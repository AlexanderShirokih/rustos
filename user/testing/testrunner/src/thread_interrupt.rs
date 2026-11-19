//! E2E запроса прерывания потока: прерывание ожиданий, доставка события прерывания
//! обработчику исключений и слияние запросов.
//!
//! Обработчик считает события прерывания и запоминает кадр последнего. Синхронное исключение
//! `brk` переводит поток в обработку и исполняет действие теста. Поток в обработке не получает
//! событий, и его ожидания запрос прерывания не снимает. С `LEAVES_BY_ITSELF` обработчик
//! выводит поток из обработки своими инструкциями, без входа в ядро.

use alloc::vec::Vec;
use core::{
    arch::{asm, naked_asm},
    sync::atomic::{
        AtomicBool, AtomicU32, AtomicU64,
        Ordering::{Acquire, Relaxed, Release},
    },
};

use kernel_objects::{Error, Port, Signal, Thread};
use runtime::{
    Instant, Timeout, port_recv, process_exit, signal_wait_one, spawn_owned,
    thread_exception_return, thread_interrupt, thread_terminate, thread_yield,
};
use spin::Mutex;
use syscall::{Rights, SIGNALED, SyscallError, SyscallOp, UserExceptionFrame, UserExceptionKind};

use crate::{
    exception_handler::{Handler, leave_handling},
    fixture::{Fixture, JOIN_TIMEOUT},
    fixture_protocol::{OP_INTERRUPT_CALLER, OP_READ_SLOT, READ_REPLY_LEN, encode_request},
    ipc_raw,
};

const RETURN_FAILED_EXIT_CODE: u64 = 0xE1;
const INSTRUCTION_BYTES: u64 = 4;
const TERMINATE_EXIT_CODE: u32 = 0x77;
const INTERRUPT_TIMEOUT: Timeout = Timeout::from_secs(5);
const UNINTERRUPTED_WAIT_TIMEOUT: Timeout = Timeout::from_millis(5);
const JOINED_THREAD_LIFETIME: Timeout = Timeout::from_millis(20);
const SLOT_READ_TIMEOUT: Timeout = Timeout::from_secs(5);
const IPC_BUFFER_ADDR: u16 = SyscallOp::ThreadIpcBufferAddr as u16;
const SIGNAL_WAIT_ONE: u16 = SyscallOp::SignalWaitOne as u16;

static INTERRUPTS: AtomicU32 = AtomicU32::new(0);
static LAST_INTERRUPT: Mutex<Option<UserExceptionFrame>> = Mutex::new(None);
static IN_HANDLING: Mutex<Option<fn()>> = Mutex::new(None);
static LEAVES_BY_ITSELF: AtomicBool = AtomicBool::new(false);
static WAIT_RESULTS: Mutex<Vec<Option<SyscallError>>> = Mutex::new(Vec::new());
static LOOP_READY: AtomicBool = AtomicBool::new(false);
static LOOP_STOP: AtomicU64 = AtomicU64::new(0);
static TERMINATED_READY: AtomicBool = AtomicBool::new(false);
static CALL_PORT: Mutex<Option<Port>> = Mutex::new(None);
static CALLER_HANDLE: AtomicU32 = AtomicU32::new(0);
static CALL_REPLIED: AtomicBool = AtomicBool::new(false);

#[unsafe(naked)]
extern "C" fn handler_entry() -> ! {
    naked_asm!("b {handle}", handle = sym handle)
}

extern "C" fn handle(frame: *mut UserExceptionFrame) -> ! {
    // SAFETY: ядро передаёт в x0 адрес кадра на стеке обработчика, кадр принадлежит
    // обработчику до возврата.
    let frame = unsafe { &mut *frame };

    if frame.kind == UserExceptionKind::INTERRUPT {
        *LAST_INTERRUPT.lock() = Some(*frame);
        INTERRUPTS.fetch_add(1, Release);
    } else {
        frame.pc += INSTRUCTION_BYTES;
        let action = *IN_HANDLING.lock();
        if let Some(action) = action {
            action();
        }
        if LEAVES_BY_ITSELF.load(Relaxed) {
            leave_handling(frame)
        }
    }

    // SAFETY: после `brk` обработчик сдвинул `pc` за инструкцию, а событие прерывания
    // возвращает поток туда, где его застал запрос.
    unsafe { thread_exception_return(frame) };
    process_exit(RETURN_FAILED_EXIT_CODE)
}

fn register() -> Handler {
    Handler::register(handler_entry)
}

fn reset(in_handling: Option<fn()>) {
    INTERRUPTS.store(0, Relaxed);
    *LAST_INTERRUPT.lock() = None;
    *IN_HANDLING.lock() = in_handling;
    LEAVES_BY_ITSELF.store(false, Relaxed);
    WAIT_RESULTS.lock().clear();
}

fn reset_leaving_by_itself(in_handling: fn()) {
    reset(Some(in_handling));
    LEAVES_BY_ITSELF.store(true, Relaxed);
}

fn take_interrupt() -> UserExceptionFrame {
    LAST_INTERRUPT
        .lock()
        .take()
        .expect("the handler received the interrupt event")
}

fn enter_handling() -> u64 {
    let resume_pc: u64;
    // SAFETY: `brk` уходит в обработчик, который исполняет действие теста и переносит `pc`
    // за инструкцию. Регистры, которые меняет действие, восстанавливает
    // `ThreadExceptionReturn`.
    unsafe {
        asm!(
            "adr {resume_pc}, 1f",
            "brk #0",
            "1:",
            resume_pc = out(reg) resume_pc,
            options(nostack),
        );
    }

    resume_pc
}

fn interrupt_self() {
    let thread = Thread::self_thread().expect("thread_self handle");

    assert_eq!(
        thread_interrupt(thread.as_raw()),
        0,
        "interrupt the current thread"
    );
}

fn wait_signal(signal: &Signal, timeout: Timeout) -> Option<SyscallError> {
    SyscallError::from_return(signal_wait_one(signal.as_raw(), SIGNALED, timeout))
}

fn await_interrupts(count: u32) {
    let started = Instant::now();

    while INTERRUPTS.load(Acquire) < count {
        assert!(
            Instant::now().since(started) < INTERRUPT_TIMEOUT,
            "the interrupt event reaches the handler"
        );
        thread_yield();
    }
}

fn waits_in_handling() {
    interrupt_self();
    interrupt_self();

    let port = Port::create().expect("port");
    let received = port_recv(port.as_raw(), UNINTERRUPTED_WAIT_TIMEOUT).err();
    let signal = Signal::create().expect("signal");
    let repeated = wait_signal(&signal, UNINTERRUPTED_WAIT_TIMEOUT);

    WAIT_RESULTS.lock().extend([received, repeated]);
}

#[test_harness::test]
fn interrupt_in_handling_keeps_its_waits_and_follows_the_handler_return() {
    reset(Some(waits_in_handling));
    let _handler = register();

    let resume_pc = enter_handling();

    test_harness::check_eq!(
        *WAIT_RESULTS.lock(),
        [Some(SyscallError::Timeout), Some(SyscallError::Timeout)]
    );
    test_harness::check_eq!(INTERRUPTS.load(Acquire), 1);
    let frame = take_interrupt();
    test_harness::check_eq!(frame.pc, resume_pc);
    test_harness::check_eq!([frame.esr, frame.far], [0, 0]);
}

struct LeftHandling {
    after_brk: u64,
    after_call: u64,
    result: i64,
}

fn leave_handling_and_call<const CALL: u16>(
    stack: Option<u64>,
    arguments: [u64; 3],
) -> LeftHandling {
    let (after_brk, after_call): (u64, u64);
    let result: i64;
    // SAFETY: `brk` уходит в обработчик, который исполняет действие теста и возвращает поток
    // своими инструкциями с `x19`-`x30` и `sp` кадра, поэтому входы блока лежат в этих
    // регистрах. Остальные регистры объявлены изменяемыми. Блок возвращает `sp` из `x25`, а
    // вызов на другом стеке его память не трогает.
    unsafe {
        asm!(
            "adr x20, 1f",
            "adr x21, 2f",
            "brk #0",
            "1:",
            "mov x25, sp",
            "cbz x26, 3f",
            "mov sp, x26",
            "3:",
            "mov x0, x22",
            "mov x1, x23",
            "mov x2, x24",
            "svc #{call}",
            "2:",
            "mov sp, x25",
            call = const CALL,
            out("x20") after_brk,
            out("x21") after_call,
            in("x22") arguments[0],
            in("x23") arguments[1],
            in("x24") arguments[2],
            out("x25") _,
            in("x26") stack.unwrap_or(0),
            lateout("x0") result,
            clobber_abi("C"),
        );
    }

    LeftHandling {
        after_brk,
        after_call,
        result,
    }
}

fn wait_arguments(signal: &Signal, timeout: Timeout) -> [u64; 3] {
    [
        u64::from(signal.as_raw().raw()),
        u64::from(SIGNALED),
        timeout.raw(),
    ]
}

#[test_harness::test]
fn interrupt_in_handling_left_without_the_kernel_follows_the_next_kernel_return() {
    reset_leaving_by_itself(interrupt_self);
    let _handler = register();

    let left = leave_handling_and_call::<IPC_BUFFER_ADDR>(None, [0; 3]);

    test_harness::check_eq!(INTERRUPTS.load(Acquire), 1);
    let pc = take_interrupt().pc;
    test_harness::check!(left.after_brk <= pc && pc <= left.after_call);
}

#[test_harness::test]
fn wait_after_handling_left_without_the_kernel_is_interrupted() {
    reset_leaving_by_itself(interrupt_self);
    let signal = Signal::create().expect("signal");
    let _handler = register();

    let left = leave_handling_and_call::<SIGNAL_WAIT_ONE>(
        None,
        wait_arguments(&signal, UNINTERRUPTED_WAIT_TIMEOUT),
    );

    // Прерывание процессора между выходом из обработки и вызовом доставляет событие до
    // ожидания, и тогда ожидание доживает до срока.
    let expected = if take_interrupt().pc == left.after_call {
        SyscallError::Interrupted
    } else {
        SyscallError::Timeout
    };
    test_harness::check_eq!(SyscallError::from_return(left.result), Some(expected));
}

#[test_harness::test]
fn wait_on_the_handler_stack_reentered_without_the_kernel_is_not_interrupted() {
    reset_leaving_by_itself(interrupt_self);
    let signal = Signal::create().expect("signal");
    let handler = register();

    let left = leave_handling_and_call::<SIGNAL_WAIT_ONE>(
        Some(handler.stack_top()),
        wait_arguments(&signal, UNINTERRUPTED_WAIT_TIMEOUT),
    );
    test_harness::check_eq!(
        SyscallError::from_return(left.result),
        Some(SyscallError::Timeout)
    );

    thread_yield();
    test_harness::check_eq!(INTERRUPTS.load(Acquire), 1);
}

#[test_harness::test]
fn interrupt_before_registration_keeps_waits_and_reaches_the_new_handler() {
    reset(None);
    interrupt_self();

    let signal = Signal::create().expect("signal");
    test_harness::check_eq!(
        wait_signal(&signal, UNINTERRUPTED_WAIT_TIMEOUT),
        Some(SyscallError::Timeout)
    );
    test_harness::check_eq!(INTERRUPTS.load(Acquire), 0);

    let _handler = register();

    test_harness::check_eq!(INTERRUPTS.load(Acquire), 1);
    test_harness::check_eq!(take_interrupt().kind, UserExceptionKind::INTERRUPT);
}

fn spin_until_stopped() -> (u64, u64) {
    let (start, end): (u64, u64);
    // SAFETY: цикл читает и пишет только атомики модуля, а событие прерывания возвращает
    // поток в цикл с тем же регистровым состоянием.
    unsafe {
        asm!(
            "adr {start}, 1f",
            "adr {end}, 2f",
            "1:",
            "stlrb {one:w}, [{ready}]",
            "ldar {stop}, [{stop_flag}]",
            "cbz {stop}, 1b",
            "2:",
            start = out(reg) start,
            end = out(reg) end,
            one = in(reg) 1u32,
            ready = in(reg) LOOP_READY.as_ptr(),
            stop = out(reg) _,
            stop_flag = in(reg) LOOP_STOP.as_ptr(),
            options(nostack),
        );
    }

    (start, end)
}

#[test_harness::test]
fn interrupt_of_a_running_thread_reaches_its_handler_inside_the_loop() {
    reset(None);
    LOOP_READY.store(false, Relaxed);
    LOOP_STOP.store(0, Relaxed);

    let worker = spawn_owned(|| {
        let _handler = register();
        let (start, end) = spin_until_stopped();
        let pc = take_interrupt().pc;

        u32::from(start <= pc && pc < end)
    })
    .expect("spawn the looping thread");
    while !LOOP_READY.load(Acquire) {
        thread_yield();
    }

    test_harness::check_eq!(thread_interrupt(worker.handle()), 0);
    await_interrupts(1);
    LOOP_STOP.store(1, Release);

    worker.wait(JOIN_TIMEOUT).expect("looping thread finishes");
    test_harness::check_eq!(worker.exit_code(), Ok(1));
    worker
        .join(Timeout::POLL)
        .expect("release the looping thread");
}

#[test_harness::test]
fn interrupt_in_handling_left_without_the_kernel_reaches_a_thread_that_makes_no_calls() {
    reset_leaving_by_itself(interrupt_self);
    LOOP_READY.store(false, Relaxed);
    LOOP_STOP.store(0, Relaxed);

    let worker = spawn_owned(|| {
        let _handler = register();
        // SAFETY: `brk` уходит в обработчик, который ставит потоку запрос прерывания и
        // возвращает поток своими инструкциями с `x19`-`x30` и `sp` кадра. Остальные регистры
        // объявлены изменяемыми.
        unsafe {
            asm!("brk #0", clobber_abi("C"));
        }
        spin_until_stopped();

        INTERRUPTS.load(Acquire)
    })
    .expect("spawn the looping thread");
    while !LOOP_READY.load(Acquire) {
        thread_yield();
    }

    await_interrupts(1);
    LOOP_STOP.store(1, Release);

    worker.wait(JOIN_TIMEOUT).expect("looping thread finishes");
    test_harness::check_eq!(worker.exit_code(), Ok(1));
    worker
        .join(Timeout::POLL)
        .expect("release the looping thread");
}

#[test_harness::test]
fn join_waits_out_the_interrupt_of_its_wait() {
    reset(None);
    let _handler = register();
    let current = Thread::self_thread().expect("thread_self handle");
    let joiner = current.as_raw();

    let worker = spawn_owned(move || {
        let signal = Signal::create().expect("signal");
        let _ = wait_signal(&signal, JOINED_THREAD_LIFETIME);
        let interrupted = thread_interrupt(joiner);
        let _ = wait_signal(&signal, JOINED_THREAD_LIFETIME);

        u32::from(interrupted == 0)
    })
    .expect("spawn the joined thread");

    test_harness::check_eq!(worker.wait(JOIN_TIMEOUT), Ok(()));
    test_harness::check_eq!(worker.exit_code(), Ok(1));
    test_harness::check_eq!(INTERRUPTS.load(Acquire), 1);
    worker
        .join(Timeout::POLL)
        .expect("release the joined thread");
}

fn waits_until_terminated() {
    interrupt_self();

    let signal = Signal::create().expect("signal");
    TERMINATED_READY.store(true, Release);
    let _ = wait_signal(&signal, Timeout::INFINITE);
}

#[test_harness::test]
fn terminate_wins_over_a_pending_interrupt() {
    reset(Some(waits_until_terminated));
    TERMINATED_READY.store(false, Relaxed);

    let worker = spawn_owned(|| {
        let _handler = register();
        enter_handling();

        0
    })
    .expect("spawn the terminated thread");
    while !TERMINATED_READY.load(Acquire) {
        thread_yield();
    }

    test_harness::check_eq!(
        thread_terminate(worker.handle(), u64::from(TERMINATE_EXIT_CODE)),
        0
    );
    worker
        .wait(JOIN_TIMEOUT)
        .expect("terminated thread finishes");
    test_harness::check_eq!(worker.exit_code(), Ok(TERMINATE_EXIT_CODE));
    test_harness::check_eq!(INTERRUPTS.load(Acquire), 0);
    worker
        .join(Timeout::POLL)
        .expect("release the terminated thread");
}

#[test_harness::test]
fn interrupt_from_another_process_cancels_an_accepted_call() {
    reset(None);
    let (process, port) = Fixture::spawn().into_parts();
    let current = Thread::self_thread().expect("thread_self handle");
    let transferred = current
        .duplicate(Rights::WRITE | Rights::TRANSFER, None)
        .expect("transferable thread handle");

    let handler = register();
    ipc_raw::write_frame(
        &encode_request(OP_INTERRUPT_CALLER, 0),
        &[transferred.into_raw().raw()],
    );
    let called = port.call(INTERRUPT_TIMEOUT);
    drop(handler);

    test_harness::check!(matches!(
        called,
        Err(Error::Syscall(SyscallError::Interrupted))
    ));
    test_harness::check_eq!(INTERRUPTS.load(Acquire), 1);
    test_harness::check_eq!(take_interrupt().kind, UserExceptionKind::INTERRUPT);

    ipc_raw::write_frame(&encode_request(OP_READ_SLOT, 0), &[]);
    port.call(SLOT_READ_TIMEOUT)
        .expect("fixture answers the slot read");
    let mut slot = [0u8; READ_REPLY_LEN];
    ipc_raw::read_frame(&mut slot);
    let refusal = u64::from_le_bytes(slot[..8].try_into().expect("slot bytes"));
    test_harness::check_eq!(refusal, u64::from(SyscallError::PeerClosed.code()));

    drop(port);
    process.join(JOIN_TIMEOUT).expect("fixture finishes");
    drop(current);
}

fn calls_in_handling() {
    let port = CALL_PORT.lock().take().expect("fixture port");
    ipc_raw::write_frame(
        &encode_request(OP_INTERRUPT_CALLER, 0),
        &[CALLER_HANDLE.load(Acquire)],
    );
    CALL_REPLIED.store(port.call(INTERRUPT_TIMEOUT).is_ok(), Release);
    *CALL_PORT.lock() = Some(port);
}

#[test_harness::test]
fn call_in_handling_gets_the_reply_and_the_event_follows_the_handler_return() {
    reset(Some(calls_in_handling));
    CALL_REPLIED.store(false, Relaxed);
    let (process, port) = Fixture::spawn().into_parts();
    let current = Thread::self_thread().expect("thread_self handle");
    let transferred = current
        .duplicate(Rights::WRITE | Rights::TRANSFER, None)
        .expect("transferable thread handle");
    CALLER_HANDLE.store(transferred.into_raw().raw(), Release);
    *CALL_PORT.lock() = Some(port);

    let handler = register();
    let resume_pc = enter_handling();
    drop(handler);

    test_harness::check!(CALL_REPLIED.load(Acquire));
    test_harness::check_eq!(INTERRUPTS.load(Acquire), 1);
    test_harness::check_eq!(take_interrupt().pc, resume_pc);

    let port = CALL_PORT.lock().take().expect("fixture port");
    ipc_raw::write_frame(&encode_request(OP_READ_SLOT, 0), &[]);
    port.call(SLOT_READ_TIMEOUT)
        .expect("fixture answers the slot read");
    let mut slot = [0u8; READ_REPLY_LEN];
    ipc_raw::read_frame(&mut slot);
    let refusal = u64::from_le_bytes(slot[..8].try_into().expect("slot bytes"));
    test_harness::check_eq!(refusal, 0);

    drop(port);
    process.join(JOIN_TIMEOUT).expect("fixture finishes");
    drop(current);
}
