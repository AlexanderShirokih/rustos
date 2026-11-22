//! Таблица дескрипторов гостя и их флагов. Копии дескриптора разделяют открытое описание.

use alloc::sync::Arc;

use ::linux_process::{Device, errno, status_flags};
use filesystem_abi::AccessMode;
use filesystem_client::FileSystemEnvironment;
use linux_personality_abi::OutputStream;
use posix::{Description, DescriptorTable, Errno, OpenOptions};
use runtime::Mutex as RuntimeMutex;
use spin::Mutex;

use crate::directory::Directory;

const DESCRIPTORS_MAX: usize = 1024;

static TABLE: Mutex<DescriptorTable<Entry>> = Mutex::new(DescriptorTable::new(DESCRIPTORS_MAX));

struct Entry {
    open: Open,
    close_on_exec: bool,
}

#[derive(Clone)]
pub(crate) enum Open {
    Input,
    Output(OutputStream),
    File(Arc<File>),
    Directory(Arc<Directory>),
    Device(Device, Status),
}

#[derive(Clone, Copy)]
pub(crate) struct Status {
    access: AccessMode,
    append: bool,
}

pub(crate) struct File {
    pub(crate) description: RuntimeMutex<Description<FileSystemEnvironment>>,
    pub(crate) access: AccessMode,
}

impl Status {
    pub(crate) const fn of(options: OpenOptions) -> Self {
        Self {
            access: options.access,
            append: options.append,
        }
    }

    pub(crate) const fn access(self) -> AccessMode {
        self.access
    }
}

impl Open {
    pub(crate) fn access(&self) -> AccessMode {
        match self {
            Self::Input => AccessMode::Read,
            Self::Output(_) => AccessMode::Write,
            Self::File(file) => file.access,
            Self::Directory(directory) => directory.status().access(),
            Self::Device(_, status) => status.access(),
        }
    }

    pub(crate) fn status_flags(&self) -> u64 {
        // `O_APPEND` принадлежит описанию, и копии дескриптора получают одно значение. Файл читает
        // его у `Description`, которое по нему пишет, остальные виды хранят его при открытии.
        // Встроенные потоки открыты обработчиком без `O_APPEND`, а положенное на их номер
        // описание приносит своё состояние.
        let append = match self {
            Self::File(file) => file.description.lock().appends(),
            Self::Directory(directory) => directory.status().append,
            Self::Device(_, status) => status.append,
            Self::Input | Self::Output(_) => false,
        };

        status_flags(self.access(), append)
    }
}

pub(crate) fn open_standard() -> Result<(), Errno> {
    let mut table = TABLE.lock();
    for open in [
        Open::Input,
        Open::Output(OutputStream::Stdout),
        Open::Output(OutputStream::Stderr),
    ] {
        table.insert(Entry {
            open,
            close_on_exec: false,
        })?;
    }

    Ok(())
}

pub(crate) fn insert(open: Open, close_on_exec: bool) -> Result<u64, u64> {
    let number = TABLE
        .lock()
        .insert(Entry {
            open,
            close_on_exec,
        })
        .map_err(errno)?;

    descriptor_of(number)
}

pub(crate) fn get(descriptor: u64) -> Result<Open, u64> {
    let number = number(descriptor)?;

    TABLE
        .lock()
        .get_mut(number)
        .map(|entry| entry.open.clone())
        .map_err(errno)
}

pub(crate) fn close(descriptor: u64) -> Result<(), u64> {
    let number = number(descriptor)?;
    // Узел закрывается вызовом к серверу после снятия замка таблицы.
    let removed = TABLE.lock().remove(number);

    removed.map(drop).ok_or(errno(Errno::BadDescriptor))
}

pub(crate) fn duplicate_from(old: u64, minimum: u64, close_on_exec: bool) -> Result<u64, u64> {
    let old = number(old)?;
    // Граница выше любого номера таблицы отвергается как неверный аргумент.
    let minimum = usize::try_from(minimum).unwrap_or(usize::MAX);
    let mut table = TABLE.lock();
    let open = table.get_mut(old).map_err(errno)?.open.clone();
    let number = table
        .insert_from(
            minimum,
            Entry {
                open,
                close_on_exec,
            },
        )
        .map_err(errno)?;

    descriptor_of(number)
}

pub(crate) fn duplicate_onto(old: u64, new: u64, close_on_exec: bool) -> Result<u64, u64> {
    let (old, new) = (number(old)?, number(new)?);
    let replaced = {
        let mut table = TABLE.lock();
        let open = table.get_mut(old).map_err(errno)?.open.clone();

        table
            .replace(
                new,
                Entry {
                    open,
                    close_on_exec,
                },
            )
            .map_err(errno)?
    };
    // Узел прежней записи закрывается вызовом к серверу после снятия замка таблицы.
    drop(replaced);

    descriptor_of(new)
}

pub(crate) fn close_on_exec(descriptor: u64) -> Result<bool, u64> {
    let number = number(descriptor)?;

    TABLE
        .lock()
        .get_mut(number)
        .map(|entry| entry.close_on_exec)
        .map_err(errno)
}

pub(crate) fn set_close_on_exec(descriptor: u64, close_on_exec: bool) -> Result<(), u64> {
    let number = number(descriptor)?;

    TABLE
        .lock()
        .get_mut(number)
        .map(|entry| entry.close_on_exec = close_on_exec)
        .map_err(errno)
}

fn number(descriptor: u64) -> Result<usize, u64> {
    // Linux принимает дескриптор как `unsigned int` из младших 32 бит регистра.
    usize::try_from(descriptor & u64::from(u32::MAX)).map_err(|_| errno(Errno::BadDescriptor))
}

fn descriptor_of(number: usize) -> Result<u64, u64> {
    u64::try_from(number).map_err(|_| errno(Errno::TooManyFiles))
}
