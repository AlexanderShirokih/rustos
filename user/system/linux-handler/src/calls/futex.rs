//! Ожидание и пробуждение `futex` и уступка процессора `sched_yield`.

use core::{sync::atomic::Ordering::SeqCst, time::Duration};

use ::linux_process::{Clock, EINTR, ENOSYS, FutexOperation, errno};
use posix::Errno;
use runtime::{Wake, futex_wake_at, thread_yield};

use crate::{calls::time, guest::Guest, memory, threads};

const EINVAL: u64 = errno(Errno::InvalidArgument);
const EAGAIN: u64 = errno(Errno::Again);
const ETIMEDOUT: u64 = errno(Errno::TimedOut);

pub(super) fn sched_yield() -> u64 {
    thread_yield();

    0
}

pub(super) fn futex(guest: &Guest, arguments: [u64; 6]) -> Result<u64, u64> {
    let [address, op_raw, val, fourth, address2, val3] = arguments;
    let operation = FutexOperation::decode(op_raw).ok_or(ENOSYS)?;
    #[allow(clippy::cast_possible_truncation)]
    let (val32, val3_32) = (val as u32, val3 as u32);

    match operation {
        FutexOperation::Wait => {
            let timeout = (fourth != 0)
                .then(|| time::decode_duration(fourth))
                .transpose()?;
            wait(address, val32, timeout)
        }
        FutexOperation::WaitBitset { realtime } => {
            if val3_32 == 0 {
                return Err(EINVAL);
            }
            let timeout = (fourth != 0)
                .then(|| absolute_timeout(guest, fourth, realtime))
                .transpose()?;
            wait(address, val32, timeout)
        }
        FutexOperation::Wake => wake_up_to(address, clamped_limit(val32)),
        FutexOperation::WakeBitset => {
            if val3_32 == 0 {
                return Err(EINVAL);
            }
            wake_up_to(address, clamped_limit(val32))
        }
        FutexOperation::Requeue => {
            let _ = memory::futex_word(address2)?;
            #[allow(clippy::cast_possible_truncation)]
            let limit = requeue_limit(val32, fourth as u32)?;
            wake_up_to(address, limit)
        }
        FutexOperation::CmpRequeue => {
            let _ = memory::futex_word(address2)?;
            #[allow(clippy::cast_possible_truncation)]
            let limit = requeue_limit(val32, fourth as u32)?;
            let word = memory::futex_word(address)?;
            if word.load(SeqCst) != val3_32 {
                return Err(EAGAIN);
            }
            wake_up_to(address, limit)
        }
    }
}

fn wait(address: u64, expected: u32, timeout: Option<Duration>) -> Result<u64, u64> {
    let word = memory::futex_word(address)?;
    if word.load(SeqCst) != expected {
        return Err(EAGAIN);
    }
    if timeout == Some(Duration::ZERO) {
        return Err(ETIMEDOUT);
    }

    match threads::current().wait_word(word, expected, timeout) {
        Wake::Woken => Ok(0),
        Wake::TimedOut => Err(ETIMEDOUT),
        Wake::Stopped => Err(EINTR),
    }
}

fn wake_up_to(address: u64, max: u32) -> Result<u64, u64> {
    let _ = memory::futex_word(address)?;
    if max == 0 {
        return Ok(0);
    }
    let addr = usize::try_from(address).map_err(|_| EINVAL)?;

    Ok(u64::from(futex_wake_at(addr).min(max)))
}

const fn clamped_limit(limit: u32) -> u32 {
    if limit.cast_signed() < 0 { 0 } else { limit }
}

const fn requeue_limit(wake_limit: u32, requeue_limit: u32) -> Result<u32, u64> {
    if wake_limit.cast_signed() < 0 || requeue_limit.cast_signed() < 0 {
        return Err(EINVAL);
    }
    Ok(wake_limit.saturating_add(requeue_limit))
}

fn absolute_timeout(guest: &Guest, address: u64, realtime: bool) -> Result<Duration, u64> {
    let target = time::decode_duration(address)?;
    let clock = if realtime {
        Clock::Realtime
    } else {
        Clock::Monotonic
    };

    Ok(target.saturating_sub(time::now(guest, clock)))
}
