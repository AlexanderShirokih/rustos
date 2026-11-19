//! Буфер проверки с запасом нетронутых байт по краям диапазона.
#![allow(unsafe_code)]

use alloc::{vec, vec::Vec};
use core::ops::Range;

pub(crate) const SHIFT_LIMIT: usize = 16;

const BOUNDARY: usize = 64;

const GUARD: usize = 32;

const UNTOUCHED: u8 = 0xC3;

const PATTERN_PERIOD: usize = 251;

pub(crate) struct Arena {
    bytes: Vec<u8>,
    base: usize,
}

impl Arena {
    pub(crate) fn new(len: usize) -> Self {
        let bytes = vec![UNTOUCHED; len + 2 * GUARD + BOUNDARY + SHIFT_LIMIT];
        let base = bytes.as_ptr().align_offset(BOUNDARY) + GUARD;

        Self { bytes, base }
    }

    pub(crate) fn at(&mut self, shift: usize) -> *mut u8 {
        self.bytes.as_mut_ptr().wrapping_add(self.base + shift)
    }

    pub(crate) fn range(&self, shift: usize, len: usize) -> Range<usize> {
        let start = self.base + shift;

        start..start + len
    }

    pub(crate) fn reset(&mut self) {
        for byte in &mut self.bytes {
            store(byte, UNTOUCHED);
        }
    }

    pub(crate) fn stage(&mut self, shift: usize, len: usize, seed: u8) {
        let start = self.base + shift;
        for (index, byte) in self.bytes.iter_mut().skip(start).take(len).enumerate() {
            store(byte, pattern_byte(index, seed));
        }
    }

    pub(crate) fn holds(&self, expected: impl Fn(usize) -> Option<u8>) -> bool {
        self.bytes
            .iter()
            .enumerate()
            .all(|(position, byte)| *byte == expected(position).unwrap_or(UNTOUCHED))
    }
}

pub(crate) fn pattern_byte(index: usize, seed: u8) -> u8 {
    // Период взаимно прост с размерами блоков процедур, и блок с чужого места даёт другие байты.
    u8::try_from(index % PATTERN_PERIOD)
        .unwrap_or_default()
        .wrapping_mul(31)
        .wrapping_add(seed)
}

fn store(byte: &mut u8, value: u8) {
    // Обычную запись в цикле компилятор сводит к вызову `memset`, то есть к проверяемой процедуре.
    // SAFETY: уникальная ссылка на байт действительна для записи.
    unsafe { core::ptr::from_mut(byte).write_volatile(value) };
}
