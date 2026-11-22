//! Прогон сервера персональности Linux с тестовыми гостями.
//!
//! Тестовый родитель запускает сервер, как любого ребёнка, с журналом, корнем пространства имён
//! и сессией `Image`, которую обслуживает поток теста. Тест вызывает экспорт `Linux` сервера и
//! читает строки, которые сервер пишет в журнал. Бюджет сервера вмещает одного гостя.
//! Завершение процесса тест наблюдает по возврату бюджета, после которого следующий `spawn`
//! перестаёт отказывать `NoSpace`. На требование `rtc` сервера стенд отвечает, только когда тест
//! запускает часы стенда.

use alloc::{format, string::String, vec, vec::Vec};

use bootstrap_abi::{ImageError, bootstrap, image};
use component_startup::Attributes;
use filesystem_abi::{NodeKind, namespace};
use ipc::{CallError, IntoWireValue, Listener as _, Protocol as _, wire::Cap};
use kernel_objects::{Delivery, Mapping, MemoryRegion, Port, Resource, Session};
use linux_personality_abi::{SpawnError, WaitError, encode_request, linux};
use rootkeeper::relay::LogSessions as _;
use runtime::{JoinHandle, MemoryAccess, PortTransport, Timeout, UserMemFlags, spawn_owned};
use syscall::{Rights, kind};

use crate::{
    composition::{pause, view},
    filesystem::{connect, ram_session, root_view},
    fixture::{process_bytes, program},
    log_relay::{
        LINUX_PERSONALITY_BADGE, ScenarioLogSessions, SharedSourceNames,
        await_component_lines_with_prefix, start_component_relay, stop_component_relay,
    },
    parent::{Answer, Child, Parent},
    rootkeeper_system::{DISK_MOUNT_TIMEOUT, PLATFORM, ROUTER, finish, indexed, resolve},
    selftest_clock::{RTC_REQUIREMENT, SelftestClock},
};

const SERVER: &str = "/linux-personality/exec";
const SERVER_NAME: &str = "linux-personality";
const GUEST: &str = "/boot/testrunner/guests/start";
const HELLO: &str = "/boot/testrunner/guests/hello";
const STDIO: &str = "/boot/testrunner/guests/stdio";
const MEMORY: &str = "/boot/testrunner/guests/memory";
const TIME: &str = "/boot/testrunner/guests/time";
const FILES: &str = "/boot/testrunner/guests/files";
const SIGNALS: &str = "/boot/testrunner/guests/signals";
const THREADS: &str = "/boot/testrunner/guests/threads";
const CALLS: &str = "/boot/testrunner/guests/calls";
const NATIVE_PROGRAM: &str = "/boot/cxx-exit/exec";
const MISSING: &str = "/boot/testrunner/guests/missing";
const BUSYBOX: &str = "/data/bin/busybox";
const BUSYBOX_VIEW: &str = "busybox-root";
const GUEST_FILE: &str = "/linux-guest-file";
const GUEST_DIRECTORY: &str = "/linux-guest-directory";

const GUEST_ENVIRONMENT: &[&str] = &["GUEST_NAME=start"];
const BUSYBOX_ENVIRONMENT: &[&str] = &["GUEST_NAME=start", "PATH=/data/bin"];
const UNKNOWN_CALL_NUMBER: u64 = 4095;
const PASSED_EXIT_CODE: i32 = 42;
const ABRT_EXIT_CODE: i32 = 134;
const USR1_EXIT_CODE: i32 = 138;
const SEGV_EXIT_CODE: i32 = 139;
const TERM_EXIT_CODE: i32 = 143;
const TSTP_EXIT_CODE: i32 = 148;
const HELLO_LINE: &str = "hello from a Linux guest";
const WRITTEN_LINE: &str = "written from one call site";
const STDERR_TAIL: &str = "stderr tail without a newline";
const KEPT_LINE: &str = "accessible pages kept";

const GUEST_RESOURCE_BYTES: u64 = 64 * 1024 * 1024;
const SERVER_SLACK_BYTES: u64 = 4 * 1024 * 1024;

const SERVER_REPLY_TIMEOUT: Timeout = Timeout::from_secs(10);
const IMAGE_REQUEST_TIMEOUT: Timeout = Timeout::from_secs(10);
const BUDGET_RETURN_TIMEOUT: Timeout = Timeout::from_secs(5);
const BUDGET_POLL_PAUSE: Timeout = Timeout::from_millis(20);

struct ImageService;

struct Stand {
    environment: &'static [&'static str],
    owns_relay: bool,
    _parent: Parent,
    importer: Option<Port>,
    session: Option<Session<linux::Protocol>>,
    image: Option<JoinHandle>,
}

impl image::Service<Delivery> for ImageService {
    fn region(
        &self,
        _frame: &Delivery,
    ) -> impl IntoWireValue<Delivery, Read = Result<Cap<kind::MemoryRegion>, ImageError>> {
        bootstrap::Client::new(PortTransport::new(crate::bootstrap_handle()))
            .acquire_userland_image()
            .wait()
            .map(MemoryRegion::from)
            .map_err(|_| ImageError::NoSpace)
    }
}

impl Stand {
    fn start() -> Self {
        Self::start_with(None)
    }

    fn start_with(rtc: Option<Answer>) -> Self {
        start_component_relay(SharedSourceNames);

        Self::launch(root_view(), rtc, true, GUEST_ENVIRONMENT)
    }

    fn start_in(namespace: Port) -> Self {
        Self::launch(namespace, None, false, BUSYBOX_ENVIRONMENT)
    }

    fn launch(
        namespace: Port,
        rtc: Option<Answer>,
        owns_relay: bool,
        environment: &'static [&'static str],
    ) -> Self {
        let log = ScenarioLogSessions
            .session(LINUX_PERSONALITY_BADGE)
            .expect("server log session");
        let (image_port, image) = serve_image();
        let budget = process_bytes(&program(SERVER)) + GUEST_RESOURCE_BYTES + SERVER_SLACK_BYTES;
        let parent = Parent::start();
        let mut server = Child::new(SERVER, SERVER_NAME);
        if let Some(rtc) = rtc {
            server = server.requirement(RTC_REQUIREMENT, rtc);
        }
        let server = parent.add(
            server
                .log(Answer::log(log))
                .requirement(
                    "namespace",
                    Answer::Transfer {
                        protocol: namespace::Protocol::ID,
                        source: Some(namespace),
                    },
                )
                .requirement(
                    "image",
                    Answer::Transfer {
                        protocol: image::Protocol::ID,
                        source: Some(image_port),
                    },
                )
                .export::<linux::Protocol>()
                .budget(budget),
        );
        let importer = parent.importer(vec![("linux", Answer::export::<linux::Protocol>(server))]);
        let session = Self::open(&importer);

        Self {
            environment,
            owns_relay,
            _parent: parent,
            importer: Some(importer),
            session: Some(session),
            image: Some(image),
        }
    }

    fn open(importer: &Port) -> Session<linux::Protocol> {
        component_startup::session::<linux::Protocol>(
            importer.as_raw(),
            "linux",
            Attributes::empty(),
            SERVER_REPLY_TIMEOUT,
        )
        .expect("open the Linux session")
    }

    fn client(session: &Session<linux::Protocol>) -> linux::Client<PortTransport> {
        linux::Client::new(PortTransport::new(session.handle().as_raw()))
            .with_wait(SERVER_REPLY_TIMEOUT)
    }

    fn spawn(&self, path: &str, arguments: &[&str]) -> Result<i32, CallError<SpawnError>> {
        spawn_with(self.session(), self.environment, path, arguments)
    }

    fn spawn_when_free(&self, path: &str, arguments: &[&str]) -> i32 {
        let mut waited = Timeout::POLL;
        let spawned = loop {
            match self.spawn(path, arguments) {
                Err(CallError::Remote(SpawnError::NoSpace)) if waited < BUDGET_RETURN_TIMEOUT => {
                    pause(BUDGET_POLL_PAUSE);
                    waited = waited.saturating_add(BUDGET_POLL_PAUSE);
                }
                other => break other,
            }
        };

        spawned.expect("the budget of the ended guest returns")
    }

    fn wait(&self, pid: i32) -> Result<i32, CallError<WaitError>> {
        Self::client(self.session()).wait(pid).wait()
    }

    fn session(&self) -> &Session<linux::Protocol> {
        self.session.as_ref().expect("the Linux session is open")
    }

    fn server_lines(prefix: &str) -> Vec<String> {
        Self::server_lines_at_least(prefix, 1)
    }

    fn server_lines_at_least(prefix: &str, count: usize) -> Vec<String> {
        await_component_lines_with_prefix(SERVER_NAME, prefix, count)
            .into_iter()
            .filter(|line| line.starts_with(prefix))
            .collect()
    }
}

impl Drop for Stand {
    fn drop(&mut self) {
        drop(self.session.take());
        drop(self.importer.take());
        if let Some(image) = self.image.take() {
            let _ = image.join(IMAGE_REQUEST_TIMEOUT);
        }
        if self.owns_relay {
            stop_component_relay();
        }
    }
}

fn spawn_with(
    session: &Session<linux::Protocol>,
    environment: &[&str],
    path: &str,
    arguments: &[&str],
) -> Result<i32, CallError<SpawnError>> {
    let arguments: Vec<&[u8]> = arguments
        .iter()
        .map(|argument| argument.as_bytes())
        .collect();
    let environment: Vec<&[u8]> = environment
        .iter()
        .map(|variable| variable.as_bytes())
        .collect();
    let block =
        encode_request(path.as_bytes(), &arguments, &environment).expect("launch request encodes");

    Stand::client(session).spawn(launch_region(&block)).wait()
}

fn launch_region(block: &[u8]) -> MemoryRegion {
    let resource = Resource::self_resource().expect("self metering resource");
    let size = u64::try_from(block.len())
        .expect("block length fits u64")
        .next_multiple_of(userland::USERLAND_PAGE_SIZE);
    let region = resource
        .create_virtual(size, MemoryAccess::RW)
        .expect("launch region");
    Mapping::new(&region, size, UserMemFlags::ReadWrite)
        .expect("map launch region")
        .copy_in(block)
        .expect("write launch block");

    region
}

fn serve_image() -> (Port, JoinHandle) {
    let port = Port::create().expect("image port");
    let client = port
        .duplicate(Rights::WRITE | Rights::TRANSFER, None)
        .expect("image session");
    let thread = spawn_owned(move || {
        let mut bytes = [0; ipc::wire::MESSAGE_INLINE_MAX];
        let served = PortTransport::new(port.as_raw())
            .recv(&mut bytes, IMAGE_REQUEST_TIMEOUT)
            .map_err(drop)
            .and_then(|frame| image::dispatch(&ImageService, frame).map_err(drop));

        u32::from(served.is_err())
    })
    .expect("image thread");

    (client, thread)
}

#[test_harness::test]
fn linux_guest_sees_its_arguments_and_exits_with_its_code() {
    let stand = Stand::start();
    let pid = stand
        .spawn(GUEST, &["first", "second"])
        .expect("spawn the guest");

    test_harness::check!(pid > 0);
    test_harness::check_eq!(stand.wait(pid), Ok(PASSED_EXIT_CODE));
    test_harness::check_eq!(stand.wait(pid), Err(CallError::Remote(WaitError::NotFound)));
    // Стартовый код musl обходится без вызовов сверх исполняемых обработчиком.
    test_harness::check_eq!(
        Stand::server_lines(&format!("pid {pid}: unknown call")),
        [format!("pid {pid}: unknown call {UNKNOWN_CALL_NUMBER}")]
    );
}

#[test_harness::test]
fn linux_guest_reads_its_credentials_and_parent() {
    let stand = Stand::start();
    let pid = stand
        .spawn(GUEST, &["credentials"])
        .expect("spawn the guest");

    test_harness::check_eq!(stand.wait(pid), Ok(PASSED_EXIT_CODE));
}

#[test_harness::test]
fn linux_guest_reading_address_zero_exits_by_segmentation_fault() {
    let stand = Stand::start();
    let pid = stand.spawn(GUEST, &["fault"]).expect("spawn the guest");

    test_harness::check_eq!(stand.wait(pid), Ok(SEGV_EXIT_CODE));
    let prefix = format!("pid {pid}: signal 11 at pc ");
    test_harness::check!(
        Stand::server_lines(&prefix)
            .iter()
            .any(|line| line.ends_with(", address 0x0"))
    );
}

#[test_harness::test]
fn linux_spawn_refuses_a_missing_file_and_a_native_program() {
    let stand = Stand::start();

    test_harness::check_eq!(
        stand.spawn(MISSING, &[]),
        Err(CallError::Remote(SpawnError::NotFound))
    );
    test_harness::check_eq!(
        stand.spawn(NATIVE_PROGRAM, &[]),
        Err(CallError::Remote(SpawnError::NotExecutable))
    );
}

#[test_harness::test]
fn linux_process_ends_when_its_client_leaves() {
    let stand = Stand::start();
    let importer = stand.importer.as_ref().expect("importer is open");
    let leaving = Stand::open(importer);
    spawn_with(&leaving, GUEST_ENVIRONMENT, GUEST, &["spin"]).expect("spawn the spinning guest");

    test_harness::check_eq!(
        stand.spawn(GUEST, &["spin"]),
        Err(CallError::Remote(SpawnError::NoSpace))
    );
    drop(leaving);
    let pid = stand.spawn_when_free(GUEST, &["first", "second"]);

    test_harness::check_eq!(stand.wait(pid), Ok(PASSED_EXIT_CODE));
}

#[test_harness::test]
fn linux_hello_prints_its_line_with_its_pid() {
    let stand = Stand::start();
    let first = stand.spawn_when_free(HELLO, &[]);
    test_harness::check_eq!(stand.wait(first), Ok(0));
    let second = stand.spawn_when_free(HELLO, &[]);
    test_harness::check_eq!(stand.wait(second), Ok(0));

    test_harness::check!(first != second);
    for pid in [first, second] {
        let prefix = format!("pid {pid} stdout: ");
        test_harness::check_eq!(
            Stand::server_lines(&prefix),
            [format!("{prefix}{HELLO_LINE}")]
        );
    }
}

#[test_harness::test]
fn linux_standard_streams_answer_like_linux() {
    let stand = Stand::start();
    for mode in ["closed", "input", "null", "terminal"] {
        let pid = stand.spawn_when_free(STDIO, &[mode]);
        test_harness::check_eq!((mode, stand.wait(pid)), (mode, Ok(PASSED_EXIT_CODE)));
    }
}

#[test_harness::test]
fn linux_unterminated_stderr_line_reaches_the_log_at_exit() {
    let stand = Stand::start();
    let pid = stand.spawn(STDIO, &["tail"]).expect("spawn the guest");

    test_harness::check_eq!(stand.wait(pid), Ok(0));
    let prefix = format!("pid {pid} stderr: ");
    test_harness::check_eq!(
        Stand::server_lines(&prefix),
        [format!("{prefix}{STDERR_TAIL}")]
    );
}

#[test_harness::test]
fn linux_memory_calls_answer_like_linux() {
    let stand = Stand::start();
    for mode in [
        "heap",
        "heap-regrowth",
        "heap-limit",
        "malloc",
        "file",
        "fixed",
        "no-access",
        "protect-two",
        "write-unmapped",
    ] {
        let pid = stand.spawn_when_free(MEMORY, &[mode]);
        test_harness::check_eq!((mode, stand.wait(pid)), (mode, Ok(PASSED_EXIT_CODE)));
    }
}

#[test_harness::test]
fn linux_calls_from_one_site_answer_like_linux() {
    let stand = Stand::start();
    for mode in [
        "repeat",
        "replaced",
        "registers",
        "outside",
        "sleep",
        "unavailable-stack",
        "interrupted-calls",
    ] {
        let pid = stand.spawn_when_free(CALLS, &[mode]);
        test_harness::check_eq!((mode, stand.wait(pid)), (mode, Ok(PASSED_EXIT_CODE)));
    }
}

#[test_harness::test]
fn linux_waiting_call_from_a_replaced_site_reaches_the_server() {
    let stand = Stand::start();
    let pid = stand.spawn(CALLS, &["waiting"]).expect("spawn the guest");

    test_harness::check_eq!(stand.wait(pid), Ok(PASSED_EXIT_CODE));
    let prefix = format!("pid {pid} stdout: ");
    test_harness::check_eq!(
        Stand::server_lines(&prefix),
        [format!("{prefix}{WRITTEN_LINE}")]
    );
}

#[test_harness::test(bench)]
fn bench_linux_guest_call() {
    let stand = Stand::start();
    let pid = stand.spawn(CALLS, &["bench"]).expect("spawn the guest");

    test_harness::check_eq!(stand.wait(pid), Ok(PASSED_EXIT_CODE));
    let prefix = format!("pid {pid} stdout: ");
    for line in Stand::server_lines(&prefix) {
        let numbers = line.trim_start_matches(prefix.as_str());
        test_harness::report!("linux guest call {numbers}");
    }
}

#[test_harness::test]
fn linux_access_to_a_page_without_rights_exits_by_segmentation_fault() {
    let stand = Stand::start();
    for mode in ["guard", "unmap-middle"] {
        let pid = stand.spawn_when_free(MEMORY, &[mode]);
        test_harness::check_eq!((mode, stand.wait(pid)), (mode, Ok(SEGV_EXIT_CODE)));
        let prefix = format!("pid {pid} stdout: ");
        test_harness::check_eq!(
            (mode, Stand::server_lines(&prefix)),
            (mode, vec![format!("{prefix}{KEPT_LINE}")])
        );
    }
}

#[test_harness::test]
fn linux_clocks_sleep_and_random_bytes_answer_like_linux() {
    let stand = Stand::start();
    for mode in [
        "monotonic",
        "unknown",
        "epoch",
        "sleep",
        "invalid",
        "random",
    ] {
        let pid = stand.spawn_when_free(TIME, &[mode]);
        test_harness::check_eq!((mode, stand.wait(pid)), (mode, Ok(PASSED_EXIT_CODE)));
    }
}

#[test_harness::test]
fn linux_realtime_follows_the_machine_clock() {
    let clock = SelftestClock::start(SERVER_REPLY_TIMEOUT);
    let stand = Stand::start_with(Some(clock.answer()));
    let pid = stand.spawn(TIME, &["realtime"]).expect("spawn the guest");

    test_harness::check_eq!(stand.wait(pid), Ok(PASSED_EXIT_CODE));
    drop(stand);
    clock.finish();
}

#[test_harness::test]
fn linux_files_answer_like_linux() {
    let stand = Stand::start();
    for mode in [
        "read",
        "missing",
        "reuse",
        "not-directory",
        "directory",
        "metadata",
        "random",
        "zero",
        "null",
        "listing",
        "listing-small",
        "listing-file",
        "listing-rewind",
        "listing-seek",
        "listing-seek-end",
        "mkdir-image",
        "dupfd",
        "dup-position",
        "getfd",
        "getfl",
        "getfl-device",
        "getfl-directory",
        "cloexec-flags",
        "cloexec-copies",
        "cloexec-open",
        "fcntl-unknown",
        "getcwd",
        "directory-stat",
    ] {
        let pid = stand.spawn_when_free(FILES, &[mode]);
        test_harness::check_eq!((mode, stand.wait(pid)), (mode, Ok(PASSED_EXIT_CODE)));
    }

    let path = format!("/tmp{GUEST_FILE}");
    for mode in [
        "write",
        "end",
        "vectors",
        "write-only",
        "dup3-output",
        "getfl-append",
        "getfl-redirect",
    ] {
        let pid = stand.spawn_when_free(FILES, &[mode, &path]);
        test_harness::check_eq!((mode, stand.wait(pid)), (mode, Ok(PASSED_EXIT_CODE)));
    }
    connect(ram_session())
        .unlink(GUEST_FILE, NodeKind::File)
        .wait()
        .expect("guest file removed");

    let directory = format!("/tmp{GUEST_DIRECTORY}");
    for mode in ["rmdir", "rmdir-nonempty"] {
        let pid = stand.spawn_when_free(FILES, &[mode, &directory]);
        test_harness::check_eq!((mode, stand.wait(pid)), (mode, Ok(PASSED_EXIT_CODE)));
    }
    let pid = stand.spawn_when_free(FILES, &["mkdir", &directory]);
    test_harness::check_eq!(stand.wait(pid), Ok(PASSED_EXIT_CODE));
    connect(ram_session())
        .unlink(GUEST_DIRECTORY, NodeKind::Directory)
        .wait()
        .expect("guest directory removed");
}

#[test_harness::test]
fn linux_signals_deliver_frames_masks_and_fault_handlers() {
    let stand = Stand::start();
    let pid = stand.spawn_when_free(SIGNALS, &["pids"]);
    test_harness::check_eq!(stand.wait(pid), Ok(PASSED_EXIT_CODE));
    let prefix = format!("pid {pid} stdout: ");
    test_harness::check_eq!(Stand::server_lines(&prefix), [format!("{prefix}{pid}")]);

    for mode in [
        "action-mask",
        "raise",
        "block-pending",
        "two-pending",
        "handler-mask",
        "nodefer",
        "segv-jump",
        "segv-accerr",
        "ill-trap",
        "altstack",
        "preserve-reg",
        "sigchld",
        "replaced-site",
        "stub-fault",
        "foreign-pid",
    ] {
        let pid = stand.spawn_when_free(SIGNALS, &[mode]);
        test_harness::check_eq!((mode, stand.wait(pid)), (mode, Ok(PASSED_EXIT_CODE)));
    }

    for (mode, expected) in [
        ("resethand", USR1_EXIT_CODE),
        ("segv-blocked", SEGV_EXIT_CODE),
        ("corrupt-frame", SEGV_EXIT_CODE),
        ("abort", ABRT_EXIT_CODE),
        ("sigtstp", TSTP_EXIT_CODE),
        ("stack-overflow", SEGV_EXIT_CODE),
    ] {
        let pid = stand.spawn_when_free(SIGNALS, &[mode]);
        test_harness::check_eq!((mode, stand.wait(pid)), (mode, Ok(expected)));
    }
}

#[test_harness::test]
fn linux_threads_futex_and_cross_thread_signals_answer_like_linux() {
    let stand = Stand::start();
    for mode in [
        "join",
        "shared",
        "fork",
        "tids",
        "futex-wait",
        "mutex",
        "condvar",
        "futex-pi",
        "pthread-kill-spin",
        "clone-signal-race",
        "kill-mask",
        "futex-eintr",
        "sleep-eintr",
        "comm",
        "comm-memory",
        "comm-threads",
    ] {
        let pid = stand.spawn_when_free(THREADS, &[mode]);
        test_harness::check_eq!((mode, stand.wait(pid)), (mode, Ok(PASSED_EXIT_CODE)));
    }

    for (mode, expected) in [
        ("main-exit", 7),
        ("exit-group", 5),
        ("sigterm-waiter", TERM_EXIT_CODE),
    ] {
        let pid = stand.spawn_when_free(THREADS, &[mode]);
        test_harness::check_eq!((mode, stand.wait(pid)), (mode, Ok(expected)));
    }
}

fn guest_lines(pid: i32, stream: &str, count: usize) -> Vec<String> {
    let prefix = format!("pid {pid} {stream}: ");

    Stand::server_lines_at_least(&prefix, count)
        .into_iter()
        .map(|line| String::from(line.trim_start_matches(prefix.as_str())))
        .collect()
}

fn busybox(stand: &Stand, arguments: &[&str]) -> (i32, i32) {
    let pid = stand.spawn_when_free(BUSYBOX, arguments);
    let code = stand.wait(pid).expect("the BusyBox process ends");

    (pid, code)
}

#[test_harness::test]
fn linux_busybox_runs_applets_and_the_shell_without_fork() {
    let (composition, _) = indexed(&[PLATFORM, ROUTER]);
    let importer = composition.importer(&[view(BUSYBOX_VIEW, "/")]);
    let root = importer.port::<namespace::Protocol>(BUSYBOX_VIEW);
    for mount in ["/data", "/tmp"] {
        resolve(&root, mount, DISK_MOUNT_TIMEOUT).expect("the mount of the BusyBox stand");
    }
    let stand = Stand::start_in(root);
    let mut pids = Vec::new();
    let mut run = |arguments: &[&str]| {
        let (pid, code) = busybox(&stand, arguments);
        pids.push(pid);

        (pid, code)
    };

    let (pid, code) = run(&["cat", "/data/hello.txt"]);
    test_harness::check_eq!(code, 0);
    test_harness::check_eq!(guest_lines(pid, "stdout", 1), ["hello from the ext4 disk"]);

    let (pid, code) = run(&["ls", "/data"]);
    let names = guest_lines(pid, "stdout", 4);
    test_harness::check_eq!(code, 0);
    for name in ["bin", "dir", "hello.txt", "large.bin"] {
        test_harness::check!(names.iter().any(|listed| listed == name));
    }

    let (pid, code) = run(&["wc", "-c", "/data/hello.txt"]);
    test_harness::check_eq!(code, 0);
    test_harness::check_eq!(guest_lines(pid, "stdout", 1), ["25 /data/hello.txt"]);

    let (pid, code) = run(&["cat", "/data/missing"]);
    test_harness::check_eq!(code, 1);
    test_harness::check!(
        guest_lines(pid, "stderr", 1)
            .iter()
            .any(|line| line.contains("can't open '/data/missing'"))
    );

    let script = "x=4; if [ \"$x\" -eq 4 ]; then echo \"x is $x\"; fi; \
                  for w in a b; do printf '%s\\n' \"$w\"; done; exit 7";
    let (pid, code) = run(&["sh", "-c", script]);
    test_harness::check_eq!(code, 7);
    test_harness::check_eq!(guest_lines(pid, "stdout", 3), ["x is 4", "a", "b"]);

    let script = "basename /data/bin/busybox; dirname /data/dir/nested.txt";
    let (pid, code) = run(&["sh", "-c", script]);
    test_harness::check_eq!(code, 0);
    test_harness::check_eq!(guest_lines(pid, "stdout", 2), ["busybox", "/data/dir"]);

    let script = "mkdir /tmp/busybox-dir && [ -d /tmp/busybox-dir ] && rmdir /tmp/busybox-dir \
                  && [ ! -e /tmp/busybox-dir ] && echo removed";
    let (pid, code) = run(&["sh", "-c", script]);
    test_harness::check_eq!(code, 0);
    test_harness::check_eq!(guest_lines(pid, "stdout", 1), ["removed"]);

    let (pid, code) = run(&["sh", "-c", "echo \"$PPID\""]);
    test_harness::check_eq!(code, 0);
    test_harness::check_eq!(guest_lines(pid, "stdout", 1), ["0"]);

    let (pid, code) = run(&["sh", "-c", "nosuch-command"]);
    test_harness::check_eq!(code, 127);
    test_harness::check!(
        guest_lines(pid, "stderr", 1)
            .iter()
            .any(|line| line.contains("nosuch-command: not found"))
    );

    let (_, code) = run(&["sh", "-c", "echo written by sh > /tmp/busybox-file"]);
    test_harness::check_eq!(code, 0);
    let (pid, code) = run(&["cat", "/tmp/busybox-file"]);
    test_harness::check_eq!(code, 0);
    test_harness::check_eq!(guest_lines(pid, "stdout", 1), ["written by sh"]);

    let (pid, code) = run(&["sh", "-c", "echo lost > /data/new"]);
    test_harness::check_eq!(code, 1);
    test_harness::check!(
        guest_lines(pid, "stderr", 1)
            .iter()
            .any(|line| line.contains("Read-only file system"))
    );

    let journal = Stand::server_lines_at_least("pid ", 0);
    for pid in pids {
        let prefix = format!("pid {pid}: unknown call");
        test_harness::check_eq!(
            journal
                .iter()
                .filter(|line| line.starts_with(&prefix))
                .collect::<Vec<_>>(),
            Vec::<&String>::new()
        );
    }
    drop(stand);
    finish(composition);
}
