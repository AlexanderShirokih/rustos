//! Раскладка физической памяти ядра.

use hal_aarch64_paging::mem_flags::Aarch64MemFlags;
use io::{MemoryRange, Vec};
use kbase::interval_set::StaticIntervalSet;
use memory::{
    aligned::Aligned,
    physical_address::{PageAlignedAddress, PhysicalAddress},
    virtual_address::{PageAlignedVirtualAddress, VirtualAddress},
};

pub(crate) const MAX_MEMORY_REGIONS: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RegionTag {
    Kernel,
    Heap,
    Unmapped,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TooManyMemoryRegions;

pub(crate) struct MemoryLayout {
    regions: Vec<MemoryRegion, MAX_MEMORY_REGIONS>,
}

impl MemoryLayout {
    pub(crate) const fn new() -> Self {
        Self {
            regions: Vec::new(),
        }
    }

    pub(crate) fn add(&mut self, region: MemoryRegion) -> Result<(), TooManyMemoryRegions> {
        self.regions.push(region).ok_or(TooManyMemoryRegions)
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &MemoryRegion> {
        self.regions.iter()
    }

    pub(crate) fn free_heap_regions(
        &self,
    ) -> Result<StaticIntervalSet<PageAlignedAddress, MAX_MEMORY_REGIONS>, ()> {
        let mut free_regions = StaticIntervalSet::<PageAlignedAddress, MAX_MEMORY_REGIONS>::new();

        // Добавление свободных областей (heap-регионы)
        for heap in self.iter().filter(|region| region.is_heap()) {
            free_regions.add(heap.range).ok_or(())?;
        }

        // Вычитаем занятые (зарезервированные) области
        for region in self.iter().filter(|region| !region.is_heap()) {
            free_regions.remove(region.range).ok_or(())?;
        }

        Ok(free_regions)
    }

    pub(crate) fn push_mapped_non_heap_regions(
        &self,
        out: &mut Vec<MemoryRegion, MAX_MEMORY_REGIONS>,
    ) -> Result<(), TooManyMemoryRegions> {
        for region in self
            .iter()
            .filter(|region| !region.is_heap() && region.tag != RegionTag::Unmapped)
        {
            if region.tag == RegionTag::Kernel {
                out.push(*region).ok_or(TooManyMemoryRegions)?;
            } else {
                self.push_outside_unmapped(region, out)?;
            }
        }

        Ok(())
    }

    fn push_outside_unmapped(
        &self,
        region: &MemoryRegion,
        out: &mut Vec<MemoryRegion, MAX_MEMORY_REGIONS>,
    ) -> Result<(), TooManyMemoryRegions> {
        let mut pieces = StaticIntervalSet::<PageAlignedAddress, MAX_MEMORY_REGIONS>::new();
        pieces.add(region.range).ok_or(TooManyMemoryRegions)?;

        for hole in self.iter().filter(|hole| hole.tag == RegionTag::Unmapped) {
            pieces.remove(hole.range).ok_or(TooManyMemoryRegions)?;
        }

        for piece in pieces.iter() {
            out.push(MemoryRegion {
                range: *piece,
                ..*region
            })
            .ok_or(TooManyMemoryRegions)?;
        }

        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MemoryRegion {
    /// Тип региона.
    pub tag: RegionTag,
    /// Страницы региона.
    pub range: MemoryRange<PageAlignedAddress>,
    /// Атрибуты памяти.
    pub flags: Aarch64MemFlags,
}

impl MemoryRegion {
    pub(crate) fn enclosing(
        tag: RegionTag,
        bytes: &MemoryRange<PhysicalAddress>,
        flags: Aarch64MemFlags,
    ) -> Option<Self> {
        Some(Self {
            tag,
            range: MemoryRange::enclosing(bytes)?,
            flags,
        })
    }

    pub(crate) fn virtual_start(&self, higher_half_base: usize) -> PageAlignedVirtualAddress {
        // База higher-half и start выровнены по странице, сумма тоже.
        debug_assert!(higher_half_base.is_multiple_of(PageAlignedVirtualAddress::ALIGNMENT));
        PageAlignedVirtualAddress::aligned_down(VirtualAddress::new(
            higher_half_base + self.range.start().as_usize(),
        ))
    }

    pub(crate) fn is_heap(&self) -> bool {
        self.tag == RegionTag::Heap
    }
}
