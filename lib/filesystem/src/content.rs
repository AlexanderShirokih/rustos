//! Держатели выданного содержимого хранилищ и отставка освобождённых хранилищ.
//!
//! Корень освобождённого хранилища без держателей закрывается сразу. Корень с держателями
//! уходит в отставку и закрывается, когда для каждого держателя его сессия подтвердила
//! отставку следующим запросом либо сам держатель уничтожен. Место под отставку резервирует
//! выдача содержимого, и освобождение память не выделяет.

use alloc::{rc::Rc, vec::Vec};
use core::cell::RefCell;

use filesystem_abi::{FileSystemError, NodeDescriptor};

use crate::{session::ClientId, store::StoreId};

/// Держатели содержимого текущих хранилищ и отставленные корни типа `R`.
pub struct ContentHolders<R> {
    table: Rc<RefCell<Table<R>>>,
}

/// Держатель содержимого, выданного одному дескриптору сессии. Уничтожение снимает его
/// держания текущих хранилищ и подтверждает его отставки.
pub struct ContentHolder<R> {
    table: Rc<RefCell<Table<R>>>,
    key: HolderKey,
}

struct Table<R> {
    current: Vec<Current>,
    retired: Vec<Retired<R>>,
}

struct Current {
    store: StoreId,
    holders: Vec<HolderKey>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct HolderKey {
    client: ClientId,
    fd: NodeDescriptor,
}

struct Retired<R> {
    _root: R,
    holders: Vec<HolderKey>,
}

impl<R> ContentHolders<R> {
    pub fn new() -> Self {
        Self {
            table: Rc::new(RefCell::new(Table {
                current: Vec::new(),
                retired: Vec::new(),
            })),
        }
    }

    /// Держатель дескриптора `fd` сессии `client` без держаний.
    pub fn holder(&self, client: ClientId, fd: NodeDescriptor) -> ContentHolder<R> {
        ContentHolder {
            table: Rc::clone(&self.table),
            key: HolderKey { client, fd },
        }
    }

    /// Освобождает хранилище `store` с корнем `root`. Корень без держателей закрывается сразу,
    /// с держателями уходит в отставку. Номер `store` после вызова держателей не имеет.
    pub fn release(&self, store: StoreId, root: R) {
        let mut table = self.table.borrow_mut();
        let Some(position) = table
            .current
            .iter()
            .position(|current| current.store == store)
        else {
            return;
        };

        let Current { holders, .. } = table.current.swap_remove(position);
        // Место под запись зарезервировал `hold`, и вставка не выделяет память.
        table.retired.push(Retired {
            _root: root,
            holders,
        });
    }

    /// Подтверждает отставки сессии `client`. Корень, который больше никто не держит,
    /// закрывается.
    pub fn acknowledge(&self, client: ClientId) {
        self.table
            .borrow_mut()
            .confirm(|holder| holder.client == client);
    }
}

impl<R> Default for ContentHolders<R> {
    fn default() -> Self {
        Self::new()
    }
}

impl<R> ContentHolder<R> {
    /// Записывает выдачу содержимого хранилища `store`. Повторная выдача держание не
    /// удваивает. Без места под держание и его будущую отставку - `NoSpace`, и держание не
    /// записывается.
    pub fn hold(&self, store: StoreId) -> Result<(), FileSystemError> {
        let mut table = self.table.borrow_mut();
        let table = &mut *table;
        // Каждое текущее хранилище уходит в отставку одной записью.
        table
            .retired
            .try_reserve(table.current.len().saturating_add(1))
            .map_err(|_| FileSystemError::NoSpace)?;
        match table
            .current
            .iter_mut()
            .find(|current| current.store == store)
        {
            Some(current) if current.holders.contains(&self.key) => {}
            Some(current) => try_push(&mut current.holders, self.key)?,
            None => {
                let mut holders = Vec::new();
                try_push(&mut holders, self.key)?;
                try_push(&mut table.current, Current { store, holders })?;
            }
        }

        Ok(())
    }
}

impl<R> Drop for ContentHolder<R> {
    fn drop(&mut self) {
        // Держатель не хранится в таблице и не уничтожается под её заёмом.
        let mut table = self.table.borrow_mut();
        let key = self.key;
        table.current.retain_mut(|current| {
            current.holders.retain(|holder| *holder != key);
            !current.holders.is_empty()
        });
        table.confirm(|holder| *holder == key);
    }
}

impl<R> Table<R> {
    fn confirm(&mut self, confirmed: impl Fn(&HolderKey) -> bool) {
        if self.retired.is_empty() {
            return;
        }

        for retired in &mut self.retired {
            retired.holders.retain(|holder| !confirmed(holder));
        }
        self.retired.retain(|retired| !retired.holders.is_empty());
    }
}

fn try_push<T>(items: &mut Vec<T>, item: T) -> Result<(), FileSystemError> {
    items.try_reserve(1).map_err(|_| FileSystemError::NoSpace)?;
    items.push(item);

    Ok(())
}

#[cfg(test)]
mod tests {
    use alloc::rc::Rc;
    use core::cell::Cell;
    use std::vec::Vec;

    use super::*;

    struct Root(Rc<Cell<usize>>);

    impl Drop for Root {
        fn drop(&mut self) {
            self.0.set(self.0.get() + 1);
        }
    }

    const STORE: StoreId = StoreId::from_raw(3);
    const ALICE: ClientId = ClientId::from_raw(1);
    const BOB: ClientId = ClientId::from_raw(2);
    const CAROL: ClientId = ClientId::from_raw(3);

    fn fd(raw: u32) -> NodeDescriptor {
        NodeDescriptor::from_raw(raw)
    }

    fn root(drops: &Rc<Cell<usize>>) -> Root {
        Root(Rc::clone(drops))
    }

    #[test]
    fn a_root_without_holders_closes_on_release() {
        let drops = Rc::new(Cell::new(0));
        let holders = ContentHolders::new();

        holders.release(STORE, root(&drops));

        assert_eq!(drops.get(), 1);
    }

    #[test]
    fn a_retired_root_closes_after_every_holder_acknowledged() {
        let drops = Rc::new(Cell::new(0));
        let holders = ContentHolders::new();
        let alice = holders.holder(ALICE, fd(1));
        let bob = holders.holder(BOB, fd(4));
        alice.hold(STORE).unwrap();
        bob.hold(STORE).unwrap();
        bob.hold(STORE).unwrap();
        assert_eq!(
            holders
                .table
                .borrow()
                .current
                .first()
                .map(|current| current.holders.len()),
            Some(2)
        );

        holders.release(STORE, root(&drops));
        holders.acknowledge(CAROL);
        holders.acknowledge(ALICE);
        assert_eq!(drops.get(), 0);

        holders.acknowledge(BOB);
        assert_eq!(drops.get(), 1);
    }

    #[test]
    fn an_acknowledgement_before_release_confirms_nothing() {
        let drops = Rc::new(Cell::new(0));
        let holders = ContentHolders::new();
        let alice = holders.holder(ALICE, fd(1));
        alice.hold(STORE).unwrap();

        holders.acknowledge(ALICE);
        holders.release(STORE, root(&drops));
        assert_eq!(drops.get(), 0);

        holders.acknowledge(ALICE);
        assert_eq!(drops.get(), 1);
    }

    #[test]
    fn a_dropped_holder_releases_only_its_own_holding() {
        let drops = Rc::new(Cell::new(0));
        let holders = ContentHolders::new();
        let shared = StoreId::from_raw(4);
        let first = holders.holder(ALICE, fd(1));
        let second = holders.holder(ALICE, fd(2));
        let bob = holders.holder(BOB, fd(2));
        first.hold(STORE).unwrap();
        first.hold(shared).unwrap();
        second.hold(shared).unwrap();
        bob.hold(shared).unwrap();

        drop(first);
        holders.release(STORE, root(&drops));
        assert_eq!(drops.get(), 1);

        holders.release(shared, root(&drops));
        holders.acknowledge(BOB);
        assert_eq!(drops.get(), 1);
        holders.acknowledge(ALICE);
        assert_eq!(drops.get(), 2);
    }

    // Сессия, ушедшая без следующего запроса, не оставляет отставленный корень открытым.
    #[test]
    fn a_dropped_holder_confirms_its_retirements() {
        let drops = Rc::new(Cell::new(0));
        let holders = ContentHolders::new();
        let alice = holders.holder(ALICE, fd(1));
        let bob = holders.holder(BOB, fd(1));
        alice.hold(STORE).unwrap();
        bob.hold(STORE).unwrap();

        holders.release(STORE, root(&drops));
        drop(alice);
        assert_eq!(drops.get(), 0);

        drop(bob);
        assert_eq!(drops.get(), 1);
    }

    #[test]
    fn retired_roots_stay_within_the_live_holders() {
        const SESSIONS: usize = 4;
        const STEPS: usize = 4000;

        let drops = Rc::new(Cell::new(0));
        let holders = ContentHolders::new();
        // Новое хранилище занимает первый свободный номер до освобождения прежнего, и номера
        // растущего файла чередуются.
        let mut current = StoreId::from_raw(0);
        let mut releases = 0;
        let mut live: Vec<Option<ContentHolder<Root>>> = (0..SESSIONS).map(|_| None).collect();
        let mut state = 0x2545_F491_u64;
        for _ in 0..STEPS {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let index = (state >> 33) as usize % SESSIONS;
            let client = ClientId::from_raw(1 + index as u64);
            let slot = &mut live[index];
            match (state >> 40) % 5 {
                0 => {
                    holders.acknowledge(client);
                    slot.get_or_insert_with(|| holders.holder(client, fd(1)))
                        .hold(current)
                        .unwrap();
                }
                1 => {
                    holders.release(current, root(&drops));
                    releases += 1;
                    current = StoreId::from_raw(1 - current.raw());
                }
                2 => {
                    holders.acknowledge(client);
                    *slot = None;
                }
                3 => holders.acknowledge(client),
                _ => *slot = None,
            }

            let retired = holders.table.borrow().retired.len();
            assert!(retired <= live.iter().flatten().count());
            assert_eq!(drops.get() + retired, releases);
        }
    }
}
