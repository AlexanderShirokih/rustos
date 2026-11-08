//! `MemoryReserve` на маппере хоста не создаёт записей таблиц страниц и отказывает по ABI.

#![allow(clippy::unwrap_used)]

mod common;

use core::num::NonZeroUsize;
use std::sync::Arc;

use kbase::LockCell;
use memory::{UserVmEntry, testing::PageMapper};
use syscall_kernel::SyscallError;

use crate::common::{USER_VM_ARENA_END, err, reserve, runtimes, test_lock, user_vm_allocator};

const PAGE: usize = memory::PAGE_SIZE.get();

#[test]
fn reserve_takes_va_without_page_table_entries() {
    let _g = test_lock();
    let mapper = Arc::new(PageMapper::new());
    runtimes()
        .1
        .set_user_vm(mapper.clone(), user_vm_allocator());

    let base = usize::try_from(reserve(0, 4 * PAGE).unwrap()).unwrap();

    assert!(mapper.calls().is_empty());
    assert_eq!(reserve(base + PAGE, PAGE), err(SyscallError::NotFound));
    assert_eq!(
        reserve(USER_VM_ARENA_END - PAGE, 2 * PAGE),
        err(SyscallError::NotFound)
    );
    assert_eq!(reserve(base + 1, PAGE), err(SyscallError::InvalidArgument));
    assert_eq!(reserve(0, PAGE + 1), err(SyscallError::InvalidArgument));
    let at = USER_VM_ARENA_END - 2 * PAGE;
    assert_eq!(reserve(at, PAGE), Ok(at as u64));
}

#[test]
fn reserve_refuses_full_mapping_table() {
    let _g = test_lock();
    let allocator = user_vm_allocator();
    runtimes()
        .1
        .set_user_vm(Arc::new(PageMapper::new()), allocator.clone());
    let size = NonZeroUsize::new(PAGE).unwrap();
    allocator.with_lock(|alloc| while alloc.allocate(size, UserVmEntry::Reserve).is_ok() {});

    assert_eq!(reserve(0, PAGE), err(SyscallError::OutOfMappings));
}
