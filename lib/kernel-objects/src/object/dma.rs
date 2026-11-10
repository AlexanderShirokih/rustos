//! Непрерывный регион памяти, доступный устройству.

use core::ops::Deref;

use syscall::{MemoryAccess, PAGE_SIZE, Rights, UserMemFlags};

use crate::{
    error::{Error, Result},
    object::memory::{MappedPages, Mapping, MemoryRegion, Resource},
};

/// Регион процесса из физически смежных страниц, отображённый на чтение и запись, с физическим
/// адресом первой страницы для устройства. Байты отображения даёт [`MappedPages`], к которому
/// буфер разыменовывается.
///
/// Устройство, которому передан физический адрес, должно обращаться к памяти когерентно с
/// процессором.
#[derive(Debug)]
pub struct DmaBuffer {
    mapping: Mapping,
    address: u64,
}

impl DmaBuffer {
    /// Выделяет буфер длиной `size`, округлённой вверх до страницы.
    ///
    /// Отказы:
    /// - `OutOfBounds` - округлённая длина не помещается в `u64`;
    /// - `OutOfMemory` - нет свободного смежного участка нужной длины;
    /// - ошибка `memory_create_virtual`, `memory_region_inspect` либо `memory_map`.
    pub fn new(size: u64) -> Result<Self> {
        let size = size
            .checked_next_multiple_of(PAGE_SIZE as u64)
            .ok_or(Error::OutOfBounds)?;
        let region = Resource::self_resource()?.create_contiguous(size, MemoryAccess::RW)?;
        let address = region.inspect()?.range.start();
        let mapping = Mapping::new(region, size, UserMemFlags::ReadWrite)?;
        Ok(Self { mapping, address })
    }

    /// Физический адрес первого байта буфера.
    pub fn physical_address(&self) -> u64 {
        self.address
    }

    /// Выдаёт производную capability региона с правами `rights`.
    ///
    /// Корень региона и его отображение остаются у буфера. Разрушение буфера отзывает выданную
    /// capability и её производные.
    pub fn share(&self, rights: Rights) -> Result<MemoryRegion> {
        self.mapping.region().duplicate(rights, None)
    }

    /// Копирует `len` байт с `source_offset` отображения `source` в буфер со смещения `offset`.
    pub fn copy_from(
        &mut self,
        offset: usize,
        source: &MappedPages,
        source_offset: usize,
        len: usize,
    ) -> Result<()> {
        source.copy_to(source_offset, &self.mapping, offset, len)
    }
}

impl Deref for DmaBuffer {
    type Target = MappedPages;

    fn deref(&self) -> &MappedPages {
        &self.mapping
    }
}
