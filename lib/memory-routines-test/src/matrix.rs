//! Перебор смещений и длин и сверка результата процедуры.
#![allow(unsafe_code)]

use alloc::vec::Vec;
use core::{
    ffi::{c_int, c_void},
    ops::RangeInclusive,
};

use crate::arena::{Arena, SHIFT_LIMIT, pattern_byte};

/// Процедура с контрактом `memcpy` либо `memmove`.
pub type CopyRoutine = unsafe extern "C" fn(*mut c_void, *const c_void, usize) -> *mut c_void;

/// Процедура с контрактом `memset`.
pub type FillRoutine = unsafe extern "C" fn(*mut c_void, c_int, usize) -> *mut c_void;

/// Первый случай, в котором результат процедуры разошёлся с побайтным.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mismatch {
    /// Смещение начала приёмника.
    pub destination_shift: usize,
    /// Смещение начала источника. У заполнения равно нулю.
    pub source_shift: usize,
    /// Длина диапазона.
    pub len: usize,
}

const SHORT_LENS: RangeInclusive<usize> = 0..=40;

const EDGE_LENS: [usize; 19] = [
    47, 48, 63, 64, 65, 95, 96, 97, 127, 128, 129, 159, 160, 161, 255, 256, 257, 1023, 4099,
];

const LONG_LEN: usize = 256;

const LONG_SHIFT_STEP: usize = 5;

const MOVE_REACH: usize = 129;

const MOVE_DISTANCES: [isize; 10] = [-129, -64, -17, -8, -1, 1, 8, 17, 64, 129];

const FILL_VALUES: [u8; 2] = [0, 0xA5];

/// Длины диапазонов матрицы, каждая от 0 до 40 и длины у границ блоков процедур до 4099.
pub fn lens() -> impl Iterator<Item = usize> {
    SHORT_LENS.chain(EDGE_LENS)
}

/// Смещения начала диапазона длины `len`. Длинные диапазоны идут с прореженными смещениями.
pub fn shifts(len: usize) -> impl Iterator<Item = usize> {
    let step = if len > LONG_LEN { LONG_SHIFT_STEP } else { 1 };

    (0..SHIFT_LIMIT).step_by(step)
}

/// Образец содержимого длины `len`. Разные `seed` дают разные образцы.
pub fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len).map(|index| pattern_byte(index, seed)).collect()
}

/// Копия между двумя буферами при каждом сочетании смещений источника и приёмника.
pub fn copy(routine: CopyRoutine) -> Result<(), Mismatch> {
    const SEED: u8 = 1;

    for len in lens() {
        let mut source = Arena::new(len);
        let mut target = Arena::new(len);
        for source_shift in shifts(len) {
            for destination_shift in shifts(len) {
                source.reset();
                target.reset();
                source.stage(source_shift, len, SEED);
                let destination = target.at(destination_shift).cast::<c_void>();
                let origin = source.at(source_shift).cast_const().cast::<c_void>();
                // SAFETY: оба диапазона лежат внутри своих арен.
                let returned = unsafe { routine(destination, origin, len) };

                let read = source.range(source_shift, len);
                let written = target.range(destination_shift, len);
                let exact = returned == destination
                    && source.holds(|position| staged(&read, position, SEED))
                    && target.holds(|position| staged(&written, position, SEED));
                if !exact {
                    return Err(Mismatch {
                        destination_shift,
                        source_shift,
                        len,
                    });
                }
            }
        }
    }

    Ok(())
}

/// Перенос внутри одного буфера на адрес ниже и выше исходного, с перекрытием и без него.
pub fn overlapping_move(routine: CopyRoutine) -> Result<(), Mismatch> {
    const SEED: u8 = 2;

    for len in lens() {
        let mut arena = Arena::new(len + 2 * MOVE_REACH);
        for distance in MOVE_DISTANCES {
            for shift in shifts(len) {
                let source_shift = MOVE_REACH + shift;
                let destination_shift = source_shift.wrapping_add_signed(distance);
                arena.reset();
                arena.stage(source_shift, len, SEED);
                let destination = arena.at(destination_shift).cast::<c_void>();
                let origin = arena.at(source_shift).cast_const().cast::<c_void>();
                // SAFETY: оба диапазона лежат внутри арены.
                let returned = unsafe { routine(destination, origin, len) };

                let read = arena.range(source_shift, len);
                let written = arena.range(destination_shift, len);
                let exact = returned == destination
                    && arena.holds(|position| {
                        staged(&written, position, SEED).or_else(|| staged(&read, position, SEED))
                    });
                if !exact {
                    return Err(Mismatch {
                        destination_shift,
                        source_shift,
                        len,
                    });
                }
            }
        }
    }

    Ok(())
}

/// Заполнение нулём и ненулевым байтом при каждом смещении приёмника.
pub fn fill(routine: FillRoutine) -> Result<(), Mismatch> {
    for value in FILL_VALUES {
        for len in lens() {
            let mut arena = Arena::new(len);
            for destination_shift in shifts(len) {
                arena.reset();
                let destination = arena.at(destination_shift).cast::<c_void>();
                // SAFETY: диапазон лежит внутри арены.
                let returned = unsafe { routine(destination, c_int::from(value), len) };

                let written = arena.range(destination_shift, len);
                let exact = returned == destination
                    && arena.holds(|position| written.contains(&position).then_some(value));
                if !exact {
                    return Err(Mismatch {
                        destination_shift,
                        source_shift: 0,
                        len,
                    });
                }
            }
        }
    }

    Ok(())
}

fn staged(range: &core::ops::Range<usize>, position: usize, seed: u8) -> Option<u8> {
    range
        .contains(&position)
        .then(|| pattern_byte(position - range.start, seed))
}
