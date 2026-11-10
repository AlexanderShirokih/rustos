//! Состояние клиентов сервера: таблица сессий и открытые узлы внутри каждой.

use alloc::{
    collections::{BTreeMap, btree_map::Entry},
    vec::Vec,
};
use core::num::NonZeroU16;

use filesystem_abi::{AccessMode, FileSystemError, NodeDescriptor, node_slot::NODE_SLOT_COUNT};

use crate::node::NodeId;

/// Ключ клиента в таблице сессий. Значение назначает сервер при выдаче
/// клиенту capability его сессии.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ClientId(u64);

/// Узел, открытый сессией: его идентичность вместе с режимом доступа.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenNode {
    pub node: NodeId,
    pub mode: AccessMode,
}

struct DescriptorSlot<D> {
    generation: u16,
    occupant: Option<Occupant<D>>,
}

struct Occupant<D> {
    node: OpenNode,
    attachment: D,
}

impl<D> DescriptorSlot<D> {
    const fn fresh() -> Self {
        Self {
            generation: 0,
            occupant: None,
        }
    }

    fn is_vacant(&self) -> bool {
        // Исчерпанное поколение выводит слот из оборота. Иначе дескриптор повторит значение
        // жившего когда-то.
        self.occupant.is_none() && self.generation < u16::MAX
    }

    fn occupy(&mut self, slot: u32, open_node: OpenNode, attachment: D) -> NodeDescriptor {
        let issued = NonZeroU16::MIN.saturating_add(self.generation);
        self.generation = issued.get();
        self.occupant = Some(Occupant {
            node: open_node,
            attachment,
        });
        NodeDescriptor::pack(issued, slot)
    }

    fn issued(&self, fd: NodeDescriptor) -> bool {
        self.generation == fd.generation()
    }
}

/// Открытые узлы одного клиента вместе с прикреплением `A`, которое
/// сервер держит при сессии, и прикреплением `D` каждого открытого дескриптора.
pub struct Session<A, D> {
    attachment: A,
    open_nodes: Vec<DescriptorSlot<D>>,
}

/// Сессии по ключу клиента.
pub struct SessionTable<A, D> {
    sessions: BTreeMap<ClientId, Session<A, D>>,
}

impl ClientId {
    pub const fn from_raw(raw: u64) -> Self {
        Self(raw)
    }

    pub const fn raw(self) -> u64 {
        self.0
    }
}

impl<A, D> Session<A, D> {
    pub fn attachment(&self) -> &A {
        &self.attachment
    }

    pub fn attachment_mut(&mut self) -> &mut A {
        &mut self.attachment
    }

    /// Узел, открытый под дескриптором `fd`. Дескриптор вне сессии либо с ушедшим
    /// поколением - `BadDescriptor`.
    pub fn get(&self, fd: NodeDescriptor) -> Result<OpenNode, FileSystemError> {
        self.open_nodes
            .get(fd.slot() as usize)
            .filter(|slot| slot.issued(fd))
            .and_then(|slot| slot.occupant.as_ref())
            .map(|occupant| occupant.node)
            .ok_or(FileSystemError::BadDescriptor)
    }

    /// Прикрепление открытого дескриптора `fd`. Оно уничтожается при закрытии дескриптора и
    /// при снятии сессии.
    /// Дескриптор вне сессии либо с ушедшим поколением - `BadDescriptor`.
    pub fn descriptor_mut(&mut self, fd: NodeDescriptor) -> Result<&mut D, FileSystemError> {
        self.issued_mut(fd)?
            .occupant
            .as_mut()
            .map(|occupant| &mut occupant.attachment)
            .ok_or(FileSystemError::BadDescriptor)
    }

    /// Забирает у сессии её открытые узлы. Держателей с этих узлов снимает вызывающий.
    pub fn into_open_nodes(self) -> impl Iterator<Item = OpenNode> {
        self.open_nodes
            .into_iter()
            .filter_map(|slot| slot.occupant.map(|occupant| occupant.node))
    }

    /// Закрывает узел, освобождая его слот под выдачу со свежим поколением.
    pub fn close(&mut self, fd: NodeDescriptor) -> Result<OpenNode, FileSystemError> {
        self.issued_mut(fd)?
            .occupant
            .take()
            .map(|occupant| occupant.node)
            .ok_or(FileSystemError::BadDescriptor)
    }

    fn issued_mut(
        &mut self,
        fd: NodeDescriptor,
    ) -> Result<&mut DescriptorSlot<D>, FileSystemError> {
        self.open_nodes
            .get_mut(fd.slot() as usize)
            .filter(|slot| slot.issued(fd))
            .ok_or(FileSystemError::BadDescriptor)
    }
}

impl<A, D: Default> Session<A, D> {
    /// Открывает дескриптор, занимая свободный слот. Сверх потолка -
    /// `TooManyOpenFiles`. Значение дескриптора содержит поколение слота. Отставший
    /// вызов по закрытому дескриптору не попадает в новый узел этого слота.
    pub fn open(&mut self, open_node: OpenNode) -> Result<NodeDescriptor, FileSystemError> {
        let slot = match self.open_nodes.iter().position(DescriptorSlot::is_vacant) {
            Some(slot) => slot,
            None if self.open_nodes.len() < NODE_SLOT_COUNT => {
                self.open_nodes.push(DescriptorSlot::fresh());
                self.open_nodes.len() - 1
            }
            None => return Err(FileSystemError::TooManyOpenFiles),
        };
        let index = u32::try_from(slot).map_err(|_| FileSystemError::TooManyOpenFiles)?;
        let descriptor = self
            .open_nodes
            .get_mut(slot)
            .ok_or(FileSystemError::TooManyOpenFiles)?;
        Ok(descriptor.occupy(index, open_node, D::default()))
    }
}

impl<A: Default, D> Default for Session<A, D> {
    fn default() -> Self {
        Self {
            attachment: A::default(),
            open_nodes: Vec::new(),
        }
    }
}

impl<A, D> SessionTable<A, D> {
    pub const fn new() -> Self {
        Self {
            sessions: BTreeMap::new(),
        }
    }

    pub fn get(&self, client: ClientId) -> Option<&Session<A, D>> {
        self.sessions.get(&client)
    }

    /// Снимает сессию с таблицы и отдаёт её вызывающему вместе с открытыми узлами и
    /// прикреплением. Держателей узлов снимает вызывающий, обойдя
    /// [`Session::into_open_nodes`]. Незнакомый ключ - `None`.
    pub fn remove(&mut self, client: ClientId) -> Option<Session<A, D>> {
        self.sessions.remove(&client)
    }

    /// Сессия клиента. Незнакомый ключ - `NoSession`.
    pub fn get_mut(&mut self, client: ClientId) -> Result<&mut Session<A, D>, FileSystemError> {
        self.sessions
            .get_mut(&client)
            .ok_or(FileSystemError::NoSession)
    }
}

impl<A: Default, D> SessionTable<A, D> {
    /// Создаёт сессию клиента с прикреплением по умолчанию. Занятый ключ -
    /// `AlreadyExists`.
    ///
    /// Единственный способ создать сессию. Кадр сессии не создаёт. Явность отделяет
    /// отставший кадр ушедшего клиента от живой сессии и от убранной, чьё событие
    /// об уходе уже прочитано.
    pub fn open(&mut self, client: ClientId) -> Result<&mut Session<A, D>, FileSystemError> {
        match self.sessions.entry(client) {
            Entry::Occupied(_) => Err(FileSystemError::AlreadyExists),
            Entry::Vacant(slot) => Ok(slot.insert(Session::default())),
        }
    }
}

impl<A, D> Default for SessionTable<A, D> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use std::rc::Rc;

    use filesystem_abi::{AccessMode, FileSystemError, NodeDescriptor};

    use super::{ClientId, NODE_SLOT_COUNT, OpenNode, Session, SessionTable};
    use crate::node::NodeId;

    const ALICE: ClientId = ClientId::from_raw(1);
    const BOB: ClientId = ClientId::from_raw(2);

    fn open_node(node: u32) -> OpenNode {
        OpenNode {
            node: NodeId::from_raw(node),
            mode: AccessMode::Read,
        }
    }

    fn table() -> SessionTable<(), ()> {
        SessionTable::new()
    }

    fn session(sessions: &mut SessionTable<(), ()>, client: ClientId) -> &mut Session<(), ()> {
        sessions.get_mut(client).expect("established session")
    }

    #[test]
    fn session_appears_only_when_opened() {
        let mut sessions = table();
        assert_eq!(
            sessions.get_mut(ALICE).err(),
            Some(FileSystemError::NoSession)
        );
        sessions.open(ALICE).expect("open");
        assert!(sessions.get(ALICE).is_some());
        assert_eq!(
            sessions.get_mut(BOB).err(),
            Some(FileSystemError::NoSession)
        );
    }

    #[test]
    fn opening_an_established_session_is_rejected() {
        let mut sessions = table();
        sessions.open(ALICE).expect("open");
        assert_eq!(
            sessions.open(ALICE).err(),
            Some(FileSystemError::AlreadyExists)
        );
    }

    #[test]
    fn descriptors_are_isolated_between_sessions() {
        let mut sessions = table();
        let alice = sessions
            .open(ALICE)
            .expect("open")
            .open(open_node(7))
            .expect("open");
        let bob = sessions
            .open(BOB)
            .expect("open")
            .open(open_node(9))
            .expect("open");
        assert_eq!(alice, bob);

        assert_eq!(session(&mut sessions, ALICE).get(alice), Ok(open_node(7)));
        assert_eq!(session(&mut sessions, BOB).get(bob), Ok(open_node(9)));

        // Закрытие у одного клиента не трогает одноимённый номер у другого.
        assert_eq!(session(&mut sessions, ALICE).close(alice), Ok(open_node(7)));
        assert_eq!(
            session(&mut sessions, ALICE).get(alice),
            Err(FileSystemError::BadDescriptor)
        );
        assert_eq!(session(&mut sessions, BOB).get(bob), Ok(open_node(9)));
    }

    #[test]
    fn unknown_and_closed_descriptors_are_rejected() {
        let mut sessions = table();
        let session = sessions.open(ALICE).expect("open");
        let fd = session.open(open_node(7)).expect("open");
        assert_eq!(
            session.get(NodeDescriptor::from_raw(fd.raw() + 1)),
            Err(FileSystemError::BadDescriptor)
        );
        assert_eq!(session.close(fd), Ok(open_node(7)));
        assert_eq!(session.close(fd), Err(FileSystemError::BadDescriptor));
    }

    #[test]
    fn closed_slot_is_reused_under_a_fresh_descriptor() {
        let mut sessions = table();
        let session = sessions.open(ALICE).expect("open");
        let first = session.open(open_node(7)).expect("open");
        let second = session.open(open_node(8)).expect("open");
        assert_eq!(session.close(first), Ok(open_node(7)));

        // Слот переиспользуется, а значение дескриптора - нет: поколение слота ушло вперёд.
        let reopened = session.open(open_node(9)).expect("open");
        assert_eq!(reopened.slot(), first.slot());
        assert_ne!(reopened, first);
        assert_eq!(session.get(second), Ok(open_node(8)));
    }

    #[test]
    fn stale_descriptor_of_a_reused_slot_is_rejected() {
        let mut sessions = table();
        let session = sessions.open(ALICE).expect("open");
        let stale = session.open(open_node(7)).expect("open");
        assert_eq!(session.close(stale), Ok(open_node(7)));
        let fresh = session.open(open_node(9)).expect("open");
        assert_eq!(fresh.slot(), stale.slot());

        // Отставший вызов закрытым дескриптором не достаёт до нового узла слота.
        assert_eq!(session.get(stale), Err(FileSystemError::BadDescriptor));
        assert_eq!(session.close(stale), Err(FileSystemError::BadDescriptor));
        assert_eq!(session.get(fresh), Ok(open_node(9)));
    }

    #[test]
    fn descriptor_limit_is_enforced_per_session() {
        let mut sessions = table();
        let session = sessions.open(ALICE).expect("open");
        let first = session.open(open_node(7)).expect("open within the limit");
        for _ in 1..NODE_SLOT_COUNT {
            session.open(open_node(7)).expect("open within the limit");
        }
        assert_eq!(
            session.open(open_node(7)),
            Err(FileSystemError::TooManyOpenFiles)
        );

        // Потолок считает открытые дескрипторы, без учёта выданных когда-либо.
        assert_eq!(session.close(first), Ok(open_node(7)));
        let reopened = session.open(open_node(8)).expect("open");
        assert_eq!(reopened.slot(), first.slot());

        // Потолок принадлежит каждой сессии по отдельности.
        assert!(sessions.open(BOB).expect("open").open(open_node(7)).is_ok());
    }

    #[test]
    fn removed_session_forgets_its_descriptors() {
        let mut sessions = table();
        sessions
            .open(ALICE)
            .expect("open")
            .open(open_node(7))
            .expect("open");
        assert!(sessions.remove(ALICE).is_some());
        assert!(sessions.get(ALICE).is_none());
        assert!(sessions.remove(ALICE).is_none());
        // Кадр убранной сессии её не воскрешает.
        assert_eq!(
            sessions.get_mut(ALICE).err(),
            Some(FileSystemError::NoSession)
        );
    }

    #[test]
    fn attachment_is_owned_by_the_session() {
        let mut sessions: SessionTable<u32, ()> = SessionTable::new();
        *sessions.open(ALICE).expect("open").attachment_mut() = 42;
        assert_eq!(*sessions.open(BOB).expect("open").attachment(), 0);
        assert_eq!(
            *sessions.get_mut(ALICE).expect("established").attachment(),
            42
        );
    }

    #[test]
    fn a_descriptor_attachment_lives_until_its_descriptor_closes() {
        let probe = Rc::new(());
        let mut sessions: SessionTable<(), Option<Rc<()>>> = SessionTable::new();
        let session = sessions.open(ALICE).expect("open");
        let closed = session.open(open_node(7)).expect("open");
        let kept = session.open(open_node(8)).expect("open");
        *session.descriptor_mut(closed).expect("open") = Some(Rc::clone(&probe));
        *session.descriptor_mut(kept).expect("open") = Some(Rc::clone(&probe));

        session.close(closed).expect("close");
        assert_eq!(Rc::strong_count(&probe), 2);
        assert_eq!(
            session.descriptor_mut(closed).err(),
            Some(FileSystemError::BadDescriptor)
        );
        let reopened = session.open(open_node(9)).expect("open");
        assert!(session.descriptor_mut(reopened).expect("open").is_none());

        drop(sessions.remove(ALICE));
        assert_eq!(Rc::strong_count(&probe), 1);
    }
}
