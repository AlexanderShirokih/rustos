//! Задача активной операции сессии удерживает окно до Finish/Abort или срока.

use alloc::{
    rc::{Rc, Weak},
    vec::Vec,
};
use core::cell::RefCell;

use executor::{Mutex, TaskHandle};
use filesystem::{ClientId, ClientSlot, FileSystemBackend, NodeId, OpenNode, Reader, Window};
use filesystem_abi::{
    APPEND_OFFSET, AccessMode, DirCursor, FileSystemError, IO_FRAME_BYTES, IO_SCRATCH_BYTES,
    IO_TRANSFER_MAX, IoBootstrap, IoPhase, IoRecord, NodeDescriptor,
    node_slot::{IO_RESPONSE_RING_BYTES, IO_RING_BYTES, NodeSlotWriter},
};
use ipc::{
    Timeout,
    wire::{IpcError, MessageBuf},
};
use kernel_objects::{MappedPages, Mapping, MemoryRegion, RingConsumer, RingProducer, Signal};
use runtime::{MemoryAccess, UserMemFlags};
use syscall::Rights;
use userland::USERLAND_PAGE_SIZE;

use crate::{
    error::no_space,
    server::Shared,
    service::FileSystemState,
    slots::{self, Bracket},
    store::{StoreTable, window_rights},
};

const OPERATION_TIMEOUT: Timeout = Timeout::from_secs(2);
const OPERATIONS_PER_TURN: usize = 16;

pub(crate) struct Lease<B: FileSystemBackend + 'static> {
    shared: Rc<Shared<B>>,
    volume: usize,
    pub(crate) node: NodeId,
    pub(crate) lock: Rc<Mutex<()>>,
}

pub(crate) struct Exchange {
    registration: Rc<RefCell<Registration>>,
    responses: Rc<RingProducer>,
    scratch: MemoryRegion,
    _task: TaskHandle,
}

#[derive(Default)]
struct Registration {
    binding: Option<Binding>,
    generation: u64,
}

struct Binding {
    window: Option<WindowKey>,
    writable: bool,
    region: MemoryRegion,
    stage: Stage,
    _node_lock: Rc<Mutex<()>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct WindowKey {
    generation: u64,
    offset: u64,
    size: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    Offered,
    Claimed,
    Registered,
}

struct Rings {
    requests: MemoryRegion,
    responses: MemoryRegion,
    scratch: MemoryRegion,
    request_ready: Signal,
    response_ready: Signal,
}

struct Worker<B> {
    shared: Rc<Shared<B>>,
    volume: usize,
    client: ClientId,
    requests: RingConsumer,
    responses: Rc<RingProducer>,
    registration: Rc<RefCell<Registration>>,
    outgoing: RefCell<MessageBuf>,
    incoming: RefCell<[u8; IO_FRAME_BYTES]>,
    scratch: Mapping,
    buffer: RefCell<Vec<u8>>,
    node_lock: RefCell<Option<Rc<Mutex<()>>>>,
}

struct Prepared {
    ready: IoRecord,
    staging_window: Option<MemoryRegion>,
    target: Option<Window>,
    writing: bool,
}

impl<B: FileSystemBackend + 'static> Lease<B> {
    pub(crate) async fn node(
        shared: Rc<Shared<B>>,
        volume: usize,
        node: NodeId,
    ) -> Result<Self, FileSystemError> {
        Self::found(shared, volume, |_| Ok(node)).await
    }

    pub(crate) async fn descriptor(
        shared: Rc<Shared<B>>,
        volume: usize,
        client: ClientId,
        fd: NodeDescriptor,
    ) -> Result<Self, FileSystemError> {
        Self::found(shared, volume, |state| {
            Ok(state.sessions.get_mut(client)?.get(fd)?.node)
        })
        .await
    }

    async fn found(
        shared: Rc<Shared<B>>,
        volume: usize,
        find: impl FnOnce(&mut FileSystemState<B>) -> Result<NodeId, FileSystemError>,
    ) -> Result<Self, FileSystemError> {
        let (node, lock, backend) = shared.with_state(volume, |state| {
            let node = find(state)?;
            let backend = state.backend.clone();

            if let Some(lock) = state.locks.get(&node).and_then(Weak::upgrade) {
                return Ok((node, lock, backend));
            }

            state.locks.retain(|_, lock| lock.strong_count() != 0);
            let lock = Rc::new(Mutex::new(()));
            state.locks.insert(node, Rc::downgrade(&lock));
            Ok((node, lock, backend))
        })?;
        backend.retain(node).await?;

        Ok(Self {
            shared,
            volume,
            node,
            lock,
        })
    }
}

impl<B: FileSystemBackend + 'static> Drop for Lease<B> {
    fn drop(&mut self) {
        self.shared.release(self.volume, [self.node]);
    }
}

impl Exchange {
    pub(crate) fn start<B: FileSystemBackend + 'static>(
        shared: &Rc<Shared<B>>,
        volume: usize,
        client: ClientId,
    ) -> Result<IoBootstrap<MemoryRegion, Signal>, FileSystemError> {
        shared.with_state(volume, |state| detached(state, client))?;

        let executor = shared.executor.upgrade().ok_or(FileSystemError::NoSpace)?;
        let rings = Rings::create()?;
        let ends = rings.ends()?;
        let root = rings
            .scratch
            .duplicate(window_rights(true, true), None)
            .map_err(no_space)?;

        let worker = Worker::new(shared.clone(), volume, client, rings)?;
        let registration = worker.registration.clone();
        let responses = worker.responses.clone();
        let task = executor
            .spawn_now(async move {
                let _ = worker.run().await;
            })
            .abort_on_drop();

        let exchange = Self {
            registration,
            responses,
            scratch: root,
            _task: task,
        };
        exchange.attach(shared, volume, client)?;

        Ok(ends)
    }

    fn attach<B: FileSystemBackend + 'static>(
        self,
        shared: &Rc<Shared<B>>,
        volume: usize,
        client: ClientId,
    ) -> Result<(), FileSystemError> {
        let pending = shared.with_state(volume, |state| {
            state.sessions.get_mut(client)?.attachment_mut().io = Some(self);
            pending_slots(state, client)
        })?;
        for (node, seq, reader) in pending {
            shared.spawn(slots::publish(
                shared.clone(),
                volume,
                node,
                seq,
                Some(reader),
            ));
        }

        Ok(())
    }

    pub(crate) fn slots(&self) -> NodeSlotWriter<'_> {
        NodeSlotWriter::new(self.responses.trailer())
    }

    pub(crate) fn scratch(&self) -> Result<MemoryRegion, FileSystemError> {
        self.scratch
            .duplicate(window_rights(true, false), None)
            .map_err(no_space)
    }

    pub(crate) fn claim(&self, generation: u64) -> Result<MemoryRegion, FileSystemError> {
        let mut registration = self.registration.borrow_mut();
        let current = registration.generation == generation;
        let binding = registration
            .binding
            .as_mut()
            .filter(|binding| current && binding.stage == Stage::Offered)
            .ok_or(FileSystemError::NoBuffer)?;
        let region = binding
            .region
            .duplicate(window_rights(binding.writable, false), None)
            .map_err(no_space)?;

        binding.stage = Stage::Claimed;
        Ok(region)
    }
}

impl Registration {
    fn reusable(&self, window: Option<WindowKey>, writable: bool) -> bool {
        self.binding.as_ref().is_some_and(|binding| {
            window.is_some() && binding.window == window && binding.writable == writable
        })
    }

    fn register(&mut self) -> Result<(), FileSystemError> {
        let binding = self.binding.as_mut().ok_or(FileSystemError::NoBuffer)?;
        if binding.stage == Stage::Offered {
            return Err(FileSystemError::NoBuffer);
        }

        binding.stage = Stage::Registered;
        Ok(())
    }

    fn abort(&mut self) {
        if self
            .binding
            .as_ref()
            .is_some_and(|binding| binding.stage != Stage::Registered)
        {
            self.binding = None;
        }
    }
}

impl Rings {
    fn create() -> Result<Self, FileSystemError> {
        let resource = kernel_objects::Resource::self_resource().map_err(no_space)?;
        let ring_bytes = IO_RING_BYTES as u64;

        Ok(Self {
            requests: resource
                .create_virtual(ring_bytes, MemoryAccess::RW)
                .map_err(no_space)?,
            responses: resource
                .create_virtual(ring_bytes, MemoryAccess::RW)
                .map_err(no_space)?,
            scratch: resource
                .create_virtual(u64::from(IO_SCRATCH_BYTES), MemoryAccess::RW)
                .map_err(no_space)?,
            request_ready: Signal::create().map_err(no_space)?,
            response_ready: Signal::create().map_err(no_space)?,
        })
    }

    fn ends(&self) -> Result<IoBootstrap<MemoryRegion, Signal>, FileSystemError> {
        let rights = Rights::READ | Rights::WRITE | Rights::TRANSFER;

        Ok(IoBootstrap {
            requests: self.requests.duplicate(rights, None).map_err(no_space)?,
            request_ready: self
                .request_ready
                .duplicate(rights, None)
                .map_err(no_space)?,
            responses: self.responses.duplicate(rights, None).map_err(no_space)?,
            response_ready: self
                .response_ready
                .duplicate(rights, None)
                .map_err(no_space)?,
        })
    }
}

impl<B: FileSystemBackend + 'static> Worker<B> {
    fn new(
        shared: Rc<Shared<B>>,
        volume: usize,
        client: ClientId,
        rings: Rings,
    ) -> Result<Self, FileSystemError> {
        let Rings {
            requests,
            responses,
            scratch,
            request_ready,
            response_ready,
        } = rings;
        let responses = RingProducer::new(
            responses,
            IO_RESPONSE_RING_BYTES,
            IO_FRAME_BYTES,
            response_ready,
        )
        .ok_or(FileSystemError::NoSpace)?;

        Ok(Self {
            shared,
            volume,
            client,
            requests: RingConsumer::new(requests, IO_RING_BYTES, IO_FRAME_BYTES, request_ready)
                .ok_or(FileSystemError::NoSpace)?,
            responses: Rc::new(responses),
            registration: Rc::new(RefCell::new(Registration::default())),
            outgoing: RefCell::new(MessageBuf::new()),
            incoming: RefCell::new([0; IO_FRAME_BYTES]),
            scratch: Mapping::full(scratch, UserMemFlags::ReadWrite)
                .map_err(|refused| no_space(refused.error))?,
            buffer: RefCell::new(Vec::new()),
            node_lock: RefCell::new(None),
        })
    }

    async fn receive(&self) -> Result<IoRecord, IpcError> {
        loop {
            {
                let mut bytes = self.incoming.borrow_mut();
                if let Some(len) = self.requests.try_pop(&mut *bytes)? {
                    // Запись кольца подтверждает отставку хранилищ, как кадр управляющего порта.
                    let _ = self.shared.with_state(self.volume, |state| {
                        state.stores.acknowledge(self.client);
                        Ok(())
                    });
                    return IoRecord::decode(bytes.get(..len).ok_or(IpcError::Truncated)?);
                }
            }

            executor::wait(self.requests.wait_item())
                .await
                .map_err(|_| IpcError::PeerClosed)?;
        }
    }

    fn send(&self, record: IoRecord) -> Result<(), IpcError> {
        let mut outgoing = self.outgoing.borrow_mut();
        record.encode(&mut outgoing)?;
        self.responses.push(outgoing.as_bytes())
    }

    async fn run(self) -> Result<(), IpcError> {
        let mut sequence = 0;
        let mut served = 0;
        loop {
            let request = self.receive().await?;
            sequence = next_sequence(sequence, request)?;
            let completed = self.operation(request).await.unwrap_or_else(|error| {
                let mut done = request;
                done.phase = IoPhase::Done;
                done.result = Err(error);
                done
            });
            self.send(completed)?;
            served += 1;
            if served == OPERATIONS_PER_TURN {
                served = 0;
                executor::yield_now().await;
            }
        }
    }

    async fn operation(&self, request: IoRecord) -> Result<IoRecord, FileSystemError> {
        if request.size > IO_TRANSFER_MAX {
            return Err(FileSystemError::BufferTooSmall);
        }

        let (lease, opened) = self.lease(request.fd).await?;
        // Worker хранит замок последнего узла сессии, и следующая операция над этим узлом
        // берёт тот же замок.
        let _ = self.node_lock.replace(Some(lease.lock.clone()));
        let _locked = lease.lock.lock().await;
        let _bracket = (request.phase == IoPhase::Write)
            .then(|| Bracket::open(&self.shared, self.volume, lease.node))
            .transpose()?;

        self.locked(&lease, opened, request).await
    }

    async fn lease(&self, fd: u32) -> Result<(Lease<B>, OpenNode), FileSystemError> {
        let fd = NodeDescriptor::from_raw(fd);
        let mut opened = None;
        let lease = Lease::found(self.shared.clone(), self.volume, |state| {
            let node = state.sessions.get_mut(self.client)?.get(fd)?;
            opened = Some(node);
            Ok(node.node)
        })
        .await?;
        let opened = opened.ok_or(FileSystemError::NoSession)?;

        Ok((lease, opened))
    }

    async fn locked(
        &self,
        lease: &Lease<B>,
        opened: OpenNode,
        request: IoRecord,
    ) -> Result<IoRecord, FileSystemError> {
        if (request.phase == IoPhase::List || request.scratch) && request.size > IO_SCRATCH_BYTES {
            return Err(FileSystemError::BufferTooSmall);
        }

        let (backend, stores) = self.shared.parts(self.volume)?;
        if request.phase == IoPhase::List {
            return self.list(&*backend, opened, request).await;
        }

        let prepared = prepare(&*backend, &stores, opened, request).await?;
        if request.scratch {
            return self
                .through_scratch(&*backend, &stores, lease.node, &prepared)
                .await;
        }

        self.transfer(&*backend, &stores, lease, opened.mode, prepared)
            .await
    }

    async fn transfer(
        &self,
        backend: &B,
        stores: &StoreTable,
        lease: &Lease<B>,
        mode: AccessMode,
        mut prepared: Prepared,
    ) -> Result<IoRecord, FileSystemError> {
        if prepared.ready.result == Ok(0) {
            prepared.ready.phase = IoPhase::Done;
            return Ok(prepared.ready);
        }

        let window = prepare_window(stores, mode, &mut prepared)?;
        if !prepared.writing && prepared.target.is_none() {
            self.fill(backend, stores, lease.node, &mut prepared)
                .await?;
        }
        self.offer(stores, lease, window, &mut prepared)?;

        // Один срок ограничивает регистрацию и перенос. Отмена future освобождает блокировку узла.
        let completed = executor::timeout(OPERATION_TIMEOUT, self.complete(lease, prepared)).await;
        if !matches!(completed, Some(Ok(_))) {
            self.registration.borrow_mut().binding = None;
        }

        completed.ok_or(FileSystemError::Unresponsive)?
    }

    fn offer(
        &self,
        stores: &StoreTable,
        lease: &Lease<B>,
        window: Option<WindowKey>,
        prepared: &mut Prepared,
    ) -> Result<(), FileSystemError> {
        let writable = prepared.ready.writable;
        let mut registration = self.registration.borrow_mut();
        if !registration.reusable(window, writable) {
            let region = offered_region(stores, prepared)?;
            registration.generation = registration
                .generation
                .checked_add(1)
                .ok_or(FileSystemError::NoSpace)?;
            registration.binding = Some(Binding {
                window,
                writable,
                region,
                stage: Stage::Offered,
                _node_lock: lease.lock.clone(),
            });
        }

        let binding = registration
            .binding
            .as_ref()
            .ok_or(FileSystemError::NoBuffer)?;
        prepared.ready.region = registration.generation;
        prepared.ready.phase = if binding.stage == Stage::Registered {
            IoPhase::Ready
        } else {
            IoPhase::Register
        };

        Ok(())
    }

    async fn complete(
        &self,
        lease: &Lease<B>,
        prepared: Prepared,
    ) -> Result<IoRecord, FileSystemError> {
        let mut ready = prepared.ready;
        let next = self.exchange(ready).await?;
        let next = self.register(&mut ready, next).await?;
        Self::validate(ready, next)?;

        self.finish(lease, &prepared, ready, next).await
    }

    async fn exchange(&self, record: IoRecord) -> Result<IoRecord, FileSystemError> {
        self.send(record)
            .map_err(|_| FileSystemError::Unresponsive)?;

        self.receive()
            .await
            .map_err(|_| FileSystemError::Unresponsive)
    }

    async fn register(
        &self,
        ready: &mut IoRecord,
        next: IoRecord,
    ) -> Result<IoRecord, FileSystemError> {
        if ready.phase != IoPhase::Register || next.phase == IoPhase::Abort {
            return Ok(next);
        }

        Self::validate(*ready, next)?;
        if next.phase != IoPhase::Registered {
            return Err(FileSystemError::NotSupported);
        }
        self.registration.borrow_mut().register()?;
        ready.phase = IoPhase::Ready;

        self.exchange(*ready).await
    }

    async fn finish(
        &self,
        lease: &Lease<B>,
        prepared: &Prepared,
        ready: IoRecord,
        next: IoRecord,
    ) -> Result<IoRecord, FileSystemError> {
        let mut done = ready;
        done.phase = IoPhase::Done;
        if next.phase == IoPhase::Abort {
            self.registration.borrow_mut().abort();
            done.result = Ok(0);
            return Ok(done);
        }

        if next.phase != IoPhase::Finish || next.size > ready.result? {
            return Err(FileSystemError::BufferTooSmall);
        }

        if prepared.writing && next.size != 0 {
            self.commit(lease.node, prepared, ready.offset, next.size)
                .await?;
        }
        done.result = Ok(next.size);

        Ok(done)
    }

    async fn commit(
        &self,
        node: NodeId,
        prepared: &Prepared,
        offset: u64,
        count: u32,
    ) -> Result<(), FileSystemError> {
        let (backend, stores) = self.shared.parts(self.volume)?;
        if let Some(source) = &prepared.staging_window {
            let target = prepared.target.ok_or(FileSystemError::NotSupported)?;
            stores.copy_from(target, source, offset, count as usize)?;
        }

        commit_write(&*backend, node, offset, count).await
    }

    async fn through_scratch(
        &self,
        backend: &B,
        stores: &StoreTable,
        node: NodeId,
        prepared: &Prepared,
    ) -> Result<IoRecord, FileSystemError> {
        let mut done = prepared.ready;
        done.phase = IoPhase::Done;

        let count = done.result?;
        if count != 0 {
            done.result = Ok(self
                .copy_scratch(backend, stores, node, prepared, count)
                .await?);
        }

        Ok(done)
    }

    async fn copy_scratch(
        &self,
        backend: &B,
        stores: &StoreTable,
        node: NodeId,
        prepared: &Prepared,
        count: u32,
    ) -> Result<u32, FileSystemError> {
        let offset = prepared.ready.offset;
        if prepared.writing {
            let target = prepared.target.ok_or(FileSystemError::NotSupported)?;
            stores.copy_from_pages(target, offset, &self.scratch, count as usize)?;
            commit_write(backend, node, offset, count).await?;
            return Ok(count);
        }

        if let Some(source) = prepared.target {
            stores.copy_into_pages(source, offset, &self.scratch, count as usize)?;
            return Ok(count);
        }

        self.read_into(backend, stores, node, offset, count, &self.scratch)
            .await
    }

    async fn fill(
        &self,
        backend: &B,
        stores: &StoreTable,
        node: NodeId,
        prepared: &mut Prepared,
    ) -> Result<(), FileSystemError> {
        let region = prepared
            .staging_window
            .as_ref()
            .ok_or(FileSystemError::NotSupported)?;
        let target = Mapping::full(region, UserMemFlags::ReadWrite)
            .map_err(|refused| no_space(refused.error))?;
        let count = prepared.ready.result?;
        prepared.ready.result = Ok(self
            .read_into(backend, stores, node, prepared.ready.offset, count, &target)
            .await?);

        Ok(())
    }

    async fn read_into(
        &self,
        backend: &B,
        stores: &StoreTable,
        node: NodeId,
        offset: u64,
        count: u32,
        target: &MappedPages,
    ) -> Result<u32, FileSystemError> {
        self.staged(count as usize, target, async |bytes| {
            let read = backend.read_at(stores, node, offset, bytes).await?;
            let count = u32::try_from(read).map_err(|_| FileSystemError::BufferTooSmall)?;
            Ok((count, read))
        })
        .await
    }

    async fn list(
        &self,
        backend: &B,
        opened: OpenNode,
        request: IoRecord,
    ) -> Result<IoRecord, FileSystemError> {
        if !opened.mode.readable() {
            return Err(FileSystemError::WrongMode);
        }

        let cursor = DirCursor::from_raw(
            u32::try_from(request.offset).map_err(|_| FileSystemError::NotSupported)?,
        );
        let batch = self
            .staged(request.size as usize, &self.scratch, async |bytes| {
                let batch = backend.list(opened.node, cursor, bytes).await?;
                Ok((batch, batch.len))
            })
            .await?;

        let mut done = request;
        done.phase = IoPhase::Done;
        done.listed = batch.listed;
        done.writable = false;
        done.result = Ok(u32::try_from(batch.len).map_err(|_| FileSystemError::BufferTooSmall)?);
        Ok(done)
    }

    async fn staged<T>(
        &self,
        size: usize,
        target: &MappedPages,
        produce: impl AsyncFnOnce(&mut [u8]) -> Result<(T, usize), FileSystemError>,
    ) -> Result<T, FileSystemError> {
        let mut buffer = self.take_buffer(size)?;
        let produced = match buffer.get_mut(..size) {
            Some(bytes) => produce(bytes).await,
            None => Err(FileSystemError::BufferTooSmall),
        };
        let copied = produced.and_then(|(value, len)| {
            target
                .copy_in_at(0, buffer.get(..len).ok_or(FileSystemError::BufferTooSmall)?)
                .map_err(no_space)?;
            Ok(value)
        });
        self.buffer.replace(buffer);

        copied
    }

    fn take_buffer(&self, size: usize) -> Result<Vec<u8>, FileSystemError> {
        let mut buffer = self.buffer.take();
        let missing = size.saturating_sub(buffer.len());
        if missing != 0 {
            buffer
                .try_reserve_exact(missing)
                .map_err(|_| FileSystemError::NoSpace)?;
            buffer.resize(size, 0);
        }

        Ok(buffer)
    }

    fn validate(ready: IoRecord, next: IoRecord) -> Result<(), FileSystemError> {
        if next.id != ready.id || next.fd != ready.fd || next.region != ready.region {
            return Err(FileSystemError::NotSupported);
        }

        Ok(())
    }
}

fn next_sequence(sequence: u64, request: IoRecord) -> Result<u64, IpcError> {
    if request.id <= sequence
        || !matches!(
            request.phase,
            IoPhase::Read | IoPhase::Write | IoPhase::List
        )
    {
        return Err(IpcError::InvalidValue);
    }

    Ok(request.id)
}

fn detached<B>(state: &mut FileSystemState<B>, client: ClientId) -> Result<(), FileSystemError> {
    if state.sessions.get_mut(client)?.attachment().io.is_some() {
        return Err(FileSystemError::AlreadyExists);
    }

    Ok(())
}

fn pending_slots<B>(
    state: &FileSystemState<B>,
    client: ClientId,
) -> Result<Vec<(NodeId, u64, Reader)>, FileSystemError> {
    // Дескрипторы, открытые до обмена, получают слоты вместе с ним.
    let mut pending = Vec::new();
    for ClientSlot { node, slot, seq } in state.slots.of_client(client) {
        let reader = Reader { client, slot };
        slots::begin(state, seq, &[reader]);
        pending
            .try_reserve(1)
            .map_err(|_| FileSystemError::NoSpace)?;
        pending.push((node, seq, reader));
    }

    Ok(pending)
}

async fn prepare<B: FileSystemBackend>(
    backend: &B,
    stores: &StoreTable,
    opened: OpenNode,
    mut ready: IoRecord,
) -> Result<Prepared, FileSystemError> {
    let writing = ready.phase == IoPhase::Write;
    permits(opened.mode, writing)?;
    let metadata = backend.metadata(opened.node).await?;
    if metadata.kind.is_directory() {
        return Err(FileSystemError::IsADirectory);
    }

    let count = transfer_count(&mut ready, metadata.size, writing)?;
    let target = if count == 0 {
        None
    } else {
        target_window(backend, stores, opened.node, writing, ready.offset, count).await?
    };

    Ok(Prepared {
        ready,
        staging_window: None,
        target,
        writing,
    })
}

fn permits(mode: AccessMode, writing: bool) -> Result<(), FileSystemError> {
    let permitted = if writing {
        mode.writable()
    } else {
        mode.readable()
    };
    if !permitted {
        return Err(FileSystemError::WrongMode);
    }

    Ok(())
}

fn transfer_count(ready: &mut IoRecord, size: u64, writing: bool) -> Result<u32, FileSystemError> {
    if writing && ready.offset == APPEND_OFFSET {
        ready.offset = size;
    }

    let count = if writing {
        ready.size
    } else {
        u32::try_from(size.saturating_sub(ready.offset).min(u64::from(ready.size)))
            .map_err(|_| FileSystemError::NoSpace)?
    };
    ready.result = Ok(count);

    Ok(count)
}

async fn target_window<B: FileSystemBackend>(
    backend: &B,
    stores: &StoreTable,
    node: NodeId,
    writing: bool,
    offset: u64,
    count: u32,
) -> Result<Option<Window>, FileSystemError> {
    if writing {
        return backend
            .prepare_write(stores, node, offset, count as usize)
            .await
            .map(Some);
    }

    match backend.read_window(node).await {
        Ok(window) => Ok(Some(window)),
        // Узел без окна хранилища читается через бекенд.
        Err(FileSystemError::NotSupported) => Ok(None),
        Err(error) => Err(error),
    }
}

fn prepare_window(
    stores: &StoreTable,
    mode: AccessMode,
    prepared: &mut Prepared,
) -> Result<Option<WindowKey>, FileSystemError> {
    prepared.ready.writable = mode.writable();
    if prepared.writing && !mode.readable() {
        prepared.staging_window = Some(fresh(stores, prepared.ready.result? as usize)?);
        prepared.ready.start = 0;
        return Ok(None);
    }

    let Some(window) = prepared.target else {
        // Чтение без окна идёт через временный регион, который заполняет сервер.
        prepared.ready.writable = false;
        prepared.staging_window = Some(fresh(stores, prepared.ready.result? as usize)?);
        prepared.ready.start = 0;
        return Ok(None);
    };

    prepared.ready.start = prepared.ready.offset;
    Ok(Some(WindowKey {
        generation: stores.generation(window.store)?,
        offset: window.offset,
        size: window.size,
    }))
}

fn offered_region(
    stores: &StoreTable,
    prepared: &Prepared,
) -> Result<MemoryRegion, FileSystemError> {
    let writable = prepared.ready.writable;
    if let Some(region) = &prepared.staging_window {
        return region
            .duplicate(window_rights(writable, true), None)
            .map_err(no_space);
    }

    let mode = if writable {
        AccessMode::ReadWrite
    } else {
        AccessMode::Read
    };
    stores.slice(
        prepared.target.ok_or(FileSystemError::NotSupported)?,
        mode,
        true,
    )
}

async fn commit_write<B: FileSystemBackend>(
    backend: &B,
    node: NodeId,
    offset: u64,
    count: u32,
) -> Result<(), FileSystemError> {
    let end = offset
        .checked_add(u64::from(count))
        .ok_or(FileSystemError::NoSpace)?;
    backend.commit_write(node, end).await
}

fn fresh(stores: &StoreTable, size: usize) -> Result<MemoryRegion, FileSystemError> {
    let size = u64::try_from(size)
        .map_err(|_| FileSystemError::NoSpace)?
        .div_ceil(USERLAND_PAGE_SIZE)
        * USERLAND_PAGE_SIZE;
    stores
        .resource()
        .create_virtual(size, MemoryAccess::RW)
        .map_err(no_space)
}
