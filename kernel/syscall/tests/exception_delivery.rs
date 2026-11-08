//! Доставка исключения обработчику потока, регистрация обработчика и возврат из обработчика.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::cast_possible_truncation
)]
#![allow(clippy::indexing_slicing, clippy::panic, clippy::unwrap_in_result)]

mod common;

use std::sync::Arc;

use memory::{
    MemFlags, PAGE_SIZE, memory_mapper::MemoryMapper, testing::PageMapper,
    virtual_address::VirtualAddress,
};
use syscall::{USER_EXCEPTION_FRAME_SIZE, UserExceptionFrame, UserExceptionKind};
use syscall_kernel::{
    DeliveryRefusal, SyscallError, SyscallOp, SyscallRuntime, deliver_user_exception, user_return,
};

use crate::common::{StubSyscallRuntime, TestFrame, dispatch, runtimes, test_lock};

const STACK_PAGE: usize = 0x2000_0000;
const STACK_TOP: u64 = (STACK_PAGE + 2 * PAGE_SIZE.get()) as u64;
const FRAME_VA: u64 = STACK_TOP - USER_EXCEPTION_FRAME_SIZE as u64;
const ENTRY: u64 = 0x4000_1000;
const TLS: u64 = 0x5000_0040;
const UNMAPPED_STACK_TOP: u64 = 0x3000_0000;
const HIGHEST_ALIGNED: u64 = !0xF;
const UNTOUCHED_RETURN: i64 = 0x1234;

type Setup = fn(&StubSyscallRuntime);

fn reset() -> (Arc<StubSyscallRuntime>, Arc<PageMapper>) {
    let (_, stub) = runtimes();
    let mapper =
        PageMapper::with_mapping(STACK_PAGE, 2, &[], MemFlags::user_rw()).expect("map stack");
    stub.set_mapper(mapper.clone());
    stub.set_current_exception_handler(None);
    stub.set_handling_exception(false);
    stub.set_interrupt_pending(false);

    (stub.clone(), mapper)
}

fn register(stack_top: u64) -> Result<u64, i64> {
    dispatch(
        SyscallOp::ThreadExceptionHandlerSet,
        [ENTRY, stack_top, TLS, 0, 0, 0],
    )
}

fn faulting_frame() -> TestFrame {
    let mut frame = TestFrame::new(0, [0; 6]);
    for (index, reg) in frame.user.regs.iter_mut().enumerate() {
        *reg = 0x100 + index as u64;
    }
    frame.user.sp = 0x7000_0000;
    frame.user.pc = 0x4000_2000;
    frame.user.pstate = 0x4000_0000;
    frame.user.tpidr_el0 = 0x6000_0000;
    frame.user.esr = 0x9200_0007;
    frame.user.far = 0x10;
    frame.user.simd[3] = u128::MAX - 3;

    frame
}

fn read_frame(mapper: &PageMapper, va: u64) -> UserExceptionFrame {
    let mut bytes = [0u8; USER_EXCEPTION_FRAME_SIZE];
    mapper
        .copy_user_in(VirtualAddress::new(va as usize), &mut bytes)
        .expect("frame is mapped");

    UserExceptionFrame::from_bytes(&bytes)
}

fn exception_return(frame_va: u64) -> TestFrame {
    let mut frame = TestFrame::new(
        SyscallOp::ThreadExceptionReturn as u16,
        [frame_va, 0, 0, 0, 0, 0],
    );
    frame.ret = UNTOUCHED_RETURN;
    syscall_kernel::dispatch(&mut frame);

    frame
}

#[test]
fn deliver_user_exception_writes_the_frame_below_the_stack_top() {
    let _guard = test_lock();
    let (stub, mapper) = reset();
    register(STACK_TOP).unwrap();

    let mut frame = faulting_frame();
    let mut expected = frame.user;
    deliver_user_exception(&mut frame).unwrap();

    expected.kind = UserExceptionKind::SYNCHRONOUS;
    assert_eq!(read_frame(&mapper, FRAME_VA), expected);
    assert_eq!(
        [
            frame.user.pc,
            frame.user.regs[0],
            frame.user.sp,
            frame.user.tpidr_el0
        ],
        [ENTRY, FRAME_VA, FRAME_VA, TLS]
    );
    assert!(stub.current_handling_exception());
}

#[test]
fn deliver_user_exception_refusal_keeps_the_thread_state() {
    let _guard = test_lock();
    let cases: [(Setup, DeliveryRefusal); 4] = [
        (|_| {}, DeliveryRefusal::NoHandler),
        (
            |stub| {
                register(STACK_TOP).unwrap();
                stub.set_handling_exception(true);
            },
            DeliveryRefusal::Handling,
        ),
        (
            |_| {
                register(UNMAPPED_STACK_TOP).unwrap();
            },
            DeliveryRefusal::StackUnavailable,
        ),
        (
            |_| {
                register(HIGHEST_ALIGNED).unwrap();
            },
            DeliveryRefusal::StackUnavailable,
        ),
    ];
    for (setup, refusal) in cases {
        let (stub, _) = reset();
        setup(&stub);
        let handling = stub.current_handling_exception();

        let mut frame = faulting_frame();
        let saved = frame.user;
        assert_eq!(deliver_user_exception(&mut frame), Err(refusal));
        assert_eq!(frame.user, saved);
        assert_eq!(stub.current_handling_exception(), handling);
    }
}

#[test]
fn exception_handler_set_refusal_keeps_the_previous_handler() {
    let _guard = test_lock();
    let (stub, _) = reset();
    register(STACK_TOP).unwrap();
    let previous = stub.current_exception_handler();

    assert_eq!(
        dispatch(
            SyscallOp::ThreadExceptionHandlerSet,
            [ENTRY, STACK_TOP - 8, TLS, 0, 0, 0]
        ),
        Err(i64::from(SyscallError::InvalidArgument))
    );
    assert_eq!(stub.current_exception_handler(), previous);
}

#[test]
fn exception_handler_set_with_zero_entry_removes_the_handler() {
    let _guard = test_lock();
    let (stub, _) = reset();
    register(STACK_TOP).unwrap();

    assert_eq!(
        dispatch(SyscallOp::ThreadExceptionHandlerSet, [0, 3, TLS, 0, 0, 0]),
        Ok(0)
    );
    assert_eq!(stub.current_exception_handler(), None);

    let mut frame = TestFrame::new(0, [0; 6]);
    syscall_kernel::dispatch(&mut frame);
    assert_eq!(frame.ret, i64::from(SyscallError::BadSyscall));
    assert_eq!(frame.user.pc, 0);
}

#[test]
fn exception_handler_receives_svc_zero_without_a_return_value() {
    let _guard = test_lock();
    let (stub, mapper) = reset();
    register(STACK_TOP).unwrap();

    let mut frame = TestFrame::new(0, [0; 6]);
    frame.ret = UNTOUCHED_RETURN;
    frame.user.regs[8] = 64;
    syscall_kernel::dispatch(&mut frame);

    assert_eq!(frame.ret, UNTOUCHED_RETURN);
    assert_eq!(frame.user.pc, ENTRY);
    assert_eq!(read_frame(&mapper, FRAME_VA).regs[8], 64);
    assert!(stub.current_handling_exception());
}

#[test]
#[should_panic(expected = "exit_current_process")]
fn exception_handler_svc_zero_while_handling_exits_the_process() {
    let _guard = test_lock();
    let (stub, _) = reset();
    register(STACK_TOP).unwrap();
    stub.set_handling_exception(true);

    syscall_kernel::dispatch(&mut TestFrame::new(0, [0; 6]));
}

#[test]
fn exception_return_loads_the_frame_in_and_outside_handling() {
    let _guard = test_lock();
    for handling in [true, false] {
        let (stub, mapper) = reset();
        stub.set_handling_exception(handling);
        let loaded = faulting_frame().user;
        mapper
            .copy_user_out(VirtualAddress::new(FRAME_VA as usize), &loaded.to_bytes())
            .unwrap();

        let frame = exception_return(FRAME_VA);
        assert_eq!(frame.ret, UNTOUCHED_RETURN);
        assert_eq!(frame.user, loaded);
        assert!(!stub.current_handling_exception());
    }
}

#[test]
fn exception_return_rejects_a_misaligned_or_unmapped_frame() {
    let _guard = test_lock();
    let (stub, _) = reset();
    stub.set_handling_exception(true);

    for frame_va in [FRAME_VA + 8, UNMAPPED_STACK_TOP, HIGHEST_ALIGNED] {
        let frame = exception_return(frame_va);
        assert_eq!(frame.ret, i64::from(SyscallError::InvalidArgument));
        assert_eq!(frame.user, UserExceptionFrame::zeroed());
        assert!(stub.current_handling_exception());
    }
}

#[test]
fn user_return_enters_the_handler_with_an_interrupt_frame() {
    let _guard = test_lock();
    let (stub, mapper) = reset();
    register(STACK_TOP).unwrap();
    stub.set_interrupt_pending(true);

    let mut frame = faulting_frame();
    let mut expected = frame.user;
    user_return(&mut frame);

    expected.kind = UserExceptionKind::INTERRUPT;
    expected.esr = 0;
    expected.far = 0;
    assert_eq!(read_frame(&mapper, FRAME_VA), expected);
    assert_eq!(
        [frame.user.pc, frame.user.sp, frame.user.tpidr_el0],
        [ENTRY, FRAME_VA, TLS]
    );
    assert!(stub.current_handling_exception());
}

#[test]
fn user_return_without_an_interrupt_keeps_the_thread_state() {
    let _guard = test_lock();
    let (stub, _) = reset();
    register(STACK_TOP).unwrap();

    let mut frame = faulting_frame();
    let expected = frame.user;
    user_return(&mut frame);

    assert_eq!(frame.user, expected);
    assert!(!stub.current_handling_exception());
}

#[test]
#[should_panic(expected = "exit_current_process must not be called")]
fn user_return_exits_the_process_when_the_frame_is_not_written() {
    let _guard = test_lock();
    let (stub, _) = reset();
    register(UNMAPPED_STACK_TOP).unwrap();
    stub.set_interrupt_pending(true);

    user_return(&mut faulting_frame());
}
