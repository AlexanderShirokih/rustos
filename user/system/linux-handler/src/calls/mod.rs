//! Вызовы Linux по областям. Вызов возвращает результат либо номер `errno` отказа.

mod files;
mod io;
mod memory;
mod process;
mod signal;
mod time;

use ::linux_process::Call;

use crate::guest::{Arguments, Guest};

pub(crate) fn execute(
    call: Call,
    arguments: Arguments,
    current_sp: u64,
    guest: &Guest,
) -> Result<u64, u64> {
    let [first, second, third, fourth, ..] = arguments;

    match call {
        Call::Exit | Call::ExitGroup => process::exit(first),
        Call::SetTidAddress => Ok(process::set_tid_address(guest, first)),
        Call::Read => io::read(first, second, third),
        Call::Readv => io::readv(first, second, third),
        Call::Write => io::write(guest, first, second, third),
        Call::Writev => io::writev(guest, first, second, third),
        Call::Ioctl => io::ioctl(first),
        Call::Close => io::close(first),
        Call::Brk => Ok(memory::brk(first)),
        Call::Mmap => memory::mmap(first, second, third, fourth),
        Call::Munmap => memory::munmap(first, second),
        Call::Mprotect => memory::mprotect(first, second, third),
        Call::ClockGettime => time::clock_gettime(guest, first, second),
        Call::ClockGetres => time::clock_getres(first, second),
        Call::Gettimeofday => time::gettimeofday(guest, first, second),
        Call::Nanosleep => time::nanosleep(first),
        Call::ClockNanosleep => time::clock_nanosleep(guest, first, second, third),
        Call::Getrandom => time::getrandom(first, second, third),
        Call::Openat => files::openat(guest, first, second, third),
        Call::Lseek => files::lseek(first, second, third),
        Call::Fstat => files::fstat(first, second),
        Call::Newfstatat => files::newfstatat(guest, first, second, third, fourth),
        Call::RtSigaction => signal::rt_sigaction(first, second, third, fourth),
        Call::RtSigprocmask => signal::rt_sigprocmask(first, second, third, fourth),
        Call::RtSigpending => signal::rt_sigpending(first, second),
        Call::Sigaltstack => signal::sigaltstack(first, second, current_sp),
        Call::Kill => signal::kill(guest, first, second),
        Call::Tkill => signal::tkill(guest, first, second),
        Call::Tgkill => signal::tgkill(guest, first, second, third),
        Call::Getpid | Call::Gettid => Ok(signal::getpid(guest)),
        // `rt_sigreturn` обрабатывается в `guest::call` мимо записи результата.
        Call::RtSigreturn => Ok(0),
    }
}
