//! Виды ошибок POSIX и их получение из отказов файловой системы.
//!
//! Отказ файловой системы получает вид того же смысла, отказ транспорта и отказ без такого
//! вида - [`Errno::Io`].

use filesystem_abi::FileSystemError;
use filesystem_client::Failure;

/// Вид ошибки POSIX. Номер вида в своём ABI задаёт фронтенд.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Errno {
    /// Дескриптор не открыт либо открыт без нужного права (`EBADF`).
    BadDescriptor,
    /// Аргумент вне допустимых значений (`EINVAL`).
    InvalidArgument,
    /// Отказ ввода-вывода (`EIO`).
    Io,
    /// Не хватает памяти (`ENOMEM`).
    OutOfMemory,
    /// Объект не поддерживает позиционирование (`ESPIPE`).
    IllegalSeek,
    /// Имени нет (`ENOENT`).
    NotFound,
    /// Компонент пути не каталог (`ENOTDIR`).
    NotADirectory,
    /// Операция над файлом применена к каталогу (`EISDIR`).
    IsADirectory,
    /// Каталог не пуст (`ENOTEMPTY`).
    NotEmpty,
    /// Имя уже занято (`EEXIST`).
    Exists,
    /// Исчерпан предел открытых файлов (`EMFILE`).
    TooManyFiles,
    /// Файловая система только для чтения (`EROFS`).
    ReadOnly,
    /// Нет места на томе (`ENOSPC`).
    NoSpace,
    /// Операция пересекает границу тома (`EXDEV`).
    CrossDevice,
    /// Операция не поддерживается (`ENOTSUP`).
    NotSupported,
    /// Срок ожидания истёк (`ETIMEDOUT`).
    TimedOut,
    /// Нет связи с нужным сервисом (`ENOTCONN`).
    NotConnected,
    /// Ресурс временно занят, вызов стоит повторить (`EAGAIN`).
    Again,
    /// Ожидание ведёт к взаимной блокировке (`EDEADLK`).
    Deadlock,
    /// Ресурс занят (`EBUSY`).
    Busy,
    /// Операция не разрешена (`EPERM`).
    NotPermitted,
    /// Функция не реализована (`ENOSYS`).
    NoSystem,
}

impl From<Failure> for Errno {
    fn from(failure: Failure) -> Self {
        match failure {
            Failure::FileSystem(error) => Self::from(error),
            Failure::Transport(_) => Self::Io,
        }
    }
}

impl From<FileSystemError> for Errno {
    fn from(error: FileSystemError) -> Self {
        match error {
            FileSystemError::NotFound => Self::NotFound,
            FileSystemError::NotADirectory => Self::NotADirectory,
            FileSystemError::IsADirectory => Self::IsADirectory,
            FileSystemError::NotEmpty => Self::NotEmpty,
            FileSystemError::AlreadyExists => Self::Exists,
            FileSystemError::InvalidPath => Self::InvalidArgument,
            FileSystemError::TooManyOpenFiles => Self::TooManyFiles,
            FileSystemError::ReadOnly => Self::ReadOnly,
            FileSystemError::NoSpace => Self::NoSpace,
            FileSystemError::CrossMount => Self::CrossDevice,
            FileSystemError::NotSupported => Self::NotSupported,
            FileSystemError::Unresponsive => Self::TimedOut,
            FileSystemError::WrongMode => Self::BadDescriptor,
            FileSystemError::BadDescriptor
            | FileSystemError::Io
            | FileSystemError::NoSession
            | FileSystemError::NoBuffer
            | FileSystemError::BufferTooSmall => Self::Io,
        }
    }
}
