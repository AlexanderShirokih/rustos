//! VA-полосы, которые kernel-тесты занимают в своих user-AS.
//!
//! Полоса принадлежит одному тесту. Активный AS одного теста не транслирует
//! адреса другого, и TLB-запись, сохранившаяся через переключение, остаётся его
//! собственной. Непересечение полос удерживает тест ниже.

use core::num::NonZeroUsize;

use hal_aarch64_paging::level::{L1, L2, Level};
use io::MemoryRange;
use memory::virtual_address::PageAlignedVirtualAddress;

const MIB: usize = 1 << 20;
const L2_BLOCK_SIZE: usize = 1usize << L2::SHIFT;
const L1_BLOCK_SIZE: usize = 1usize << L1::SHIFT;

pub(super) fn page_flags() -> MemoryRange<PageAlignedVirtualAddress> {
    window(0x5200_0000, MIB)
}

pub(super) fn asid() -> MemoryRange<PageAlignedVirtualAddress> {
    window(0x5400_0000, MIB)
}

pub(super) fn lower_half_walk() -> MemoryRange<PageAlignedVirtualAddress> {
    window(0x5600_0000, MIB)
}

pub(super) fn unmap() -> MemoryRange<PageAlignedVirtualAddress> {
    window(0x6000_0000, 8 * MIB)
}

pub(super) fn unmap_l2_block() -> MemoryRange<PageAlignedVirtualAddress> {
    window(0x7000_0000, L2_BLOCK_SIZE)
}

pub(super) fn unmap_l1_block() -> MemoryRange<PageAlignedVirtualAddress> {
    window(0x8000_0000, L1_BLOCK_SIZE)
}

pub(super) fn unmap_partial_block() -> MemoryRange<PageAlignedVirtualAddress> {
    window(0xC000_0000, L2_BLOCK_SIZE)
}

fn window(start: usize, size: usize) -> MemoryRange<PageAlignedVirtualAddress> {
    MemoryRange::new(
        PageAlignedVirtualAddress::from_usize(start).expect("probe window start is page-aligned"),
        NonZeroUsize::new(size).expect("probe window is non-empty"),
    )
    .expect("probe window end is representable")
}

#[test_harness::test]
fn probe_windows_are_disjoint() {
    let windows = [
        page_flags(),
        asid(),
        lower_half_walk(),
        unmap(),
        unmap_l2_block(),
        unmap_l1_block(),
        unmap_partial_block(),
    ];

    for (index, window) in windows.iter().enumerate() {
        for other in windows.iter().skip(index + 1) {
            test_harness::check!(!window.overlaps(other));
        }
    }
}
