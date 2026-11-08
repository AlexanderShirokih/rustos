//! Отказы `ThreadInterrupt` и постановка запроса прерывания по handle потока.

#![allow(clippy::unwrap_used)]
#![allow(clippy::indexing_slicing, clippy::panic, clippy::unwrap_in_result)]

mod common;

use std::sync::Arc;

use capability::{Capability, CapabilityTarget, HandleTable, Rights, Signal, ThreadObject};
use kbase::{LockCell, MutexCell};
use syscall_kernel::{SyscallError, SyscallOp};

use crate::common::{dispatch, runtimes, test_lock};

fn interrupt(target: CapabilityTarget, rights: Rights) -> Result<u64, i64> {
    let (rt, stub) = runtimes();
    stub.take_interrupted();
    let table = Arc::new(MutexCell::new(HandleTable::with_capacity(4)));
    let id = table
        .with_lock(|tbl| tbl.insert(Capability::new(target, rights)))
        .unwrap();
    rt.set_handle_table(table);

    dispatch(
        SyscallOp::ThreadInterrupt,
        [u64::from(id.raw().get()), 0, 0, 0, 0, 0],
    )
}

#[test]
fn thread_interrupt_requests_the_interrupt_of_the_thread_under_the_handle() {
    let _guard = test_lock();
    let thread = ThreadObject::new();

    assert_eq!(
        interrupt(CapabilityTarget::Thread(thread.clone()), Rights::WRITE),
        Ok(0)
    );
    let interrupted = runtimes().1.take_interrupted();
    assert_eq!(interrupted.len(), 1);
    assert!(Arc::ptr_eq(&interrupted[0], &thread));
}

#[test]
fn thread_interrupt_without_write_is_access_denied() {
    let _guard = test_lock();

    assert_eq!(
        interrupt(CapabilityTarget::Thread(ThreadObject::new()), Rights::READ),
        Err(SyscallError::AccessDenied.as_return_value())
    );
    assert!(runtimes().1.take_interrupted().is_empty());
}

#[test]
fn thread_interrupt_on_a_non_thread_handle_is_wrong_type() {
    let _guard = test_lock();

    assert_eq!(
        interrupt(CapabilityTarget::Signal(Signal::new()), Rights::WRITE),
        Err(SyscallError::WrongType.as_return_value())
    );
}

#[test]
fn thread_interrupt_on_a_missing_handle_is_bad_handle() {
    let _guard = test_lock();
    let (rt, _) = runtimes();
    rt.set_handle_table(Arc::new(MutexCell::new(HandleTable::with_capacity(4))));

    assert_eq!(
        dispatch(SyscallOp::ThreadInterrupt, [1, 0, 0, 0, 0, 0]),
        Err(SyscallError::BadHandle.as_return_value())
    );
}
