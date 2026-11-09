//! Архитектурно-независимое описание user-process образа: сегменты
//! VA -> init-байты + права + параметры user-стека.

use io::MemoryRange;
use memory::{
    MemFlags,
    memory_mapper::MemoryMappingError,
    virtual_address::{PageAlignedVirtualAddress, VirtualAddress},
};

/// Один сегмент user-образа: непрерывный диапазон VA с инициализационными
/// данными и правами.
pub struct UserSegment<'a> {
    /// VA-диапазон сегмента. Хвост, не покрытый `init_bytes`, остаётся занулённым (BSS).
    pub range: MemoryRange<PageAlignedVirtualAddress>,
    /// Байты, копируемые в начало сегмента. Длина не должна превышать размер `range`.
    pub init_bytes: &'a [u8],
    /// Права доступа (типичные конструкторы - `MemFlags::user_rx/ro/rw`).
    pub perms: MemFlags,
}

/// Описание user-process образа. Передаётся в
/// `UserProcessLauncher::spawn_user_process_with_launch`.
pub struct UserImage<'a> {
    /// Сегменты программы. Не должны пересекаться по VA-диапазонам.
    pub segments: &'a [UserSegment<'a>],
    /// User entry point (попадает в первый PC user-thread).
    pub entry: VirtualAddress,
    /// Вершина user-stack (выровнена на 4К). Под
    /// `[user_stack_top - user_stack_size, user_stack_top)` маппится
    /// `user_stack_size / PAGE_SIZE` страниц с правами `user_rw`.
    pub user_stack_top: VirtualAddress,
    /// Размер user-стека (кратен 4К).
    pub user_stack_size: usize,
}

/// Ошибки валидации/загрузки `UserImage`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UserImageError {
    /// `user_stack_size` не кратен 4К или равен нулю, `user_stack_top` не выровнена на
    /// 4К, либо `user_stack_size` превышает `user_stack_top`.
    MisalignedStack,
    /// `init_bytes.len()` больше размера сегмента.
    InitBytesExceedMapped,
    /// Два сегмента пересекаются по VA-диапазону.
    OverlappingSegments,
    /// `entry` не лежит ни в одном из исполняемых сегментов.
    EntryNotInExecSegment,
    /// User-стек пересекается с одним из сегментов.
    StackOverlapsSegment,
    /// Ошибка маппинга / выделения фреймов.
    Mapping(MemoryMappingError),
}

impl From<MemoryMappingError> for UserImageError {
    fn from(value: MemoryMappingError) -> Self {
        UserImageError::Mapping(value)
    }
}

impl UserImage<'_> {
    /// VA-диапазон user-стека `[user_stack_top - user_stack_size, user_stack_top)`.
    pub fn user_stack(&self) -> Result<MemoryRange<PageAlignedVirtualAddress>, UserImageError> {
        let top = PageAlignedVirtualAddress::new(self.user_stack_top)
            .ok_or(UserImageError::MisalignedStack)?;
        let base = self
            .user_stack_top
            .as_usize()
            .checked_sub(self.user_stack_size)
            .and_then(PageAlignedVirtualAddress::from_usize)
            .ok_or(UserImageError::MisalignedStack)?;

        MemoryRange::from_bounds(base, top).ok_or(UserImageError::MisalignedStack)
    }

    /// Проверяет инварианты образа без выполнения каких-либо аллокаций.
    pub fn validate(&self) -> Result<(), UserImageError> {
        let stack = self.user_stack()?;
        // Границы сегментов выровнены, поэтому страница точки входа лежит в сегменте
        // вместе с ней.
        let entry_page = PageAlignedVirtualAddress::aligned_down(self.entry);

        let mut found_entry_in_exec = false;
        for (i, seg) in self.segments.iter().enumerate() {
            if seg.init_bytes.len() > seg.range.size().get() {
                return Err(UserImageError::InitBytesExceedMapped);
            }
            if seg.range.overlaps(&stack) {
                return Err(UserImageError::StackOverlapsSegment);
            }
            if self
                .segments
                .iter()
                .take(i)
                .any(|other| other.range.overlaps(&seg.range))
            {
                return Err(UserImageError::OverlappingSegments);
            }

            if seg.range.contains(entry_page) && segment_is_executable(seg.perms) {
                found_entry_in_exec = true;
            }
        }

        if !found_entry_in_exec {
            return Err(UserImageError::EntryNotInExecSegment);
        }
        Ok(())
    }
}

fn segment_is_executable(flags: MemFlags) -> bool {
    match flags {
        MemFlags::Cached(p) => matches!(p.user.executable, memory::mem_flags::Executable::Allowed),
        MemFlags::WriteCombining(_) | MemFlags::Device(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use core::num::NonZeroUsize;

    use super::*;

    const PAGE: usize = memory::PAGE_SIZE.get();

    fn span(va: usize, size: usize) -> MemoryRange<PageAlignedVirtualAddress> {
        PageAlignedVirtualAddress::from_usize(va)
            .zip(NonZeroUsize::new(size))
            .and_then(|(start, size)| MemoryRange::new(start, size))
            .expect("segment range in test")
    }

    fn rx_segment(va: usize, size: usize, init: &[u8]) -> UserSegment<'_> {
        UserSegment {
            range: span(va, size),
            init_bytes: init,
            perms: MemFlags::user_rx(),
        }
    }

    fn rw_segment(va: usize, size: usize, init: &[u8]) -> UserSegment<'_> {
        UserSegment {
            range: span(va, size),
            init_bytes: init,
            perms: MemFlags::user_rw(),
        }
    }

    fn make_image<'a>(segs: &'a [UserSegment<'a>], entry: usize) -> UserImage<'a> {
        UserImage {
            segments: segs,
            entry: VirtualAddress::new(entry),
            user_stack_top: VirtualAddress::new(0x1_0000_0000),
            user_stack_size: 4 * PAGE,
        }
    }

    #[test]
    fn validate_accepts_minimal_image() {
        let segs = [rx_segment(0x4000_0000, PAGE, &[0xAA; 8])];
        let image = make_image(&segs, 0x4000_0000);
        assert_eq!(image.validate(), Ok(()));
    }

    #[test]
    fn validate_rejects_misaligned_stack() {
        let segs = [rx_segment(0x4000_0000, PAGE, &[])];
        let image = UserImage {
            segments: &segs,
            entry: VirtualAddress::new(0x4000_0000),
            user_stack_top: VirtualAddress::new(0x1_0000_0001),
            user_stack_size: 4 * PAGE,
        };
        assert_eq!(image.validate(), Err(UserImageError::MisalignedStack));
    }

    #[test]
    fn validate_rejects_init_bytes_exceed_mapped() {
        let big = [0u8; PAGE + 10];
        let segs = [rx_segment(0x4000_0000, PAGE, &big)];
        let image = make_image(&segs, 0x4000_0000);
        assert_eq!(image.validate(), Err(UserImageError::InitBytesExceedMapped));
    }

    #[test]
    fn validate_rejects_overlapping_segments() {
        let segs = [
            rx_segment(0x4000_0000, 2 * PAGE, &[]),
            rw_segment(0x4000_0000 + PAGE, PAGE, &[]),
        ];
        let image = make_image(&segs, 0x4000_0000);
        assert_eq!(image.validate(), Err(UserImageError::OverlappingSegments));
    }

    #[test]
    fn validate_rejects_stack_overlapping_segment() {
        let segs = [rx_segment(0x1_0000_0000 - 2 * PAGE, 2 * PAGE, &[])];
        let image = UserImage {
            segments: &segs,
            entry: VirtualAddress::new(0x1_0000_0000 - 2 * PAGE),
            user_stack_top: VirtualAddress::new(0x1_0000_0000),
            user_stack_size: 4 * PAGE,
        };
        assert_eq!(image.validate(), Err(UserImageError::StackOverlapsSegment));
    }

    #[test]
    fn validate_rejects_entry_in_non_exec_segment() {
        let segs = [rw_segment(0x4000_0000, PAGE, &[])];
        let image = make_image(&segs, 0x4000_0000);
        assert_eq!(image.validate(), Err(UserImageError::EntryNotInExecSegment));
    }

    #[test]
    fn validate_rejects_entry_outside_segments() {
        let segs = [rx_segment(0x4000_0000, PAGE, &[])];
        let image = make_image(&segs, 0x5000_0000);
        assert_eq!(image.validate(), Err(UserImageError::EntryNotInExecSegment));
    }

    #[test]
    fn validate_rejects_zero_stack_size() {
        let segs = [rx_segment(0x4000_0000, PAGE, &[])];
        let image = UserImage {
            segments: &segs,
            entry: VirtualAddress::new(0x4000_0000),
            user_stack_top: VirtualAddress::new(0x1_0000_0000),
            user_stack_size: 0,
        };
        assert_eq!(image.validate(), Err(UserImageError::MisalignedStack));
    }

    #[test]
    fn validate_rejects_entry_on_exclusive_segment_end() {
        // entry == seg_end (exclusive граница) не считается точкой внутри сегмента.
        // Проверка `entry < seg_end` поэтому отвергает такой образ.
        let segs = [rx_segment(0x4000_0000, PAGE, &[])];
        let image = make_image(&segs, 0x4000_0000 + PAGE);
        assert_eq!(image.validate(), Err(UserImageError::EntryNotInExecSegment));
    }

    #[test]
    fn validate_accepts_two_non_overlapping_segments() {
        let segs = [
            rx_segment(0x4000_0000, PAGE, &[]),
            rw_segment(0x4000_0000 + PAGE, PAGE, &[]),
        ];
        let image = make_image(&segs, 0x4000_0000);
        assert_eq!(image.validate(), Ok(()));
    }
}
