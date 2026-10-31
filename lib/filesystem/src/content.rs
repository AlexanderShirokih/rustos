//! Держатели выданного содержимого хранилищ и отставка освобождённых хранилищ.
//!
//! Корень освобождённого хранилища без держателей закрывается сразу. Корень с держателями
//! уходит в отставку и закрывается, когда каждая сессия-держатель подтвердила отставку
//! следующим запросом либо ушла. Место под отставку резервирует выдача содержимого, и
//! освобождение память не выделяет.

use alloc::vec::Vec;

use filesystem_abi::{FileSystemError, NodeDescriptor};

use crate::{session::ClientId, store::StoreId};

/// Держатели содержимого текущих хранилищ и отставленные корни типа `R`.
pub struct ContentHolders<R> {
    current: Vec<Current>,
    retired: Vec<Retired<R>>,
}

struct Current {
    store: StoreId,
    holders: Vec<Holder>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Holder {
    client: ClientId,
    fd: NodeDescriptor,
}

struct Retired<R> {
    _root: R,
    holders: Vec<Holder>,
}

impl<R> ContentHolders<R> {
    pub const fn new() -> Self {
        Self {
            current: Vec::new(),
            retired: Vec::new(),
        }
    }

    /// Записывает выдачу содержимого хранилища `store` дескриптору `fd` сессии `client`.
    /// Повторная выдача той же паре держание не удваивает. Без места под держание и его
    /// будущую отставку - `NoSpace`, и держание не записывается.
    pub fn hold(
        &mut self,
        store: StoreId,
        client: ClientId,
        fd: NodeDescriptor,
    ) -> Result<(), FileSystemError> {
        let no_space = |_| FileSystemError::NoSpace;
        // Каждое текущее хранилище уходит в отставку одной записью.
        self.retired
            .try_reserve(self.current.len().saturating_add(1))
            .map_err(no_space)?;
        let holder = Holder { client, fd };
        match self
            .current
            .iter_mut()
            .find(|current| current.store == store)
        {
            Some(current) if current.holders.contains(&holder) => {}
            Some(current) => {
                current.holders.try_reserve(1).map_err(no_space)?;
                current.holders.push(holder);
            }
            None => {
                let mut holders = Vec::new();
                holders.try_reserve(1).map_err(no_space)?;
                holders.push(holder);
                self.current.try_reserve(1).map_err(no_space)?;
                self.current.push(Current { store, holders });
            }
        }

        Ok(())
    }

    /// Освобождает хранилище `store` с корнем `root`. Корень без держателей закрывается сразу,
    /// с держателями уходит в отставку. Номер `store` после вызова держателей не имеет.
    pub fn release(&mut self, store: StoreId, root: R) {
        let Some(position) = self
            .current
            .iter()
            .position(|current| current.store == store)
        else {
            return;
        };

        let Current { holders, .. } = self.current.swap_remove(position);
        // Место под запись зарезервировал `hold`, и вставка не выделяет память.
        self.retired.push(Retired {
            _root: root,
            holders,
        });
    }

    /// Подтверждает отставки сессии `client`. Корень, который больше никто не держит,
    /// закрывается.
    pub fn acknowledge(&mut self, client: ClientId) {
        if self.retired.is_empty() {
            return;
        }

        for retired in &mut self.retired {
            retired.holders.retain(|holder| holder.client != client);
        }
        self.retired.retain(|retired| !retired.holders.is_empty());
    }

    /// Снимает держание текущего хранилища дескриптором `fd` сессии `client`.
    pub fn forget(&mut self, client: ClientId, fd: NodeDescriptor) {
        let closed = Holder { client, fd };
        self.current.retain_mut(|current| {
            current.holders.retain(|holder| *holder != closed);
            !current.holders.is_empty()
        });
    }

    /// Снимает держания ушедшей сессии `client` и подтверждает её отставки.
    pub fn depart(&mut self, client: ClientId) {
        self.current.retain_mut(|current| {
            current.holders.retain(|holder| holder.client != client);
            !current.holders.is_empty()
        });
        self.acknowledge(client);
    }
}

impl<R> Default for ContentHolders<R> {
    fn default() -> Self {
        Self::new()
    }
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
        let mut holders = ContentHolders::new();

        holders.release(STORE, root(&drops));

        assert_eq!(drops.get(), 1);
    }

    #[test]
    fn a_retired_root_closes_after_every_holder_acknowledged() {
        let drops = Rc::new(Cell::new(0));
        let mut holders = ContentHolders::new();
        holders.hold(STORE, ALICE, fd(1)).unwrap();
        holders.hold(STORE, BOB, fd(4)).unwrap();
        holders.hold(STORE, BOB, fd(4)).unwrap();
        assert_eq!(
            holders.current.first().map(|current| current.holders.len()),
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
        let mut holders = ContentHolders::new();
        holders.hold(STORE, ALICE, fd(1)).unwrap();

        holders.acknowledge(ALICE);
        holders.release(STORE, root(&drops));
        assert_eq!(drops.get(), 0);

        holders.acknowledge(ALICE);
        assert_eq!(drops.get(), 1);
    }

    #[test]
    fn a_closed_descriptor_drops_only_its_own_holding() {
        let drops = Rc::new(Cell::new(0));
        let mut holders = ContentHolders::new();
        let shared = StoreId::from_raw(4);
        holders.hold(STORE, ALICE, fd(1)).unwrap();
        holders.hold(shared, ALICE, fd(1)).unwrap();
        holders.hold(shared, ALICE, fd(2)).unwrap();
        holders.hold(shared, BOB, fd(2)).unwrap();

        holders.forget(ALICE, fd(1));
        holders.release(STORE, root(&drops));
        assert_eq!(drops.get(), 1);

        holders.release(shared, root(&drops));
        holders.acknowledge(BOB);
        assert_eq!(drops.get(), 1);
        holders.acknowledge(ALICE);
        assert_eq!(drops.get(), 2);
    }

    #[test]
    fn a_departed_session_confirms_its_retirements_and_drops_its_holdings() {
        let drops = Rc::new(Cell::new(0));
        let mut holders = ContentHolders::new();
        let next = StoreId::from_raw(4);
        holders.hold(STORE, ALICE, fd(1)).unwrap();
        holders.release(STORE, root(&drops));
        holders.hold(next, ALICE, fd(1)).unwrap();
        holders.hold(next, BOB, fd(1)).unwrap();

        holders.depart(ALICE);
        assert_eq!(drops.get(), 1);

        holders.release(next, root(&drops));
        assert_eq!(drops.get(), 1);
        holders.acknowledge(BOB);
        assert_eq!(drops.get(), 2);
    }

    #[test]
    fn retired_roots_stay_within_the_open_pairs_with_content() {
        const SESSIONS: u64 = 4;
        const STEPS: usize = 4000;

        let drops = Rc::new(Cell::new(0));
        let mut holders = ContentHolders::new();
        // Новое хранилище занимает первый свободный номер до освобождения прежнего, и номера
        // растущего файла чередуются.
        let mut current = StoreId::from_raw(0);
        let mut releases = 0;
        let mut with_content: Vec<ClientId> = Vec::new();
        let mut state = 0x2545_F491_u64;
        for _ in 0..STEPS {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let client = ClientId::from_raw(1 + (state >> 33) % SESSIONS);
            match (state >> 40) % 5 {
                0 => {
                    holders.acknowledge(client);
                    holders.hold(current, client, fd(1)).unwrap();
                    if !with_content.contains(&client) {
                        with_content.push(client);
                    }
                }
                1 => {
                    holders.release(current, root(&drops));
                    releases += 1;
                    current = StoreId::from_raw(1 - current.raw());
                }
                2 => {
                    holders.acknowledge(client);
                    holders.forget(client, fd(1));
                    with_content.retain(|open| *open != client);
                }
                3 => holders.acknowledge(client),
                _ => {
                    holders.depart(client);
                    with_content.retain(|open| *open != client);
                }
            }

            assert!(holders.retired.len() <= with_content.len());
            assert_eq!(drops.get() + holders.retired.len(), releases);
        }
    }
}
