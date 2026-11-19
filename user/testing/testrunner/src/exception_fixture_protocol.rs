//! Протокол фикстуры исключений, которые не достаются обработчику, и коды её выхода.

// Модуль подключён к обоим бинарям, и каждый пользуется своим подмножеством.
#![allow(dead_code)]

use core::sync::atomic::AtomicU64;

pub(crate) const FAULT_WITHOUT_HANDLER: u64 = 1;
pub(crate) const FAULT_IN_HANDLER: u64 = 2;
pub(crate) const SVC_ZERO_IN_HANDLER: u64 = 3;
pub(crate) const UNMAPPED_HANDLER_STACK: u64 = 4;
pub(crate) const FAULT_ON_HANDLER_STACK: u64 = 5;
pub(crate) const SVC_ZERO_AT_HANDLER_STACK_TOP: u64 = 6;
pub(crate) const WRITE_TO_HANDLER_STACK_GUARD: u64 = 7;
pub(crate) const RETURN_ONTO_HANDLER_STACK: u64 = 8;

pub(crate) const MAP_FAILED_EXIT_CODE: u32 = 1;
pub(crate) const UNKNOWN_MODE_EXIT_CODE: u32 = 2;
pub(crate) const REGISTER_FAILED_EXIT_CODE: u32 = 3;
pub(crate) const SURVIVED_EXIT_CODE: u32 = 4;
pub(crate) const HANDLER_RETURNED_EXIT_CODE: u32 = 5;

#[repr(C)]
pub(crate) struct ExceptionOrder {
    /// Режим фикстуры. Пишет запускающая сторона до старта фикстуры.
    pub mode: AtomicU64,
}
