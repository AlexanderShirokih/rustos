//! Матрица проверки процедур копирования и заполнения памяти по смещениям начал и длинам.
//!
//! [`copy`], [`overlapping_move`] и [`fill`] принимают процедуру указателем и сверяют с
//! ожидаемым значением каждый байт буфера, то есть диапазон приёмника, источник и байты вокруг
//! них. Образец пишется и сверяется побайтно, без вызова проверяемой процедуры.
//!
//! ```
//! # use core::ffi::c_void;
//! unsafe extern "C" fn bytewise(
//!     target: *mut c_void,
//!     source: *const c_void,
//!     count: usize,
//! ) -> *mut c_void {
//!     unsafe { core::ptr::copy(source.cast::<u8>(), target.cast::<u8>(), count) };
//!     target
//! }
//!
//! assert_eq!(memory_routines_test::copy(bytewise), Ok(()));
//! assert_eq!(memory_routines_test::overlapping_move(bytewise), Ok(()));
//! ```

#![no_std]

extern crate alloc;

mod arena;
mod matrix;

pub use matrix::{
    CopyRoutine, FillRoutine, Mismatch, copy, fill, lens, overlapping_move, pattern, shifts,
};
