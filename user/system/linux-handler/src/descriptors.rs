//! Таблица дескрипторов гостя.

use alloc::sync::Arc;

use ::linux_process::{Device, errno};
use filesystem_abi::AccessMode;
use filesystem_client::FileSystemEnvironment;
use linux_personality_abi::OutputStream;
use posix::{Description, DescriptorTable, Errno};
use runtime::Mutex as RuntimeMutex;
use spin::Mutex;

const DESCRIPTORS_MAX: usize = 1024;

static TABLE: Mutex<DescriptorTable<Open>> = Mutex::new(DescriptorTable::new(DESCRIPTORS_MAX));

#[derive(Clone)]
pub(crate) enum Open {
    Input,
    Output(OutputStream),
    File(Arc<File>),
    Device(Device, AccessMode),
}

pub(crate) struct File {
    pub(crate) description: RuntimeMutex<Description<FileSystemEnvironment>>,
    pub(crate) access: AccessMode,
}

impl Open {
    pub(crate) fn access(&self) -> AccessMode {
        match self {
            Self::Input => AccessMode::Read,
            Self::Output(_) => AccessMode::Write,
            Self::File(file) => file.access,
            Self::Device(_, access) => *access,
        }
    }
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

pub(crate) fn insert(open: Open) -> Result<u64, u64> {
    let number = TABLE.lock().insert(open).map_err(errno)?;

    u64::try_from(number).map_err(|_| errno(Errno::TooManyFiles))
}

pub(crate) fn get(descriptor: u64) -> Result<Open, u64> {
    let number = number(descriptor)?;

    TABLE
        .lock()
        .get_mut(number)
        .map(|open| open.clone())
        .map_err(errno)
}

pub(crate) fn close(descriptor: u64) -> Result<(), u64> {
    let number = number(descriptor)?;
    // Узел закрывается вызовом к серверу после снятия замка таблицы.
    let removed = TABLE.lock().remove(number);

    removed.map(drop).ok_or(errno(Errno::BadDescriptor))
}

fn number(descriptor: u64) -> Result<usize, u64> {
    // Linux принимает дескриптор как `unsigned int` из младших 32 бит регистра.
    usize::try_from(descriptor & u64::from(u32::MAX)).map_err(|_| errno(Errno::BadDescriptor))
}
