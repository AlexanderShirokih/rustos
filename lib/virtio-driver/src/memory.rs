//! Непрерывный регион памяти, доступный устройству.

use kernel_objects::{DmaBuffer, MappedPages, MemoryRegion};
use syscall::Rights;
use virtio::{DeviceMemory, OutOfRange};

const HALF_WORD: usize = 2;

/// Непрерывный регион памяти процесса с физическим адресом для устройства.
pub struct DmaRegion {
    buffer: DmaBuffer,
}

impl DmaRegion {
    /// Выделяет регион длиной `size`, округлённой вверх до страницы.
    pub fn new(size: u64) -> Result<Self, kernel_objects::Error> {
        DmaBuffer::new(size).map(|buffer| Self { buffer })
    }

    /// Выдаёт производную capability региона с правами `rights`.
    ///
    /// Корень региона и его отображение остаются у `DmaRegion`. Разрушение `DmaRegion` отзывает
    /// выданную capability и её производные.
    pub fn share(&self, rights: Rights) -> Result<MemoryRegion, kernel_objects::Error> {
        self.buffer.share(rights)
    }

    /// Копирует `len` байт с `source_offset` отображения `source` в регион со смещения `offset`.
    pub fn copy_from(
        &mut self,
        offset: usize,
        source: &MappedPages,
        source_offset: usize,
        len: usize,
    ) -> Result<(), kernel_objects::Error> {
        self.buffer.copy_from(offset, source, source_offset, len)
    }
}

impl DeviceMemory for DmaRegion {
    fn read(&self, offset: usize, destination: &mut [u8]) -> Result<(), OutOfRange> {
        if let Ok(half_word) = <&mut [u8; HALF_WORD]>::try_from(&mut *destination)
            && offset.is_multiple_of(HALF_WORD)
        {
            let value = self.buffer.read_u16_at(offset).map_err(|_| OutOfRange)?;
            *half_word = value.to_ne_bytes();
            return Ok(());
        }
        self.buffer
            .copy_out_at(offset, destination)
            .map_err(|_| OutOfRange)
    }

    fn write(&mut self, offset: usize, source: &[u8]) -> Result<(), OutOfRange> {
        if let Ok(half_word) = <[u8; HALF_WORD]>::try_from(source)
            && offset.is_multiple_of(HALF_WORD)
        {
            let value = u16::from_ne_bytes(half_word);
            return self
                .buffer
                .write_u16_at(offset, value)
                .map_err(|_| OutOfRange);
        }
        self.buffer
            .copy_in_at(offset, source)
            .map_err(|_| OutOfRange)
    }

    fn physical_address(&self) -> u64 {
        self.buffer.physical_address()
    }
}
