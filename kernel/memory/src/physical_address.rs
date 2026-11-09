use core::{
    fmt::{Debug, Display, Formatter, LowerHex},
    num::NonZeroUsize,
};

use crate::aligned::Aligned;

/// Адрес физической памяти без гарантии выравнивания.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct PhysicalAddress(usize);

impl PhysicalAddress {
    pub const fn new(address: usize) -> Self {
        Self(address)
    }

    pub const fn as_usize(self) -> usize {
        self.0
    }

    pub const fn as_u64(self) -> u64 {
        self.0 as u64
    }

    pub const fn align_down(self, frame_size: usize) -> PageAlignedAddress {
        debug_assert!(frame_size == PageAlignedAddress::ALIGNMENT);

        PageAlignedAddress::aligned_down(self)
    }

    pub const fn align_up(self, frame_size: usize) -> PageAlignedAddress {
        debug_assert!(frame_size == PageAlignedAddress::ALIGNMENT);

        PageAlignedAddress::aligned_up(self)
    }

    #[inline]
    pub const fn add(&self, x: usize) -> Self {
        Self(self.0 + x)
    }

    #[inline]
    pub fn checked_add(&self, x: usize) -> Option<Self> {
        self.0.checked_add(x).map(Self)
    }

    #[inline]
    pub fn checked_sub(&self, x: usize) -> Option<Self> {
        self.0.checked_sub(x).map(Self)
    }

    #[inline]
    #[allow(clippy::should_implement_trait)]
    pub fn sub(self, x: usize) -> Self {
        Self(self.0 - x)
    }
}

impl io::Address for PhysicalAddress {
    type Size = NonZeroUsize;

    fn checked_add(self, size: NonZeroUsize) -> Option<Self> {
        self.0.checked_add(size.get()).map(Self)
    }

    fn size_to(self, end: Self) -> Option<NonZeroUsize> {
        io::Address::size_to(self.0, end.0)
    }
}

impl Display for PhysicalAddress {
    fn fmt(&self, f: &mut Formatter<'_>) -> core::fmt::Result {
        f.write_fmt(format_args!("0x{:x}", self.0))
    }
}
impl Debug for PhysicalAddress {
    fn fmt(&self, f: &mut Formatter<'_>) -> core::fmt::Result {
        write!(f, "PhysicalAddress({self})")
    }
}

impl From<PhysicalAddress> for usize {
    fn from(address: PhysicalAddress) -> Self {
        address.0
    }
}

impl From<usize> for PhysicalAddress {
    fn from(v: usize) -> Self {
        Self(v)
    }
}

/// Физический адрес, выровненный на границу `Self::ALIGNMENT` (`1 << SHIFT` байт).
/// `new` и `from_usize` отклоняют невыровненное значение, `new_unchecked` принимает любое.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct AlignedPhysicalAddress<const SHIFT: u8>(usize);

impl<const SHIFT: u8> AlignedPhysicalAddress<SHIFT> {
    /// Нулевой адрес - выровнен на любую границу.
    pub const ZERO: Self = Self(0);

    pub const fn new(address: PhysicalAddress) -> Option<Self> {
        if address.0.is_multiple_of(Self::ALIGNMENT) {
            Some(Self(address.0))
        } else {
            None
        }
    }

    pub const fn from_usize(address: usize) -> Option<Self> {
        if address.is_multiple_of(Self::ALIGNMENT) {
            Some(Self(address))
        } else {
            None
        }
    }

    /// Собирает `Self` из `address` без проверки выравнивания. Вызывающий отвечает за
    /// то, что `address` уже кратен `Self::ALIGNMENT` - иначе нарушается инвариант типа.
    pub const fn new_unchecked(address: PhysicalAddress) -> Self {
        Self(address.0)
    }

    /// Округляет `address` вниз до кратного `Self::ALIGNMENT`. Деление не переполняет
    /// `usize` ни при каком `address`.
    pub const fn aligned_down(address: PhysicalAddress) -> Self {
        let aligned = (address.0 / Self::ALIGNMENT) * Self::ALIGNMENT;
        Self(aligned)
    }

    /// Округляет `address` вверх до кратного `Self::ALIGNMENT`. Переполняет `usize`,
    /// если `address` отстоит от `usize::MAX` меньше чем на `Self::ALIGNMENT`.
    pub const fn aligned_up(address: PhysicalAddress) -> Self {
        let aligned = address.0.div_ceil(Self::ALIGNMENT) * Self::ALIGNMENT;
        Self(aligned)
    }

    pub const fn as_usize(self) -> usize {
        self.0
    }

    pub const fn is_zero(self) -> bool {
        self.0 == 0usize
    }

    pub const fn as_physical_address(self) -> PhysicalAddress {
        PhysicalAddress(self.0)
    }

    pub const fn next_aligned(&self) -> Self {
        Self::new_unchecked(PhysicalAddress::new(self.0 + Self::ALIGNMENT))
    }

    pub const fn alignment(&self) -> usize {
        Self::ALIGNMENT
    }
}

impl<const SHIFT: u8> Display for AlignedPhysicalAddress<SHIFT> {
    fn fmt(&self, f: &mut Formatter<'_>) -> core::fmt::Result {
        f.write_fmt(format_args!("0x{:x}", self.0))
    }
}

impl<const SHIFT: u8> Debug for AlignedPhysicalAddress<SHIFT> {
    fn fmt(&self, f: &mut Formatter<'_>) -> core::fmt::Result {
        write!(f, "AlignedPhysicalAddress({self})")
    }
}

impl<const SHIFT: u8> io::Address for AlignedPhysicalAddress<SHIFT> {
    type Size = NonZeroUsize;

    fn checked_add(self, size: NonZeroUsize) -> Option<Self> {
        if !size.get().is_multiple_of(Self::ALIGNMENT) {
            return None;
        }

        self.0.checked_add(size.get()).map(Self)
    }

    fn size_to(self, end: Self) -> Option<NonZeroUsize> {
        io::Address::size_to(self.0, end.0)
    }
}

impl io::PageAddress for PageAlignedAddress {
    type Unaligned = PhysicalAddress;

    const PAGE: NonZeroUsize = crate::PAGE_SIZE;

    fn page_down(address: PhysicalAddress) -> Self {
        Self::aligned_down(address)
    }

    fn page_up(address: PhysicalAddress) -> Option<Self> {
        address
            .0
            .checked_next_multiple_of(Self::ALIGNMENT)
            .map(Self)
    }

    fn page_count(size: NonZeroUsize) -> usize {
        size.get() / Self::ALIGNMENT
    }
}

impl<const SHIFT: u8> Aligned for AlignedPhysicalAddress<SHIFT> {
    const ALIGNMENT: usize = 1usize << SHIFT;
}

impl<const SHIFT: u8> LowerHex for AlignedPhysicalAddress<SHIFT> {
    fn fmt(&self, f: &mut Formatter<'_>) -> core::fmt::Result {
        LowerHex::fmt(&self.as_usize(), f)
    }
}

impl<const SHIFT: u8> From<AlignedPhysicalAddress<SHIFT>> for PhysicalAddress {
    fn from(addr: AlignedPhysicalAddress<SHIFT>) -> Self {
        PhysicalAddress(addr.0)
    }
}

// Псевдоним для частного случая
pub type PageAlignedAddress = AlignedPhysicalAddress<12>; // 4KB страницы

#[cfg(test)]
mod tests {
    use core::num::NonZeroUsize;
    use std::vec::Vec;

    use io::MemoryRange;

    use super::*;

    #[test]
    fn aligned_down_rounds_toward_zero() {
        let addr = PageAlignedAddress::aligned_down(PhysicalAddress::new(0x1234));
        assert_eq!(addr.as_usize(), 0x1000);
    }

    #[test]
    fn aligned_up_rounds_away_from_zero() {
        let addr = PageAlignedAddress::aligned_up(PhysicalAddress::new(0x1234));
        assert_eq!(addr.as_usize(), 0x2000);
    }

    #[test]
    fn exact_boundary_stays_put() {
        let down = PageAlignedAddress::aligned_down(PhysicalAddress::new(0x2000));
        let up = PageAlignedAddress::aligned_up(PhysicalAddress::new(0x2000));
        assert_eq!(down.as_usize(), 0x2000);
        assert_eq!(up.as_usize(), 0x2000);
    }

    #[test]
    fn reservation_over_reserve_direction() {
        let start = PageAlignedAddress::aligned_down(PhysicalAddress::new(0x1234));
        let end = PageAlignedAddress::aligned_up(PhysicalAddress::new(0x3001));
        assert_eq!(start.as_usize(), 0x1000);
        assert_eq!(end.as_usize(), 0x4000);
    }

    #[test]
    fn from_usize_accepts_aligned_and_rejects_misaligned() {
        assert!(PageAlignedAddress::from_usize(0x2000).is_some());
        assert_eq!(
            PageAlignedAddress::from_usize(0x2000).unwrap().as_usize(),
            0x2000
        );
        // Не кратно размеру страницы.
        assert!(PageAlignedAddress::from_usize(0x2001).is_none());
        assert!(PageAlignedAddress::from_usize(0x0FFF).is_none());
        // Ноль выровнен.
        assert!(PageAlignedAddress::from_usize(0).is_some());
    }

    #[test]
    fn new_validates_alignment_like_from_usize() {
        assert!(PageAlignedAddress::new(PhysicalAddress::new(0x3000)).is_some());
        assert!(PageAlignedAddress::new(PhysicalAddress::new(0x3001)).is_none());
    }

    #[test]
    fn checked_add_and_sub_report_overflow() {
        let addr = PhysicalAddress::new(0x1000);

        assert_eq!(addr.checked_add(0x1000).unwrap().as_usize(), 0x2000);
        assert_eq!(addr.checked_sub(0x1000).unwrap().as_usize(), 0);

        // Переполнение вверх.
        assert!(PhysicalAddress::new(usize::MAX).checked_add(1).is_none());
        // Переполнение вниз.
        assert!(PhysicalAddress::new(0).checked_sub(1).is_none());
    }

    #[test]
    fn next_aligned_advances_by_one_page() {
        let addr = PageAlignedAddress::from_usize(0x1000).unwrap();
        assert_eq!(addr.next_aligned().as_usize(), 0x2000);
        // Остаётся выровненным.
        assert_eq!(
            addr.next_aligned().as_usize() % PageAlignedAddress::ALIGNMENT,
            0
        );
    }

    #[test]
    fn two_pages_end_and_enumerate() {
        let start = PageAlignedAddress::from_usize(0x1000).unwrap();
        let range = MemoryRange::new(start, NonZeroUsize::new(0x2000).unwrap()).unwrap();

        assert_eq!(range.end().as_usize(), 0x3000);
        assert_eq!(
            range
                .pages()
                .map(PageAlignedAddress::as_usize)
                .collect::<Vec<_>>(),
            [0x1000, 0x2000]
        );
    }

    #[test]
    fn page_range_rejects_partial_page_size() {
        let start = PageAlignedAddress::from_usize(0x1000).unwrap();

        assert!(MemoryRange::new(start, NonZeroUsize::new(0x800).unwrap()).is_none());
    }

    #[test]
    fn is_zero_distinguishes_zero_from_nonzero() {
        assert!(PageAlignedAddress::from_usize(0).unwrap().is_zero());
        assert!(!PageAlignedAddress::from_usize(0x1000).unwrap().is_zero());
    }
}
