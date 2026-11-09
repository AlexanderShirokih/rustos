use core::{alloc::Layout, fmt::Formatter, num::NonZeroUsize, ptr::NonNull};

use io::MemoryRange;

use crate::{
    align::align_up_checked,
    physical_address::{PageAlignedAddress, PhysicalAddress},
};

/// Простой bump-аллокатор для непрерывного диапазона памяти.
///
/// Выделяет память последовательно, увеличивая смещение. Отдельная аллокация не
/// отслеживается - структура не предоставляет операции освобождения.
pub struct BumpAllocator {
    start: usize,
    end: usize,
    offset: usize,
}

impl BumpAllocator {
    pub fn new(range: MemoryRange<PageAlignedAddress>) -> Self {
        Self {
            start: range.start().as_usize(),
            end: range.end().as_usize(),
            offset: 0,
        }
    }

    pub const fn remaining(&self) -> usize {
        // `end > start` по построению диапазона, offset не превосходит `end - start`.
        (self.end - self.start).saturating_sub(self.offset)
    }

    /// Диапазон фактически использованной памяти `[start, start + offset)`. `None` до первой
    /// выдачи.
    pub fn used(&self) -> Option<MemoryRange<PhysicalAddress>> {
        MemoryRange::new(
            PhysicalAddress::new(self.start),
            NonZeroUsize::new(self.offset)?,
        )
    }

    pub fn allocate(&mut self, layout: Layout) -> Result<NonNull<u8>, BumpAllocError> {
        let align = layout.align();
        let size = layout.size();
        let base = self.start;
        let current = base
            .checked_add(self.offset)
            .ok_or(BumpAllocError::AddressOverflow)?;
        let aligned = align_up_checked(current, align).ok_or(BumpAllocError::AddressOverflow)?;

        let new_offset = (aligned - base)
            .checked_add(size)
            .ok_or(BumpAllocError::AddressOverflow)?;

        let end_addr = base
            .checked_add(new_offset)
            .ok_or(BumpAllocError::AddressOverflow)?;
        if end_addr > self.end {
            return Err(BumpAllocError::OutOfMemory {
                required_size: size,
                available_size: self.remaining(),
            });
        }

        self.offset = new_offset;

        NonNull::new(aligned as *mut u8).ok_or(BumpAllocError::AddressOverflow)
    }
}

/// Ошибки при выделении памяти через bump-аллокатор.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BumpAllocError {
    /// Арифметика адреса переполнила `usize`: при вычислении текущего адреса,
    /// выровненного адреса, нового смещения либо итогового адреса аллокации.
    AddressOverflow,

    /// Итоговый адрес аллокации выходит за конец региона, заданного в `new`.
    OutOfMemory {
        /// Запрошенный размер в байтах.
        required_size: usize,
        /// Доступный размер в байтах.
        available_size: usize,
    },
}

impl core::fmt::Display for BumpAllocError {
    fn fmt(&self, f: &mut Formatter<'_>) -> core::fmt::Result {
        match self {
            BumpAllocError::AddressOverflow => write!(f, "Address overflow"),

            BumpAllocError::OutOfMemory {
                required_size,
                available_size,
            } => {
                write!(
                    f,
                    "Out of memory: required {required_size} bytes, available {available_size} bytes"
                )
            }
        }
    }
}
