//! Исполнение вызовов Linux и синхронных исключений из кадров гостя.

use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

use ::linux_process::{Call, ENOSYS, Fault};
use linux_personality_abi::linux_process;
use runtime::{FAILED_EXIT_CODE, PortTransport, process_exit};
use spin::Once;
use syscall::{Handle, UserExceptionFrame, kind};

use crate::arch;

const EXIT_STATUS_MASK: u64 = 0xff;

static GUEST: Once<Guest> = Once::new();

static CLEAR_TID_ADDRESS: AtomicU64 = AtomicU64::new(0);

struct Guest {
    server: Handle<kind::Port>,
    pid: i32,
}

#[derive(Clone, Copy)]
pub(crate) enum Exception {
    Call,
    Fault(Fault),
}

pub(crate) fn install(server: Handle<kind::Port>, pid: i32) {
    GUEST.call_once(|| Guest { server, pid });
}

pub(crate) fn handle(frame: &mut UserExceptionFrame, exception: Exception) {
    // `enter` заполняет состояние до регистрации обработчика.
    let Some(guest) = GUEST.get() else {
        process_exit(FAILED_EXIT_CODE.cast_unsigned().into())
    };
    let server = linux_process::Client::new(PortTransport::new(guest.server));

    match exception {
        Exception::Call => call(frame, guest, &server),
        Exception::Fault(fault) => {
            let _ = server.fault(fault.signal(), frame.pc, frame.far).wait();
            process_exit(u64::from(fault.exit_code()))
        }
    }
}

fn call(
    frame: &mut UserExceptionFrame,
    guest: &Guest,
    server: &linux_process::Client<PortTransport>,
) {
    let number = arch::call_number(frame);
    let argument = arch::call_argument(frame);

    let result = match Call::from_number(number) {
        Some(Call::Exit | Call::ExitGroup) => process_exit(argument & EXIT_STATUS_MASK),
        Some(Call::SetTidAddress) => {
            CLEAR_TID_ADDRESS.store(argument, Relaxed);
            u64::from(guest.pid.cast_unsigned())
        }
        None => {
            let _ = server.unknown_call(number).wait();
            ENOSYS.wrapping_neg()
        }
    };
    arch::set_call_result(frame, result);
}
