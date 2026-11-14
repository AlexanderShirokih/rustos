//! Вход обработчика исключений, регистры вызова Linux и разбор синдрома AArch64.
#![allow(unsafe_code)]

use core::arch::naked_asm;

use linux_process::Fault;
use runtime::{FAILED_EXIT_CODE, process_exit, thread_exception_return};
use syscall::{UserExceptionFrame, UserExceptionKind};

use crate::guest::{self, Arguments, Exception};

const CALL_NUMBER_REGISTER: usize = 8;
const CALL_ARGUMENT_REGISTER: usize = 0;

const EC_SHIFT: u64 = 26;
const EC_MASK: u64 = 0x3F;
const EC_UNKNOWN: u64 = 0x00;
const EC_SVC: u64 = 0x15;
const EC_INSTRUCTION_ABORT_LOWER: u64 = 0x20;
const EC_DATA_ABORT_LOWER: u64 = 0x24;
const EC_BRK: u64 = 0x3C;

#[unsafe(naked)]
pub(crate) extern "C" fn handler_entry() -> ! {
    naked_asm!("b {handle}", handle = sym handle)
}

pub(crate) fn resume(frame: &UserExceptionFrame) {
    // SAFETY: кадр описывает поток гостя с регистрами, стеком и `pc` внутри сегментов,
    // отображённых обработчиком, либо прерванное состояние, которое ядро сохранило в кадр.
    unsafe { thread_exception_return(frame) };
}

extern "C" fn handle(frame: *mut UserExceptionFrame) -> ! {
    // SAFETY: ядро передаёт адрес кадра на стеке обработчика первым аргументом входа, а
    // `handler_entry` переходит сюда без изменения аргументов. Кадр принадлежит обработчику до
    // возврата.
    let frame = unsafe { &mut *frame };

    if frame.kind == UserExceptionKind::SYNCHRONOUS {
        guest::handle(frame, exception(frame.esr));
    }

    resume(frame);
    process_exit(FAILED_EXIT_CODE.cast_unsigned().into())
}

pub(crate) const fn call_number(frame: &UserExceptionFrame) -> u64 {
    frame.regs[CALL_NUMBER_REGISTER]
}

pub(crate) const fn call_arguments(frame: &UserExceptionFrame) -> Arguments {
    let [x0, x1, x2, x3, x4, x5, ..] = frame.regs;

    [x0, x1, x2, x3, x4, x5]
}

pub(crate) const fn set_call_result(frame: &mut UserExceptionFrame, value: u64) {
    frame.regs[CALL_ARGUMENT_REGISTER] = value;
}

fn exception(esr: u64) -> Exception {
    let fault = match (esr >> EC_SHIFT) & EC_MASK {
        EC_SVC => return Exception::Call,
        EC_INSTRUCTION_ABORT_LOWER | EC_DATA_ABORT_LOWER => Fault::MemoryAccess,
        EC_UNKNOWN => Fault::UndefinedInstruction,
        EC_BRK => Fault::Breakpoint,
        _ => Fault::Other,
    };

    Exception::Fault(fault)
}
