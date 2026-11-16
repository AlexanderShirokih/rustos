//! Вход обработчика исключений, регистры вызова Linux, разбор синдрома и кадр сигнала AArch64.
#![allow(unsafe_code)]

use core::arch::naked_asm;

use linux_process::{
    Fault,
    aarch64::{
        Context, RestoredContext, SIGNAL_FRAME_ALIGN, SIGNAL_FRAME_BYTES,
        SIGNAL_FRAME_RECORD_OFFSET, SIGNAL_UCONTEXT_OFFSET, read_frame, write_frame,
    },
};
use runtime::{FAILED_EXIT_CODE, process_exit, thread_exception_return};
use syscall::{UserExceptionFrame, UserExceptionKind};

use crate::{
    guest::{self, Arguments, Exception},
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
