//! Тела процедур в `memcpy.s` и `memset.s` - Arm Optimized Routines в редакции picolibc 1.8.12
//! под лицензией MIT.
#![allow(unsafe_code)]

use core::{
    arch::naked_asm,
    ffi::{c_int, c_void},
};

/// Копирует `count` байт из `source` в `destination` и возвращает `destination`. Диапазоны
/// могут перекрываться. Копия до 128 байт загружает весь диапазон в регистры до первой записи,
/// а длинная копия при приёмнике выше источника идёт с конца.
///
/// # Safety
///
/// `source` читается, а `destination` пишется на `count` байт обычной памяти.
#[unsafe(naked)]
pub unsafe extern "C" fn copy(
    _destination: *mut c_void,
    _source: *const c_void,
    _count: usize,
) -> *mut c_void {
    naked_asm!(include_str!("memcpy.s"))
}

/// Заполняет `count` байт от `destination` младшим байтом `value` и возвращает `destination`.
///
/// # Safety
///
/// `destination` пишется на `count` байт обычной памяти.
#[unsafe(naked)]
pub unsafe extern "C" fn fill(
    _destination: *mut c_void,
    _value: c_int,
    _count: usize,
) -> *mut c_void {
    naked_asm!(include_str!("memset.s"))
}
