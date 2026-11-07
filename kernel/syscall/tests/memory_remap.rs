//! `MemoryRemap` части маппинга на маппере хоста меняет права только страниц диапазона и
//! оставляет маппинг одной записью.

#![allow(clippy::unwrap_used)]
#![allow(clippy::expect_used)]

mod common;

use core::num::NonZeroUsize;
use std::sync::Arc;

use capability::{Capability, HandleTable};
use kbase::{LockCell, MutexCell};
use memory::{
    AccessMask, MemoryRegion,
    memory_mapper::{MemoryMapper, UserCopyError},
    physical_address::PageAlignedAddress,
    testing::{PageMapper, UnmapCall},
    virtual_address::VirtualAddress,
};
use syscall::{RemapFlags, UserMemFlags};
use syscall_kernel::{SyscallError, SyscallOp};

use crate::common::{dispatch, runtimes, test_lock, user_vm_allocator};

const PAGE: usize = memory::PAGE_SIZE.get();
const MAPPING_PAGES: usize = 3;

fn map_three_pages() -> (Arc<PageMapper>, usize) {
    let (kernel, stub) = runtimes();
    let mapper = Arc::new(PageMapper::new());
    stub.set_user_vm(mapper.clone(), user_vm_allocator());
    let table = Arc::new(MutexCell::new(HandleTable::with_capacity(8)));
    kernel.set_handle_table(table.clone());

    let region = Arc::new(MemoryRegion::create_physical_normal(
        PageAlignedAddress::from_usize(0x8000_0000).unwrap(),
        NonZeroUsize::new(MAPPING_PAGES * PAGE).unwrap(),
        AccessMask::RW,
    ));
    let handle = table
        .with_lock(|tbl| tbl.insert(Capability::new_with_default_rights(region)))
        .expect("insert region");
    let base = dispatch(
        SyscallOp::MemoryMap,
        [
            u64::from(handle.raw().get()),
            (MAPPING_PAGES * PAGE) as u64,
            UserMemFlags::ReadWrite.raw(),
            0,
            0,
            0,
        ],
    )
    .expect("map region");

    (mapper, usize::try_from(base).unwrap())
}

fn remap(va: usize, size: usize, flags: impl Into<RemapFlags>) -> Result<u64, i64> {
    dispatch(
        SyscallOp::MemoryRemap,
        [va as u64, size as u64, flags.into().raw(), 0, 0, 0],
    )
}

fn write(mapper: &PageMapper, va: usize, bytes: &[u8]) -> Result<(), UserCopyError> {
    mapper.copy_user_out(VirtualAddress::new(va), bytes)
}

#[test]
fn remap_of_middle_page_keeps_mapping_whole() {
    let _g = test_lock();
    let (mapper, base) = map_three_pages();

    remap(base + PAGE, PAGE, UserMemFlags::ReadOnly).expect("remap middle page");

    assert_eq!(write(&mapper, base, &[1]), Ok(()));
    assert_eq!(
        write(&mapper, base + PAGE, &[1]),
        Err(UserCopyError::AccessDenied)
    );
    assert_eq!(write(&mapper, base + 2 * PAGE, &[1]), Ok(()));
    assert_eq!(
        remap(base + 2 * PAGE, 2 * PAGE, UserMemFlags::ReadOnly),
        Err(SyscallError::NotFound.as_return_value())
    );

    dispatch(
        SyscallOp::MemoryFree,
        [base as u64, (MAPPING_PAGES * PAGE) as u64, 0, 0, 0, 0],
    )
    .expect("free whole mapping");
    assert_eq!(
        mapper.unmaps(),
        [UnmapCall {
            va: base,
            size: MAPPING_PAGES * PAGE,
        }]
    );
}

#[test]
fn no_access_page_keeps_its_bytes() {
    let _g = test_lock();
    let (mapper, base) = map_three_pages();
    let page = base + 2 * PAGE;
    write(&mapper, page, b"kept").unwrap();

    remap(page, PAGE, RemapFlags::NoAccess).expect("remap to no access");
    let mut bytes = [0u8; 4];
    assert_eq!(
        mapper.copy_user_in(VirtualAddress::new(page), &mut bytes),
        Err(UserCopyError::AccessDenied)
    );

    remap(page, PAGE, UserMemFlags::ReadWrite).expect("remap back to read-write");
    mapper
        .copy_user_in(VirtualAddress::new(page), &mut bytes)
        .unwrap();
    assert_eq!(&bytes, b"kept");

    assert_eq!(
        dispatch(
            SyscallOp::MemoryAllocate,
            [1, PAGE as u64, RemapFlags::NoAccess.raw(), 0, 0, 0],
        ),
        Err(SyscallError::InvalidArgument.as_return_value())
    );
}
