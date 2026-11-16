//! Таблица pid, запуск процессов и обслуживание контрактов `Linux` и `LinuxProcess`.

use alloc::{
    boxed::Box,
    collections::{BTreeMap, BTreeSet},
    format,
    rc::Rc,
    vec::Vec,
};
use core::cell::RefCell;

use ::linux_process::Placement;
use component_startup::{Import, MintedSession, SessionError, SessionPort};
use executor::PortChannel;
use filesystem_abi::{AccessMode, FileSystemError, OpenFlags, Path, namespace};
use filesystem_client::{Failure, FileSystem, FileSystemEnvironment, OpenNode};
use ipc::{IntoWireValue, wire::Cap};
use kernel_objects::{
    Delivery, IssuedHandle, Mapping, MemoryRegion, Port, Process, ReadOnlyMapping, Resource,
    Session, SessionTransport,
};
use linux_personality_abi::{
    FilesystemError, LaunchBlock, OutputStream, SpawnError, StartError, WaitError, linux,
    linux_process,
};
use log_abi::{LOG_MESSAGE_MAX, LineAssembler, Utf8Assembler};
use rtc_abi::rtc;
use runtime::{MemoryAccess, Timeout, UserMemFlags, log_fmt};
use syscall::{MAX_PROCESS_NAME_LEN, ProcessName, SIGNALED, WaitItem, kind};
use userland::{DecodedProgram, USERLAND_PAGE_SIZE, decode_program};
use userland_image::{COMPONENT_PROGRAM_NAME, entry_name};
use userland_loader::{ImagePages, load_program};

type Files = FileSystem<FileSystemEnvironment>;

type Clock = rtc::Client<PortChannel<SessionTransport>>;
type Namespace = namespace::Client<SessionTransport>;

pub(crate) const ROOT_SESSION_TIMEOUT: Timeout = Timeout::from_secs(2);

const HANDLER_DIRECTORY: &str = "/linux-handler";

const GUEST_RESOURCE_BYTES: u64 = 64 * 1024 * 1024;

const LAUNCH_REQUEST_MAX_BYTES: usize = 256 * 1024;

const UNKNOWN_CALLS_LOGGED_MAX: usize = 512;

const LONGEST_OUTPUT_PREFIX: usize = "pid 18446744073709551615 stderr: ".len();

const OUTPUT_LINE_MAX: usize = LOG_MESSAGE_MAX - LONGEST_OUTPUT_PREFIX;

pub(crate) struct Handler {
    program: DecodedProgram<'static>,
    pages: ImagePages<'static>,
}

pub(crate) struct Server {
    handler: Handler,
    namespace: Namespace,
    files: RefCell<Files>,
    clients: Rc<SessionPort>,
    processes: Rc<SessionPort>,
    resource: Resource,
    table: RefCell<BTreeMap<u64, Entry>>,
    rtc: Import<rtc::Protocol>,
    clock: RefCell<Option<Rc<Clock>>>,
}

struct Entry {
    client: u64,
    process: Rc<Process>,
    _launch_owner: MemoryRegion,
    launch: Option<MemoryRegion>,
    unknown_calls: BTreeSet<u64>,
    stdout: Box<Output>,
    stderr: Box<Output>,
}

struct Output {
    text: Utf8Assembler,
    lines: LineAssembler<OUTPUT_LINE_MAX>,
}

struct ProgramFile {
    bytes: Vec<u8>,
}

impl Handler {
    pub(crate) fn find(mapping: &'static ReadOnlyMapping) -> Option<Self> {
        let image = userland_image::decode(mapping.as_bytes()).ok()?;
        let entry = image.entry(&format!("{HANDLER_DIRECTORY}/{COMPONENT_PROGRAM_NAME}"))?;

        Some(Self {
            program: decode_program(entry.data()).ok()?,
            pages: ImagePages::new(mapping),
        })
    }
}

impl Entry {
    fn output(&mut self, stream: OutputStream) -> &mut Output {
        match stream {
            OutputStream::Stdout => &mut self.stdout,
            OutputStream::Stderr => &mut self.stderr,
        }
    }

    fn finish_output(&mut self, pid: u64) {
        self.stdout
            .finish(|line| log_output(pid, OutputStream::Stdout, line));
        self.stderr
            .finish(|line| log_output(pid, OutputStream::Stderr, line));
    }
}

impl Output {
    const fn new() -> Self {
        Self {
            text: Utf8Assembler::new(),
            lines: LineAssembler::new(),
        }
    }

    fn push(&mut self, bytes: &[u8], mut emit: impl FnMut(&str)) {
        let Self { text, lines } = self;
        text.push(bytes, |chunk| lines.push(chunk, &mut emit));
    }

    fn finish(&mut self, mut emit: impl FnMut(&str)) {
        let Self { text, lines } = self;
        text.finish(|chunk| lines.push(chunk, &mut emit));
        lines.flush(emit);
    }
}

impl Server {
    pub(crate) fn new(
        handler: Handler,
        namespace: Namespace,
        files: Files,
        clients: Rc<SessionPort>,
        processes: Rc<SessionPort>,
        resource: Resource,
        rtc: Import<rtc::Protocol>,
    ) -> Self {
        Self {
            handler,
            namespace,
            files: RefCell::new(files),
            clients,
            processes,
            resource,
            table: RefCell::new(BTreeMap::new()),
            rtc,
            clock: RefCell::new(None),
        }
    }

    pub(crate) fn open_client(&self) -> Result<Port, SessionError> {
        self.clients.open_session()
    }

    pub(crate) fn client_gone(&self, badge: u64) {
        self.table.borrow_mut().retain(|pid, entry| {
            let kept = entry.client != badge;
            if !kept {
                entry.finish_output(*pid);
            }

            kept
        });
    }

    pub(crate) fn process_gone(&self, badge: u64) {
        // Сессия обработчика закрывается после его последнего кадра `output`.
        if let Some(entry) = self.table.borrow_mut().get_mut(&badge) {
            entry.finish_output(badge);
        }
    }

    fn spawn_from(&self, client: u64, launch: MemoryRegion) -> Result<i32, SpawnError> {
        // Клиент может писать в свой регион, и блок разбирается по копии.
        let request = read_request(launch)?;
        let block = LaunchBlock::decode(&request).ok_or(SpawnError::Malformed)?;
        let path = core::str::from_utf8(block.path()).map_err(|_| SpawnError::NotFound)?;
        let file = self.read_program(path)?;

        let MintedSession { badge, port } = self
            .processes
            .create_session()
            .map_err(|_| SpawnError::NoSpace)?;
        let pid = i32::try_from(badge.get()).map_err(|_| SpawnError::NoSpace)?;
        let bytes = block
            .with_program(pid, &file.bytes)
            .ok_or(SpawnError::NoSpace)?;
        let (launch_owner, launch) = launch_region_and_slice(&self.resource, &bytes)?;
        let process = self.start_handler(path, port)?;

        self.table.borrow_mut().insert(
            badge.get(),
            Entry {
                client,
                process: Rc::new(process),
                _launch_owner: launch_owner,
                launch: Some(launch),
                unknown_calls: BTreeSet::new(),
                stdout: Box::new(Output::new()),
                stderr: Box::new(Output::new()),
            },
        );

        Ok(pid)
    }

    fn start_handler(&self, path: &str, port: Port) -> Result<Process, SpawnError> {
        let resource = self
            .resource
            .split(GUEST_RESOURCE_BYTES)
            .map_err(|_| SpawnError::NoSpace)?;

        load_program(
            &self.handler.program,
            Some(&self.handler.pages),
            truncated_process_name(path).ok_or(SpawnError::NotFound)?,
            &resource,
            port,
        )
        .map_err(|_| SpawnError::NoSpace)
    }

    fn read_program(&self, path: &str) -> Result<ProgramFile, SpawnError> {
        let path = Path::new(path).map_err(|_| SpawnError::NotFound)?;
        let mut files = self.files.borrow_mut();
        let mut node = files
            .open(path, AccessMode::Read, OpenFlags::NONE)
            .map_err(open_error)?;
        let bytes = read_all(&mut node)?;
        drop(node);
        drop(files);

        let program = ::linux_process::decode(&bytes).map_err(|_| SpawnError::NotExecutable)?;
        if !matches!(program.placement(), Placement::Relocatable { .. }) {
            return Err(SpawnError::NotExecutable);
        }

        Ok(ProgramFile { bytes })
    }

    async fn clock(&self) -> Option<Rc<Clock>> {
        if let Some(clock) = self.clock.borrow().clone() {
            return Some(clock);
        }

        let clock = Rc::new(PortChannel::client(self.rtc.open_async().await.ok()?));
        // Пока этот запрос ждал сессию, её мог открыть и записать другой.
        Some(self.clock.borrow_mut().get_or_insert(clock).clone())
    }

    fn process_of(&self, client: u64, pid: u64) -> Option<Rc<Process>> {
        self.table
            .borrow()
            .get(&pid)
            .filter(|entry| entry.client == client)
            .map(|entry| entry.process.clone())
    }
}

impl linux::Service<Delivery> for Server {
    fn spawn(
        &self,
        frame: &Delivery,
        launch: IssuedHandle<kind::MemoryRegion>,
    ) -> Result<i32, SpawnError> {
        self.spawn_from(frame.badge, MemoryRegion::from(launch))
    }

    async fn wait(&self, frame: &Delivery, pid: i32) -> Result<i32, WaitError> {
        let pid = u64::try_from(pid).map_err(|_| WaitError::NotFound)?;
        let process = self
            .process_of(frame.badge, pid)
            .ok_or(WaitError::NotFound)?;
        executor::wait(WaitItem::new(process.as_raw(), SIGNALED))
            .await
            .map_err(|_| WaitError::NotFound)?;
        let code = process.exit_code().map_err(|_| WaitError::NotFound)?;
        let mut entry = self
            .table
            .borrow_mut()
            .remove(&pid)
            .ok_or(WaitError::NotFound)?;
        entry.finish_output(pid);

        Ok(code.cast_signed())
    }
}

impl linux_process::Service<Delivery> for Server {
    fn start(
        &self,
        frame: &Delivery,
    ) -> impl IntoWireValue<Delivery, Read = Result<Cap<kind::MemoryRegion>, StartError>> {
        self.table
            .borrow_mut()
            .get_mut(&frame.badge)
            .and_then(|entry| entry.launch.take())
            .ok_or(StartError::Taken)
    }

    fn filesystem(
        &self,
        _frame: &Delivery,
    ) -> impl IntoWireValue<
        Delivery,
        Read = Result<ipc::wire::Session<namespace::Protocol>, FilesystemError>,
    > {
        root_session(&self.namespace).ok_or(FilesystemError::Unavailable)
    }

    fn unknown_call(&self, frame: &Delivery, number: u64) {
        let first = self
            .table
            .borrow_mut()
            .get_mut(&frame.badge)
            .filter(|entry| entry.unknown_calls.len() < UNKNOWN_CALLS_LOGGED_MAX)
            .is_some_and(|entry| entry.unknown_calls.insert(number));
        if first {
            log_fmt(format_args!("pid {}: unknown call {number}", frame.badge));
        }
    }

    fn fault(&self, frame: &Delivery, signal: u8, pc: u64, address: u64) {
        log_fmt(format_args!(
            "pid {}: signal {signal} at pc {pc:#x}, address {address:#x}",
            frame.badge
        ));
    }

    fn output(&self, frame: &Delivery, stream: OutputStream, bytes: &[u8]) {
        if let Some(entry) = self.table.borrow_mut().get_mut(&frame.badge) {
            entry
                .output(stream)
                .push(bytes, |line| log_output(frame.badge, stream, line));
        }
    }

    async fn realtime(&self, _frame: &Delivery) -> Option<u64> {
        self.clock().await?.now().await.ok()
    }

    fn thread_id(&self, _frame: &Delivery) -> Option<i32> {
        i32::try_from(self.processes.create_badge().get()).ok()
    }
}

fn log_output(pid: u64, stream: OutputStream, line: &str) {
    let name = match stream {
        OutputStream::Stdout => "stdout",
        OutputStream::Stderr => "stderr",
    };
    log_fmt(format_args!("pid {pid} {name}: {line}"));
}

pub(crate) fn root_session(namespace: &Namespace) -> Option<Session<namespace::Protocol>> {
    namespace
        .open_root(Path::ROOT.as_str())
        .wait()
        .ok()
        .map(Session::from_session)
}

fn read_all(node: &mut OpenNode<FileSystemEnvironment>) -> Result<Vec<u8>, SpawnError> {
    let size = node.size().map_err(|_| SpawnError::NotExecutable)?;
    let mut bytes = zeroed(usize::try_from(size).map_err(|_| SpawnError::NoSpace)?)?;
    let mut read = 0;
    while let Some(rest) = bytes.get_mut(read..).filter(|rest| !rest.is_empty()) {
        match node.read(rest) {
            Ok(0) | Err(_) => return Err(SpawnError::NotExecutable),
            Ok(count) => read += count,
        }
    }

    Ok(bytes)
}

fn open_error(failure: Failure) -> SpawnError {
    match failure {
        Failure::FileSystem(FileSystemError::NotFound) => SpawnError::NotFound,
        Failure::FileSystem(_) => SpawnError::NotExecutable,
        Failure::Transport(_) => SpawnError::NoSpace,
    }
}

fn zeroed(length: usize) -> Result<Vec<u8>, SpawnError> {
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(length)
        .map_err(|_| SpawnError::NoSpace)?;
    bytes.resize(length, 0);

    Ok(bytes)
}

fn read_request(launch: MemoryRegion) -> Result<Vec<u8>, SpawnError> {
    let mapping =
        Mapping::full(launch, UserMemFlags::ReadOnly).map_err(|_| SpawnError::Malformed)?;
    let length = usize::try_from(mapping.size_bytes())
        .ok()
        .filter(|length| *length <= LAUNCH_REQUEST_MAX_BYTES)
        .ok_or(SpawnError::Malformed)?;
    let mut request = zeroed(length)?;
    mapping
        .copy_out(&mut request)
        .map_err(|_| SpawnError::Malformed)?;

    Ok(request)
}

fn launch_region_and_slice(
    resource: &Resource,
    bytes: &[u8],
) -> Result<(MemoryRegion, MemoryRegion), SpawnError> {
    let length = u64::try_from(bytes.len()).map_err(|_| SpawnError::NoSpace)?;
    let size = length.div_ceil(USERLAND_PAGE_SIZE) * USERLAND_PAGE_SIZE;
    let region = resource
        .create_virtual(size, MemoryAccess::RW)
        .map_err(|_| SpawnError::NoSpace)?;
    let mapping =
        Mapping::new(&region, size, UserMemFlags::ReadWrite).map_err(|_| SpawnError::NoSpace)?;
    mapping.copy_in(bytes).map_err(|_| SpawnError::NoSpace)?;
    drop(mapping);
    let readable = region
        .slice(0, size, MemoryAccess::READ)
        .map_err(|_| SpawnError::NoSpace)?;

    Ok((region, readable))
}

fn truncated_process_name(path: &str) -> Option<ProcessName<'_>> {
    let name = entry_name(path);

    ProcessName::new(name.get(..name.floor_char_boundary(MAX_PROCESS_NAME_LEN))?)
}
