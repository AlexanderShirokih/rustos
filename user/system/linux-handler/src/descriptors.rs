//! Таблица дескрипторов гостя.

use ::linux_process::errno;
use linux_personality_abi::OutputStream;
use posix::{DescriptorTable, Errno};
use spin::Mutex;

const DESCRIPTORS_MAX: usize = 1024;

static TABLE: Mutex<DescriptorTable<Open>> = Mutex::new(DescriptorTable::new(DESCRIPTORS_MAX));

#[derive(Clone, Copy)]
pub(crate) enum Open {
    Input,
    Output(OutputStream),
}

pub(crate) fn open_standard() -> Result<(), Errno> {
    let mut table = TABLE.lock();
    for open in [
        Open::Input,
        Open::Output(OutputStream::Stdout),
        Open::Output(OutputStream::Stderr),
    ] {
        table.insert(open)?;
    }

    Ok(())
}

pub(crate) fn get(descriptor: u64) -> Result<Open, u64> {
    let number = number(descriptor)?;

    TABLE.lock().get_mut(number).copied().map_err(errno)
}

pub(crate) fn close(descriptor: u64) -> Result<(), u64> {
    let number = number(descriptor)?;

    TABLE
        .lock()
        .remove(number)
        .map(drop)
        .ok_or(errno(Errno::BadDescriptor))
}

fn number(descriptor: u64) -> Result<usize, u64> {
    // Linux принимает дескриптор как `unsigned int` из младших 32 бит регистра.
    usize::try_from(descriptor & u64::from(u32::MAX)).map_err(|_| errno(Errno::BadDescriptor))
}
