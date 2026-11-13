//! Выдача и подмешивание пула энтропии системы.
mod common;

use syscall_kernel::SyscallOp;

use crate::common::{dispatch, dispatch_pair, runtimes, test_lock};

fn draw() -> u64 {
    let (ret, bits) = dispatch_pair(SyscallOp::EntropyDraw, [0; 6]);
    assert_eq!(ret, 0);

    bits
}

#[test]
fn consecutive_draws_differ() {
    let _guard = test_lock();
    let _ = runtimes();

    assert_ne!(draw(), draw());
}

#[test]
fn draw_after_mixing_zeros_is_fresh_and_nonzero() {
    let _guard = test_lock();
    let _ = runtimes();
    let before = [draw(), draw()];

    assert_eq!(dispatch(SyscallOp::EntropyMix, [0; 6]), Ok(0));
    let after = draw();

    assert_ne!(after, 0);
    assert!(!before.contains(&after));
}
