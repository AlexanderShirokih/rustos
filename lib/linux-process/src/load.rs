/// Размещение программы в резерве с базой, которую получают адреса файла, и краями резерва
/// вне программы.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AlignedLoad {
    /// Сдвиг адресов файла, кратный выравниванию программы.
    pub base: u64,
    /// Байты в начале резерва до программы.
    pub head_bytes: u64,
    /// Начало байтов в конце резерва за программой.
    pub tail_start: u64,
    pub tail_bytes: u64,
}

/// Размещает программу из `bytes` байт, которая начинается в файле с адреса `first`, в
/// резерве `reserved_bytes` байт с начала `reserved_start` на базе, кратной `align`. `None`
/// означает нулевое выравнивание либо программу, которая с выравниванием не помещается в
/// резерв.
pub fn aligned_load(
    reserved_start: u64,
    reserved_bytes: u64,
    first: u64,
    bytes: u64,
    align: u64,
) -> Option<AlignedLoad> {
    let head_bytes = first.wrapping_sub(reserved_start).checked_rem(align)?;
    let tail_bytes = reserved_bytes.checked_sub(head_bytes)?.checked_sub(bytes)?;
    let loaded = reserved_start.checked_add(head_bytes)?;

    Some(AlignedLoad {
        base: loaded.checked_sub(first)?,
        head_bytes,
        tail_start: loaded.checked_add(bytes)?,
        tail_bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_aligned_program_takes_the_whole_reserve() {
        assert_eq!(
            aligned_load(0x1_0000, 0x3000, 0, 0x3000, 0x1000),
            Some(AlignedLoad {
                base: 0x1_0000,
                head_bytes: 0,
                tail_start: 0x1_3000,
                tail_bytes: 0,
            })
        );
    }

    #[test]
    fn a_wider_alignment_moves_the_program_up_and_frees_both_edges() {
        assert_eq!(
            aligned_load(0x1_3000, 0x1_4000, 0, 0x5000, 0x1_0000),
            Some(AlignedLoad {
                base: 0x2_0000,
                head_bytes: 0xD000,
                tail_start: 0x2_5000,
                tail_bytes: 0x2000,
            })
        );
    }

    #[test]
    fn a_program_starting_past_zero_keeps_its_offset_from_the_base() {
        let load = aligned_load(0x1_3000, 0x1_4000, 0x1000, 0x5000, 0x1_0000).unwrap();

        assert_eq!(load.base, 0x2_0000);
        assert_eq!(load.head_bytes, 0xE000);
        assert_eq!(load.tail_start, 0x2_6000);
        assert_eq!(load.tail_bytes, 0x1000);
    }

    #[test]
    fn a_reserve_without_room_for_the_alignment_is_refused() {
        assert_eq!(aligned_load(0x1_3000, 0x5000, 0, 0x5000, 0x1_0000), None);
        assert_eq!(aligned_load(0x1_3000, 0x5000, 0, 0x5000, 0), None);
    }
}
