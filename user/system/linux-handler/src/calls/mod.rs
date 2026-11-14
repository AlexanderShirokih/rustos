//! Вызовы Linux по областям. Вызов возвращает результат либо номер `errno` отказа.

mod io;
mod process;

use ::linux_process::Call;

use crate::guest::{Arguments, Guest};

pub(crate) fn execute(call: Call, arguments: Arguments, guest: &Guest) -> Result<u64, u64> {
    let [first, second, third, ..] = arguments;

    match call {
        Call::Exit | Call::ExitGroup => process::exit(first),
        Call::SetTidAddress => Ok(process::set_tid_address(guest, first)),
        Call::Read => io::read(first, second, third),
        Call::Readv => io::readv(first, second, third),
        Call::Write => io::write(guest, first, second, third),
        Call::Writev => io::writev(guest, first, second, third),
        Call::Ioctl => io::ioctl(first),
        Call::Close => io::close(first),
    }
}
