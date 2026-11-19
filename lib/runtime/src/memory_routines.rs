//! Символы `memcpy`, `memmove` и `memset` программы для кода компилятора и библиотеки C.
//! Определения перекрывают слабые символы `compiler_builtins` и переходят на процедуры
//! `memory-routines`.

use core::{
    arch::naked_asm,
    ffi::{c_int, c_void},
};

#[unsafe(no_mangle)]
#[unsafe(naked)]
unsafe extern "C" fn memcpy(
    _destination: *mut c_void,
    _source: *const c_void,
    _count: usize,
) -> *mut c_void {
    naked_asm!("b {copy}", copy = sym memory_routines::copy)
}

#[unsafe(no_mangle)]
#[unsafe(naked)]
unsafe extern "C" fn memmove(
    _destination: *mut c_void,
    _source: *const c_void,
    _count: usize,
) -> *mut c_void {
    naked_asm!("b {copy}", copy = sym memory_routines::copy)
}

#[unsafe(no_mangle)]
#[unsafe(naked)]
unsafe extern "C" fn memset(
    _destination: *mut c_void,
    _value: c_int,
    _count: usize,
) -> *mut c_void {
    naked_asm!("b {fill}", fill = sym memory_routines::fill)
}
