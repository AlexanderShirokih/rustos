//! Символы `memcpy`, `memmove` и `memset` ядра. Определения перекрывают слабые символы
//! `compiler_builtins`.
//!
//! При включённой трансляции адресов этого CPU вход переходит на процедуры `memory-routines`.
//! При выключенной трансляции обращения к данным получают атрибуты памяти устройства, и
//! невыровненное обращение даёт исключение выравнивания. Вход переходит на [`aligned_move`] и
//! [`aligned_fill`]. Они обращаются к памяти словом по адресу, кратному 8, либо байтом и не
//! трогают векторные регистры.

use core::{
    arch::naked_asm,
    ffi::{c_int, c_void},
};

use crate::branch_by_translation;

#[unsafe(no_mangle)]
#[unsafe(naked)]
pub(crate) unsafe extern "C" fn memcpy(
    _destination: *mut c_void,
    _source: *const c_void,
    _count: usize,
) -> *mut c_void {
    branch_by_translation!(on = memory_routines::copy, off = aligned_move)
}

#[unsafe(no_mangle)]
#[unsafe(naked)]
pub(crate) unsafe extern "C" fn memmove(
    _destination: *mut c_void,
    _source: *const c_void,
    _count: usize,
) -> *mut c_void {
    branch_by_translation!(on = memory_routines::copy, off = aligned_move)
}

#[unsafe(no_mangle)]
#[unsafe(naked)]
pub(crate) unsafe extern "C" fn memset(
    _destination: *mut c_void,
    _value: c_int,
    _count: usize,
) -> *mut c_void {
    branch_by_translation!(on = memory_routines::fill, off = aligned_fill)
}

#[unsafe(naked)]
pub(crate) unsafe extern "C" fn aligned_move(
    _destination: *mut c_void,
    _source: *const c_void,
    _count: usize,
) -> *mut c_void {
    naked_asm!(include_str!("memory_routines/aligned_move.s"))
}

#[unsafe(naked)]
pub(crate) unsafe extern "C" fn aligned_fill(
    _destination: *mut c_void,
    _value: c_int,
    _count: usize,
) -> *mut c_void {
    naked_asm!(include_str!("memory_routines/aligned_fill.s"))
}
