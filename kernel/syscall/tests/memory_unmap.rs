//! `MemoryUnmap` и замена по адресу на маппере хоста: отказы по ABI, возврат бюджета и отзыв
//! частей маппинга.

#![allow(clippy::unwrap_used)]
#![allow(clippy::expect_used)]

mod common;

use core::num::NonZeroUsize;
use std::sync::Arc;

use capability::{Capability, HandleId, HandleTable, Resource};
use io::MemoryRange;
use kbase::{LockCell, MutexCell};
use memory::{
    AccessMask, FrameBitmap, MemoryRegion, UserVmAllocator, UserVmEntry,
    frame_allocator::PhysicalFrameAllocator, memory_mapper::MemoryMapper,
    physical_address::PageAlignedAddress, testing::PageMapper, virtual_address::VirtualAddress,
};
use syscall::{MEMORY_MAP_AT, MEMORY_MAP_REPLACE, UserMemFlags};
use syscall_kernel::{SyscallError, SyscallOp};

use crate::common::{dispatch, err, reserve, runtimes, test_lock, user_vm_allocator};

const PAGE: usize = memory::PAGE_SIZE.get();
const FRAMES: usize = 64;

struct Env {
    mapper: Arc<PageMapper>,
    fa: &'static PhysicalFrameAllocator<MutexCell<FrameBitmap>>,
    allocator: Arc<MutexCell<UserVmAllocator>>,
    table: Arc<MutexCell<HandleTable>>,
    resource_h: u64,
    resource: Arc<Resource>,
}

fn setup() -> Env {
    let (kernel, stub) = runtimes();
    let mapper = Arc::new(PageMapper::new());
    let allocator = user_vm_allocator();
    stub.set_user_vm(mapper.clone(), allocator.clone());

    let frames = MemoryRange::new(
        PageAlignedAddress::from_usize(0).unwrap(),
        NonZeroUsize::new(FRAMES * PAGE).unwrap(),
    )
    .unwrap();
    let fa: &'static PhysicalFrameAllocator<MutexCell<FrameBitmap>> = Box::leak(Box::new(
        PhysicalFrameAllocator::new([frames].into_iter()).unwrap(),
    ));
    stub.set_frame_allocator(fa);

    let table = Arc::new(MutexCell::new(HandleTable::with_capacity(8)));
    kernel.set_handle_table(table.clone());

    let resource = Resource::new(AccessMask::RW, 1024);
    let id = table
        .with_lock(|tbl| tbl.insert(Capability::new_with_default_rights(resource.clone())))
        .expect("insert resource");

    Env {
        mapper,
        fa,
        allocator,
        table,
        resource_h: u64::from(id.raw().get()),
        resource,
    }
}

fn ok(result: Result<u64, i64>) -> usize {
    usize::try_from(result.expect("syscall succeeds")).unwrap()
}

fn allocate(env: &Env, pages: usize, flags: u64, va: usize) -> Result<u64, i64> {
    dispatch(
        SyscallOp::MemoryAllocate,
        [
            env.resource_h,
            (pages * PAGE) as u64,
            UserMemFlags::ReadWrite.raw() | flags,
            va as u64,
            0,
            0,
        ],
    )
}

fn map(handle: HandleId, pages: usize, flags: u64, va: usize) -> Result<u64, i64> {
    dispatch(
        SyscallOp::MemoryMap,
        [
            u64::from(handle.raw().get()),
            (pages * PAGE) as u64,
            UserMemFlags::ReadWrite.raw() | flags,
            va as u64,
            0,
            0,
        ],
    )
}

fn unmap(va: usize, pages: usize) -> Result<u64, i64> {
    dispatch(
        SyscallOp::MemoryUnmap,
        [va as u64, (pages * PAGE) as u64, 0, 0, 0, 0],
    )
}

fn free(va: usize, pages: usize) -> Result<u64, i64> {
    dispatch(
        SyscallOp::MemoryFree,
        [va as u64, (pages * PAGE) as u64, 0, 0, 0, 0],
    )
}

fn write_page(env: &Env, va: usize, byte: u8) {
    env.mapper
        .copy_user_out(VirtualAddress::new(va), &[byte])
        .unwrap();
}

fn read_page(env: &Env, va: usize) -> u8 {
    let mut byte = [0];
    env.mapper
        .copy_user_in(VirtualAddress::new(va), &mut byte)
        .unwrap();

    byte[0]
}

#[test]
fn budget_returns_with_the_last_part() {
    let _g = test_lock();
    let env = setup();
    let budget_before = env.resource.remaining_budget();
    let base = ok(allocate(&env, 4, 0, 0));

    unmap(base + PAGE, 2).unwrap();
    free(base, 1).unwrap();
    assert_eq!(env.resource.remaining_budget(), budget_before - 4);
    free(base + 3 * PAGE, 1).unwrap();

    assert_eq!(env.resource.remaining_budget(), budget_before);
}

#[test]
fn unmap_refuses_free_page_split_physical_mapping_and_bad_range() {
    let _g = test_lock();
    let env = setup();
    let base = ok(allocate(&env, 2, 0, 0));
    let region = Arc::new(MemoryRegion::create_physical_normal(
        common::pa_range(0x8000_0000, 2 * PAGE),
        AccessMask::RW,
    ));
    let handle = env
        .table
        .with_lock(|tbl| tbl.insert(Capability::new_with_default_rights(region)))
        .unwrap();
    let physical = ok(map(handle, 2, 0, 0));

    assert_eq!(unmap(physical, 3), err(SyscallError::NotFound));
    assert_eq!(
        unmap(physical + PAGE, 1),
        err(SyscallError::InvalidArgument)
    );
    assert_eq!(unmap(base + 1, 1), err(SyscallError::InvalidArgument));
    assert_eq!(
        dispatch(SyscallOp::MemoryUnmap, [base as u64, 0, 0, 0, 0, 0]),
        err(SyscallError::InvalidArgument)
    );
    for op in [SyscallOp::MemoryUnmap, SyscallOp::MemoryFree] {
        assert_eq!(
            dispatch(op, [base as u64, (PAGE + 1) as u64, 0, 0, 0, 0]),
            err(SyscallError::InvalidArgument)
        );
    }
    assert!(env.mapper.unmaps().is_empty());
    assert_eq!(unmap(physical, 2), Ok(0));
}

#[test]
fn revocation_after_split_revokes_every_part() {
    let _g = test_lock();
    let env = setup();
    let region = Arc::new(
        MemoryRegion::create_virtual(env.fa, NonZeroUsize::new(3).unwrap(), AccessMask::RW)
            .unwrap()
            .zero(env.mapper.as_ref()),
    );
    let handle = env
        .table
        .with_lock(|tbl| tbl.insert(Capability::new_with_default_rights(region)))
        .unwrap();
    let base = ok(map(handle, 3, 0, 0));
    unmap(base + PAGE, 1).unwrap();

    env.table
        .with_lock(|tbl| tbl.remove(handle))
        .unwrap()
        .release();

    for part in [base, base + 2 * PAGE] {
        assert_eq!(
            dispatch(
                SyscallOp::MemoryRemap,
                [
                    part as u64,
                    PAGE as u64,
                    UserMemFlags::ReadOnly.raw(),
                    0,
                    0,
                    0
                ],
            ),
            err(SyscallError::Revoked)
        );
    }
}

#[test]
fn replace_swaps_segment_for_zeroed_pages_and_returns_old_budget() {
    let _g = test_lock();
    let env = setup();
    let budget_before = env.resource.remaining_budget();
    let span = ok(reserve(0, 4 * PAGE));
    ok(allocate(&env, 4, MEMORY_MAP_AT, span));
    write_page(&env, span + PAGE, 0x5A);

    assert_eq!(
        allocate(&env, 2, MEMORY_MAP_AT | MEMORY_MAP_REPLACE, span + PAGE),
        Ok((span + PAGE) as u64)
    );

    assert_eq!(read_page(&env, span + PAGE), 0);
    unmap(span, 1).unwrap();
    unmap(span + 3 * PAGE, 1).unwrap();
    assert_eq!(env.resource.remaining_budget(), budget_before - 2);
    free(span + PAGE, 2).unwrap();
    assert_eq!(env.resource.remaining_budget(), budget_before);
    assert_eq!(free(span, 4), Ok(0));
}

// Отказ `OutOfMappings` при проверке места после снятия терял старый маппинг и обнулял кадры
// нового региона.
#[test]
fn replace_without_room_keeps_old_mapping_and_budget() {
    let _g = test_lock();
    let env = setup();
    let base = ok(allocate(&env, 3, 0, 0));
    write_page(&env, base + PAGE, 0x77);
    let budget_before = env.resource.remaining_budget();
    let zeroed_before = env.mapper.zeroed_frames().len();
    let size = NonZeroUsize::new(PAGE).unwrap();
    let fillers: Vec<_> = env.allocator.with_lock(|alloc| {
        core::iter::from_fn(|| {
            alloc
                .allocate(size, UserVmEntry::Reserve)
                .ok()
                .map(|range| range.range())
        })
        .collect()
    });

    assert_eq!(
        allocate(&env, 1, MEMORY_MAP_AT | MEMORY_MAP_REPLACE, base + PAGE),
        err(SyscallError::OutOfMappings)
    );

    assert_eq!(read_page(&env, base + PAGE), 0x77);
    assert_eq!(env.resource.remaining_budget(), budget_before);
    assert_eq!(env.mapper.zeroed_frames().len(), zeroed_before);
    assert!(env.mapper.unmaps().is_empty());
    env.allocator.with_lock(|alloc| {
        for filler in fillers {
            alloc.free(filler).unwrap();
        }
    });
}
