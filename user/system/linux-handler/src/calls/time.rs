//! Часы, прерываемый сон и случайные байты.
//!
//! Часы реального времени идут от снимка `runtime`, который ставит первое их чтение по ответу
//! сервера. Без службы часов снимок берёт целые секунды монотонных часов. Сон прерывается
//! незаблокированным сигналом с `-EINTR` и записывает остаток срока при относительном сне.

use core::time::Duration;

use ::linux_process::{
    Clock, EINTR, GETRANDOM_BYTES_MAX, GRND_INSECURE, GRND_NONBLOCK, GRND_RANDOM, TIMER_ABSTIME,
    Timespec, Timeval, errno,
};
use posix::Errno;
use runtime::{Instant, Wake};

use crate::{guest::Guest, memory, threads};

const GRND_KNOWN: u64 = GRND_NONBLOCK | GRND_RANDOM | GRND_INSECURE;

const TIMEZONE_BYTES: usize = 2 * size_of::<core::ffi::c_int>();

pub(super) fn clock_gettime(guest: &Guest, id: u64, address: u64) -> Result<u64, u64> {
    let clock = clock(id)?;
    memory::write_bytes(
        address,
        &Timespec::from_duration(now(guest, clock)).encode(),
    )?;

    Ok(0)
}

pub(super) fn clock_getres(id: u64, address: u64) -> Result<u64, u64> {
    clock(id)?;
    if address != 0 {
        memory::write_bytes(
            address,
            &Timespec::from_duration(Instant::resolution()).encode(),
        )?;
    }

    Ok(0)
}

pub(super) fn gettimeofday(guest: &Guest, time: u64, timezone: u64) -> Result<u64, u64> {
    if time != 0 {
        memory::write_bytes(time, &Timeval::from_duration(realtime(guest)).encode())?;
    }
    if timezone != 0 {
        memory::write_bytes(timezone, &[0; TIMEZONE_BYTES])?;
    }

    Ok(0)
}

pub(super) fn nanosleep(request: u64, remain: u64) -> Result<u64, u64> {
    sleep_for(decode_duration(request)?, (remain != 0).then_some(remain))
}

pub(super) fn clock_nanosleep(
    guest: &Guest,
    id: u64,
    flags: u64,
    request: u64,
    remain: u64,
) -> Result<u64, u64> {
    if flags & !TIMER_ABSTIME != 0 {
        return Err(errno(Errno::InvalidArgument));
    }
    let clock = clock(id)?;
    let term = decode_duration(request)?;
    if flags & TIMER_ABSTIME == 0 {
        return sleep_for(term, (remain != 0).then_some(remain));
    }

    sleep_for(term.saturating_sub(now(guest, clock)), None)
}

pub(super) fn getrandom(address: u64, length: u64, flags: u64) -> Result<u64, u64> {
    if flags & !GRND_KNOWN != 0 {
        return Err(errno(Errno::InvalidArgument));
    }
    let length = length.min(GETRANDOM_BYTES_MAX);
    runtime::random::fill_bytes(memory::writable(address, length)?);

    Ok(length)
}

fn sleep_for(duration: Duration, remain: Option<u64>) -> Result<u64, u64> {
    if duration.is_zero() {
        return Ok(0);
    }
    let deadline = monotonic().saturating_add(duration);
    let me = threads::current();
    loop {
        let left = deadline.saturating_sub(monotonic());
        if left.is_zero() {
            return Ok(0);
        }
        match me.sleep(left) {
            Wake::TimedOut => return Ok(0),
            Wake::Woken => {}
            Wake::Stopped => {
                if let Some(address) = remain {
                    let rest = deadline.saturating_sub(monotonic());
                    memory::write_bytes(address, &Timespec::from_duration(rest).encode())?;
                }
                return Err(EINTR);
            }
        }
    }
}

fn clock(id: u64) -> Result<Clock, u64> {
    Clock::from_id(id).ok_or(errno(Errno::InvalidArgument))
}

pub(super) fn decode_duration(request: u64) -> Result<Duration, u64> {
    Timespec::decode(&memory::read_array(request)?)
        .to_duration()
        .ok_or(errno(Errno::InvalidArgument))
}

pub(super) fn now(guest: &Guest, clock: Clock) -> Duration {
    match clock {
        Clock::Monotonic => monotonic(),
        Clock::Realtime => realtime(guest),
    }
}

fn monotonic() -> Duration {
    Duration::from_nanos(Instant::now().as_nanos())
}

fn realtime(guest: &Guest) -> Duration {
    if let Some(time) = runtime::realtime() {
        return time;
    }

    // Снимок привязан к моменту установки, и без службы часов секунды монотонных часов
    // сохраняют отсчёт от загрузки системы, а не от первого чтения.
    let seconds = guest
        .server()
        .realtime()
        .wait()
        .ok()
        .flatten()
        .unwrap_or_else(|| monotonic().as_secs());
    runtime::install_realtime(seconds);

    runtime::realtime().unwrap_or_else(monotonic)
}
