#![allow(clippy::unwrap_used)]

mod common;

use std::sync::Arc;

use common::{make_range, nz};
use kbase::{LockCell, MutexCell};
use memory::{
    AccessMask, FrameBitmap, MemFlags, MemoryRegion, UnmapRangeError,
    frame_allocator::PhysicalFrameAllocator,
    memory_mapper::MemoryMapper,
    physical_address::PageAlignedAddress,
    range_allocator::RangeError,
    testing::{PageMapper, UnmapCall},
    user_vm_allocator::{MappingBacking, MappingTag, UserVmAllocator, UserVmEntry},
    user_vm_context::UserVmContext,
    virtual_address::{PageAlignedVirtualAddress, VirtualAddress},
};

const PAGE: usize = memory::PAGE_SIZE.get();
const ARENA: usize = 0x4000_0000;
const REGION_PA: usize = 0x8000_0000;

fn region() -> Arc<MemoryRegion> {
    Arc::new(MemoryRegion::create_physical_device(
        PageAlignedAddress::from_usize(REGION_PA).unwrap(),
        nz(PAGE),
        AccessMask::RW,
    ))
}

fn tag_of(region: &Arc<MemoryRegion>) -> MappingTag {
    MappingTag {
        backing: Some(MappingBacking {
            region: region.clone(),
            revocation: None,
        }),
        grant: AccessMask::RW,
    }
}

fn mapping_tag() -> MappingTag {
    tag_of(&region())
}

fn page_va(page: usize) -> PageAlignedVirtualAddress {
    PageAlignedVirtualAddress::from_usize(ARENA + page * PAGE).unwrap()
}

fn map_page(mapper: &PageMapper, base: PageAlignedVirtualAddress) {
    mapper
        .map_exact(
            base,
            PageAlignedAddress::from_usize(REGION_PA).unwrap(),
            PAGE,
            MemFlags::user_rw(),
        )
        .unwrap();
}

fn setup() -> (UserVmContext, Arc<PageMapper>, PageAlignedVirtualAddress) {
    let mapper = Arc::new(PageMapper::new());
    let mut alloc = UserVmAllocator::new(page_va(0), VirtualAddress::new(ARENA + 16 * PAGE));
    let base = alloc
        .allocate(nz(PAGE), UserVmEntry::mapping(mapping_tag()))
        .unwrap()
        .base();
    map_page(&mapper, base);
    let ctx = UserVmContext::new(mapper.clone(), Arc::new(MutexCell::new(alloc)));
    (ctx, mapper, base)
}

fn setup_reserve_4_to_8_with_mapping_at_5()
-> (UserVmContext, Arc<PageMapper>, PageAlignedVirtualAddress) {
    let (ctx, mapper, _) = setup();
    let base = page_va(5);
    ctx.allocator().with_lock(|allocator| {
        allocator
            .allocate_at(page_va(4), nz(4 * PAGE), UserVmEntry::Reserve)
            .unwrap();
        allocator
            .split(
                base,
                nz(PAGE),
                UserVmEntry::Mapping {
                    tag: mapping_tag(),
                    in_reserve: true,
                },
            )
            .unwrap();
    });
    map_page(&mapper, base);
    (ctx, mapper, base)
}

fn reserves_as_page_pages(ctx: &UserVmContext) -> Vec<(usize, usize)> {
    ctx.allocator().with_lock(|allocator| {
        allocator
            .allocated()
            .iter()
            .filter(|range| range.tag().is_reserve())
            .map(|range| {
                (
                    (range.base().as_usize() - ARENA) / PAGE,
                    range.pages().get(),
                )
            })
            .collect()
    })
}

#[test]
fn unmap_range_unmaps_and_frees() {
    let (ctx, mapper, base) = setup();
    ctx.unmap_range(base, nz(PAGE), |_| true);

    assert_eq!(
        mapper.unmaps(),
        [UnmapCall {
            va: base.as_usize(),
            size: PAGE
        }]
    );
    ctx.allocator()
        .with_lock(|a| assert!(a.lookup(base, nz(PAGE)).is_err()));
}

#[test]
fn unmap_range_is_idempotent() {
    let (ctx, mapper, base) = setup();
    ctx.unmap_range(base, nz(PAGE), |_| true);
    ctx.unmap_range(base, nz(PAGE), |_| true);

    assert_eq!(mapper.unmaps().len(), 1);
}

#[test]
fn drain_releases_mappings_while_an_allocator_clone_survives() {
    let (ctx, mapper, base) = setup();
    let allocator = ctx.allocator().clone();

    ctx.drain();
    drop(ctx);

    assert_eq!(
        mapper.unmaps(),
        [UnmapCall {
            va: base.as_usize(),
            size: PAGE
        }]
    );
    allocator.with_lock(|a| assert_eq!(a.live_count(), 0));
}

#[test]
fn revocation_reserves_va_without_retaining_the_region() {
    let (ctx, mapper, base) = setup();
    let held_region = ctx.allocator().with_lock(|allocator| {
        Arc::downgrade(
            allocator
                .lookup(base, nz(PAGE))
                .unwrap()
                .tag()
                .as_mapping()
                .unwrap()
                .backing
                .as_ref()
                .map(|backing| &backing.region)
                .unwrap(),
        )
    });
    ctx.revoke_range(base, nz(PAGE), |_| true);
    assert!(held_region.upgrade().is_none());
    ctx.allocator().with_lock(|allocator| {
        let revoked = allocator.lookup(base, nz(PAGE)).unwrap();
        assert!(revoked.tag().as_mapping().unwrap().backing.is_none());
        let next = allocator
            .allocate(nz(PAGE), UserVmEntry::mapping(mapping_tag()))
            .unwrap();
        assert_ne!(next.base(), base);
    });
    ctx.unmap_range(base, nz(PAGE), |_| true);
    ctx.allocator()
        .with_lock(|allocator| assert!(allocator.lookup(base, nz(PAGE)).is_err()));
    assert_eq!(mapper.unmaps().len(), 1);
}

#[test]
fn unmap_range_returns_reserve_mapping_to_reserve() {
    let (ctx, mapper, base) = setup_reserve_4_to_8_with_mapping_at_5();
    assert_eq!(reserves_as_page_pages(&ctx), [(4, 1), (6, 2)]);

    ctx.unmap_range(base, nz(PAGE), |_| true);

    assert_eq!(reserves_as_page_pages(&ctx), [(4, 4)]);
    assert!(
        mapper
            .unmaps()
            .iter()
            .any(|call| call.va == base.as_usize())
    );
}

#[test]
fn unmap_range_returns_revoked_reserve_mapping_to_reserve() {
    let (ctx, _mapper, base) = setup_reserve_4_to_8_with_mapping_at_5();
    ctx.revoke_range(base, nz(PAGE), |_| true);
    ctx.allocator().with_lock(|allocator| {
        let revoked = allocator.lookup(base, nz(PAGE)).unwrap().tag();
        assert!(matches!(
            revoked,
            UserVmEntry::Mapping {
                tag: MappingTag { backing: None, .. },
                in_reserve: true,
            }
        ));
    });

    ctx.unmap_range(base, nz(PAGE), |_| true);

    assert_eq!(reserves_as_page_pages(&ctx), [(4, 4)]);
}

#[test]
fn free_range_releases_reserve_subrange_to_arena() {
    let (ctx, _mapper, base) = setup_reserve_4_to_8_with_mapping_at_5();
    assert_eq!(
        ctx.free_range(page_va(5), nz(2 * PAGE)),
        Err(RangeError::NotFound)
    );

    ctx.free_range(page_va(7), nz(PAGE)).unwrap();
    ctx.free_range(base, nz(PAGE)).unwrap();
    assert_eq!(reserves_as_page_pages(&ctx), [(4, 3)]);
    ctx.free_range(page_va(4), nz(3 * PAGE)).unwrap();

    assert!(reserves_as_page_pages(&ctx).is_empty());
    ctx.allocator().with_lock(|allocator| {
        allocator
            .allocate_at(page_va(4), nz(4 * PAGE), UserVmEntry::Reserve)
            .unwrap();
    });
}

#[test]
fn drain_releases_reserve_with_mapping_inside() {
    let (ctx, mapper, base) = setup_reserve_4_to_8_with_mapping_at_5();

    ctx.drain();

    ctx.allocator()
        .with_lock(|allocator| assert_eq!(allocator.live_count(), 0));
    assert!(
        mapper
            .unmaps()
            .iter()
            .any(|call| call.va == base.as_usize())
    );
}

#[test]
fn unmap_range_skips_reserve_and_foreign_mapping() {
    let (ctx, _mapper, base) = setup_reserve_4_to_8_with_mapping_at_5();

    ctx.unmap_range(base, nz(PAGE), |_| false);
    ctx.unmap_range(page_va(4), nz(PAGE), |_| true);

    assert_eq!(reserves_as_page_pages(&ctx), [(4, 1), (6, 2)]);
    ctx.allocator()
        .with_lock(|allocator| assert!(allocator.lookup(base, nz(PAGE)).is_ok()));
}

#[test]
fn install_range_returns_reserve_range_on_install_failure() {
    let (ctx, _mapper, _) = setup_reserve_4_to_8_with_mapping_at_5();
    let place = |allocator: &mut UserVmAllocator| {
        let entry = UserVmEntry::Mapping {
            tag: mapping_tag(),
            in_reserve: true,
        };

        allocator
            .split(page_va(6), nz(PAGE), entry)
            .map(|range| range.base())
    };

    let failed = ctx.install_range(nz(PAGE), place, |_, _| Err(RangeError::NotFound));
    assert_eq!(failed, Err(RangeError::NotFound));
    assert_eq!(reserves_as_page_pages(&ctx), [(4, 1), (6, 2)]);

    let installed = ctx.install_range(nz(PAGE), place, |_, _| Ok(()));
    assert_eq!(installed, Ok(page_va(6)));
    assert_eq!(reserves_as_page_pages(&ctx), [(4, 1), (7, 1)]);
}

fn virtual_region(pages: usize) -> Arc<MemoryRegion> {
    let fa: &'static PhysicalFrameAllocator<MutexCell<FrameBitmap>> = Box::leak(Box::new(
        PhysicalFrameAllocator::new([make_range(0, 16)].into_iter()).unwrap(),
    ));
    let region = MemoryRegion::create_virtual(fa, nz(pages), AccessMask::RW)
        .unwrap()
        .zero(&PageMapper::new());

    Arc::new(region)
}

fn backed_by(region: &Arc<MemoryRegion>) -> impl Fn(&MappingTag) -> bool + '_ {
    |tag| {
        tag.backing
            .as_ref()
            .is_some_and(|backing| Arc::ptr_eq(&backing.region, region))
    }
}

fn setup_split_virtual_mapping() -> (UserVmContext, Arc<PageMapper>, Arc<MemoryRegion>) {
    let (ctx, mapper, _) = setup();
    let region = virtual_region(4);
    let base = ctx.allocator().with_lock(|allocator| {
        allocator
            .allocate_at(
                page_va(1),
                nz(4 * PAGE),
                UserVmEntry::mapping(tag_of(&region)),
            )
            .unwrap()
            .base()
    });
    region
        .install(mapper.as_ref(), base, MemFlags::user_rw())
        .unwrap();

    ctx.unmap_to_reserve(page_va(2), nz(2 * PAGE)).unwrap();

    (ctx, mapper, region)
}

fn layout(ctx: &UserVmContext) -> Vec<(usize, usize, &'static str)> {
    ctx.allocator().with_lock(|allocator| {
        allocator
            .allocated()
            .iter()
            .map(|range| {
                let kind = match range.tag() {
                    UserVmEntry::Reserve => "reserve",
                    UserVmEntry::Mapping { tag, .. } if tag.backing.is_none() => "revoked",
                    UserVmEntry::Mapping { .. } => "mapping",
                    UserVmEntry::IpcBuffer(_) => "ipc buffer",
                };
                (
                    (range.base().as_usize() - ARENA) / PAGE,
                    range.pages().get(),
                    kind,
                )
            })
            .collect()
    })
}

#[test]
fn unmap_to_reserve_leaves_two_parts_sharing_the_region() {
    let (ctx, mapper, region) = setup_split_virtual_mapping();

    assert_eq!(
        layout(&ctx),
        [
            (0, 1, "mapping"),
            (1, 1, "mapping"),
            (2, 2, "reserve"),
            (4, 1, "mapping")
        ]
    );
    assert_eq!(
        mapper.unmaps(),
        [UnmapCall {
            va: page_va(2).as_usize(),
            size: 2 * PAGE
        }]
    );
    ctx.allocator().with_lock(|allocator| {
        for page in [1, 4] {
            let part = allocator.lookup(page_va(page), nz(PAGE)).unwrap();
            assert!(backed_by(&region)(part.tag().as_mapping().unwrap()));
        }
    });
    assert_eq!(Arc::strong_count(&region), 3);
}

#[test]
fn revocation_after_split_unmaps_every_part_and_spares_the_hole() {
    let (ctx, mapper, region) = setup_split_virtual_mapping();
    let hole = virtual_region(1);
    ctx.allocator().with_lock(|allocator| {
        let entry = UserVmEntry::Mapping {
            tag: tag_of(&hole),
            in_reserve: true,
        };
        allocator.split(page_va(2), nz(PAGE), entry).unwrap();
    });
    hole.install(mapper.as_ref(), page_va(2), MemFlags::user_rw())
        .unwrap();

    ctx.revoke_range(page_va(1), nz(4 * PAGE), backed_by(&region));

    assert_eq!(
        layout(&ctx),
        [
            (0, 1, "mapping"),
            (1, 1, "revoked"),
            (2, 1, "mapping"),
            (3, 1, "reserve"),
            (4, 1, "revoked")
        ]
    );
    assert_eq!(Arc::strong_count(&region), 1);
}

#[test]
fn unmap_range_after_split_releases_every_part() {
    let (ctx, _mapper, region) = setup_split_virtual_mapping();

    ctx.unmap_range(page_va(1), nz(4 * PAGE), backed_by(&region));

    assert_eq!(layout(&ctx), [(0, 1, "mapping"), (2, 2, "reserve")]);
    assert_eq!(Arc::strong_count(&region), 1);
}

#[test]
fn unmap_to_reserve_refuses_to_split_live_physical_mapping() {
    let (ctx, mapper, base) = setup();
    ctx.allocator().with_lock(|allocator| {
        allocator
            .allocate_at(page_va(1), nz(PAGE), UserVmEntry::Reserve)
            .unwrap();
    });

    assert_eq!(
        ctx.unmap_to_reserve(page_va(1), nz(2 * PAGE)),
        Err(UnmapRangeError::Range(RangeError::NotFound))
    );
    assert_eq!(
        ctx.unmap_to_reserve(page_va(0), nz(3 * PAGE)),
        Err(UnmapRangeError::Range(RangeError::NotFound))
    );
    let physical = Arc::new(MemoryRegion::create_physical_device(
        PageAlignedAddress::from_usize(REGION_PA).unwrap(),
        nz(2 * PAGE),
        AccessMask::RW,
    ));
    ctx.allocator().with_lock(|allocator| {
        allocator
            .allocate_at(
                page_va(2),
                nz(2 * PAGE),
                UserVmEntry::mapping(tag_of(&physical)),
            )
            .unwrap();
    });
    assert_eq!(
        ctx.unmap_to_reserve(page_va(1), nz(2 * PAGE)),
        Err(UnmapRangeError::SplitsBlockMapping)
    );
    assert!(mapper.unmaps().is_empty());

    ctx.revoke_range(page_va(2), nz(2 * PAGE), |_| true);
    ctx.unmap_to_reserve(page_va(1), nz(2 * PAGE)).unwrap();
    ctx.unmap_to_reserve(base, nz(PAGE)).unwrap();
    assert_eq!(layout(&ctx), [(0, 3, "reserve"), (3, 1, "revoked")]);
}

#[test]
fn ipc_buffer_survives_process_calls_until_unmap_ipc_buffer() {
    let (ctx, mapper, _) = setup();
    let buffer = region();
    let held = Arc::downgrade(&buffer);
    let base = ctx.allocator().with_lock(|allocator| {
        allocator
            .allocate(nz(PAGE), UserVmEntry::IpcBuffer(buffer))
            .unwrap()
            .base()
    });
    map_page(&mapper, base);
    assert_eq!(base, page_va(1));

    let refused = Err(UnmapRangeError::Range(RangeError::NotFound));
    assert_eq!(ctx.free_range(base, nz(PAGE)), Err(RangeError::NotFound));
    assert_eq!(ctx.unmap_to_reserve(page_va(0), nz(2 * PAGE)), refused);
    assert_eq!(
        ctx.allocator()
            .with_lock(|allocator| UserVmContext::check_replace(allocator, base, nz(PAGE))),
        refused
    );
    ctx.unmap_range(base, nz(PAGE), |_| true);
    ctx.revoke_range(base, nz(PAGE), |_| true);
    assert!(mapper.unmaps().is_empty());
    assert!(held.upgrade().is_some());

    ctx.unmap_ipc_buffer(base, nz(PAGE));
    assert!(held.upgrade().is_none());
    assert_eq!(
        mapper.unmaps(),
        [UnmapCall {
            va: base.as_usize(),
            size: PAGE
        }]
    );
    ctx.allocator()
        .with_lock(|allocator| assert!(allocator.lookup(base, nz(PAGE)).is_err()));
}

#[test]
fn unmap_ipc_buffer_skips_mapping_at_the_same_base() {
    let (ctx, mapper, base) = setup();

    ctx.unmap_ipc_buffer(base, nz(PAGE));

    assert!(mapper.unmaps().is_empty());
    ctx.allocator()
        .with_lock(|allocator| assert!(allocator.lookup(base, nz(PAGE)).is_ok()));
}
