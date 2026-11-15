use core::cell::RefCell;

use ext4::{DeviceError, Target};
use filesystem_abi::FileSystemError;
use kernel_objects::MappedPages;

/// Приёмник чтения файла. Смещение `at` отсчитывается от начала приёмника, диапазон за его
/// границей даёт `NoSpace`.
pub trait ReadTarget {
    /// Копирует `bytes` в приёмник со смещения `at`.
    fn put(&self, at: usize, bytes: &[u8]) -> Result<(), FileSystemError>;

    /// Копирует `len` байт отображения `pages` со смещения `from` в приёмник со смещения `at`.
    fn put_pages(
        &self,
        at: usize,
        pages: &MappedPages,
        from: usize,
        len: usize,
    ) -> Result<(), FileSystemError>;

    /// Заполняет нулями `len` байт приёмника со смещения `at`.
    fn zero(&self, at: usize, len: usize) -> Result<(), FileSystemError>;
}

/// Приёмник поверх среза. Отображения он не принимает.
pub struct SliceTarget<'a>(RefCell<&'a mut [u8]>);

impl<'a> SliceTarget<'a> {
    /// Приёмник поверх `out`.
    pub fn new(out: &'a mut [u8]) -> Self {
        Self(RefCell::new(out))
    }

    fn with_range(
        &self,
        at: usize,
        len: usize,
        access: impl FnOnce(&mut [u8]),
    ) -> Result<(), FileSystemError> {
        let mut out = self.0.borrow_mut();
        let range = at
            .checked_add(len)
            .and_then(|end| out.get_mut(at..end))
            .ok_or(FileSystemError::NoSpace)?;
        access(range);

        Ok(())
    }
}

impl ReadTarget for SliceTarget<'_> {
    fn put(&self, at: usize, bytes: &[u8]) -> Result<(), FileSystemError> {
        self.with_range(at, bytes.len(), |range| range.copy_from_slice(bytes))
    }

    fn put_pages(
        &self,
        _: usize,
        _: &MappedPages,
        _: usize,
        _: usize,
    ) -> Result<(), FileSystemError> {
        Err(FileSystemError::NotSupported)
    }

    fn zero(&self, at: usize, len: usize) -> Result<(), FileSystemError> {
        self.with_range(at, len, |range| range.fill(0))
    }
}

impl ReadTarget for MappedPages {
    fn put(&self, at: usize, bytes: &[u8]) -> Result<(), FileSystemError> {
        self.copy_in_at(at, bytes)
            .map_err(|_| FileSystemError::NoSpace)
    }

    fn put_pages(
        &self,
        at: usize,
        pages: &MappedPages,
        from: usize,
        len: usize,
    ) -> Result<(), FileSystemError> {
        pages
            .copy_to(from, self, at, len)
            .map_err(|_| FileSystemError::NoSpace)
    }

    fn zero(&self, at: usize, len: usize) -> Result<(), FileSystemError> {
        self.zero_at(at, len).map_err(|_| FileSystemError::NoSpace)
    }
}

impl Target<[u8]> for dyn ReadTarget + '_ {
    fn put(&self, at: usize, from: &[u8], skip: usize, len: usize) -> Result<(), DeviceError> {
        let bytes = skip
            .checked_add(len)
            .and_then(|end| from.get(skip..end))
            .ok_or(DeviceError)?;

        ReadTarget::put(self, at, bytes).map_err(|_| DeviceError)
    }

    fn zero(&self, at: usize, len: usize) -> Result<(), DeviceError> {
        ReadTarget::zero(self, at, len).map_err(|_| DeviceError)
    }
}

impl Target<MappedPages> for dyn ReadTarget + '_ {
    fn put(
        &self,
        at: usize,
        from: &MappedPages,
        skip: usize,
        len: usize,
    ) -> Result<(), DeviceError> {
        self.put_pages(at, from, skip, len).map_err(|_| DeviceError)
    }

    fn zero(&self, at: usize, len: usize) -> Result<(), DeviceError> {
        ReadTarget::zero(self, at, len).map_err(|_| DeviceError)
    }
}
