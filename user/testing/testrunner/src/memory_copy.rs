//! Копирование и заполнение обычной памяти при любом смещении начал и любой длине: процедуры
//! `memcpy`, `memmove`, `memset` и операции маппинга. Процедуры проверяет матрица
//! `memory-routines-test`. Проверки маппинга сверяют диапазон с образцом и байты вокруг
//! диапазона с исходным заполнением.

use alloc::{vec, vec::Vec};
use core::ffi::{c_int, c_void};

use kernel_objects::{Mapping, Resource};
use memory_routines_test::{lens, pattern, shifts};
use runtime::{MemoryAccess, UserMemFlags};

const PAGE_SIZE: u64 = syscall::PAGE_SIZE as u64;

const SHIFT_LIMIT: usize = 16;

const GUARD: usize = 32;

const UNTOUCHED: u8 = 0xC3;

unsafe extern "C" {
    fn memcpy(destination: *mut c_void, source: *const c_void, count: usize) -> *mut c_void;
    fn memmove(destination: *mut c_void, source: *const c_void, count: usize) -> *mut c_void;
    fn memset(destination: *mut c_void, value: c_int, count: usize) -> *mut c_void;
}

fn guarded(content: &[u8]) -> Vec<u8> {
    let mut expected = vec![UNTOUCHED; content.len() + 2 * GUARD];
    expected[GUARD..GUARD + content.len()].copy_from_slice(content);
    expected
}

fn mapped(pages: u64) -> Mapping {
    let resource = Resource::self_resource().expect("self metering resource");
    let region = resource
        .create_virtual(pages * PAGE_SIZE, MemoryAccess::RW)
        .expect("create region");
    Mapping::full(region, UserMemFlags::ReadWrite).expect("map region")
}

fn read_mapping(mapping: &Mapping, offset: usize, len: usize) -> Vec<u8> {
    let base = usize::try_from(mapping.va()).expect("va fits usize");
    (0..len)
        .map(|index| {
            let address = (base + offset + index) as *const u8;
            // SAFETY: адрес лежит в отображении `mapping`, которое живо на время вызова.
            unsafe { address.read_volatile() }
        })
        .collect()
}

fn fill_mapping(mapping: &Mapping, len: usize) {
    let base = usize::try_from(mapping.va()).expect("va fits usize");
    for index in 0..len + 2 * GUARD + SHIFT_LIMIT {
        let address = (base + index) as *mut u8;
        // SAFETY: адрес лежит в отображении `mapping` на запись, которое живо на время вызова.
        unsafe { address.write_volatile(UNTOUCHED) };
    }
}

#[test_harness::test]
fn memcpy_copies_every_length_between_any_shifts() {
    test_harness::check_eq!(memory_routines_test::copy(memcpy), Ok(()));
}

#[test_harness::test]
fn memmove_handles_overlap_in_both_directions() {
    test_harness::check_eq!(memory_routines_test::overlapping_move(memmove), Ok(()));
}

#[test_harness::test]
fn memset_fills_every_length_at_any_shift() {
    test_harness::check_eq!(memory_routines_test::fill(memset), Ok(()));
}

#[test_harness::test]
fn mapping_copy_in_and_out_are_exact_at_any_shift() {
    let mapping = mapped(2);
    for len in lens() {
        let content = pattern(len, 3);
        for mapping_shift in shifts(len) {
            for buffer_shift in shifts(len) {
                fill_mapping(&mapping, len);
                let mut source = vec![UNTOUCHED; buffer_shift + len];
                source[buffer_shift..].copy_from_slice(&content);
                mapping
                    .copy_in_at(GUARD + mapping_shift, &source[buffer_shift..])
                    .expect("copy into mapping");
                test_harness::check_eq!(
                    read_mapping(&mapping, mapping_shift, len + 2 * GUARD),
                    guarded(&content)
                );

                let start = buffer_shift + GUARD;
                let mut target = vec![UNTOUCHED; start + len + GUARD];
                mapping
                    .copy_out_at(GUARD + mapping_shift, &mut target[start..start + len])
                    .expect("copy out of mapping");
                test_harness::check_eq!(&target[buffer_shift..], &guarded(&content)[..]);
            }
        }
    }
}

#[test_harness::test]
fn mapping_copy_to_and_zero_are_exact_at_any_shift() {
    let source = mapped(2);
    let target = mapped(2);
    for len in lens() {
        let content = pattern(len, 4);
        for source_shift in shifts(len) {
            for target_shift in shifts(len) {
                fill_mapping(&source, len);
                fill_mapping(&target, len);
                source
                    .copy_in_at(GUARD + source_shift, &content)
                    .expect("stage source");
                source
                    .copy_to(GUARD + source_shift, &target, GUARD + target_shift, len)
                    .expect("copy between mappings");
                test_harness::check_eq!(
                    read_mapping(&target, target_shift, len + 2 * GUARD),
                    guarded(&content)
                );

                target
                    .zero_at(GUARD + target_shift, len)
                    .expect("zero mapping range");
                test_harness::check_eq!(
                    read_mapping(&target, target_shift, len + 2 * GUARD),
                    guarded(&vec![0; len])
                );
            }
        }
    }
}
