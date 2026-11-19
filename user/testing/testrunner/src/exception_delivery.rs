//! E2E доставки синхронных исключений EL0 обработчику потока и возврата из обработчика.
//!
//! Обработчик записывает полученный кадр в `DELIVERED`, сдвигает `pc` за инструкцию
//! исключения либо пишет результат вызова Linux в `x0` и возвращает поток. Проверки идут в
//! тестовом потоке после возврата.

use core::{
    arch::{asm, naked_asm},
    sync::atomic::{AtomicU32, Ordering::Relaxed},
};

use kernel_objects::{Mapping, Resource};
use runtime::{MemoryAccess, UserMemFlags, ipc_buffer_addr, process_exit, thread_exception_return};
use spin::Mutex;
use syscall::{
    Rights, USER_EXCEPTION_FRAME_SIZE, USER_VA_END, UserExceptionFrame, UserExceptionKind,
};
use userland::USERLAND_PAGE_SIZE;

use crate::{
    exception_fixture_protocol::{
        ExceptionOrder, FAULT_IN_HANDLER, FAULT_ON_HANDLER_STACK, FAULT_WITHOUT_HANDLER,
        HANDLER_RETURNED_EXIT_CODE, MAP_FAILED_EXIT_CODE, REGISTER_FAILED_EXIT_CODE,
        RETURN_ONTO_HANDLER_STACK, SURVIVED_EXIT_CODE, SVC_ZERO_AT_HANDLER_STACK_TOP,
        SVC_ZERO_IN_HANDLER, UNKNOWN_MODE_EXIT_CODE, UNMAPPED_HANDLER_STACK,
        WRITE_TO_HANDLER_STACK_GUARD,
    },
    exception_handler::{Handler, leave_handling, thread_pointer},
    fixture::{JOIN_TIMEOUT, spawn_entry},
};

const EXCEPTION_FIXTURE: &str = "/exception-fixture/exec";
pub(crate) const RETURN_FAILED_EXIT_CODE: u64 = 0xE0;

const EC_SHIFT: u64 = 26;
const EC_MASK: u64 = 0x3F;
const EC_UNKNOWN: u64 = 0x00;
const EC_SVC: u64 = 0x15;
const EC_DATA_ABORT_LOWER: u64 = 0x24;
const EC_BRK: u64 = 0x3C;
const ISS_IMM16_MASK: u64 = 0xFFFF;
const INSTRUCTION_BYTES: u64 = 4;
const SPSR_MODE_MASK: u64 = 0xF;
const SPSR_EL1H: u64 = 0b0101;
const SPSR_DAIF: u64 = 0x3C0;
const Z_FLAG: u64 = 1 << 30;

const BRK_IMM: u16 = 0x2A;
const LINUX_GETPID: u64 = 172;
const LINUX_ARGS: [u64; 6] = [0x10, 0x11, 0x12, 0x13, 0x14, 0x15];
const THREAD_POINTER_MARKER: u64 = 0xA5A5_0000_0000_0042;
const RESUMED_X9: u64 = 0x5EED_0009;
const RESUMED_X21: u64 = 0x5EED_0021;

const MODE_RESUME: u32 = 0;
const MODE_FORGE_PSTATE: u32 = 1;
const MODE_NATIVE_CALL: u32 = 2;
const MODE_LEAVE: u32 = 3;

static MODE: AtomicU32 = AtomicU32::new(MODE_RESUME);
static DELIVERIES: AtomicU32 = AtomicU32::new(0);
static DELIVERED: Mutex<Option<Delivery>> = Mutex::new(None);

#[derive(Clone, Copy)]
struct Delivery {
    frame: UserExceptionFrame,
    frame_va: u64,
    entry_sp: u64,
    entry_thread_pointer: u64,
    native_result: i64,
}

struct LinuxCall {
    result: u64,
    next_pc: u64,
}

fn register(mode: u32) -> Handler {
    MODE.store(mode, Relaxed);
    DELIVERIES.store(0, Relaxed);
    *DELIVERED.lock() = None;

    Handler::register(handler_entry)
}

#[unsafe(naked)]
extern "C" fn handler_entry() -> ! {
    naked_asm!("mov x1, sp", "mrs x2, tpidr_el0", "b {handle}", handle = sym handle)
}

extern "C" fn handle(
    frame: *mut UserExceptionFrame,
    entry_sp: u64,
    entry_thread_pointer: u64,
) -> ! {
    // SAFETY: ядро передаёт в x0 адрес кадра на стеке обработчика, кадр принадлежит
    // обработчику до возврата.
    let frame = unsafe { &mut *frame };
    let delivered = *frame;
    let mode = MODE.load(Relaxed);
    let native_result = if mode == MODE_NATIVE_CALL {
        ipc_buffer_addr()
    } else {
        0
    };

    if exception_class(frame.esr) == EC_SVC {
        frame.regs[0] = linux_result(frame.regs[8], &frame.regs[..6]);
    } else {
        frame.pc += INSTRUCTION_BYTES;
    }
    if mode == MODE_FORGE_PSTATE {
        frame.pstate = SPSR_EL1H | SPSR_DAIF | Z_FLAG;
    }
    *DELIVERED.lock() = Some(Delivery {
        frame: delivered,
        frame_va: core::ptr::from_ref(frame) as u64,
        entry_sp,
        entry_thread_pointer,
        native_result,
    });
    DELIVERIES.fetch_add(1, Relaxed);
    if mode == MODE_LEAVE {
        leave_handling(frame)
    }

    // SAFETY: кадр описывает прерванный поток, у которого обработчик сдвинул `pc` за
    // инструкцию исключения либо записал результат вызова в `x0`.
    unsafe { thread_exception_return(frame) };
    process_exit(RETURN_FAILED_EXIT_CODE)
}

fn take_delivery() -> Delivery {
    DELIVERED
        .lock()
        .take()
        .expect("the handler received the exception")
}

fn linux_result(number: u64, args: &[u64]) -> u64 {
    args.iter().fold(!number, |acc, arg| acc.wrapping_add(*arg))
}

fn exception_class(esr: u64) -> u64 {
    (esr >> EC_SHIFT) & EC_MASK
}

fn vector_pattern() -> [u128; 32] {
    core::array::from_fn(|index| {
        (u128::from(!(index as u64)) << 64) | (0xABCD_0000 + index as u128)
    })
}

fn linux_call(vectors: &[u128; 32]) -> LinuxCall {
    let result: u64;
    let next_pc: u64;
    // SAFETY: `vectors` - живой массив из 32 векторов, чтение лежит в его границах.
    // TPIDR_EL0 держит метку только внутри блока. `svc #0` переводит поток в обработчик с
    // его TLS, а после возврата блок восстанавливает регистр. Векторные регистры объявлены
    // изменяемыми.
    unsafe {
        asm!(
            "mrs {saved}, tpidr_el0",
            "msr tpidr_el0, {marker}",
            "ldp q0,  q1,  [{vectors}, #0]",
            "ldp q2,  q3,  [{vectors}, #32]",
            "ldp q4,  q5,  [{vectors}, #64]",
            "ldp q6,  q7,  [{vectors}, #96]",
            "ldp q8,  q9,  [{vectors}, #128]",
            "ldp q10, q11, [{vectors}, #160]",
            "ldp q12, q13, [{vectors}, #192]",
            "ldp q14, q15, [{vectors}, #224]",
            "ldp q16, q17, [{vectors}, #256]",
            "ldp q18, q19, [{vectors}, #288]",
            "ldp q20, q21, [{vectors}, #320]",
            "ldp q22, q23, [{vectors}, #352]",
            "ldp q24, q25, [{vectors}, #384]",
            "ldp q26, q27, [{vectors}, #416]",
            "ldp q28, q29, [{vectors}, #448]",
            "ldp q30, q31, [{vectors}, #480]",
            "adr {next_pc}, 1f",
            "cmp xzr, xzr",
            "svc #0",
            "1:",
            "msr tpidr_el0, {saved}",
            saved = out(reg) _,
            marker = in(reg) THREAD_POINTER_MARKER,
            vectors = in(reg) vectors.as_ptr(),
            next_pc = out(reg) next_pc,
            in("x8") LINUX_GETPID,
            inout("x0") LINUX_ARGS[0] => result,
            in("x1") LINUX_ARGS[1],
            in("x2") LINUX_ARGS[2],
            in("x3") LINUX_ARGS[3],
            in("x4") LINUX_ARGS[4],
            in("x5") LINUX_ARGS[5],
            out("v0") _, out("v1") _, out("v2") _, out("v3") _,
            out("v4") _, out("v5") _, out("v6") _, out("v7") _,
            out("v8") _, out("v9") _, out("v10") _, out("v11") _,
            out("v12") _, out("v13") _, out("v14") _, out("v15") _,
            out("v16") _, out("v17") _, out("v18") _, out("v19") _,
            out("v20") _, out("v21") _, out("v22") _, out("v23") _,
            out("v24") _, out("v25") _, out("v26") _, out("v27") _,
            out("v28") _, out("v29") _, out("v30") _, out("v31") _,
            options(nostack),
        );
    }

    LinuxCall { result, next_pc }
}

fn two_linux_calls() {
    // SAFETY: обработчик в режиме `MODE_LEAVE` возвращает поток своими инструкциями с
    // `x19`-`x30` и `sp` кадра. Остальные регистры объявлены изменяемыми.
    unsafe {
        asm!("svc #0", "svc #0", clobber_abi("C"));
    }
}

fn linux_call_at(sp: u64) {
    // SAFETY: блок возвращает `sp` из `x20`, который обработчик в режиме `MODE_LEAVE`
    // загружает из кадра вместе с `sp` вызова. Вызов стек не трогает.
    unsafe {
        asm!(
            "mov x20, sp",
            "mov sp, {sp}",
            "svc #0",
            "mov sp, x20",
            sp = in(reg) sp,
            out("x20") _,
            clobber_abi("C"),
        );
    }
}

fn faulting_load() -> u64 {
    let load_pc: u64;
    // SAFETY: чтение даёт исключение, обработчик переносит `pc` за инструкцию, а регистр
    // результата объявлен изменяемым.
    unsafe {
        asm!(
            "adr {load_pc}, 1f",
            "1:",
            "ldr {value}, [{address}]",
            load_pc = out(reg) load_pc,
            value = out(reg) _,
            address = in(reg) USER_VA_END,
            options(nostack),
        );
    }

    load_pc
}

fn breakpoint() -> (u64, u64) {
    let brk_pc: u64;
    let nzcv: u64;
    // SAFETY: `brk` уходит в обработчик, который переносит `pc` за инструкцию и пишет
    // `DELIVERED`.
    unsafe {
        asm!(
            "cmp {one}, #0",
            "adr {brk_pc}, 1f",
            "1:",
            "brk #{imm}",
            "mrs {nzcv}, nzcv",
            one = in(reg) 1u64,
            brk_pc = out(reg) brk_pc,
            nzcv = out(reg) nzcv,
            imm = const BRK_IMM,
            options(nostack),
        );
    }

    (brk_pc, nzcv)
}

fn undefined_instruction() -> u64 {
    let udf_pc: u64;
    // SAFETY: `udf` уходит в обработчик, который переносит `pc` за инструкцию и пишет
    // `DELIVERED`.
    unsafe {
        asm!(
            "adr {udf_pc}, 1f",
            "1:",
            "udf #0",
            udf_pc = out(reg) udf_pc,
            options(nostack, preserves_flags),
        );
    }

    udf_pc
}

#[test_harness::test]
fn linux_call_reaches_the_handler_on_its_stack_and_returns_its_result() {
    let handler = register(MODE_RESUME);
    let vectors = vector_pattern();
    let call = linux_call(&vectors);
    let delivery = take_delivery();
    let frame = delivery.frame;

    test_harness::check_eq!(exception_class(frame.esr), EC_SVC);
    test_harness::check_eq!(frame.esr & ISS_IMM16_MASK, 0);
    test_harness::check_eq!(frame.regs[8], LINUX_GETPID);
    test_harness::check_eq!(frame.regs[..6], LINUX_ARGS);
    test_harness::check_eq!(frame.pc, call.next_pc);
    test_harness::check_eq!(frame.kind, UserExceptionKind::SYNCHRONOUS);
    test_harness::check_eq!(frame.simd, vectors);
    test_harness::check!(frame.pstate & Z_FLAG != 0);
    test_harness::check_eq!(frame.pstate & SPSR_MODE_MASK, 0);
    test_harness::check_eq!(call.result, linux_result(LINUX_GETPID, &LINUX_ARGS));

    test_harness::check_eq!(delivery.entry_thread_pointer, handler.tls());
    test_harness::check_eq!(frame.tpidr_el0, THREAD_POINTER_MARKER);
    test_harness::check_eq!(thread_pointer(), handler.tls());
    test_harness::check_eq!(delivery.entry_sp, delivery.frame_va);
    // Вершина стека кратна 16, и кадр ложится вплотную под неё.
    test_harness::check_eq!(
        delivery.frame_va,
        handler.stack_top() - USER_EXCEPTION_FRAME_SIZE as u64
    );
}

#[test_harness::test]
fn data_abort_reaches_the_handler_and_resumes_after_the_load() {
    let _handler = register(MODE_RESUME);
    let load_pc = faulting_load();
    let frame = take_delivery().frame;

    test_harness::check_eq!(exception_class(frame.esr), EC_DATA_ABORT_LOWER);
    test_harness::check_eq!(frame.far, USER_VA_END);
    test_harness::check_eq!(frame.pc, load_pc);
}

#[test_harness::test]
fn breakpoint_reaches_the_handler_with_its_immediate() {
    let _handler = register(MODE_RESUME);
    faulting_load();
    take_delivery();
    let (brk_pc, _) = breakpoint();
    let frame = take_delivery().frame;

    test_harness::check_eq!(exception_class(frame.esr), EC_BRK);
    test_harness::check_eq!(frame.esr & ISS_IMM16_MASK, u64::from(BRK_IMM));
    test_harness::check_eq!(frame.pc, brk_pc);
    test_harness::check_eq!(frame.far, 0);
}

#[test_harness::test]
fn undefined_instruction_reaches_the_handler() {
    let _handler = register(MODE_RESUME);
    let udf_pc = undefined_instruction();
    let frame = take_delivery().frame;

    test_harness::check_eq!(exception_class(frame.esr), EC_UNKNOWN);
    test_harness::check_eq!(frame.pc, udf_pc);
}

#[test_harness::test]
fn forged_pstate_resumes_in_el0_with_the_condition_flags() {
    let _handler = register(MODE_FORGE_PSTATE);
    let (_, nzcv) = breakpoint();
    take_delivery();

    test_harness::check_eq!(nzcv, Z_FLAG);
    test_harness::check!(ipc_buffer_addr() > 0);
}

#[test_harness::test]
fn handler_makes_native_calls() {
    let _handler = register(MODE_NATIVE_CALL);
    breakpoint();
    let delivery = take_delivery();

    test_harness::check_eq!(delivery.native_result, ipc_buffer_addr());
}

#[test_harness::test]
fn handler_left_by_its_own_instructions_receives_the_next_exception() {
    let _handler = register(MODE_LEAVE);
    two_linux_calls();

    test_harness::check_eq!(DELIVERIES.load(Relaxed), 2);
}

#[test_harness::test]
fn exception_at_the_lower_bound_of_the_handler_stack_reaches_the_handler() {
    let handler = register(MODE_LEAVE);
    linux_call_at(handler.stack_bottom());

    test_harness::check_eq!(DELIVERIES.load(Relaxed), 1);
    test_harness::check_eq!(take_delivery().frame.sp, handler.stack_bottom());
}

#[test_harness::test]
fn exception_return_outside_handling_resumes_at_the_frame() {
    let mut frame = UserExceptionFrame::zeroed();
    frame.regs[9] = RESUMED_X9;
    frame.regs[21] = RESUMED_X21;
    let x9: u64;
    let x21: u64;
    // SAFETY: блок сохраняет в кадр указатели стека и кадра, callee-saved регистры,
    // TPIDR_EL0, FPCR/FPSR и `pc` метки после `svc`, и поток продолжает работу на ней с
    // теми же значениями. Остальные регистры кадр обнуляет, и они объявлены изменяемыми. При
    // отказе вызов меняет только x0, и блок обнуляет x9.
    unsafe {
        asm!(
            "stp x18, x19, [x0, #144]",
            "stp x22, x23, [x0, #176]",
            "stp x24, x25, [x0, #192]",
            "stp x26, x27, [x0, #208]",
            "stp x28, x29, [x0, #224]",
            "str x30, [x0, #240]",
            "mov x1, sp",
            "str x1, [x0, #248]",
            "adr x1, 1f",
            "str x1, [x0, #256]",
            "mrs x1, tpidr_el0",
            "str x1, [x0, #272]",
            "mrs x1, fpcr",
            "str x1, [x0, #280]",
            "mrs x1, fpsr",
            "str x1, [x0, #288]",
            "stp q8,  q9,  [x0, #448]",
            "stp q10, q11, [x0, #480]",
            "stp q12, q13, [x0, #512]",
            "stp q14, q15, [x0, #544]",
            "svc #{op}",
            "mov x9, xzr",
            "1:",
            op = const syscall::SyscallOp::ThreadExceptionReturn as u16,
            inout("x0") &raw mut frame => _,
            lateout("x9") x9,
            out("x20") _,
            lateout("x21") x21,
            clobber_abi("C"),
        );
    }

    test_harness::check_eq!(x9, RESUMED_X9);
    test_harness::check_eq!(x21, RESUMED_X21);
}

#[test_harness::test]
fn unhandled_exceptions_exit_like_a_fault_without_handler() {
    let fault_exit = run_exception_fixture(FAULT_WITHOUT_HANDLER);
    test_harness::check!(
        ![
            0,
            MAP_FAILED_EXIT_CODE,
            UNKNOWN_MODE_EXIT_CODE,
            REGISTER_FAILED_EXIT_CODE,
            SURVIVED_EXIT_CODE,
            HANDLER_RETURNED_EXIT_CODE,
        ]
        .contains(&fault_exit)
    );

    for mode in [
        FAULT_IN_HANDLER,
        SVC_ZERO_IN_HANDLER,
        UNMAPPED_HANDLER_STACK,
        FAULT_ON_HANDLER_STACK,
        SVC_ZERO_AT_HANDLER_STACK_TOP,
        WRITE_TO_HANDLER_STACK_GUARD,
        RETURN_ONTO_HANDLER_STACK,
    ] {
        test_harness::check_eq!(run_exception_fixture(mode), fault_exit);
    }
}

fn run_exception_fixture(mode: u64) -> u32 {
    let resource = Resource::self_resource().expect("self metering resource");
    let region = resource
        .create_virtual(USERLAND_PAGE_SIZE, MemoryAccess::RW)
        .expect("create order region");
    let mapping = Mapping::new(region, USERLAND_PAGE_SIZE, UserMemFlags::ReadWrite)
        .expect("map order region");
    let va = usize::try_from(mapping.va()).expect("positive va fits usize");
    // SAFETY: map выдал RW-маппинг в страницу, и заказ лежит в его начале.
    let order = unsafe { &*(va as *const ExceptionOrder) };
    order.mode.store(mode, Relaxed);

    let lease = mapping
        .region()
        .duplicate(Rights::READ | Rights::WRITE | Rights::TRANSFER, None)
        .expect("order region for the fixture");
    let process = spawn_entry(EXCEPTION_FIXTURE, lease);
    process.join(JOIN_TIMEOUT).expect("fixture terminates");

    process.exit_code().expect("exit code")
}
