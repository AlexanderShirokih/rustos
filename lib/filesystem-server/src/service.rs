//! Состояние тома и операции над деревом имён. Заём состояния заканчивается до ожидания
//! клиента либо захвата узла асинхронным обработчиком.

use alloc::{boxed::Box, collections::BTreeMap, rc::Weak, string::String};

use component_startup::{MintedSession, SessionPort};
use filesystem::{
    ByteStore, ClientId, FileSystemBackend, NodeId, NodeMetadata, OpenNode, Reader, Session,
    SessionTable, SlotIndex,
};
use filesystem_abi::{
    AccessMode, Content, FileSystemError, NodeDescriptor, NodeInfo, NodeKind, OpenFlags, Opened,
    PATH_MAX, Path, file_system, rebase,
};
use kernel_objects::{
    Delivery, IssuedHandle, MemoryRegion, OwnedHandle, Port, ReadOnlyMapping, Resource, kind,
};
use runtime::{MemoryAccess, random};

use crate::{error::no_space, io::Exchange, slots, store::StoreTable};

const DONE: u32 = 0;

#[derive(Default)]
pub(crate) struct Attachment {
    pub(crate) io: Option<Exchange>,
    pub(crate) scope: String,
}

pub(crate) struct FileSystemState {
    pub(crate) backend: Box<dyn FileSystemBackend + Send>,
    volume: u64,
    pub(crate) sessions: SessionTable<Attachment>,
    pub(crate) stores: StoreTable,
    pub(crate) locks: BTreeMap<NodeId, Weak<executor::Mutex<()>>>,
    pub(crate) slots: SlotIndex,
}

pub(crate) struct Backing {
    pub(crate) region: MemoryRegion,
    pub(crate) node: NodeId,
}

pub(crate) struct Serving<'a> {
    pub(crate) state: &'a mut FileSystemState,
    pub(crate) service: &'a SessionPort,
}

pub(crate) fn scoped<'a>(
    scope: &str,
    tail: &'a str,
    out: &'a mut [u8; PATH_MAX],
) -> Result<Path<'a>, FileSystemError> {
    let tail = Path::new(tail)?;
    if scope.is_empty() {
        return Ok(tail);
    }
    rebase(Path::new(scope)?, tail, out)
}

fn scoped_entry<'a>(
    scope: &str,
    tail: &'a str,
    out: &'a mut [u8; PATH_MAX],
) -> Result<Path<'a>, FileSystemError> {
    // Корень окна - запись каталога над ним. Операция над именем его не называет. Корень
    // монтирования у сессии без окна отвергает бекенд.
    if !scope.is_empty() && Path::new(tail)?.is_root() {
        return Err(FileSystemError::InvalidPath);
    }
    scoped(scope, tail, out)
}

impl FileSystemState {
    pub(crate) fn new(
        backend: Box<dyn FileSystemBackend + Send>,
        backing: Option<&'static ReadOnlyMapping>,
        resource: Resource,
    ) -> Self {
        Self {
            backend,
            volume: volume_number(),
            sessions: SessionTable::new(),
            stores: StoreTable::new(resource, backing),
            locks: BTreeMap::new(),
            slots: SlotIndex::new(),
        }
    }

    pub(crate) fn serves(&self, badge: u64) -> bool {
        self.sessions.get(ClientId::from_raw(badge)).is_some()
    }

    pub(crate) fn open_session(&mut self, badge: u64) -> Result<(), FileSystemError> {
        self.sessions.open(ClientId::from_raw(badge)).map(|_| ())
    }

    fn open_session_scoped(&mut self, badge: u64, scope: String) -> Result<(), FileSystemError> {
        let session = self.sessions.open(ClientId::from_raw(badge))?;
        session.attachment_mut().scope = scope;
        Ok(())
    }

    pub(crate) fn remove_session(&mut self, badge: u64) -> Option<Exchange> {
        // Нулевой значок ядро выдаёт кадру без значка. За ним сессия отсутствует.
        if badge == 0 {
            return None;
        }

        let client = ClientId::from_raw(badge);
        let mut session = self.sessions.remove(client)?;
        self.slots.forget(client);
        self.stores.depart(client);
        let exchange = session.attachment_mut().io.take();
        for open_node in session.into_open_nodes() {
            self.backend.release(&mut self.stores, open_node.node);
        }
        exchange
    }

    fn open_node(
        &mut self,
        client: ClientId,
        node: NodeId,
        mode: AccessMode,
    ) -> Result<NodeDescriptor, FileSystemError> {
        self.backend.retain(node)?;
        let fd = match self
            .sessions
            .get_mut(client)
            .and_then(|session| session.open(OpenNode { node, mode }))
        {
            Ok(fd) => fd,
            Err(error) => {
                self.backend.release(&mut self.stores, node);
                return Err(error);
            }
        };
        if let Err(error) = self.attach_reader(client, node, mode, fd) {
            let _ = self.close_node(client, fd);
            return Err(error);
        }

        Ok(fd)
    }

    fn attach_reader(
        &mut self,
        client: ClientId,
        node: NodeId,
        mode: AccessMode,
        fd: NodeDescriptor,
    ) -> Result<(), FileSystemError> {
        // Слот получает только дескриптор, читающий байты файла.
        if !mode.readable() || self.backend.metadata(node)?.kind.is_directory() {
            return Ok(());
        }

        let seq = self.slots.attach(node, client, fd.slot())?;
        let reader = Reader {
            client,
            slot: fd.slot(),
        };
        slots::show(self, node, seq, &[reader]);

        Ok(())
    }

    fn close_node(&mut self, client: ClientId, fd: NodeDescriptor) -> Result<(), FileSystemError> {
        let open_node = self.sessions.get_mut(client)?.close(fd)?;
        self.slots.detach(open_node.node, client, fd.slot());
        if let Some(slots) = slots::slots_of(self, client) {
            slots.clear(fd.slot());
        }
        // Хранилище, которое освобождает это закрытие, не уходит в отставку за закрытый
        // дескриптор.
        self.stores.forget(client, fd);
        self.backend.release(&mut self.stores, open_node.node);
        Ok(())
    }

    fn content(
        &mut self,
        client: ClientId,
        fd: NodeDescriptor,
        open_node: OpenNode,
    ) -> Result<Content<MemoryRegion>, FileSystemError> {
        let open_node = readable(open_node)?;
        if self.backend.is_pinned(open_node.node)? {
            return Err(FileSystemError::NotSupported);
        }
        let window = self.backend.read_window(open_node.node)?;

        self.stores.content(window.store, client, fd)
    }

    pub(crate) fn acknowledge(&mut self, badge: u64) {
        self.stores.acknowledge(ClientId::from_raw(badge));
    }
}

pub(crate) fn client_of(delivery: &Delivery) -> Result<ClientId, FileSystemError> {
    if delivery.badge == 0 {
        return Err(FileSystemError::NoSession);
    }

    Ok(ClientId::from_raw(delivery.badge))
}

impl Serving<'_> {
    fn backend_stores_session(
        &mut self,
        client: ClientId,
    ) -> Result<
        (
            &mut dyn FileSystemBackend,
            &mut StoreTable,
            &mut Session<Attachment>,
        ),
        FileSystemError,
    > {
        let FileSystemState {
            backend,
            stores,
            sessions,
            ..
        } = &mut *self.state;
        Ok((backend.as_mut(), stores, sessions.get_mut(client)?))
    }

    fn backing_slice(
        &mut self,
        client: ClientId,
        fd: NodeDescriptor,
    ) -> Result<Backing, FileSystemError> {
        let (backend, stores, session) = self.backend_stores_session(client)?;
        let open_node = readable(session.get(fd)?)?;
        let window = backend.read_window(open_node.node)?;
        if backend.metadata(open_node.node)?.size == 0 {
            return Err(FileSystemError::NotSupported);
        }

        Ok(Backing {
            region: stores.slice(window, open_node.mode, false)?,
            node: open_node.node,
        })
    }

    fn mint_root(&mut self, client: ClientId, path: &str) -> Result<Port, FileSystemError> {
        let mut full = [0; PATH_MAX];
        let (backend, _, session) = self.backend_stores_session(client)?;
        let root = scoped(&session.attachment().scope, path, &mut full)?;
        backend.lookup(root)?;
        let scope = window_scope(root);
        let MintedSession { badge, port } = self.service.create_session().map_err(no_space)?;
        // Сессия создаётся до того, как её капа ушла клиенту. Кадр по ней застанет
        // её созданной.
        self.state.open_session_scoped(badge.get(), scope)?;
        Ok(port)
    }
}

impl Serving<'_> {
    pub(crate) fn open(
        &mut self,
        delivery: &Delivery,
        path: &str,
        mode: AccessMode,
        flags: OpenFlags,
    ) -> Result<Opened<MemoryRegion>, FileSystemError> {
        let mut full = [0; PATH_MAX];
        let client = client_of(delivery)?;
        let (backend, stores, session) = self.backend_stores_session(client)?;
        let scope = &session.attachment().scope;
        // Корень окна - запись каталога над ним. Сессия его открывает, но не создаёт.
        let names_window_root = !scope.is_empty() && Path::new(path)?.is_root();
        let path = scoped(scope, path, &mut full)?;
        if mode.writable() && !backend.is_mutable() {
            return Err(FileSystemError::ReadOnly);
        }
        if names_window_root {
            backend.lookup(path)?;
        }
        let opened = open_in_backend(backend, stores, path, mode, flags)?;
        let node = opened.node;
        let metadata = backend.metadata(node)?;
        let fd = match self.state.open_node(client, node, mode) {
            Ok(fd) => fd,
            Err(error) => {
                // Узел, заведённый ради этого дескриптора, не сохраняется при отказе его выдачи.
                // Откат не даёт отказному вызову оставить в дереве узел без дескриптора.
                if opened.created {
                    let FileSystemState {
                        backend, stores, ..
                    } = &mut *self.state;
                    let _ = backend.unlink(stores, path, metadata.kind);
                }
                return Err(error);
            }
        };
        // Отказ выдачи содержимого оставляет открытие в силе.
        let content = flags
            .contains(OpenFlags::CONTENT)
            .then(|| self.state.content(client, fd, OpenNode { node, mode }).ok())
            .flatten();

        Ok(Opened {
            fd,
            info: node_info(self.state.volume, node, metadata),
            content,
        })
    }

    pub(crate) fn take_content(
        &mut self,
        delivery: &Delivery,
        fd: NodeDescriptor,
    ) -> Result<Content<MemoryRegion>, FileSystemError> {
        let client = client_of(delivery)?;
        let open_node = self.state.sessions.get_mut(client)?.get(fd)?;

        self.state.content(client, fd, open_node)
    }

    pub(crate) fn close(
        &mut self,
        delivery: &Delivery,
        fd: NodeDescriptor,
    ) -> Result<u32, FileSystemError> {
        let client = client_of(delivery)?;
        self.state.close_node(client, fd)?;
        Ok(DONE)
    }

    pub(crate) fn set_size(
        &mut self,
        delivery: &Delivery,
        fd: NodeDescriptor,
        size: u64,
    ) -> Result<u32, FileSystemError> {
        let (backend, stores, session) = self.backend_stores_session(client_of(delivery)?)?;
        let open_node = writable(session.get(fd)?)?;
        backend.set_size(stores, open_node.node, size)?;
        Ok(DONE)
    }

    pub(crate) fn stat(
        &mut self,
        delivery: &Delivery,
        fd: NodeDescriptor,
    ) -> Result<NodeInfo, FileSystemError> {
        let volume = self.state.volume;
        let (backend, _, session) = self.backend_stores_session(client_of(delivery)?)?;
        let open_node = readable(session.get(fd)?)?;
        let metadata = backend.metadata(open_node.node)?;

        Ok(node_info(volume, open_node.node, metadata))
    }

    pub(crate) fn rename(
        &mut self,
        delivery: &Delivery,
        from: &str,
        to: &str,
    ) -> Result<u32, FileSystemError> {
        let (mut full_from, mut full_to) = ([0; PATH_MAX], [0; PATH_MAX]);
        let (backend, stores, session) = self.backend_stores_session(client_of(delivery)?)?;
        let scope = &session.attachment().scope;
        let from = scoped_entry(scope, from, &mut full_from)?;
        let to = scoped_entry(scope, to, &mut full_to)?;
        backend.rename(stores, from, to)?;
        Ok(DONE)
    }

    pub(crate) fn unlink(
        &mut self,
        delivery: &Delivery,
        path: &str,
        expected: NodeKind,
    ) -> Result<u32, FileSystemError> {
        let mut full = [0; PATH_MAX];
        let (backend, stores, session) = self.backend_stores_session(client_of(delivery)?)?;
        let path = scoped_entry(&session.attachment().scope, path, &mut full)?;
        backend.unlink(stores, path, expected)?;
        Ok(DONE)
    }

    pub(crate) fn create_backed(
        &mut self,
        delivery: &Delivery,
        path: &str,
        region: IssuedHandle<kind::MemoryRegion>,
        size: u64,
    ) -> Result<u32, FileSystemError> {
        // Регион закрывается на любом отказе операции.
        let region = OwnedHandle::from(region);
        let client = client_of(delivery)?;
        let scope = self
            .state
            .sessions
            .get_mut(client)?
            .attachment()
            .scope
            .clone();
        let mut full = [0; PATH_MAX];
        let path = scoped_entry(&scope, path, &mut full)?;
        if !self.state.backend.is_mutable() {
            return Err(FileSystemError::ReadOnly);
        }

        let FileSystemState {
            backend, stores, ..
        } = &mut *self.state;
        let (store, capacity) = stores.import(region)?;
        if let Err(error) = backend.create_backed(path, store, size, capacity) {
            stores.release(store);
            return Err(error);
        }

        Ok(DONE)
    }

    pub(crate) fn backing_memory(
        &mut self,
        delivery: &Delivery,
        fd: NodeDescriptor,
    ) -> Result<Backing, FileSystemError> {
        client_of(delivery).and_then(|client| self.backing_slice(client, fd))
    }

    pub(crate) fn open_root(
        &mut self,
        delivery: &Delivery,
        path: &str,
    ) -> Result<kernel_objects::Session<file_system::Protocol>, FileSystemError> {
        // Порт сессии создаёт этот сервер, и он же обслуживает на нём `file_system`.
        client_of(delivery)
            .and_then(|client| self.mint_root(client, path))
            .map(kernel_objects::Session::from_handle)
    }
}

fn window_scope(root: Path<'_>) -> String {
    // Окно сессии - полный путь узла. Сужение складывается, а расширить окно обратно
    // производной нечем.
    if root.is_root() {
        return String::new();
    }
    String::from(root.as_str())
}

pub(crate) fn access_for(mode: AccessMode, region: MemoryAccess) -> MemoryAccess {
    let requested = if mode.writable() {
        MemoryAccess::RW
    } else {
        MemoryAccess::READ
    };
    // Доступ производной капы шире регионного ядро отвергает. Пересечение считает сервер.
    MemoryAccess::from_bits_truncate(requested.raw() & region.raw())
}

fn readable(open_node: OpenNode) -> Result<OpenNode, FileSystemError> {
    if open_node.mode.readable() {
        return Ok(open_node);
    }
    Err(FileSystemError::WrongMode)
}

fn writable(open_node: OpenNode) -> Result<OpenNode, FileSystemError> {
    if open_node.mode.writable() {
        return Ok(open_node);
    }
    Err(FileSystemError::WrongMode)
}

fn volume_number() -> u64 {
    let mut bytes = [0; size_of::<u64>()];
    random::fill_bytes(&mut bytes);

    u64::from_ne_bytes(bytes).max(1)
}

fn node_info(volume: u64, node: NodeId, metadata: NodeMetadata) -> NodeInfo {
    NodeInfo {
        kind: metadata.kind,
        size: metadata.size,
        volume,
        node: u64::from(node.raw()),
    }
}

struct OpenedNode {
    node: NodeId,
    created: bool,
}

fn open_in_backend(
    backend: &mut dyn FileSystemBackend,
    stores: &mut StoreTable,
    path: Path<'_>,
    mode: AccessMode,
    flags: OpenFlags,
) -> Result<OpenedNode, FileSystemError> {
    // Усечение меняет узел и подчиняется тому же режиму, что и запись.
    if flags.contains(OpenFlags::TRUNCATE) && !mode.writable() {
        return Err(FileSystemError::WrongMode);
    }
    let opened = match backend.lookup(path) {
        Ok(_) if flags.contains(OpenFlags::CREATE | OpenFlags::EXCLUSIVE) => {
            return Err(FileSystemError::AlreadyExists);
        }
        Ok(node) => OpenedNode {
            node,
            created: false,
        },
        Err(FileSystemError::NotFound) if flags.contains(OpenFlags::CREATE) => {
            let kind = if flags.contains(OpenFlags::DIRECTORY) {
                NodeKind::Directory
            } else {
                NodeKind::File
            };
            OpenedNode {
                node: backend.create(path, kind)?,
                created: true,
            }
        }
        Err(error) => return Err(error),
    };

    if flags.contains(OpenFlags::DIRECTORY) && !backend.metadata(opened.node)?.kind.is_directory() {
        return Err(FileSystemError::NotADirectory);
    }
    if flags.contains(OpenFlags::TRUNCATE) {
        backend.set_size(stores, opened.node, 0)?;
    }
    Ok(opened)
}
