//! Обнуление блока `dc zva`, чтение `CTR_EL0` и обслуживание кэша по адресам программы
//! исполняются на EL0 без исключения.

use alloc::vec;
use core::arch::asm;

const ZERO_BLOCK_PROHIBITED: u64 = 1 << 4;
const LOG2_WORDS_MASK: u64 = 0xF;
const DATA_LINE_SHIFT: u32 = 16;
const WORD_BYTES: usize = 4;
const FILLER: u8 = 0xA5;

#[test_harness::test]
fn zeroing_instruction_clears_exactly_one_block() {
    let id: u64;
    // SAFETY: DCZID_EL0 читается на EL0 по архитектуре, чтение не трогает память.
    unsafe {
        asm!(
            "mrs {id}, dczid_el0",
            id = out(reg) id,
            options(nomem, nostack, preserves_flags),
        );
    }

    if id & ZERO_BLOCK_PROHIBITED != 0 {
        test_harness::check!(false, "DCZID_EL0 {id:#x} prohibits dc zva");

        return;
    }

    let block = WORD_BYTES << (id & LOG2_WORDS_MASK);
    let mut bytes = vec![FILLER; 2 * block];
    let start = bytes.as_ptr().align_offset(block);

    // SAFETY: блок начинается на границе своего размера и целиком лежит в `bytes`: смещение
    // меньше размера блока, а буфер вдвое длиннее. DCZID_EL0 разрешает инструкцию на EL0.
    unsafe {
        asm!(
            "dc zva, {block}",
            block = in(reg) bytes.as_mut_ptr().add(start),
            options(nostack, preserves_flags),
        );
    }

    let mut zeroed = bytes.iter().skip(start).take(block);
    let mut kept = bytes
        .iter()
        .take(start)
        .chain(bytes.iter().skip(start + block));

    test_harness::check!(zeroed.all(|byte| *byte == 0));
    test_harness::check!(kept.all(|byte| *byte == FILLER));
}

#[test_harness::test]
fn cache_flush_over_own_buffer_keeps_its_bytes() {
    let cache_type: u64;
    // SAFETY: чтение CTR_EL0 не трогает память.
    unsafe {
        asm!(
            "mrs {cache_type}, ctr_el0",
            cache_type = out(reg) cache_type,
            options(nomem, nostack, preserves_flags),
        );
    }

    let data_line = WORD_BYTES << ((cache_type >> DATA_LINE_SHIFT) & LOG2_WORDS_MASK);
    let code_line = WORD_BYTES << (cache_type & LOG2_WORDS_MASK);
    let bytes = vec![FILLER; 4 * data_line.max(code_line)];

    for line in bytes.chunks(data_line) {
        // SAFETY: адрес лежит в `bytes`, инструкция записывает строку кэша в память и байты
        // не меняет.
        unsafe {
            asm!(
                "dc cvau, {address}",
                address = in(reg) line.as_ptr(),
                options(nostack, preserves_flags),
            );
        }
    }

    for line in bytes.chunks(code_line) {
        // SAFETY: адрес лежит в `bytes` и доступен на чтение, инструкция сбрасывает строку
        // кэша инструкций и байты не меняет.
        unsafe {
            asm!(
                "ic ivau, {address}",
                address = in(reg) line.as_ptr(),
                options(nostack, preserves_flags),
            );
        }
    }

    // SAFETY: барьеры завершают обслуживание кэша и память не трогают.
    unsafe { asm!("dsb ish", "isb", options(nomem, nostack, preserves_flags)) };

    test_harness::check!(bytes.iter().all(|byte| *byte == FILLER));
}
