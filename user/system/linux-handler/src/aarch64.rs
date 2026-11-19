//! Вход обработчика исключений, регистры вызова Linux, разбор синдрома и кадр сигнала AArch64.
#![allow(unsafe_code)]

use core::{
    arch::{asm, naked_asm},
    cell::Cell,
    mem::{offset_of, size_of},
    sync::atomic::{
        AtomicU64,
        Ordering::{Relaxed, Release},
    },
};

use linux_process::{
    Fault, RETURN_BRANCH_OFFSET, STUB_STACK_BYTES,
    aarch64::{
        Context, RestoredContext, SIGNAL_FRAME_ALIGN, SIGNAL_FRAME_BYTES,
        SIGNAL_FRAME_RECORD_OFFSET, SIGNAL_UCONTEXT_OFFSET, read_frame, write_frame,
    },
    branch_target,
};
use runtime::{FAILED_EXIT_CODE, process_exit, thread_exception_return};
use spin::Mutex;
use syscall::{PAGE_SIZE, UserExceptionFrame, UserExceptionKind};

use crate::{
    guest::{self, Arguments, Exception, Resume},
    memory,
    signals::HandlerSetup,
};

const CALL_NUMBER_REGISTER: usize = 8;
const CALL_ARGUMENT_REGISTER: usize = 0;

const EC_SHIFT: u64 = 26;
const EC_MASK: u64 = 0x3F;
const EC_UNKNOWN: u64 = 0x00;
const EC_SVC: u64 = 0x15;
const EC_INSTRUCTION_ABORT_LOWER: u64 = 0x20;
const EC_DATA_ABORT_LOWER: u64 = 0x24;
const EC_BRK: u64 = 0x3C;

pub(crate) type GuestFrame = UserExceptionFrame;

#[derive(Clone, Copy)]
pub(crate) struct FaultTrap {
    pub(crate) fault: Fault,
    pub(crate) pc: u64,
    pub(crate) address: u64,
    esr: u64,
}

const _: () = assert!(
    offset_of!(UserExceptionFrame, regs) == 0
        && offset_of!(UserExceptionFrame, sp) == 248
        && offset_of!(UserExceptionFrame, pstate) == 264
        && offset_of!(UserExceptionFrame, fpsr) == 288
        && offset_of!(UserExceptionFrame, far) == 304
        && offset_of!(UserExceptionFrame, simd) == 320
        && size_of::<UserExceptionFrame>().is_multiple_of(16),
    "call_entry addresses UserExceptionFrame by literal offsets and keeps sp a multiple of 16"
);

const CALL_SLOT_INDEX_BITS: u32 = 10;
const CALL_SLOT_HOMES: usize = 1 << CALL_SLOT_INDEX_BITS;
const CALL_SLOT_SHIFT: u32 = 6;
const PAGE_SHIFT: u32 = PAGE_SIZE.trailing_zeros();
const SLOT_BYTES: isize = size_of::<CallSlot>().cast_signed();
const SLOT_FREE: u64 = 0;
const SLOT_LEFT: u64 = 1;

#[repr(C)]
struct CallSlot {
    owner: AtomicU64,
    stack_top: AtomicU64,
    thread_pointer: AtomicU64,
    notified: AtomicU64,
    return_pc: AtomicU64,
    return_link: AtomicU64,
    return_sp: AtomicU64,
    unused: u64,
}

const _: () = assert!(
    offset_of!(CallSlot, owner) == 0
        && offset_of!(CallSlot, stack_top) == 8
        && offset_of!(CallSlot, thread_pointer) == 16
        && size_of::<CallSlot>() == 1 << CALL_SLOT_SHIFT,
    "call_entry addresses CallSlot by literal offsets"
);

static CALL_SLOTS: [CallSlot; 2 * CALL_SLOT_HOMES] = [const {
    CallSlot {
        owner: AtomicU64::new(SLOT_FREE),
        stack_top: AtomicU64::new(0),
        thread_pointer: AtomicU64::new(0),
        notified: AtomicU64::new(0),
        return_pc: AtomicU64::new(0),
        return_link: AtomicU64::new(0),
        return_sp: AtomicU64::new(0),
        unused: 0,
    }
}; 2 * CALL_SLOT_HOMES];
static CALL_SLOT_WRITER: Mutex<()> = Mutex::new(());

#[thread_local]
static CURRENT_SLOT: Cell<Option<&'static CallSlot>> = Cell::new(None);

fn current_slot_owner() -> Option<(u64, usize)> {
    let owner = u64::try_from(runtime::ipc_buffer_addr()).ok()?;
    let home = usize::try_from(owner >> PAGE_SHIFT).ok()? % CALL_SLOT_HOMES;

    Some((owner, home))
}

pub(crate) fn install_call_slot(stack_top: u64, thread_pointer: u64) -> bool {
    let Some((owner, home)) = current_slot_owner() else {
        return false;
    };
    // Вход ищет слот потока от его места без лока и не останавливается на свободных. Поэтому
    // слот годится любой от места до конца таблицы, а владелец пишется последним.
    let _writer = CALL_SLOT_WRITER.lock();
    let Some(candidates) = CALL_SLOTS.get(home..) else {
        return false;
    };
    let reusable = |slot: &&CallSlot| matches!(slot.owner.load(Relaxed), SLOT_FREE | SLOT_LEFT);
    let Some(slot) = candidates
        .iter()
        .find(|slot| slot.owner.load(Relaxed) == owner)
        .or_else(|| candidates.iter().find(reusable))
    else {
        return false;
    };
    slot.stack_top.store(stack_top, Relaxed);
    slot.thread_pointer.store(thread_pointer, Relaxed);
    slot.notified.store(
        core::ptr::from_ref(&crate::threads::current().notified) as u64,
        Relaxed,
    );
    slot.owner.store(owner, Release);
    CURRENT_SLOT.set(Some(slot));

    true
}

pub(crate) fn remove_call_slot() {
    CURRENT_SLOT.set(None);
    let Some((owner, home)) = current_slot_owner() else {
        return;
    };
    let _writer = CALL_SLOT_WRITER.lock();
    let left = CALL_SLOTS.get(home..).and_then(|candidates| {
        candidates
            .iter()
            .find(|slot| slot.owner.load(Relaxed) == owner)
    });
    if let Some(slot) = left {
        slot.owner.store(SLOT_LEFT, Release);
    }
}

pub(crate) fn call_entry_address() -> u64 {
    call_entry as *const () as u64
}

pub(crate) fn flush_instructions(address: u64, bytes: u64) {
    const LINE_LOG2_MASK: u64 = 0xF;
    const DATA_LINE_SHIFT: u32 = 16;
    const WORD_BYTES: u64 = 4;

    let cache_type: u64;
    // SAFETY: чтение CTR_EL0 не трогает память.
    unsafe {
        asm!(
            "mrs {cache_type}, ctr_el0",
            cache_type = out(reg) cache_type,
            options(nomem, nostack, preserves_flags),
        );
    }
    let data_line = WORD_BYTES << ((cache_type >> DATA_LINE_SHIFT) & LINE_LOG2_MASK);
    let code_line = WORD_BYTES << (cache_type & LINE_LOG2_MASK);
    let end = address + bytes;

    let mut line = address - address % data_line;
    while line < end {
        // SAFETY: вызывающий передаёт диапазон, отображённый на исполнение. Инструкция
        // записывает строку кэша данных в память и байты не меняет.
        unsafe { asm!("dc cvau, {line}", line = in(reg) line, options(nostack, preserves_flags)) };
        line += data_line;
    }
    // SAFETY: барьер завершает запись строк и память не трогает.
    unsafe { asm!("dsb ish", options(nomem, nostack, preserves_flags)) };

    let mut line = address - address % code_line;
    while line < end {
        // SAFETY: адрес лежит в том же диапазоне, инструкция сбрасывает строку кэша инструкций.
        unsafe { asm!("ic ivau, {line}", line = in(reg) line, options(nostack, preserves_flags)) };
        line += code_line;
    }
    // SAFETY: барьеры завершают сброс и память не трогают.
    unsafe { asm!("dsb ish", "isb", options(nomem, nostack, preserves_flags)) };
}

#[unsafe(naked)]
#[allow(clippy::too_many_lines)]
unsafe extern "C" fn call_entry() {
    naked_asm!(
        // Заглушка положила `x30` гостя на его стек и оставила рядом 8 байт под адрес возврата
        // в неё. До сохранения регистров свободен только `x30`.
        "str    x30, [sp, #8]",
        // Слот потока находит адрес его IPC-буфера в `TPIDRRO_EL0`. Поиск идёт от места слота
        // до совпадения владельца, слот потока стоит в таблице до входа потока в гостя. `x0`
        // и `x1` лежат выше текущего `sp`, вне кадра сигнала. После поиска там остаётся
        // адрес за слотом.
        "stp    x0, x1, [sp, #16]",
        "mrs    x0, tpidrro_el0",
        "adrp   x30, {slots}",
        "add    x30, x30, #:lo12:{slots}",
        "ubfx   x1, x0, #{page_shift}, #{index_bits}",
        "add    x30, x30, x1, lsl #{slot_shift}",
        "3:",
        "ldar   x1, [x30]",
        "add    x30, x30, #{slot_bytes}",
        "sub    x1, x1, x0",
        "cbnz   x1, 3b",
        "ldp    x0, x1, [sp, #16]",
        "str    x30, [sp, #24]",
        "ldur   x30, [x30, #{stack_top}]",
        // Одна инструкция переносит `sp` на вершину стека обработчика, и с неё поток находится
        // в обработке. `x30` держит расстояние до стека гостя.
        "sub    x30, sp, x30",
        "sub    sp, sp, x30",
        "sub    sp, sp, #{frame}",
        "stp    x0, x1, [sp, #0]",
        "stp    x2, x3, [sp, #16]",
        "stp    x4, x5, [sp, #32]",
        "stp    x6, x7, [sp, #48]",
        "stp    x8, x9, [sp, #64]",
        "stp    x10, x11, [sp, #80]",
        "stp    x12, x13, [sp, #96]",
        "stp    x14, x15, [sp, #112]",
        "stp    x16, x17, [sp, #128]",
        "stp    x18, x19, [sp, #144]",
        "stp    x20, x21, [sp, #160]",
        "stp    x22, x23, [sp, #176]",
        "stp    x24, x25, [sp, #192]",
        "stp    x26, x27, [sp, #208]",
        "stp    x28, x29, [sp, #224]",
        "add    x0, sp, #{frame}",
        "add    x0, x0, x30",
        "ldp    x1, x2, [x0]",
        "ldr    x3, [x0, #24]",
        "add    x0, x0, #{stub_stack}",
        "stp    x1, x0, [sp, #240]",
        // В `pc` кадра ложится адрес возврата в заглушку, `execute` меняет его на адрес гостя.
        "mrs    x1, nzcv",
        "stp    x2, x1, [sp, #256]",
        "mrs    x1, tpidr_el0",
        "mrs    x2, fpcr",
        "stp    x1, x2, [sp, #272]",
        "mrs    x1, fpsr",
        "stp    x1, xzr, [sp, #288]",
        "mov    x1, #{kind}",
        "stp    xzr, x1, [sp, #304]",
        "stp    q0, q1, [sp, #320]",
        "stp    q2, q3, [sp, #352]",
        "stp    q4, q5, [sp, #384]",
        "stp    q6, q7, [sp, #416]",
        "stp    q8, q9, [sp, #448]",
        "stp    q10, q11, [sp, #480]",
        "stp    q12, q13, [sp, #512]",
        "stp    q14, q15, [sp, #544]",
        "stp    q16, q17, [sp, #576]",
        "stp    q18, q19, [sp, #608]",
        "stp    q20, q21, [sp, #640]",
        "stp    q22, q23, [sp, #672]",
        "stp    q24, q25, [sp, #704]",
        "stp    q26, q27, [sp, #736]",
        "stp    q28, q29, [sp, #768]",
        "stp    q30, q31, [sp, #800]",
        "ldur   x1, [x3, #{thread_pointer}]",
        "msr    tpidr_el0, x1",
        "mov    x0, sp",
        "bl     {execute}",
        // Регистры `x19`-`x28` сохранил `execute` по соглашению о вызовах.
        "ldp    q0, q1, [sp, #320]",
        "ldp    q2, q3, [sp, #352]",
        "ldp    q4, q5, [sp, #384]",
        "ldp    q6, q7, [sp, #416]",
        "ldp    q8, q9, [sp, #448]",
        "ldp    q10, q11, [sp, #480]",
        "ldp    q12, q13, [sp, #512]",
        "ldp    q14, q15, [sp, #544]",
        "ldp    q16, q17, [sp, #576]",
        "ldp    q18, q19, [sp, #608]",
        "ldp    q20, q21, [sp, #640]",
        "ldp    q22, q23, [sp, #672]",
        "ldp    q24, q25, [sp, #704]",
        "ldp    q26, q27, [sp, #736]",
        "ldp    q28, q29, [sp, #768]",
        "ldp    q30, q31, [sp, #800]",
        "ldr    x1, [sp, #288]",
        "msr    fpsr, x1",
        "ldp    x1, x2, [sp, #272]",
        "msr    tpidr_el0, x1",
        "msr    fpcr, x2",
        "ldr    x1, [sp, #264]",
        "msr    nzcv, x1",
        "ldp    x0, x1, [sp, #0]",
        "ldp    x2, x3, [sp, #16]",
        "ldp    x4, x5, [sp, #32]",
        "ldp    x6, x7, [sp, #48]",
        "ldp    x8, x9, [sp, #64]",
        "ldp    x10, x11, [sp, #80]",
        "ldp    x12, x13, [sp, #96]",
        "ldp    x14, x15, [sp, #112]",
        "ldp    x16, x17, [sp, #128]",
        "ldr    x18, [sp, #144]",
        "ldr    x29, [sp, #232]",
        "ldr    x30, [sp, #248]",
        "sub    x30, x30, #{stub_stack}",
        // Одна инструкция возвращает `sp` на стек гостя, и с неё поток вне обработки.
        "mov    sp, x30",
        "b      {finish}",
        finish = sym call_return,
        slots = sym CALL_SLOTS,
        page_shift = const PAGE_SHIFT,
        index_bits = const CALL_SLOT_INDEX_BITS,
        slot_shift = const CALL_SLOT_SHIFT,
        slot_bytes = const size_of::<CallSlot>(),
        stack_top = const offset_of!(CallSlot, stack_top).cast_signed() - SLOT_BYTES,
        thread_pointer = const offset_of!(CallSlot, thread_pointer).cast_signed() - SLOT_BYTES,
        frame = const size_of::<UserExceptionFrame>(),
        stub_stack = const STUB_STACK_BYTES,
        kind = const UserExceptionKind::SYNCHRONOUS.raw(),
        execute = sym execute,
    )
}

extern "C" fn execute(frame: &mut UserExceptionFrame) {
    let return_branch = frame.pc + RETURN_BRANCH_OFFSET;
    // SAFETY: `call_entry` положил в `pc` адрес возврата в заглушку. Заглушку пишет обработчик
    // в область, отображённую до конца процесса, и следом за возвратом в ней лежит переход.
    let word = unsafe { (return_branch as *const u32).read() };
    let Some(pc) = branch_target(return_branch, word) else {
        process_exit(FAILED_EXIT_CODE.cast_unsigned().into())
    };
    frame.pc = pc;

    if guest::call_from_stub(frame) == Resume::Frame {
        resume(frame);
        process_exit(FAILED_EXIT_CODE.cast_unsigned().into())
    }

    let slot = current_call_slot();
    slot.return_pc.store(frame.pc, Relaxed);
    slot.return_link.store(frame.regs[30], Relaxed);
    slot.return_sp.store(frame.sp, Relaxed);
}

fn current_call_slot() -> &'static CallSlot {
    let Some(slot) = CURRENT_SLOT.get() else {
        process_exit(FAILED_EXIT_CODE.cast_unsigned().into())
    };

    slot
}

#[unsafe(naked)]
unsafe extern "C" fn call_return() {
    naked_asm!(
        "ldr x30, [sp, #24]",
        "ldur x30, [x30, #{notified}]",
        "ldar x30, [x30]",
        "cbnz x30, 2f",
        "ldr x30, [sp, #8]",
        "ret",
        "2: brk #0",
        notified = const offset_of!(CallSlot, notified).cast_signed() - SLOT_BYTES,
    )
}

pub(crate) fn finish_interrupted_return(frame: &mut GuestFrame) -> bool {
    let start = call_return as *const () as u64;
    let in_return = (start..start + 7 * 4).contains(&frame.pc);
    let in_stub = frame
        .pc
        .checked_sub(12)
        .and_then(crate::stubs::site_of)
        .is_some()
        || frame
            .pc
            .checked_sub(16)
            .and_then(crate::stubs::site_of)
            .is_some();
    if !in_return && !in_stub {
        return false;
    }
    let slot = current_call_slot();
    frame.pc = slot.return_pc.load(Relaxed);
    frame.regs[30] = slot.return_link.load(Relaxed);
    frame.sp = slot.return_sp.load(Relaxed);

    true
}

pub(crate) fn recover_call_entry(frame: &mut GuestFrame) -> bool {
    let entry = call_entry as *const () as u64;
    if frame.pc != entry && frame.pc != entry + 4 {
        return false;
    }
    let Some(stub) = frame.regs[30].checked_sub(12) else {
        return false;
    };
    let Some(site) = crate::stubs::site_of(stub) else {
        return false;
    };
    let Ok(link) = memory::read_array::<8>(frame.sp) else {
        return false;
    };
    frame.regs[30] = u64::from_le_bytes(link);
    frame.sp = frame.sp.wrapping_add(STUB_STACK_BYTES);
    frame.pc = site + 4;

    true
}

#[unsafe(naked)]
pub(crate) extern "C" fn handler_entry() -> ! {
    naked_asm!("b {handle}", handle = sym handle)
}

pub(crate) fn initial_frame(pc: u64, sp: u64) -> GuestFrame {
    let mut frame = UserExceptionFrame::zeroed();
    frame.pc = pc;
    frame.sp = sp;
    frame
}

pub(crate) fn clone_frame(parent: &GuestFrame, sp: u64, tls: Option<u64>) -> GuestFrame {
    let mut frame = *parent;
    frame.regs[CALL_ARGUMENT_REGISTER] = 0;
    frame.sp = sp;
    if let Some(tls) = tls {
        frame.tpidr_el0 = tls;
    }
    frame
}

pub(crate) fn resume(frame: &GuestFrame) {
    // SAFETY: кадр описывает поток гостя с регистрами, стеком и `pc` внутри сегментов,
    // отображённых обработчиком, либо прерванное состояние, которое ядро сохранило в кадр.
    unsafe { thread_exception_return(frame) };
}

extern "C" fn handle(frame: *mut UserExceptionFrame) -> ! {
    // SAFETY: ядро передаёт адрес кадра на стеке обработчика первым аргументом входа, а
    // `handler_entry` переходит сюда без изменения аргументов. Кадр принадлежит обработчику до
    // возврата.
    let frame = unsafe { &mut *frame };

    match frame.kind {
        UserExceptionKind::SYNCHRONOUS => guest::handle(frame, exception(frame)),
        UserExceptionKind::INTERRUPT => guest::handle_interrupt(frame),
        _ => {}
    }

    resume(frame);
    process_exit(FAILED_EXIT_CODE.cast_unsigned().into())
}

pub(crate) const fn call_number(frame: &GuestFrame) -> u64 {
    frame.regs[CALL_NUMBER_REGISTER]
}

pub(crate) const fn call_arguments(frame: &GuestFrame) -> Arguments {
    let [x0, x1, x2, x3, x4, x5, ..] = frame.regs;

    [x0, x1, x2, x3, x4, x5]
}

pub(crate) const fn stack_pointer(frame: &GuestFrame) -> u64 {
    frame.sp
}

pub(crate) fn in_handler_tls(frame: &GuestFrame, handler_tls: usize) -> bool {
    u64::try_from(handler_tls).is_ok_and(|tls| frame.tpidr_el0 == tls)
}

pub(crate) const fn return_address(frame: &GuestFrame) -> u64 {
    frame.pc
}

pub(crate) const fn fault_location(frame: &GuestFrame) -> (u64, u64) {
    (frame.pc, frame.far)
}

pub(crate) const fn set_call_result(frame: &mut GuestFrame, value: u64) {
    frame.regs[CALL_ARGUMENT_REGISTER] = value;
}

pub(crate) fn signal_frame_sp(top: u64) -> Option<u64> {
    let bytes = u64::try_from(SIGNAL_FRAME_BYTES).ok()?;
    let below = top.checked_sub(bytes)?;

    Some(below - below % SIGNAL_FRAME_ALIGN)
}

pub(crate) fn enter_signal(
    frame: &mut GuestFrame,
    setup: &HandlerSetup,
    trap: Option<FaultTrap>,
) -> bool {
    let mut raw = [0_u8; SIGNAL_FRAME_BYTES];
    write_frame(
        &mut raw,
        &setup.info,
        &Context {
            frame,
            mask: setup.prior_mask,
            stack: setup.stack,
            esr: trap.map(|trap| trap.esr),
        },
    );
    if memory::write_bytes(setup.frame_sp, &raw).is_err() {
        return false;
    }

    frame.regs[0] = u64::from(setup.info.signal.number());
    frame.regs[1] = setup.frame_sp;
    frame.regs[2] = setup.frame_sp + SIGNAL_UCONTEXT_OFFSET;
    frame.regs[29] = setup.frame_sp + SIGNAL_FRAME_RECORD_OFFSET;
    frame.regs[30] = setup.restorer;
    frame.sp = setup.frame_sp;
    frame.pc = setup.handler;

    true
}

pub(crate) fn restore_signal(frame: &mut GuestFrame) -> Option<RestoredContext> {
    if !frame.sp.is_multiple_of(SIGNAL_FRAME_ALIGN) {
        return None;
    }
    let bytes = memory::read_array::<SIGNAL_FRAME_BYTES>(frame.sp).ok()?;
    let mut restored = *frame;
    let context = read_frame(&bytes, &mut restored).ok()?;
    *frame = restored;

    Some(context)
}

fn exception(frame: &UserExceptionFrame) -> Exception {
    let fault = match (frame.esr >> EC_SHIFT) & EC_MASK {
        EC_SVC => return Exception::Call,
        EC_INSTRUCTION_ABORT_LOWER | EC_DATA_ABORT_LOWER => Fault::MemoryAccess,
        EC_UNKNOWN => Fault::UndefinedInstruction,
        EC_BRK => Fault::Breakpoint,
        _ => Fault::Other,
    };

    Exception::Fault(FaultTrap {
        fault,
        pc: frame.pc,
        address: frame.far,
        esr: frame.esr,
    })
}
