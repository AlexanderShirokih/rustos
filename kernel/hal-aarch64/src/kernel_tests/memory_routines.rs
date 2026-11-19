//! Проверяет матрицей смещений и длин символы `memcpy`, `memmove` и `memset` ядра при включённой
//! трансляции адресов и путь выровненных обращений.

use crate::memory_routines::{aligned_fill, aligned_move, memcpy, memmove, memset};

#[test_harness::test]
fn memcpy_copies_every_length_between_any_shifts() {
    test_harness::check_eq!(memory_routines_test::copy(memcpy), Ok(()));
}

#[test_harness::test]
fn memmove_handles_overlap_in_both_directions() {
    test_harness::check_eq!(memory_routines_test::copy(memmove), Ok(()));
    test_harness::check_eq!(memory_routines_test::overlapping_move(memmove), Ok(()));
}

#[test_harness::test]
fn memset_fills_every_length_at_any_shift() {
    test_harness::check_eq!(memory_routines_test::fill(memset), Ok(()));
}

#[test_harness::test]
fn aligned_move_matches_a_bytewise_copy() {
    test_harness::check_eq!(memory_routines_test::copy(aligned_move), Ok(()));
    test_harness::check_eq!(memory_routines_test::overlapping_move(aligned_move), Ok(()));
}

#[test_harness::test]
fn aligned_fill_matches_a_bytewise_fill() {
    test_harness::check_eq!(memory_routines_test::fill(aligned_fill), Ok(()));
}
