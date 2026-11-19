//! Матрица принимает побайтную процедуру и отвергает процедуру с каждым видом ошибки.
#![allow(unsafe_code, clippy::multiple_unsafe_ops_per_block)]

use core::{
    cell::Cell,
    ffi::{c_int, c_void},
};

use memory_routines_test::{Mismatch, copy, fill, overlapping_move};

const FIRST_NONEMPTY: Mismatch = Mismatch {
    destination_shift: 0,
    source_shift: 0,
    len: 1,
};

const FIRST_EMPTY: Mismatch = Mismatch {
    len: 0,
    ..FIRST_NONEMPTY
};

#[derive(Clone, Copy)]
enum CopyDefect {
    None,
    ForwardOnly,
    DropsLastByte,
    WritesPastTheEnd,
    ChangesTheSource,
    ReturnsTheEnd,
}

#[derive(Clone, Copy)]
enum FillDefect {
    None,
    OneByteShort,
    PastTheEnd,
    AlwaysZero,
}

thread_local! {
    static COPY_DEFECT: Cell<CopyDefect> = const { Cell::new(CopyDefect::None) };
    static FILL_DEFECT: Cell<FillDefect> = const { Cell::new(FillDefect::None) };
}

unsafe extern "C" fn defective_move(
    target: *mut c_void,
    source: *const c_void,
    count: usize,
) -> *mut c_void {
    let from = source.cast::<u8>();
    let to = target.cast::<u8>();
    // SAFETY: контракт `memmove`. Байт за диапазоном и источник лежат в буфере матрицы на запись.
    unsafe {
        match COPY_DEFECT.get() {
            CopyDefect::None | CopyDefect::ReturnsTheEnd => core::ptr::copy(from, to, count),
            CopyDefect::ForwardOnly => {
                for index in 0..count {
                    to.add(index)
                        .write_volatile(from.add(index).read_volatile());
                }
            }
            CopyDefect::DropsLastByte => core::ptr::copy(from, to, count.saturating_sub(1)),
            CopyDefect::WritesPastTheEnd => {
                core::ptr::copy(from, to, count);
                to.add(count).write(0);
            }
            CopyDefect::ChangesTheSource => {
                core::ptr::copy(from, to, count);
                from.cast_mut().write_bytes(0, count.min(1));
            }
        }
    }

    match COPY_DEFECT.get() {
        CopyDefect::ReturnsTheEnd => target.wrapping_add(count),
        _ => target,
    }
}

unsafe extern "C" fn defective_fill(
    target: *mut c_void,
    value: c_int,
    count: usize,
) -> *mut c_void {
    let (byte, len) = match FILL_DEFECT.get() {
        FillDefect::None => (value.to_le_bytes()[0], count),
        FillDefect::OneByteShort => (value.to_le_bytes()[0], count.saturating_sub(1)),
        FillDefect::PastTheEnd => (value.to_le_bytes()[0], count + 1),
        FillDefect::AlwaysZero => (0, count),
    };
    // SAFETY: контракт `memset`. Байт за диапазоном лежит в буфере матрицы.
    unsafe { core::ptr::write_bytes(target.cast::<u8>(), byte, len) };

    target
}

fn copy_with(defect: CopyDefect) -> Result<(), Mismatch> {
    COPY_DEFECT.set(defect);

    copy(defective_move)
}

fn overlapping_move_with(defect: CopyDefect) -> Result<(), Mismatch> {
    COPY_DEFECT.set(defect);

    overlapping_move(defective_move)
}

fn fill_with(defect: FillDefect) -> Result<(), Mismatch> {
    FILL_DEFECT.set(defect);

    fill(defective_fill)
}

#[test]
fn a_bytewise_routine_passes_the_matrix() {
    assert_eq!(copy_with(CopyDefect::None), Ok(()));
    assert_eq!(overlapping_move_with(CopyDefect::None), Ok(()));
    assert_eq!(fill_with(FillDefect::None), Ok(()));
}

#[test]
fn a_forward_copy_fails_only_on_overlap() {
    assert_eq!(copy_with(CopyDefect::ForwardOnly), Ok(()));
    assert_eq!(
        overlapping_move_with(CopyDefect::ForwardOnly),
        Err(Mismatch {
            destination_shift: 130,
            source_shift: 129,
            len: 2,
        })
    );
}

#[test]
fn a_short_copy_is_reported() {
    assert_eq!(copy_with(CopyDefect::DropsLastByte), Err(FIRST_NONEMPTY));
}

#[test]
fn a_write_outside_the_destination_is_reported() {
    assert_eq!(copy_with(CopyDefect::WritesPastTheEnd), Err(FIRST_EMPTY));
    assert_eq!(fill_with(FillDefect::PastTheEnd), Err(FIRST_EMPTY));
}

#[test]
fn a_changed_source_is_reported() {
    assert_eq!(copy_with(CopyDefect::ChangesTheSource), Err(FIRST_NONEMPTY));
}

#[test]
fn a_wrong_return_address_is_reported() {
    assert_eq!(copy_with(CopyDefect::ReturnsTheEnd), Err(FIRST_NONEMPTY));
}

#[test]
fn a_short_fill_is_reported() {
    assert_eq!(fill_with(FillDefect::OneByteShort), Err(FIRST_NONEMPTY));
}

#[test]
fn a_fill_with_another_value_is_reported() {
    assert_eq!(fill_with(FillDefect::AlwaysZero), Err(FIRST_NONEMPTY));
}
