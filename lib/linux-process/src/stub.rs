//! Заглушка места вызова Linux на AArch64.
//!
//! Обработчик ставит на место `svc #0` переход [`branch`] в заглушку [`call_stub`] этого места.
//! Заглушка кладёт `x30` гостя на его стек, входит в обработчик по адресу из слова входа и
//! возвращается на инструкцию за местом вызова. Рядом с `x30` гостя заглушка оставляет входу
//! 8 байт под адрес возврата в неё и 16 байт под временные регистры входа.

/// Слово инструкции `svc #0`.
pub const SUPERVISOR_CALL: u32 = 0xD400_0001;

/// Число инструкций заглушки одного места.
pub const STUB_WORDS: usize = 5;

/// Размер заглушки одного места в байтах.
pub const STUB_BYTES: u64 = STUB_WORDS as u64 * INSTRUCTION_BYTES.cast_unsigned();

/// Размер памяти, которую заглушка занимает под `sp` гостя на время вызова.
pub const STUB_STACK_BYTES: u64 = 32;

/// Смещение перехода на инструкцию за местом вызова от адреса возврата входа в заглушку.
pub const RETURN_BRANCH_OFFSET: u64 = 4;

const INSTRUCTION_BYTES: i64 = 4;
const BRANCH: u32 = 0x1400_0000;
const BRANCH_OPCODE_MASK: u32 = 0xFC00_0000;
const BRANCH_BITS: u32 = 26;
const LOAD_LINK_LITERAL: u32 = 0x5800_001E;
const LITERAL_BITS: u32 = 19;
const LITERAL_SHIFT: u32 = 5;
const PUSH_LINK: u32 = 0xF81E_0FFE;
const POP_LINK: u32 = 0xF842_07FE;
const CALL_LINK: u32 = 0xD63F_03C0;

/// Слово перехода `b` с адреса `from` на адрес `to`. `None` означает адрес, не кратный
/// размеру инструкции, либо расстояние от 128 МиБ.
pub fn branch(from: u64, to: u64) -> Option<u32> {
    Some(BRANCH | displacement(from, to, BRANCH_BITS)?)
}

/// Адрес, на который ведёт слово `word` по адресу `from`. `None` означает слово, которое не
/// является переходом `b`.
pub fn branch_target(from: u64, word: u32) -> Option<u64> {
    if word & BRANCH_OPCODE_MASK != BRANCH {
        return None;
    }
    let unused = u32::BITS - BRANCH_BITS;
    let instructions = i64::from((word << unused).cast_signed() >> unused);

    Some(from.wrapping_add_signed(instructions * INSTRUCTION_BYTES))
}

/// Слова заглушки по адресу `stub` для места вызова `site`. Слово с адресом входа обработчика
/// лежит по адресу `entry` не дальше 1 МиБ от заглушки. `None` означает адрес вне досягаемости
/// либо не кратный размеру инструкции.
pub fn call_stub(stub: u64, site: u64, entry: u64) -> Option<[u32; STUB_WORDS]> {
    let after_site = site.checked_add(4)?;
    let load_entry = stub.checked_add(4)?;
    let entry_return = stub.checked_add(12)?;
    let return_branch = entry_return.checked_add(RETURN_BRANCH_OFFSET)?;

    Some([
        PUSH_LINK,
        LOAD_LINK_LITERAL | displacement(load_entry, entry, LITERAL_BITS)? << LITERAL_SHIFT,
        CALL_LINK,
        POP_LINK,
        branch(return_branch, after_site)?,
    ])
}

fn displacement(from: u64, to: u64, bits: u32) -> Option<u32> {
    if !from.is_multiple_of(INSTRUCTION_BYTES.cast_unsigned()) {
        return None;
    }
    let bytes = to.wrapping_sub(from).cast_signed();
    if bytes % INSTRUCTION_BYTES != 0 {
        return None;
    }
    let instructions = bytes / INSTRUCTION_BYTES;
    let reach = 1i64 << (bits - 1);
    if !(-reach..reach).contains(&instructions) {
        return None;
    }

    u32::try_from(instructions & ((1i64 << bits) - 1)).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const REACH: u64 = 128 * 1024 * 1024;

    #[test]
    fn the_words_match_the_assembler() {
        // Эталон собран `llvm-mc -triple=aarch64` при слове входа по адресу 0, заглушке по
        // адресу 0x20 и месте вызова по адресу 0x1000.
        let words = call_stub(0x20, 0x1000, 0).unwrap();

        assert_eq!(
            words,
            [
                0xF81E_0FFE,
                0x58FF_FEFE,
                0xD63F_03C0,
                0xF842_07FE,
                0x1400_03F5,
            ]
        );
        assert!(!words.contains(&SUPERVISOR_CALL));
        assert_eq!(branch(0x1000, 0x20), Some(0x17FF_FC08));
    }

    #[test]
    fn the_branch_after_the_entry_return_leads_past_the_site() {
        let [.., return_branch] = call_stub(0x20, 0x1000, 0).unwrap();
        let entry_return = 0x20 + 12;

        assert_eq!(
            branch_target(entry_return + RETURN_BRANCH_OFFSET, return_branch),
            Some(0x1004)
        );
    }

    #[test]
    fn a_branch_target_is_the_address_the_branch_was_built_for() {
        for (from, to) in [(0x1000, 0x20), (0, REACH - 4), (REACH, 0), (0x40, 0x40)] {
            assert_eq!(branch_target(from, branch(from, to).unwrap()), Some(to));
        }
        assert_eq!(branch_target(0x1000, SUPERVISOR_CALL), None);
        assert_eq!(branch_target(0x1000, CALL_LINK), None);
    }

    #[test]
    fn a_branch_reaches_up_to_its_range_in_both_directions() {
        assert_eq!(branch(REACH, 0), Some(0x1600_0000));
        assert_eq!(branch(0, REACH - 4), Some(0x15FF_FFFF));
        assert_eq!(branch(0, REACH), None);
        assert_eq!(branch(REACH + 4, 0), None);
    }

    #[test]
    fn an_unaligned_address_gets_no_branch() {
        assert_eq!(branch(0x1000, 0x2002), None);
        assert_eq!(branch(0x1001, 0x2001), None);
    }

    #[test]
    fn a_stub_out_of_reach_of_its_site_or_entry_word_is_refused() {
        assert_eq!(call_stub(0x20, REACH + 0x40, 0), None);
        assert_eq!(
            call_stub(2 * 1024 * 1024, 2 * 1024 * 1024 + 0x1000, 0),
            None
        );
    }
}
