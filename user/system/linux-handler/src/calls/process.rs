//! Завершение потока и процесса, а также адрес очистки идентификатора потока.

use runtime::process_exit;

use crate::threads;

const EXIT_STATUS_MASK: u64 = 0xff;

pub(super) const PARENT_PROCESS_ID: u64 = 0;

pub(super) fn exit(status: u64) -> ! {
    threads::exit_thread(status)
}

pub(super) fn exit_group(status: u64) -> ! {
    process_exit(status & EXIT_STATUS_MASK)
}

pub(super) fn set_tid_address(address: u64) -> u64 {
    threads::set_tid_address(address)
}
