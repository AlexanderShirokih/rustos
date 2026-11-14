//! Завершение процесса и адрес очистки идентификатора потока.

use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

use runtime::process_exit;

use crate::guest::Guest;

const EXIT_STATUS_MASK: u64 = 0xff;

static CLEAR_TID_ADDRESS: AtomicU64 = AtomicU64::new(0);

pub(super) fn exit(status: u64) -> ! {
    process_exit(status & EXIT_STATUS_MASK)
}

pub(super) fn set_tid_address(guest: &Guest, address: u64) -> u64 {
    CLEAR_TID_ADDRESS.store(address, Relaxed);

    u64::from(guest.pid().cast_unsigned())
}
