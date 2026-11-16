//! Исполнение вызовов Linux, синхронных исключений и доставка сигналов гостю.

use ::linux_process::{Call, ENOSYS, Fault, Signal};
use linux_personality_abi::linux_process;
use runtime::{FAILED_EXIT_CODE, PortTransport, process_exit};
use spin::Once;
use syscall::{Handle, kind};

use crate::{
    arch::{self, FaultTrap, GuestFrame},
    calls, layout,
    signals::{self, Outcome},
};

pub(crate) type Arguments = [u64; 6];

static GUEST: Once<Guest> = Once::new();

pub(crate) struct Guest {
    server: Handle<kind::Port>,
    pid: i32,
}

#[derive(Clone, Copy)]
pub(crate) enum Exception {
    Call,
    Fault(FaultTrap),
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

pub(crate) fn handle(frame: &mut GuestFrame, exception: Exception) {
    crate::threads::settle_entry_frame(frame);
    let guest = current_guest();

    match exception {
        Exception::Call => {
            call(frame, guest);
            deliver_pending(frame, guest);
        }
        Exception::Fault(trap) => {
            let mapped = trap.fault == Fault::MemoryAccess && layout::contains(trap.address);
            let info = trap.fault.signal_info(trap.pc, trap.address, mapped);
            let outcome = signals::prepare_fault(info, arch::stack_pointer(frame));
            deliver(frame, guest, outcome, Some(trap));
        }
    }
}

pub(crate) fn handle_interrupt(frame: &mut GuestFrame) {
    crate::threads::settle_entry_frame(frame);
    let guest = current_guest();
    deliver_pending(frame, guest);
}

fn current_guest() -> &'static Guest {
    // `enter` заполняет состояние до регистрации обработчика.
    let Some(guest) = GUEST.get() else {
        process_exit(FAILED_EXIT_CODE.cast_unsigned().into())
    };
    guest
}

fn deliver_pending(frame: &mut GuestFrame, guest: &Guest) {
    let sp = arch::stack_pointer(frame);
    if let Some(outcome) = signals::next_pending(guest.pid(), sp) {
        deliver(frame, guest, outcome, None);
    }
}

fn call(frame: &mut GuestFrame, guest: &Guest) {
    let number = arch::call_number(frame);
    let arguments = arch::call_arguments(frame);

    match Call::from_number(number) {
        Some(Call::RtSigreturn) => sigreturn(frame, guest),
        Some(call) => {
            let result = calls::execute(call, arguments, frame, guest);
            arch::set_call_result(frame, result.unwrap_or_else(u64::wrapping_neg));
        }
        None => {
            let _ = guest.server().unknown_call(number).wait();
            arch::set_call_result(frame, ENOSYS.wrapping_neg());
        }
    }
}

fn sigreturn(frame: &mut GuestFrame, guest: &Guest) {
    let sp_on_entry = arch::stack_pointer(frame);
    let Some(context) = arch::restore_signal(frame) else {
        force_sigsegv(guest, frame);
    };

    signals::restore(context.mask, context.stack, sp_on_entry);
}

fn deliver(frame: &mut GuestFrame, guest: &Guest, outcome: Outcome, trap: Option<FaultTrap>) {
    match outcome {
        Outcome::Terminate(signal) => {
            if let Some(trap) = trap {
                let _ = guest
                    .server()
                    .fault(signal.number(), trap.pc, trap.address)
                    .wait();
            }
            process_exit(u64::from(signal.exit_code()));
        }
        Outcome::FrameOverflow => force_sigsegv(guest, frame),
        Outcome::Handle(setup) => {
            if !arch::enter_signal(frame, &setup, trap) {
                force_sigsegv(guest, frame);
            }
        }
    }
}

fn force_sigsegv(guest: &Guest, frame: &GuestFrame) -> ! {
    let (pc, address) = arch::fault_location(frame);
    let _ = guest
        .server()
        .fault(Signal::SIGSEGV.number(), pc, address)
        .wait();
    process_exit(u64::from(Signal::SIGSEGV.exit_code()))
}
