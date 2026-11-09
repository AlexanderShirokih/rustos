//! Величины адресного пространства и маска доступа региона в syscall ABI.

use core::num::NonZeroU64;

/// Эксклюзивный верх адресуемого userspace VA-диапазона (потолок адресного
/// пространства процесса).
pub const USER_VA_END: u64 = 0x0001_0000_0000_0000;

/// Гранула трансляции - размер страницы, которой ядро выдаёт, маппит и снимает память.
/// Байтовые размеры в memory-syscalls кратны ей.
pub const PAGE_SIZE: usize = 4096;

const PAGE_BYTES: u64 = PAGE_SIZE as u64;

/// Адрес или смещение, кратное [`PAGE_SIZE`]. Пространство значения задаёт потребитель. Это
/// виртуальный или физический адрес либо смещение внутри региона.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PageAlignedU64(u64);

/// Маска доступа `access_mask` в аргументе memory-syscall. Нулевая маска отвергается как
/// `InvalidArgument`, биты вне R/W/X ядро отбрасывает.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(transparent)]
pub struct MemoryAccess(u64);

impl PageAlignedU64 {
    /// `None`, если `value` не кратно [`PAGE_SIZE`].
    pub const fn new(value: u64) -> Option<Self> {
        if value.is_multiple_of(PAGE_BYTES) {
            Some(Self(value))
        } else {
            None
        }
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

impl From<PageAlignedU64> for u64 {
    fn from(value: PageAlignedU64) -> Self {
        value.0
    }
}

impl io::Address for PageAlignedU64 {
    type Size = NonZeroU64;

    fn checked_add(self, size: NonZeroU64) -> Option<Self> {
        Self::new(self.0.checked_add(size.get())?)
    }

    fn size_to(self, end: Self) -> Option<NonZeroU64> {
        io::Address::size_to(self.0, end.0)
    }
}

impl io::PageAddress for PageAlignedU64 {
    type Unaligned = u64;

    const PAGE: NonZeroU64 = NonZeroU64::new(PAGE_BYTES).unwrap();

    fn page_down(address: u64) -> Self {
        Self(address - address % PAGE_BYTES)
    }

    fn page_up(address: u64) -> Option<Self> {
        address.checked_next_multiple_of(PAGE_BYTES).map(Self)
    }

    fn page_count(size: NonZeroU64) -> usize {
        // `io` утверждает 64-битный `usize`, и приведение не усекает значение.
        #[allow(clippy::cast_possible_truncation)]
        let count = (size.get() / PAGE_BYTES) as usize;

        count
    }
}

impl MemoryAccess {
    pub const READ: Self = Self(1);
    pub const WRITE: Self = Self(2);
    pub const EXECUTE: Self = Self(4);
    pub const RW: Self = Self(Self::READ.0 | Self::WRITE.0);
    pub const RX: Self = Self(Self::READ.0 | Self::EXECUTE.0);
    pub const RWX: Self = Self(Self::READ.0 | Self::WRITE.0 | Self::EXECUTE.0);

    const ALL_BITS: u64 = Self::READ.0 | Self::WRITE.0 | Self::EXECUTE.0;

    /// Принимает произвольный набор битов, отбрасывая позиции вне R/W/X.
    pub const fn from_bits_truncate(bits: u64) -> Self {
        Self(bits & Self::ALL_BITS)
    }

    /// Возвращает сырое значение `access_mask`.
    pub const fn raw(self) -> u64 {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use io::MemoryRange;

    use super::*;

    fn page(value: u64) -> PageAlignedU64 {
        PageAlignedU64::new(value).unwrap()
    }

    #[test]
    fn aligned_range_refuses_size_off_the_page() {
        let size = NonZeroU64::new(0x800).unwrap();

        assert_eq!(MemoryRange::new(page(0x1000), size), None);
    }

    #[test]
    fn enclosing_rounds_bytes_out_to_pages() {
        let bytes = MemoryRange::from_bounds(0x0901_0f00_u64, 0x0901_1100).unwrap();
        let pages = MemoryRange::<PageAlignedU64>::enclosing(&bytes).unwrap();

        assert_eq!(
            (pages.start(), pages.end()),
            (page(0x0901_0000), page(0x0901_2000))
        );
        assert_eq!(pages.page_count(), 2);
    }

    #[test]
    fn enclosing_refuses_last_page_of_address_space() {
        let bytes = MemoryRange::new(u64::MAX - 0x10, NonZeroU64::MIN).unwrap();

        assert_eq!(MemoryRange::<PageAlignedU64>::enclosing(&bytes), None);
    }

    #[test]
    fn derived_masks_are_unions() {
        assert_eq!(
            MemoryAccess::RW.raw(),
            MemoryAccess::READ.raw() | MemoryAccess::WRITE.raw()
        );
        assert_eq!(
            MemoryAccess::RWX.raw(),
            MemoryAccess::READ.raw() | MemoryAccess::WRITE.raw() | MemoryAccess::EXECUTE.raw()
        );
    }

    #[test]
    fn from_bits_truncate_drops_high_bits() {
        assert_eq!(MemoryAccess::from_bits_truncate(0xFF), MemoryAccess::RWX);
        assert_eq!(MemoryAccess::from_bits_truncate(0b11), MemoryAccess::RW);
    }
}
