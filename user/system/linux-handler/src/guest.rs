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
    stubs,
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

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Resume {
    Site,
    Frame,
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
            // Адрес возврата берётся до вызова: вызов вправе сменить `pc` кадра.
            let return_address = arch::return_address(frame);
            let _ = call(frame, guest);
            stubs::replace(return_address);
        }
        Exception::Fault(trap) => {
            if arch::finish_interrupted_return(frame) {
                let _ = deliver_pending(frame, guest);
                return;
            }
            if trap.fault == Fault::MemoryAccess && arch::recover_call_entry(frame) {
                let _ = call(frame, guest);
                return;
            }
            if trap.fault == Fault::MemoryAccess
                && let Some(site) = stubs::site_of(trap.pc)
            {
                frame.pc = site + 4;
                let _ = call(frame, guest);
                return;
            }
            let mapped = trap.fault == Fault::MemoryAccess && layout::contains(trap.address);
            let info = trap.fault.signal_info(trap.pc, trap.address, mapped);
            let outcome = signals::prepare_fault(info, arch::stack_pointer(frame));
            deliver(frame, guest, outcome, Some(trap));
        }
    }
}

pub(crate) fn handle_interrupt(frame: &mut GuestFrame) {
    crate::threads::settle_entry_frame(frame);
    let _ = arch::finish_interrupted_return(frame);
    let guest = current_guest();
    let _ = deliver_pending(frame, guest);
}

fn current_guest() -> &'static Guest {
    // `enter` заполняет состояние до регистрации обработчика.
    let Some(guest) = GUEST.get() else {
        process_exit(FAILED_EXIT_CODE.cast_unsigned().into())
    };
    guest
}

fn deliver_pending(frame: &mut GuestFrame, guest: &Guest) -> bool {
    let sp = arch::stack_pointer(frame);
    let Some(outcome) = signals::next_pending(guest.pid(), sp) else {
        return false;
    };
    deliver(frame, guest, outcome, None);

    true
}

pub(crate) fn call_from_stub(frame: &mut GuestFrame) -> Resume {
    let guest = current_guest();

    call(frame, guest)
}

fn call(frame: &mut GuestFrame, guest: &Guest) -> Resume {
    let number = arch::call_number(frame);
    let arguments = arch::call_arguments(frame);

    // `rt_sigreturn` и доставка сигнала заменяют состояние гостя, и вход с заглушки
    // возобновляет гостя кадром. После остальных вызовов от прежнего кадр отличает только
    // результат, и вход возвращается в заглушку.
    // Кадр этой функции растёт по самой большой встроенной ветке, и пролог трогает каждую его
    // страницу при любом вызове. Ветки и вызовы с крупными буферами стоят вне строки.
    let resume = match Call::from_number(number) {
        Some(Call::RtSigreturn) => {
            sigreturn(frame, guest);

            Resume::Frame
        }
        Some(call) => {
            let result = calls::execute(call, arguments, frame, guest);
            arch::set_call_result(frame, result.unwrap_or_else(u64::wrapping_neg));

            Resume::Site
        }
        None => {
            unknown_call(frame, guest, number);

            Resume::Site
        }
    };

    if deliver_pending(frame, guest) {
        Resume::Frame
    } else {
        resume
    }
}

#[inline(never)]
fn unknown_call(frame: &mut GuestFrame, guest: &Guest, number: u64) {
    let _ = guest.server().unknown_call(number).wait();
    arch::set_call_result(frame, ENOSYS.wrapping_neg());
}

#[inline(never)]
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
