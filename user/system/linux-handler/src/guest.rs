//! Исполнение вызовов Linux и синхронных исключений из кадров гостя.

use ::linux_process::{Call, ENOSYS, Fault};
use linux_personality_abi::linux_process;
use runtime::{FAILED_EXIT_CODE, PortTransport, process_exit};
use spin::Once;
use syscall::{Handle, UserExceptionFrame, kind};

use crate::{arch, calls};

pub(crate) type Arguments = [u64; 6];

static GUEST: Once<Guest> = Once::new();

pub(crate) struct Guest {
    server: Handle<kind::Port>,
    pid: i32,
}

#[derive(Clone, Copy)]
pub(crate) enum Exception {
    Call,
    Fault(Fault),
}

impl Guest {
    pub(crate) const fn pid(&self) -> i32 {
        self.pid
    }

    pub(crate) fn server(&self) -> linux_process::Client<PortTransport> {
        linux_process::Client::new(PortTransport::new(self.server))
    }
}

pub(crate) fn install(server: Handle<kind::Port>, pid: i32) {
    GUEST.call_once(|| Guest { server, pid });
}

pub(crate) fn handle(frame: &mut UserExceptionFrame, exception: Exception) {
    // `enter` заполняет состояние до регистрации обработчика.
    let Some(guest) = GUEST.get() else {
        process_exit(FAILED_EXIT_CODE.cast_unsigned().into())
    };

    match exception {
        Exception::Call => call(frame, guest),
        Exception::Fault(fault) => {
            let _ = guest
                .server()
                .fault(fault.signal(), frame.pc, frame.far)
                .wait();
            process_exit(u64::from(fault.exit_code()))
        }
    }
}

fn call(frame: &mut UserExceptionFrame, guest: &Guest) {
    let number = arch::call_number(frame);
    let arguments = arch::call_arguments(frame);

    let result = if let Some(call) = Call::from_number(number) {
        calls::execute(call, arguments, guest)
    } else {
        let _ = guest.server().unknown_call(number).wait();
        Err(ENOSYS)
    };

    arch::set_call_result(frame, result.unwrap_or_else(u64::wrapping_neg));
}
