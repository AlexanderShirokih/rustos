//! Построение раскладки памяти из DeviceTree.

use fdt::{
    devicetree::DeviceTree,
    devicetreeext::{find_ram_regions, reserved_memory_ranges},
};
use hal_aarch64_paging::{
    mem_flags::Aarch64MemFlags,
    preset::{KernelData, KernelRoData, KernelText},
};
use io::MemoryRange;
use memory::physical_address::PhysicalAddress;

use crate::memory::layout::{MemoryLayout, MemoryRegion, RegionTag, TooManyMemoryRegions};

unsafe extern "C" {
    static _text_start: u8;
    static _text_end: u8;

    static _rodata_start: u8;
    static _rodata_end: u8;

    static _rw_start: u8;
    static _rw_end: u8;
}

pub(crate) struct MemoryLayoutBuildError;

impl From<TooManyMemoryRegions> for MemoryLayoutBuildError {
    fn from(_: TooManyMemoryRegions) -> Self {
        Self
    }
}

pub(crate) fn build_memory_layout(
    dt: &DeviceTree,
    userland_blob: Option<MemoryRange<PhysicalAddress>>,
) -> Result<MemoryLayout, MemoryLayoutBuildError> {
    let mut layout = MemoryLayout::new();

    let ram_regions = find_ram_regions(dt).ok_or(MemoryLayoutBuildError)?;

    for ram in ram_regions.map(MemoryRange::cast) {
        add(&mut layout, RegionTag::Heap, &ram, KernelData::flags())?;
    }

    // Device tree, userland blob (initrd) и блок резервирования памяти из FDT.
    let read_only = dt
        .memory_range()
        .map(MemoryRange::cast)
        .into_iter()
        .chain(userland_blob)
        .chain(
            dt.memory_reservations()
                .map(|reservation| reservation.range.cast()),
        );
    for reserved in read_only {
        add(
            &mut layout,
            RegionTag::Other,
            &reserved,
            KernelRoData::flags(),
        )?;
    }

    // Статические reg-диапазоны под /reserved-memory.
    let reserved_memory = reserved_memory_ranges(dt)
        .into_iter()
        .flatten()
        .map(|reserved| {
            let tag = if reserved.no_map {
                RegionTag::Unmapped
            } else {
                RegionTag::Other
            };

            (tag, reserved.range.cast())
        });
    for (tag, reserved) in reserved_memory {
        add(&mut layout, tag, &reserved, KernelRoData::flags())?;
    }

    // SAFETY: `build_memory_layout` вызывается только из pre-MMU фазы, где
    // значение символа линкера равно физическому адресу секции.
    let sections = unsafe {
        [
            (
                link_time_bytes(&_text_start, &_text_end),
                KernelText::flags(),
            ),
            (link_time_bytes(&_rw_start, &_rw_end), KernelData::flags()),
            (
                link_time_bytes(&_rodata_start, &_rodata_end),
                KernelRoData::flags(),
            ),
        ]
    };

    for (range, flags) in sections
        .into_iter()
        .filter_map(|(range, flags)| Some((range?, flags)))
    {
        add(&mut layout, RegionTag::Kernel, &range, flags)?;
    }

    Ok(layout)
}

fn add(
    layout: &mut MemoryLayout,
    tag: RegionTag,
    bytes: &MemoryRange<PhysicalAddress>,
    flags: Aarch64MemFlags,
) -> Result<(), TooManyMemoryRegions> {
    match MemoryRegion::enclosing(tag, bytes, flags) {
        Some(region) => layout.add(region),
        None => Ok(()),
    }
}

// SAFETY: вызывающий обязан находиться в pre-MMU фазе. Только там PC, а с ним и значение
// символа, совпадает с физическим адресом секции.
unsafe fn link_time_bytes(start: &u8, end: &u8) -> Option<MemoryRange<PhysicalAddress>> {
    MemoryRange::from_bounds(
        PhysicalAddress::new(core::ptr::from_ref::<u8>(start) as usize),
        PhysicalAddress::new(core::ptr::from_ref::<u8>(end) as usize),
    )
}
