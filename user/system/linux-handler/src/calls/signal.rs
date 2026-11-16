//! Вызовы действий, масок, альтернативного стека, посылки сигналов потокам и процессу, а также
//! идентификаторов процесса и потока.

use ::linux_process::{Action, AltStack, AltStackError, ESRCH, MaskHow, Signal, SignalSet, errno};
use posix::Errno;

use crate::{guest::Guest, memory, signals, threads};

const EINVAL: u64 = errno(Errno::InvalidArgument);
const ENOMEM: u64 = errno(Errno::OutOfMemory);
const EPERM: u64 = errno(Errno::NotPermitted);
const SIGSET_BYTES: u64 = SignalSet::BYTES as u64;

pub(super) fn rt_sigaction(
    signal: u64,
    new_address: u64,
    old_address: u64,
    set_size: u64,
) -> Result<u64, u64> {
    check_set_size(set_size)?;
    let signal = Signal::from_number(signal & u64::from(u32::MAX)).ok_or(EINVAL)?;
    let next = (new_address != 0)
        .then(|| parse_action(signal, new_address))
        .transpose()?;
    if old_address != 0 {
        memory::write_bytes(old_address, &signals::get_action(signal).encode())?;
    }
    if let Some(action) = next {
        let _ = signals::set_action(signal, action);
    }

    Ok(0)
}

pub(super) fn rt_sigprocmask(
    how: u64,
    set_address: u64,
    old_address: u64,
    set_size: u64,
) -> Result<u64, u64> {
    check_set_size(set_size)?;
    let update = (set_address != 0)
        .then(|| {
            let how = MaskHow::from_raw(how).ok_or(EINVAL)?;
            let set = SignalSet::decode(&memory::read_array(set_address)?);
            Ok::<_, u64>((how, set))
        })
        .transpose()?;
    if old_address != 0 {
        memory::write_bytes(old_address, &signals::change_mask(None).encode())?;
    }
    if update.is_some() {
        let _ = signals::change_mask(update);
    }

    Ok(0)
}

pub(super) fn rt_sigpending(set_address: u64, set_size: u64) -> Result<u64, u64> {
    check_set_size(set_size)?;
    memory::write_bytes(set_address, &signals::pending_blocked().encode())?;

    Ok(0)
}

pub(super) fn sigaltstack(new_address: u64, old_address: u64, current_sp: u64) -> Result<u64, u64> {
    let current = signals::get_altstack();
    let on_stack = current.contains(current_sp);
    let next = (new_address != 0)
        .then(|| parse_altstack(new_address, on_stack))
        .transpose()?;
    if old_address != 0 {
        memory::write_bytes(old_address, &current.encode(on_stack))?;
    }
    if let Some(stack) = next {
        signals::set_altstack(stack);
    }

    Ok(0)
}

pub(super) fn kill(guest: &Guest, pid: u64, signal: u64) -> Result<u64, u64> {
    let signal = parse_kill_signal(signal)?;
    let target = as_pid(pid);
    if target != guest.pid() && target != 0 {
        return Err(ESRCH);
    }
    if let Some(signal) = signal {
        signals::send_to_process(signal);
    }

    Ok(0)
}

pub(super) fn tkill(guest: &Guest, tid: u64, signal: u64) -> Result<u64, u64> {
    tgkill(guest, (-1_i32).cast_unsigned().into(), tid, signal)
}

pub(super) fn tgkill(
    guest: &Guest,
    group_id: u64,
    thread_id: u64,
    signal: u64,
) -> Result<u64, u64> {
    let group = as_pid(group_id);
    let thread = as_pid(thread_id);
    if thread <= 0 || (group <= 0 && group != -1) {
        return Err(EINVAL);
    }
    let signal = parse_kill_signal(signal)?;
    if group != -1 && group != guest.pid() {
        return Err(ESRCH);
    }
    let target = threads::find(thread).ok_or(ESRCH)?;
    if let Some(signal) = signal {
        signals::send_to_thread(&target, signal);
    }

    Ok(0)
}

pub(super) const fn getpid(guest: &Guest) -> u64 {
    guest.pid().cast_unsigned() as u64
}

pub(super) fn gettid() -> u64 {
    threads::gettid()
}

fn parse_altstack(address: u64, on_stack: bool) -> Result<AltStack, u64> {
    if on_stack {
        return Err(EPERM);
    }
    AltStack::decode(&memory::read_array(address)?).map_err(|error| match error {
        AltStackError::Flags => EINVAL,
        AltStackError::TooSmall => ENOMEM,
    })
}

fn check_set_size(set_size: u64) -> Result<(), u64> {
    (set_size == SIGSET_BYTES).then_some(()).ok_or(EINVAL)
}

fn parse_action(signal: Signal, address: u64) -> Result<Action, u64> {
    if signal.is_unblockable() {
        return Err(EINVAL);
    }
    Ok(Action::decode(&memory::read_array(address)?))
}

fn parse_kill_signal(raw: u64) -> Result<Option<Signal>, u64> {
    #[allow(clippy::cast_possible_truncation)]
    let signed = (raw as u32).cast_signed();
    if signed == 0 {
        return Ok(None);
    }
    if signed < 0 {
        return Err(EINVAL);
    }
    Signal::from_number(u64::from(signed.cast_unsigned()))
        .map(Some)
        .ok_or(EINVAL)
}

#[allow(clippy::cast_possible_truncation)]
const fn as_pid(raw: u64) -> i32 {
    (raw as u32).cast_signed()
}
