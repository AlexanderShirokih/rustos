//! Состояние тома и операции над деревом имён. Заём состояния заканчивается до ожидания
//! клиента либо бекенда.

use alloc::{
    collections::BTreeMap,
    rc::{Rc, Weak},
    string::String,
    vec::Vec,
};

use component_startup::MintedSession;
use filesystem::{
    ClientId, ContentHolder, FileSystemBackend, NodeId, NodeMetadata, OpenNode, SessionTable,
    SlotIndex, StoreId,
};
use filesystem_abi::{
    AccessMode, Content, FileSystemError, NodeDescriptor, NodeInfo, NodeKind, OpenFlags, Opened,
    PATH_MAX, Path, file_system, rebase,
};
use kernel_objects::{
    Delivery, IssuedHandle, MemoryRegion, OwnedHandle, Port, ReadOnlyMapping, Resource, kind,
};
use runtime::{MemoryAccess, random};

use crate::{error::no_space, io::Exchange, server::Shared, slots, store::StoreTable};

const DONE: u32 = 0;

#[derive(Default)]
pub(crate) struct Attachment {
    pub(crate) io: Option<Exchange>,
    pub(crate) scope: String,
}

pub(crate) struct FileSystemState<B> {
    pub(crate) backend: Rc<B>,
    volume: u64,
    pub(crate) sessions: SessionTable<Attachment, Option<ContentHolder<MemoryRegion>>>,
    pub(crate) stores: Rc<StoreTable>,
    pub(crate) locks: BTreeMap<NodeId, Weak<executor::Mutex<()>>>,
    pub(crate) slots: SlotIndex,
}

pub(crate) struct Departed {
    pub(crate) exchange: Option<Exchange>,
    pub(crate) nodes: Vec<NodeId>,
}

pub(crate) struct Backing {
    pub(crate) region: MemoryRegion,
    pub(crate) node: NodeId,
}

pub(crate) struct Serving<'a, B> {
    pub(crate) shared: &'a Rc<Shared<B>>,
    pub(crate) volume: usize,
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

impl<B> FileSystemState<B> {
    pub(crate) fn new(
        backend: B,
        backing: Option<&'static ReadOnlyMapping>,
        resource: Resource,
    ) -> Self {
        Self {
            backend: Rc::new(backend),
            volume: volume_number(),
            sessions: SessionTable::new(),
            stores: Rc::new(StoreTable::new(resource, backing)),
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

    pub(crate) fn remove_session(&mut self, badge: u64) -> Option<Departed> {
        // Нулевой значок ядро выдаёт кадру без значка. За ним сессия отсутствует.
        if badge == 0 {
            return None;
        }

        let client = ClientId::from_raw(badge);
        let mut session = self.sessions.remove(client)?;
        self.slots.forget(client);
        let exchange = session.attachment_mut().io.take();
        let nodes = session
            .into_open_nodes()
            .map(|open_node| open_node.node)
            .collect();

        Some(Departed { exchange, nodes })
    }

    pub(crate) fn acknowledge(&mut self, badge: u64) {
        self.stores.acknowledge(ClientId::from_raw(badge));
    }

    fn content(
        &mut self,
        client: ClientId,
        fd: NodeDescriptor,
        store: StoreId,
    ) -> Result<Content<MemoryRegion>, FileSystemError> {
        let holder = self
            .sessions
            .get_mut(client)?
            .descriptor_mut(fd)?
            .get_or_insert_with(|| self.stores.holder(client, fd));
        self.stores.content(store, holder)
    }

    fn scope(&self, client: ClientId) -> Result<String, FileSystemError> {
        let session = self
            .sessions
            .get(client)
            .ok_or(FileSystemError::NoSession)?;
        Ok(session.attachment().scope.clone())
    }
}

pub(crate) fn client_of(delivery: &Delivery) -> Result<ClientId, FileSystemError> {
    if delivery.badge == 0 {
        return Err(FileSystemError::NoSession);
    }

    Ok(ClientId::from_raw(delivery.badge))
}

impl<B: FileSystemBackend + 'static> Serving<'_, B> {
    pub(crate) fn state<T>(
        &self,
        operation: impl FnOnce(&mut FileSystemState<B>) -> Result<T, FileSystemError>,
    ) -> Result<T, FileSystemError> {
        self.shared.with_state(self.volume, operation)
    }

    fn parts(&self) -> Result<(Rc<B>, Rc<StoreTable>), FileSystemError> {
        self.shared.parts(self.volume)
    }

    fn descriptor(
        &self,
        client: ClientId,
        fd: NodeDescriptor,
    ) -> Result<OpenNode, FileSystemError> {
        self.state(|state| state.sessions.get_mut(client)?.get(fd))
    }

    async fn open_node(
        &self,
        client: ClientId,
        node: NodeId,
        mode: AccessMode,
        kind: NodeKind,
    ) -> Result<NodeDescriptor, FileSystemError> {
        let (backend, _) = self.parts()?;
        backend.retain(node).await?;
        let fd = match self.state(|state| {
            state
                .sessions
                .get_mut(client)
                .and_then(|session| session.open(OpenNode { node, mode }))
        }) {
            Ok(fd) => fd,
            Err(error) => {
                self.shared.release(self.volume, [node]);
                return Err(error);
            }
        };
        if let Err(error) = self.attach_reader(client, node, mode, kind, fd).await {
            let _ = self.close_node(client, fd);
            return Err(error);
        }

        Ok(fd)
    }

    async fn attach_reader(
        &self,
        client: ClientId,
        node: NodeId,
        mode: AccessMode,
        kind: NodeKind,
        fd: NodeDescriptor,
    ) -> Result<(), FileSystemError> {
        // Слот получает только дескриптор, читающий байты файла.
        if !mode.readable() || kind.is_directory() {
            return Ok(());
        }

        let reader = filesystem::Reader {
            client,
            slot: fd.slot(),
        };
        let seq = self.state(|state| {
            let seq = state.slots.attach(node, client, fd.slot())?;
            slots::begin(state, seq, &[reader]);
            Ok(seq)
        })?;
        slots::publish(self.shared.clone(), self.volume, node, seq, Some(reader)).await;

        Ok(())
    }

    fn close_node(&self, client: ClientId, fd: NodeDescriptor) -> Result<(), FileSystemError> {
        let node = self.state(|state| {
            // Держатель содержимого уничтожается вместе с дескриптором, и хранилище, которое
            // освобождает это закрытие, не уходит в отставку за закрытый дескриптор.
            let open_node = state.sessions.get_mut(client)?.close(fd)?;
            state.slots.detach(open_node.node, client, fd.slot());
            if let Some(slots) = slots::slots_of(state, client) {
                slots.clear(fd.slot());
            }
            Ok(open_node.node)
        })?;
        // Снятие держателя ждёт бекенд, и закрытие отдаёт его задаче.
        self.shared.release(self.volume, [node]);
        Ok(())
    }

    async fn content(
        &self,
        client: ClientId,
        fd: NodeDescriptor,
        open_node: OpenNode,
    ) -> Result<Content<MemoryRegion>, FileSystemError> {
        let open_node = readable(open_node)?;
        let (backend, _) = self.parts()?;
        if backend.is_pinned(open_node.node).await? {
            return Err(FileSystemError::NotSupported);
        }
        let window = backend.read_window(open_node.node).await?;

        // Дескриптор, закрытый за время ожидания бекенда, держателя не получает.
        self.state(|state| state.content(client, fd, window.store))
    }

    async fn backing_slice(
        &self,
        client: ClientId,
        fd: NodeDescriptor,
    ) -> Result<Backing, FileSystemError> {
        let open_node = readable(self.descriptor(client, fd)?)?;
        let (backend, stores) = self.parts()?;
        let window = backend.read_window(open_node.node).await?;
        if backend.metadata(open_node.node).await?.size == 0 {
            return Err(FileSystemError::NotSupported);
        }

        Ok(Backing {
            region: stores.slice(window, open_node.mode, false)?,
            node: open_node.node,
        })
    }

    async fn mint_root(&self, client: ClientId, path: &str) -> Result<Port, FileSystemError> {
        let mut full = [0; PATH_MAX];
        let scope = self.state(|state| state.scope(client))?;
        let root = scoped(&scope, path, &mut full)?;
        let (backend, _) = self.parts()?;
        backend.lookup(root).await?;
        let scope = window_scope(root);
        let MintedSession { badge, port } =
            self.shared.service.create_session().map_err(no_space)?;
        // Сессия создаётся до того, как её капа ушла клиенту. Кадр по ней застанет
        // её созданной.
        self.state(|state| state.open_session_scoped(badge.get(), scope))?;
        Ok(port)
    }
}

impl<B: FileSystemBackend + 'static> Serving<'_, B> {
    pub(crate) async fn open(
        &self,
        delivery: &Delivery,
        path: &str,
        mode: AccessMode,
        flags: OpenFlags,
        locked: Option<NodeId>,
    ) -> Result<Option<Opened<MemoryRegion>>, FileSystemError> {
        let mut full = [0; PATH_MAX];
        let client = client_of(delivery)?;
        let (volume, scope) = self.state(|state| Ok((state.volume, state.scope(client)?)))?;
        let (backend, stores) = self.parts()?;
        let path = opened_path(&*backend, &scope, path, mode, &mut full).await?;
        let Some(opened) = open_in_backend(&*backend, &stores, path, mode, flags, locked).await?
        else {
            return Ok(None);
        };
        let (fd, metadata) = self
            .issue(&*backend, &stores, client, path, opened, mode)
            .await?;
        // Отказ выдачи содержимого оставляет открытие в силе.
        let content = if flags.contains(OpenFlags::CONTENT) {
            let open_node = OpenNode {
                node: opened.node,
                mode,
            };
            self.content(client, fd, open_node).await.ok()
        } else {
            None
        };

        Ok(Some(Opened {
            fd,
            info: node_info(volume, opened.node, metadata),
            content,
        }))
    }

    async fn issue(
        &self,
        backend: &B,
        stores: &StoreTable,
        client: ClientId,
        path: Path<'_>,
        opened: OpenedNode,
        mode: AccessMode,
    ) -> Result<(NodeDescriptor, NodeMetadata), FileSystemError> {
        let metadata = backend.metadata(opened.node).await?;
        let fd = self
            .open_node(client, opened.node, mode, metadata.kind)
            .await;
        // Узел, заведённый ради этого дескриптора, не сохраняется при отказе его выдачи.
        // Откат не даёт отказному вызову оставить в дереве узел без дескриптора.
        if fd.is_err() && opened.created {
            let _ = backend.unlink(stores, path, metadata.kind).await;
        }

        Ok((fd?, metadata))
    }

    pub(crate) async fn take_content(
        &self,
        delivery: &Delivery,
        fd: NodeDescriptor,
    ) -> Result<Content<MemoryRegion>, FileSystemError> {
        let client = client_of(delivery)?;
        let open_node = self.descriptor(client, fd)?;

        self.content(client, fd, open_node).await
    }

    pub(crate) fn close(
        &self,
        delivery: &Delivery,
        fd: NodeDescriptor,
    ) -> Result<u32, FileSystemError> {
        self.close_node(client_of(delivery)?, fd)?;
        Ok(DONE)
    }

    pub(crate) async fn set_size(
        &self,
        delivery: &Delivery,
        fd: NodeDescriptor,
        size: u64,
    ) -> Result<u32, FileSystemError> {
        let open_node = writable(self.descriptor(client_of(delivery)?, fd)?)?;
        let (backend, stores) = self.parts()?;
        backend.set_size(&*stores, open_node.node, size).await?;
        Ok(DONE)
    }

    pub(crate) async fn stat(
        &self,
        delivery: &Delivery,
        fd: NodeDescriptor,
    ) -> Result<NodeInfo, FileSystemError> {
        let client = client_of(delivery)?;
        let (volume, open_node) =
            self.state(|state| Ok((state.volume, state.sessions.get_mut(client)?.get(fd)?)))?;
        let open_node = readable(open_node)?;
        let (backend, _) = self.parts()?;
        let metadata = backend.metadata(open_node.node).await?;

        Ok(node_info(volume, open_node.node, metadata))
    }

    pub(crate) async fn rename(
        &self,
        delivery: &Delivery,
        from: &str,
        to: &str,
    ) -> Result<u32, FileSystemError> {
        let (mut full_from, mut full_to) = ([0; PATH_MAX], [0; PATH_MAX]);
        let client = client_of(delivery)?;
        let scope = self.state(|state| state.scope(client))?;
        let from = scoped_entry(&scope, from, &mut full_from)?;
        let to = scoped_entry(&scope, to, &mut full_to)?;
        let (backend, stores) = self.parts()?;
        backend.rename(&*stores, from, to).await?;
        Ok(DONE)
    }

    pub(crate) async fn unlink(
        &self,
        delivery: &Delivery,
        path: &str,
        expected: NodeKind,
    ) -> Result<u32, FileSystemError> {
        let mut full = [0; PATH_MAX];
        let client = client_of(delivery)?;
        let scope = self.state(|state| state.scope(client))?;
        let path = scoped_entry(&scope, path, &mut full)?;
        let (backend, stores) = self.parts()?;
        backend.unlink(&*stores, path, expected).await?;
        Ok(DONE)
    }

    pub(crate) async fn create_backed(
        &self,
        delivery: &Delivery,
        path: &str,
        region: IssuedHandle<kind::MemoryRegion>,
        size: u64,
    ) -> Result<u32, FileSystemError> {
        // Регион закрывается на любом отказе операции.
        let region = OwnedHandle::from(region);
        let client = client_of(delivery)?;
        let scope = self.state(|state| state.scope(client))?;
        let mut full = [0; PATH_MAX];
        let path = scoped_entry(&scope, path, &mut full)?;
        let (backend, stores) = self.parts()?;
        if !backend.is_mutable() {
            return Err(FileSystemError::ReadOnly);
        }

        let (store, capacity) = stores.import(region)?;
        if let Err(error) = backend.create_backed(path, store, size, capacity).await {
            filesystem::ByteStore::release(&*stores, store);
            return Err(error);
        }

        Ok(DONE)
    }

    pub(crate) async fn backing_memory(
        &self,
        delivery: &Delivery,
        fd: NodeDescriptor,
    ) -> Result<Backing, FileSystemError> {
        self.backing_slice(client_of(delivery)?, fd).await
    }

    pub(crate) async fn open_root(
        &self,
        delivery: &Delivery,
        path: &str,
    ) -> Result<kernel_objects::Session<file_system::Protocol>, FileSystemError> {
        // Порт сессии создаёт этот сервер, и он же обслуживает на нём `file_system`.
        let port = self.mint_root(client_of(delivery)?, path).await?;
        Ok(kernel_objects::Session::from_handle(port))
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

#[derive(Clone, Copy)]
struct OpenedNode {
    node: NodeId,
    created: bool,
}

async fn opened_path<'a, B: FileSystemBackend>(
    backend: &B,
    scope: &str,
    path: &'a str,
    mode: AccessMode,
    full: &'a mut [u8; PATH_MAX],
) -> Result<Path<'a>, FileSystemError> {
    // Корень окна - запись каталога над ним. Сессия его открывает, но не создаёт.
    let names_window_root = !scope.is_empty() && Path::new(path)?.is_root();
    let path = scoped(scope, path, full)?;
    if mode.writable() && !backend.is_mutable() {
        return Err(FileSystemError::ReadOnly);
    }
    if names_window_root {
        backend.lookup(path).await?;
    }

    Ok(path)
}

async fn open_in_backend<B: FileSystemBackend>(
    backend: &B,
    stores: &StoreTable,
    path: Path<'_>,
    mode: AccessMode,
    flags: OpenFlags,
    locked: Option<NodeId>,
) -> Result<Option<OpenedNode>, FileSystemError> {
    // Усечение меняет узел и подчиняется тому же режиму, что и запись.
    if flags.contains(OpenFlags::TRUNCATE) && !mode.writable() {
        return Err(FileSystemError::WrongMode);
    }
    let found = backend.lookup(path).await;
    if let Some(locked) = locked
        && found != Ok(locked)
    {
        return Ok(None);
    }
    let opened = found_or_created(backend, path, flags, found).await?;
    apply_flags(backend, stores, opened.node, flags).await?;

    Ok(Some(opened))
}

async fn found_or_created<B: FileSystemBackend>(
    backend: &B,
    path: Path<'_>,
    flags: OpenFlags,
    found: Result<NodeId, FileSystemError>,
) -> Result<OpenedNode, FileSystemError> {
    match found {
        Ok(_) if flags.contains(OpenFlags::CREATE | OpenFlags::EXCLUSIVE) => {
            Err(FileSystemError::AlreadyExists)
        }
        Ok(node) => Ok(OpenedNode {
            node,
            created: false,
        }),
        Err(FileSystemError::NotFound) if flags.contains(OpenFlags::CREATE) => {
            let kind = if flags.contains(OpenFlags::DIRECTORY) {
                NodeKind::Directory
            } else {
                NodeKind::File
            };
            Ok(OpenedNode {
                node: backend.create(path, kind).await?,
                created: true,
            })
        }
        Err(error) => Err(error),
    }
}

async fn apply_flags<B: FileSystemBackend>(
    backend: &B,
    stores: &StoreTable,
    node: NodeId,
    flags: OpenFlags,
) -> Result<(), FileSystemError> {
    if flags.contains(OpenFlags::DIRECTORY) && !backend.metadata(node).await?.kind.is_directory() {
        return Err(FileSystemError::NotADirectory);
    }
    if flags.contains(OpenFlags::TRUNCATE) {
        backend.set_size(stores, node, 0).await?;
    }

    Ok(())
}
