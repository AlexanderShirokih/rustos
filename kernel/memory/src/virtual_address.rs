use core::{
    fmt::{Formatter, LowerHex},
    num::NonZeroUsize,
    ptr::NonNull,
};

use crate::{aligned::Aligned, physical_address::AlignedPhysicalAddress};

/// Адрес виртуальной памяти без гарантии выравнивания.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(transparent)]
pub struct VirtualAddress(usize);

impl VirtualAddress {
    pub const fn new(address: usize) -> Self {
        VirtualAddress(address)
    }

    pub const fn offset(self, offset: usize) -> Self {
        VirtualAddress::new(self.0 + offset)
    }

    pub const fn as_usize(self) -> usize {
        self.0
    }

    pub fn as_ptr<T>(&self) -> *mut T {
        self.0 as *mut T
    }
}

impl From<NonNull<u8>> for VirtualAddress {
    fn from(value: NonNull<u8>) -> Self {
        Self::new(value.as_ptr() as usize)
    }
}

impl io::Address for VirtualAddress {
    type Size = NonZeroUsize;

    fn checked_add(self, size: NonZeroUsize) -> Option<Self> {
        self.0.checked_add(size.get()).map(Self)
    }

    fn size_to(self, end: Self) -> Option<NonZeroUsize> {
        io::Address::size_to(self.0, end.0)
    }
}

/// Виртуальный адрес, выровненный на `Self::ALIGNMENT` (`1 << SHIFT` байт). `new` и
/// `from_usize` отклоняют невыровненное значение, `new_unchecked` принимает любое.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(transparent)]
pub struct AlignedVirtualAddress<const SHIFT: u8>(VirtualAddress);

impl<const SHIFT: u8> AlignedVirtualAddress<SHIFT> {
    pub const fn new(address: VirtualAddress) -> Option<Self> {
        if address.0.is_multiple_of(Self::ALIGNMENT) {
            Some(Self(address))
        } else {
            None
        }
    }

    pub fn new_unchecked(address: VirtualAddress) -> Self {
        Self(address)
    }

    pub const fn as_usize(&self) -> usize {
        self.as_virtual().as_usize()
    }

    pub const fn as_ptr<T>(&self) -> *mut T {
        self.0.0 as *mut T
    }

    pub const fn as_virtual(&self) -> VirtualAddress {
        self.0
    }

    pub const fn from_usize(address: usize) -> Option<Self> {
        if address.is_multiple_of(Self::ALIGNMENT) {
            Some(Self(VirtualAddress(address)))
        } else {
            None
        }
    }

    pub const fn identity(address: AlignedPhysicalAddress<SHIFT>) -> Self {
        Self(VirtualAddress(address.as_usize()))
    }

    pub const fn from_aligned_offset(
        address: AlignedPhysicalAddress<SHIFT>,
        offset: AlignedVirtualAddress<SHIFT>,
    ) -> Self {
        Self(VirtualAddress(address.as_usize()).offset(offset.as_usize()))
    }

    pub const fn next_aligned(&self) -> Self {
        Self(self.0.offset(Self::ALIGNMENT))
    }

    pub const fn offset(&self, bytes: usize) -> Option<Self> {
        Self::new(VirtualAddress::new(self.as_usize() + bytes))
    }

    /// Округляет `address` вниз до кратного `Self::ALIGNMENT`. Результат не больше
    /// входа, так что операция определена для любого `address`.
    pub const fn aligned_down(address: VirtualAddress) -> Self {
        Self(VirtualAddress::new(
            (address.as_usize() / Self::ALIGNMENT) * Self::ALIGNMENT,
        ))
    }

    /// Сдвигает адрес на `count` блоков выравнивания. Результат выровнен по построению.
    /// Переполнение адресного пространства заворачивается в релизе - `debug_assert`
    /// ловит его в debug-сборке.
    pub const fn add_blocks(&self, count: usize) -> Self {
        debug_assert!(
            match count.checked_mul(Self::ALIGNMENT) {
                Some(bytes) => self.as_usize().checked_add(bytes).is_some(),
                None => false,
            },
            "add_blocks overflows the address space"
        );
        Self(VirtualAddress::new(
            self.as_usize()
                .wrapping_add(count.wrapping_mul(Self::ALIGNMENT)),
        ))
    }
}

impl<const SHIFT: u8> Aligned for AlignedVirtualAddress<SHIFT> {
    const ALIGNMENT: usize = 1usize << SHIFT;
}

impl<const SHIFT: u8> io::Address for AlignedVirtualAddress<SHIFT> {
    type Size = NonZeroUsize;

    fn checked_add(self, size: NonZeroUsize) -> Option<Self> {
        if !size.get().is_multiple_of(Self::ALIGNMENT) {
            return None;
        }

        io::Address::checked_add(self.0, size).map(Self)
    }

    fn size_to(self, end: Self) -> Option<NonZeroUsize> {
        io::Address::size_to(self.0, end.0)
    }
}

impl io::PageAddress for PageAlignedVirtualAddress {
    type Unaligned = VirtualAddress;

    const PAGE: NonZeroUsize = crate::PAGE_SIZE;

    fn page_down(address: VirtualAddress) -> Self {
        Self::aligned_down(address)
    }

    fn page_up(address: VirtualAddress) -> Option<Self> {
        let up = address.0.checked_next_multiple_of(Self::ALIGNMENT)?;

        Some(Self(VirtualAddress(up)))
    }

    fn page_count(size: NonZeroUsize) -> usize {
        size.get() / Self::ALIGNMENT
    }
}

impl<const SHIFT: u8> From<AlignedVirtualAddress<SHIFT>> for VirtualAddress {
    fn from(val: AlignedVirtualAddress<SHIFT>) -> Self {
        val.0
    }
}

impl<const SHIFT: u8> LowerHex for AlignedVirtualAddress<SHIFT> {
    fn fmt(&self, f: &mut Formatter<'_>) -> core::fmt::Result {
        LowerHex::fmt(&self.as_usize(), f)
    }
}

pub type PageAlignedVirtualAddress = AlignedVirtualAddress<12>;
