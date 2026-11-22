//! Реестр потоков гостя, создание через `clone`, выход потока и прерываемое ожидание.

use alloc::{collections::BTreeMap, sync::Arc, vec::Vec};
use core::{
    cell::{Cell, RefCell},
    ptr,
    sync::atomic::{
        AtomicU32, AtomicU64,
        Ordering::{AcqRel, Acquire, SeqCst},
    },
    time::Duration,
};

use ::linux_process::{AltStack, COMM_BYTES, CloneFlags, ENOSYS, Signal, SignalSet, errno};
use posix::Errno;
use runtime::{
    Futex, IssuedHandle, JoinHandle, Priority, Timeout, Wake, futex_wait, futex_wait_until,
    futex_wake, futex_wake_at, handle_duplicate, process_exit, thread, thread_interrupt,
    thread_self,
};
use spin::Mutex;
use syscall::{PAGE_SIZE, Rights, UserExceptionHandler, kind};

use crate::{
    arch::{self, GuestFrame},
    guest::Guest,
    memory, signals,
};

const HANDLER_STACK_BYTES: usize = 64 * 1024;
const THREAD_PRIORITY: Priority = Priority::new(1);
const STACK_ALIGN: usize = 16;
const EXIT_STATUS_MASK: u64 = 0xff;
const EAGAIN: u64 = errno(Errno::Again);

static THREADS: Mutex<BTreeMap<i32, Arc<GuestThread>>> = Mutex::new(BTreeMap::new());
static EXITED: Mutex<Vec<JoinHandle>> = Mutex::new(Vec::new());

#[thread_local]
static CURRENT: RefCell<Option<Holder>> = RefCell::new(None);
#[thread_local]
static ALT_STACK: Cell<AltStack> = Cell::new(AltStack::DISABLED);
#[thread_local]
static COMM: Cell<[u8; COMM_BYTES]> = Cell::new([0; COMM_BYTES]);
#[thread_local]
static CLEAR_TID: Cell<u64> = Cell::new(0);
#[thread_local]
static INITIAL_FRAME: RefCell<Option<GuestFrame>> = RefCell::new(None);

struct Holder {
    record: Arc<GuestThread>,
    join: Option<JoinHandle>,
}

pub(crate) struct GuestThread {
    tid: i32,
    thread: runtime::IssuedHandle<kind::Thread>,
    pub(crate) signals: ThreadSignals,
    sleep: Futex,
    waiting_address: AtomicU64,
    pub(crate) notified: AtomicU64,
}

pub(crate) struct ThreadSignals {
    mask: AtomicU64,
    pending: AtomicU64,
}

struct CloneBootstrap {
    ready: Futex,
    state: Mutex<Option<ClonePayload>>,
}

struct ClonePayload {
    record: Arc<GuestThread>,
    join: JoinHandle,
    frame: GuestFrame,
    child_tid_address: Option<u64>,
    clear_tid_address: u64,
    comm: [u8; COMM_BYTES],
}

struct WaitingGuard<'a>(&'a AtomicU64);

impl Drop for WaitingGuard<'_> {
    fn drop(&mut self) {
        self.0.store(0, SeqCst);
    }
}

impl GuestThread {
    fn new(tid: i32, thread: IssuedHandle<kind::Thread>, mask: SignalSet) -> Arc<Self> {
        Arc::new(Self {
            tid,
            thread,
            signals: ThreadSignals::new(mask),
            sleep: Futex::new(0),
            waiting_address: AtomicU64::new(0),
            notified: AtomicU64::new(0),
        })
    }

    pub(crate) const fn tid(&self) -> i32 {
        self.tid
    }

    pub(crate) fn wake(&self) {
        self.notified.store(1, SeqCst);
        let _ = thread_interrupt(self.thread.as_raw());
        let address = self.waiting_address.load(SeqCst);
        if address != 0
            && let Ok(address) = usize::try_from(address)
        {
            futex_wake_at(address);
        }
    }

    pub(crate) fn wait_word(
        &self,
        word: &AtomicU32,
        expected: u32,
        timeout: Option<Duration>,
    ) -> Wake {
        self.waiting_address
            .store(ptr::from_ref(word).addr() as u64, SeqCst);
        let _guard = WaitingGuard(&self.waiting_address);

        futex_wait_until(word, expected, timeout, || signals::has_unblocked(self))
    }

    pub(crate) fn sleep(&self, duration: Duration) -> Wake {
        self.wait_word(&self.sleep, 0, Some(duration))
    }
}

impl ThreadSignals {
    const fn new(mask: SignalSet) -> Self {
        Self {
            mask: AtomicU64::new(mask.blockable().bits()),
            pending: AtomicU64::new(0),
        }
    }

    pub(crate) fn mask(&self) -> SignalSet {
        SignalSet::from_bits(self.mask.load(SeqCst))
    }

    pub(crate) fn set_mask(&self, mask: SignalSet) {
        self.mask.store(mask.blockable().bits(), SeqCst);
    }

    pub(crate) fn pending(&self) -> SignalSet {
        SignalSet::from_bits(self.pending.load(SeqCst))
    }

    pub(crate) fn insert_pending(&self, signal: Signal) {
        self.pending
            .fetch_or(1_u64 << (signal.number() - 1), SeqCst);
    }

    pub(crate) fn remove_pending(&self, signal: Signal) -> bool {
        let bit = 1_u64 << (signal.number() - 1);

        self.pending.fetch_and(!bit, AcqRel) & bit != 0
    }
}

pub(crate) fn install_main(pid: i32) -> Result<(), ()> {
    let handle = thread_self().map_err(|_| ())?;
    let record = GuestThread::new(pid, handle, SignalSet::EMPTY);
    THREADS.lock().insert(pid, Arc::clone(&record));
    *CURRENT.borrow_mut() = Some(Holder { record, join: None });

    Ok(())
}

pub(crate) fn with_current<R>(f: impl FnOnce(&GuestThread) -> R) -> R {
    match CURRENT.borrow().as_ref() {
        Some(holder) => f(&holder.record),
        None => fail_thread(),
    }
}

pub(crate) fn current() -> Arc<GuestThread> {
    match CURRENT.borrow().as_ref() {
        Some(holder) => Arc::clone(&holder.record),
        None => fail_thread(),
    }
}

pub(crate) fn settle_entry_frame(frame: &mut GuestFrame) {
    let mut initial = INITIAL_FRAME.borrow_mut();
    if let Some(saved) = initial.take()
        && arch::in_handler_tls(frame, runtime::thread_pointer())
    {
        *frame = saved;
    }
}

pub(crate) fn altstack() -> AltStack {
    ALT_STACK.get()
}

pub(crate) fn set_altstack(stack: AltStack) {
    ALT_STACK.set(stack);
}

pub(crate) fn comm() -> [u8; COMM_BYTES] {
    COMM.get()
}

pub(crate) fn set_comm(name: [u8; COMM_BYTES]) {
    COMM.set(name);
}

pub(crate) fn set_tid_address(address: u64) -> u64 {
    CLEAR_TID.set(address);

    gettid()
}

pub(crate) fn gettid() -> u64 {
    u64::from(current().tid().cast_unsigned())
}

pub(crate) fn with_threads<T>(operation: impl FnOnce(&BTreeMap<i32, Arc<GuestThread>>) -> T) -> T {
    operation(&THREADS.lock())
}

pub(crate) fn find(tid: i32) -> Option<Arc<GuestThread>> {
    THREADS.lock().get(&tid).cloned()
}

#[inline(never)]
pub(crate) fn clone_thread(
    frame: &GuestFrame,
    arguments: [u64; 6],
    guest: &Guest,
) -> Result<u64, u64> {
    let [flags, stack, parent_tid, tls, child_tid, ..] = arguments;
    let flags = CloneFlags::from_bits(flags).ok_or(ENOSYS)?;
    for join in EXITED.lock().drain(..).collect::<Vec<_>>() {
        let _ = join.join(Timeout::INFINITE);
    }
    if flags.parent_set_tid() {
        memory::check_writable(parent_tid, size_of::<i32>() as u64)?;
    }

    let tid = guest
        .server()
        .thread_id()
        .wait()
        .ok()
        .flatten()
        .ok_or(EAGAIN)?;
    let sp = if stack == 0 {
        arch::stack_pointer(frame)
    } else {
        stack
    };
    let child_frame = arch::clone_frame(frame, sp, flags.set_tls().then_some(tls));
    let handoff = Arc::new(CloneBootstrap {
        ready: Futex::new(0),
        state: Mutex::new(None),
    });

    let join = thread::Builder::new()
        .stack_bytes(HANDLER_STACK_BYTES)
        .priority(THREAD_PRIORITY)
        .spawn_owned({
            let handoff = Arc::clone(&handoff);
            move || clone_entry(handoff)
        })
        .map_err(|_| EAGAIN)?;

    let Ok(thread_handle) = handle_duplicate(join.handle(), Rights::WRITE.bits(), 0) else {
        *handoff.state.lock() = None;
        handoff.ready.store(2, SeqCst);
        futex_wake(&handoff.ready);
        let _ = join.join(Timeout::INFINITE);
        return Err(EAGAIN);
    };
    let record = GuestThread::new(tid, thread_handle, current().signals.mask());
    THREADS.lock().insert(tid, Arc::clone(&record));
    if flags.parent_set_tid() {
        let _ = memory::write_bytes(parent_tid, &tid.to_le_bytes());
    }

    *handoff.state.lock() = Some(ClonePayload {
        record,
        join,
        frame: child_frame,
        child_tid_address: flags.child_set_tid().then_some(child_tid),
        clear_tid_address: if flags.child_clear_tid() {
            child_tid
        } else {
            0
        },
        // Новый поток начинает с именем создателя на момент `clone`.
        comm: comm(),
    });
    handoff.ready.store(1, SeqCst);
    futex_wake(&handoff.ready);

    Ok(u64::from(tid.cast_unsigned()))
}

fn clone_entry(handoff: Arc<CloneBootstrap>) -> u32 {
    while handoff.ready.load(Acquire) == 0 {
        futex_wait(&handoff.ready, 0, None);
    }
    let Some(payload) = handoff.state.lock().take() else {
        return 0;
    };
    drop(handoff);

    let tid = payload.record.tid();
    CLEAR_TID.set(payload.clear_tid_address);
    set_comm(payload.comm);
    let stack_bottom = payload.join.stack().addr().get();
    *CURRENT.borrow_mut() = Some(Holder {
        record: payload.record,
        join: Some(payload.join),
    });
    if let Some(address) = payload.child_tid_address {
        let _ = memory::write_bytes(address, &tid.to_le_bytes());
    }

    enter_guest_on_current_stack(&payload.frame, stack_bottom)
}

#[allow(unsafe_code)]
fn enter_guest_on_current_stack(frame: &GuestFrame, stack_bottom: usize) -> ! {
    // Кадры входа мертвы после `ThreadExceptionReturn`, поэтому вершина стека обработчика лежит
    // ниже `frame`, а событие прерывания до перехода в гостя подменяет свой кадр из
    // `INITIAL_FRAME`.
    let anchor = ptr::from_ref(frame).addr();
    let stack_top = anchor - anchor % STACK_ALIGN;
    // Стек регистрируется вместе с защитной страницей под ним. Переполнение оставляет `sp` в
    // обработке, и ядро завершает процесс, не записывая кадр поверх живого стека.
    let stack_bytes = stack_top - (stack_bottom - PAGE_SIZE);
    let Some(handler) = u64::try_from(runtime::thread_pointer())
        .ok()
        .and_then(|tls| {
            UserExceptionHandler::new(
                arch::handler_entry as *const () as u64,
                stack_top as u64,
                stack_bytes as u64,
                tls,
            )
        })
    else {
        fail_thread()
    };
    if !arch::install_call_slot(handler.stack_top(), handler.tls()) {
        fail_thread();
    }

    *INITIAL_FRAME.borrow_mut() = Some(*frame);
    // Поток не встаёт на блокирующие ожидания между регистрацией обработчика и входом в гостя,
    // чтобы запрос прерывания вне обработки не снял ожидание.
    // SAFETY: стек потока runtime остаётся выданным до `JoinHandle::join` после терминации этого
    // потока, а вершина ниже `frame` не задевает ни `frame`, ни блок TLS над стеком.
    if unsafe { runtime::thread_exception_handler_set(Some(&handler)) } != 0 {
        fail_thread();
    }
    arch::resume(frame);
    fail_thread()
}

pub(crate) fn exit_thread(status: u64) -> ! {
    let me = current();
    let last = {
        let mut threads = THREADS.lock();
        threads.remove(&me.tid);
        threads.is_empty()
    };
    let clear = CLEAR_TID.get();
    if clear != 0
        && memory::write_bytes(clear, &0_i32.to_le_bytes()).is_ok()
        && let Ok(address) = usize::try_from(clear)
    {
        futex_wake_at(address);
    }
    if last {
        process_exit(status & EXIT_STATUS_MASK);
    }
    signals::retarget_process_pending();

    arch::remove_call_slot();
    let holder = CURRENT.borrow_mut().take();
    drop(me);
    if let Some(join) = holder.and_then(|holder| holder.join) {
        EXITED.lock().push(join);
    }

    thread::exit(u32::try_from(status & EXIT_STATUS_MASK).unwrap_or(0))
}

fn fail_thread() -> ! {
    process_exit(u64::from(runtime::FAILED_EXIT_CODE.cast_unsigned()))
}
