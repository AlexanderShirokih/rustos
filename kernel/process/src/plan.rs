//! Подготовка per-process [`UserVmAllocator`] для свежесозданного user-процесса.

use io::MemoryRange;
use memory::{UserVmAllocator, virtual_address::PageAlignedVirtualAddress};

use crate::image::UserImage;

/// Готовит per-process [`UserVmAllocator`] на "дыре" между концом верхнего
/// сегмента образа и защитной страницей под user-стеком (отсюда выдаются
/// `memory_allocate` и `memory_map`). `None`, если дыры нет - у таких процессов оба системных
/// вызова всегда вернут `OutOfMemory`.
pub fn build_user_vm_allocator(image: &UserImage<'_>) -> Option<UserVmAllocator> {
    let window = userland::user_vm_window(
        image.segments.iter().map(|seg| {
            (
                seg.range.start().as_usize() as u64,
                seg.range.size().get() as u64,
            )
        }),
        image.user_stack_top.as_usize() as u64,
        image.user_stack_size as u64,
    )?;
    let arena =
        MemoryRange::from_bounds(page_va(window.start().get())?, page_va(window.end().get())?)?;

    Some(UserVmAllocator::new(arena))
}

fn page_va(raw: u64) -> Option<PageAlignedVirtualAddress> {
    PageAlignedVirtualAddress::from_usize(usize::try_from(raw).ok()?)
}

#[cfg(test)]
mod tests {
    use core::num::NonZeroUsize;

    use memory::{MemFlags, virtual_address::VirtualAddress};

    use super::*;
    use crate::image::{UserImage, UserSegment};

    const PAGE: usize = memory::PAGE_SIZE.get();
    const STACK_TOP: usize = 0x1_0000_0000;
    const STACK_SIZE: usize = 4 * PAGE;
    const STACK_BASE: usize = STACK_TOP - STACK_SIZE;

    fn rx_segment<'a>(va: usize, size: usize) -> UserSegment<'a> {
        let range = PageAlignedVirtualAddress::from_usize(va)
            .zip(NonZeroUsize::new(size))
            .and_then(|(start, size)| MemoryRange::new(start, size))
            .expect("segment range");

        UserSegment {
            range,
            init_bytes: &[],
            perms: MemFlags::user_rx(),
        }
    }

    fn make_image<'a>(segments: &'a [UserSegment<'a>]) -> UserImage<'a> {
        UserImage {
            segments,
            entry: VirtualAddress::new(0x4000_0000),
            user_stack_top: VirtualAddress::new(STACK_TOP),
            user_stack_size: STACK_SIZE,
        }
    }

    #[test]
    fn returns_none_when_no_segments() {
        let image = make_image(&[]);
        assert!(build_user_vm_allocator(&image).is_none());
    }

    #[test]
    fn returns_none_when_image_touches_stack() {
        let segs = [rx_segment(STACK_BASE - PAGE, PAGE)];
        let image = make_image(&segs);
        assert!(
            build_user_vm_allocator(&image).is_none(),
            "no gap between image and stack must yield None"
        );
    }

    #[test]
    fn returns_alloc_with_expected_bounds() {
        let seg_va = 0x4000_0000;
        let segs = [rx_segment(seg_va, PAGE)];
        let image = make_image(&segs);

        let alloc = build_user_vm_allocator(&image).expect("non-empty gap must produce allocator");
        assert_eq!(alloc.live_count(), 0);
        assert_eq!(alloc.arena().start().as_usize(), seg_va + PAGE);
        assert_eq!(alloc.arena().end().as_usize(), STACK_BASE - PAGE);
    }

    #[test]
    fn returns_none_when_segments_above_stack() {
        let segs = [rx_segment(STACK_TOP + PAGE, PAGE)];
        let image = make_image(&segs);
        assert!(
            build_user_vm_allocator(&image).is_none(),
            "highest_aligned >= stack_base must yield None"
        );
    }
}
