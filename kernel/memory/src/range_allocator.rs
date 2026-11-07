//! Generic-аллокатор переменных диапазонов виртуальных адресов.
//!
//! Управляет полуоткрытой ареной `[arena_start, arena_end)`, выдавая
//! постранично выровненные диапазоны произвольной длины. Освобождённые
//! диапазоны возвращаются обратно в пул и автоматически сливаются с
//! соседними свободными - фрагментация ограничена сверху количеством
//! живых регионов.

use alloc::vec::Vec;
use core::{
    fmt::{Display, Formatter},
    num::NonZeroUsize,
};

use crate::{
    aligned::Aligned,
    virtual_address::{PageAlignedVirtualAddress, VirtualAddress},
};

const PAGE_SIZE: usize = PageAlignedVirtualAddress::ALIGNMENT;

/// Дефолтный лимит одновременно живых регионов в реестре.
pub const DEFAULT_LIVE_REGION_CAPACITY: usize = 256;

const DEFAULT_PREALLOCATED_LIVE_REGIONS: usize = 4;
const DEFAULT_PREALLOCATED_FREE_RANGES: usize = DEFAULT_PREALLOCATED_LIVE_REGIONS + 1;

/// Ошибки [`RangeAllocator::allocate`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AllocateError {
    /// Ни один свободный диапазон арены не вмещает запрошенный размер.
    NotEnoughSpace,
    /// Запрошенный размер не кратен размеру страницы.
    UnalignedSize,
    /// Таблица живых регионов заполнена до `capacity`.
    OutOfSlots,
}

impl Display for AllocateError {
    fn fmt(&self, f: &mut Formatter<'_>) -> core::fmt::Result {
        match self {
            AllocateError::NotEnoughSpace => f.write_str("Range allocator arena exhausted"),
            AllocateError::UnalignedSize => f.write_str("Allocation size must be page-aligned"),
            AllocateError::OutOfSlots => f.write_str("Range allocator slot table is full"),
        }
    }
}

/// Ошибки [`RangeAllocator::free`], [`RangeAllocator::lookup`] и [`RangeAllocator::set_tag`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RangeError {
    /// По `base` нет аллоцированного диапазона с таким же `size_bytes` - несовпадение
    /// размера при верном `base` даёт тот же исход.
    NotFound,
    /// Запрошенный размер не кратен размеру страницы.
    UnalignedSize,
}

fn pages_of(size_bytes: NonZeroUsize) -> Option<NonZeroUsize> {
    if !size_bytes.get().is_multiple_of(PAGE_SIZE) {
        return None;
    }
    NonZeroUsize::new(size_bytes.get() / PAGE_SIZE)
}

impl Display for RangeError {
    fn fmt(&self, f: &mut Formatter<'_>) -> core::fmt::Result {
        match self {
            RangeError::NotFound => f.write_str("No allocated range matches the request"),
            RangeError::UnalignedSize => f.write_str("Range size must be page-aligned"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AllocatedRange<Tag: Clone> {
    reserved_base: PageAlignedVirtualAddress,
    guard_pages: usize,
    base: PageAlignedVirtualAddress,
    pages: NonZeroUsize,
    tag: Tag,
}

impl<Tag: Clone> AllocatedRange<Tag> {
    pub const fn base(&self) -> PageAlignedVirtualAddress {
        self.base
    }

    pub const fn pages(&self) -> NonZeroUsize {
        self.pages
    }

    pub const fn size_bytes(&self) -> usize {
        self.pages.get() * PAGE_SIZE
    }

    pub const fn end_va(&self) -> VirtualAddress {
        VirtualAddress::new(self.base.as_usize() + self.pages.get() * PAGE_SIZE)
    }

    pub fn tag(&self) -> &Tag {
        &self.tag
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FreeRange {
    base: PageAlignedVirtualAddress,
    pages: NonZeroUsize,
}

impl FreeRange {
    pub const fn base(&self) -> PageAlignedVirtualAddress {
        self.base
    }

    pub const fn pages(&self) -> NonZeroUsize {
        self.pages
    }

    pub const fn end_va(&self) -> VirtualAddress {
        VirtualAddress::new(self.base.as_usize() + self.pages.get() * PAGE_SIZE)
    }
}

/// First-fit аллокатор VA-диапазонов. `free` принимает `base` и `size_bytes` в точности
/// как у выданного диапазона - иное сочетание отказывает [`RangeError::NotFound`].
/// Освобождённый диапазон сразу сливается с соседними свободными.
pub struct RangeAllocator<Tag: Clone> {
    arena_start: PageAlignedVirtualAddress,
    arena_end: VirtualAddress,
    free_ranges: Vec<FreeRange>,
    allocated: Vec<AllocatedRange<Tag>>,
    capacity: usize,
}

impl<Tag: Clone> RangeAllocator<Tag> {
    pub fn new(start: PageAlignedVirtualAddress, end: VirtualAddress) -> Self {
        Self::with_capacity(start, end, DEFAULT_LIVE_REGION_CAPACITY)
    }

    pub fn with_capacity(
        start: PageAlignedVirtualAddress,
        end: VirtualAddress,
        capacity: usize,
    ) -> Self {
        let has_initial_free_range = end.as_usize() > start.as_usize();
        let mut free_ranges = Vec::with_capacity(Self::preallocated_free_ranges(
            capacity,
            has_initial_free_range,
        ));
        if has_initial_free_range {
            let pages = (end.as_usize() - start.as_usize()) / PAGE_SIZE;
            if let Some(pages) = NonZeroUsize::new(pages) {
                free_ranges.push(FreeRange { base: start, pages });
            }
        }
        Self {
            arena_start: start,
            arena_end: end,
            free_ranges,
            allocated: Vec::with_capacity(Self::preallocated_live_regions(capacity)),
            capacity,
        }
    }

    const fn preallocated_live_regions(capacity: usize) -> usize {
        if capacity < DEFAULT_PREALLOCATED_LIVE_REGIONS {
            capacity
        } else {
            DEFAULT_PREALLOCATED_LIVE_REGIONS
        }
    }

    const fn preallocated_free_ranges(capacity: usize, has_initial_free_range: bool) -> usize {
        if !has_initial_free_range {
            return 0;
        }

        let max_free_ranges = capacity.saturating_add(1);
        if max_free_ranges < DEFAULT_PREALLOCATED_FREE_RANGES {
            max_free_ranges
        } else {
            DEFAULT_PREALLOCATED_FREE_RANGES
        }
    }

    pub fn arena_start(&self) -> PageAlignedVirtualAddress {
        self.arena_start
    }

    pub fn arena_end(&self) -> VirtualAddress {
        self.arena_end
    }

    pub fn live_count(&self) -> usize {
        self.allocated.len()
    }

    pub fn allocated(&self) -> &[AllocatedRange<Tag>] {
        &self.allocated
    }

    pub fn free_ranges(&self) -> &[FreeRange] {
        &self.free_ranges
    }

    /// Отказывает [`AllocateError::OutOfSlots`], если таблица живых регионов заполнена.
    /// Вызывающий проверяет слот до затрат, которые нужны для тега будущего диапазона.
    /// Проверка не резервирует слот, и [`allocate`](Self::allocate) проверяет его снова.
    pub fn ensure_free_slot(&self) -> Result<(), AllocateError> {
        if self.allocated.len() >= self.capacity {
            return Err(AllocateError::OutOfSlots);
        }
        Ok(())
    }

    pub fn allocate(
        &mut self,
        size_bytes: NonZeroUsize,
        tag: Tag,
    ) -> Result<AllocatedRange<Tag>, AllocateError> {
        self.allocate_guarded(size_bytes, 0, tag)
    }

    /// Выдаёт диапазон `size_bytes` и оставляет под ним `guard_pages` страниц арены. Эти
    /// страницы не выдаются другим диапазонам, а [`free`](Self::free) возвращает их в пул
    /// вместе с диапазоном.
    pub fn allocate_guarded(
        &mut self,
        size_bytes: NonZeroUsize,
        guard_pages: usize,
        tag: Tag,
    ) -> Result<AllocatedRange<Tag>, AllocateError> {
        let requested_pages = pages_of(size_bytes).ok_or(AllocateError::UnalignedSize)?;
        let reserved_pages = requested_pages
            .checked_add(guard_pages)
            .ok_or(AllocateError::NotEnoughSpace)?;
        self.ensure_free_slot()?;

        // `None` в остатке означает точное совпадение с запрошенным размером.
        let (idx, reserved_base, remainder) = self
            .free_ranges
            .iter()
            .enumerate()
            .find_map(|(i, r)| {
                let remainder = r.pages.get().checked_sub(reserved_pages.get())?;
                Some((i, r.base, NonZeroUsize::new(remainder)))
            })
            .ok_or(AllocateError::NotEnoughSpace)?;

        match remainder {
            None => {
                self.free_ranges.remove(idx);
            }
            Some(remainder) => {
                // Сдвигаем свободный хвост вправо - сортировка сохраняется без resort-а.
                if let Some(free) = self.free_ranges.get_mut(idx) {
                    free.base = free.base.add_blocks(reserved_pages.get());
                    free.pages = remainder;
                }
            }
        }

        let picked_base = reserved_base.add_blocks(guard_pages);
        let allocated = AllocatedRange {
            reserved_base,
            guard_pages,
            base: picked_base,
            pages: requested_pages,
            tag,
        };
        let returned = allocated.clone();
        // Совпадение невозможно: диапазон был свободен.
        let pos = match self
            .allocated
            .binary_search_by_key(&picked_base.as_usize(), |r| r.base.as_usize())
        {
            Ok(pos) | Err(pos) => pos,
        };
        self.allocated.insert(pos, allocated);
        Ok(returned)
    }

    pub fn free(
        &mut self,
        base: PageAlignedVirtualAddress,
        size_bytes: NonZeroUsize,
    ) -> Result<AllocatedRange<Tag>, RangeError> {
        let idx = self.find_exact(base, size_bytes)?;
        let removed = self.allocated.remove(idx);
        self.insert_free(
            removed.reserved_base,
            removed.pages.saturating_add(removed.guard_pages),
        );
        Ok(removed)
    }

    pub fn lookup(
        &self,
        base: PageAlignedVirtualAddress,
        size_bytes: NonZeroUsize,
    ) -> Result<&AllocatedRange<Tag>, RangeError> {
        let idx = self.find_exact(base, size_bytes)?;
        self.allocated.get(idx).ok_or(RangeError::NotFound)
    }

    /// Выданный диапазон, который без учёта своих защитных страниц целиком содержит
    /// `[base, base + size_bytes)`. Размер, не кратный странице, даёт
    /// [`RangeError::UnalignedSize`], отсутствие такого диапазона - [`RangeError::NotFound`].
    pub fn lookup_containing(
        &self,
        base: PageAlignedVirtualAddress,
        size_bytes: NonZeroUsize,
    ) -> Result<&AllocatedRange<Tag>, RangeError> {
        pages_of(size_bytes).ok_or(RangeError::UnalignedSize)?;
        let end = base
            .as_usize()
            .checked_add(size_bytes.get())
            .ok_or(RangeError::NotFound)?;
        let idx = self
            .allocated
            .partition_point(|r| r.base.as_usize() <= base.as_usize())
            .checked_sub(1)
            .ok_or(RangeError::NotFound)?;
        let region = self.allocated.get(idx).ok_or(RangeError::NotFound)?;
        if end > region.end_va().as_usize() {
            return Err(RangeError::NotFound);
        }

        Ok(region)
    }

    pub fn set_tag(
        &mut self,
        base: PageAlignedVirtualAddress,
        size_bytes: NonZeroUsize,
        new_tag: Tag,
    ) -> Result<AllocatedRange<Tag>, RangeError> {
        let idx = self.find_exact(base, size_bytes)?;
        let region = self.allocated.get_mut(idx).ok_or(RangeError::NotFound)?;
        region.tag = new_tag;
        Ok(region.clone())
    }

    fn find_exact(
        &self,
        base: PageAlignedVirtualAddress,
        size_bytes: NonZeroUsize,
    ) -> Result<usize, RangeError> {
        let requested_pages = pages_of(size_bytes).ok_or(RangeError::UnalignedSize)?;
        let idx = self
            .allocated
            .binary_search_by_key(&base.as_usize(), |r| r.base.as_usize())
            .map_err(|_| RangeError::NotFound)?;
        let region = self.allocated.get(idx).ok_or(RangeError::NotFound)?;
        if region.pages != requested_pages {
            return Err(RangeError::NotFound);
        }
        Ok(idx)
    }

    fn insert_free(&mut self, base: PageAlignedVirtualAddress, pages: NonZeroUsize) {
        let base_usize = base.as_usize();
        let end_usize = base_usize + pages.get() * PAGE_SIZE;
        let pos = self
            .free_ranges
            .partition_point(|r| r.base.as_usize() < base_usize);

        let left_index = pos.checked_sub(1);
        let touches_left = left_index.is_some_and(|i| {
            self.free_ranges
                .get(i)
                .is_some_and(|r| r.end_va().as_usize() == base_usize)
        });
        let touches_right = self
            .free_ranges
            .get(pos)
            .is_some_and(|r| r.base.as_usize() == end_usize);

        match (left_index.filter(|_| touches_left), touches_right) {
            (Some(left_index), true) => {
                // touches_right истинен только когда get(pos) вернул элемент.
                let right_pages = self.free_ranges.get(pos).map_or(0, |r| r.pages.get());
                if let Some(left) = self.free_ranges.get_mut(left_index) {
                    left.pages = left
                        .pages
                        .saturating_add(pages.get())
                        .saturating_add(right_pages);
                }
                self.free_ranges.remove(pos);
            }
            (Some(left_index), false) => {
                if let Some(left) = self.free_ranges.get_mut(left_index) {
                    left.pages = left.pages.saturating_add(pages.get());
                }
            }
            (None, true) => {
                if let Some(right) = self.free_ranges.get_mut(pos) {
                    right.base = base;
                    right.pages = right.pages.saturating_add(pages.get());
                }
            }
            (None, false) => {
                self.free_ranges.insert(pos, FreeRange { base, pages });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REGION_START: usize = 0x4000_0000;
    const REGION_END: usize = 0x8000_0000;

    fn allocator() -> RangeAllocator<u32> {
        RangeAllocator::new(
            PageAlignedVirtualAddress::from_usize(REGION_START).unwrap(),
            VirtualAddress::new(REGION_END),
        )
    }

    fn nz(value: usize) -> NonZeroUsize {
        NonZeroUsize::new(value).expect("test value must be non-zero")
    }

    fn total_pages<Tag: Clone>(a: &RangeAllocator<Tag>) -> usize {
        let f: usize = a.free_ranges().iter().map(|r| r.pages().get()).sum();
        let l: usize = a
            .allocated()
            .iter()
            .map(|r| r.pages().get() + r.guard_pages)
            .sum();
        f + l
    }

    fn arena_pages(start: usize, end: usize) -> usize {
        (end - start) / PAGE_SIZE
    }

    #[test]
    fn preallocates_for_common_small_region_count() {
        // Контракт: запрошенная стартовая ёмкость для live-регионов выделяется
        // заранее (чтобы первые аллокации не дёргали аллокатор). Точную верхнюю
        // границу ёмкости не проверяем - это деталь стратегии роста Vec.
        let a = allocator();
        assert!(
            a.allocated.capacity() >= 4,
            "default allocator should preallocate a few live-region slots"
        );

        let small: RangeAllocator<u32> = RangeAllocator::with_capacity(
            PageAlignedVirtualAddress::from_usize(REGION_START).unwrap(),
            VirtualAddress::new(REGION_END),
            2,
        );
        assert!(
            small.allocated.capacity() >= 2,
            "allocator should preallocate the requested small live-region limit"
        );
    }

    #[test]
    fn new_empty_arena_rejects_allocate() {
        let mut a: RangeAllocator<u32> = RangeAllocator::new(
            PageAlignedVirtualAddress::from_usize(REGION_START).unwrap(),
            VirtualAddress::new(REGION_START),
        );
        assert!(a.free_ranges().is_empty());
        assert_eq!(
            a.allocate(nz(PAGE_SIZE), 0),
            Err(AllocateError::NotEnoughSpace)
        );
    }

    #[test]
    fn allocate_takes_from_single_free_range() {
        let mut a = allocator();
        let r = a.allocate(nz(2 * PAGE_SIZE), 7).unwrap();
        assert_eq!(r.base().as_usize(), REGION_START);
        assert_eq!(r.pages().get(), 2);
        assert_eq!(*r.tag(), 7);
        assert_eq!(a.allocated().len(), 1);
        assert_eq!(a.free_ranges().len(), 1);
        assert_eq!(
            a.free_ranges()[0].base().as_usize(),
            REGION_START + 2 * PAGE_SIZE
        );
    }

    #[test]
    fn allocate_then_lookup_finds_region() {
        let mut a = allocator();
        let r = a.allocate(nz(PAGE_SIZE), 42).unwrap();
        let found = a.lookup(r.base(), nz(r.size_bytes())).unwrap();
        assert_eq!(found.base(), r.base());
        assert_eq!(found.pages(), r.pages());
        assert_eq!(*found.tag(), 42);
    }

    #[test]
    fn allocate_unaligned_size_rejected() {
        let mut a = allocator();
        assert_eq!(
            a.allocate(nz(PAGE_SIZE + 1), 0),
            Err(AllocateError::UnalignedSize)
        );
    }

    #[test]
    fn allocate_returns_not_enough_space_when_arena_full() {
        let mut a: RangeAllocator<u32> = RangeAllocator::new(
            PageAlignedVirtualAddress::from_usize(REGION_START).unwrap(),
            VirtualAddress::new(REGION_START + 2 * PAGE_SIZE),
        );
        a.allocate(nz(PAGE_SIZE), 0).unwrap();
        a.allocate(nz(PAGE_SIZE), 0).unwrap();
        assert_eq!(
            a.allocate(nz(PAGE_SIZE), 0),
            Err(AllocateError::NotEnoughSpace)
        );
    }

    #[test]
    fn allocate_returns_out_of_slots_when_capacity_reached() {
        let mut a: RangeAllocator<u32> = RangeAllocator::with_capacity(
            PageAlignedVirtualAddress::from_usize(REGION_START).unwrap(),
            VirtualAddress::new(REGION_END),
            2,
        );
        a.allocate(nz(PAGE_SIZE), 0).unwrap();
        assert_eq!(a.ensure_free_slot(), Ok(()));
        a.allocate(nz(PAGE_SIZE), 0).unwrap();
        assert_eq!(a.ensure_free_slot(), Err(AllocateError::OutOfSlots));
        assert_eq!(a.allocate(nz(PAGE_SIZE), 0), Err(AllocateError::OutOfSlots));
    }

    #[test]
    fn allocate_first_fit_picks_first_sufficient() {
        // A=1, B=3, C=1, D=2, E=1 - освобождаем B и D, разделённые занятым C;
        // E удерживает D от слияния с "хвостом" арены. Получаем три отдельных
        // свободных диапазона разного размера. Запрос на 2 страницы должен
        // уйти в B (первый достаточно большой), не в D (оптимальный по best-fit).
        let mut a = allocator();
        let _ra = a.allocate(nz(PAGE_SIZE), 0).unwrap();
        let rb = a.allocate(nz(3 * PAGE_SIZE), 0).unwrap();
        let _rc = a.allocate(nz(PAGE_SIZE), 0).unwrap();
        let rd = a.allocate(nz(2 * PAGE_SIZE), 0).unwrap();
        let _re = a.allocate(nz(PAGE_SIZE), 0).unwrap();
        a.free(rb.base(), nz(rb.size_bytes())).unwrap();
        a.free(rd.base(), nz(rd.size_bytes())).unwrap();
        assert_eq!(a.free_ranges().len(), 3);
        assert_eq!(a.free_ranges()[0].pages().get(), 3);
        assert_eq!(a.free_ranges()[1].pages().get(), 2);

        let new = a.allocate(nz(2 * PAGE_SIZE), 9).unwrap();
        assert_eq!(new.base(), rb.base());
    }

    #[test]
    fn allocate_smaller_than_free_range_splits_remainder() {
        let mut a = allocator();
        let r1 = a.allocate(nz(PAGE_SIZE), 0).unwrap();
        let r2 = a.allocate(nz(PAGE_SIZE), 0).unwrap();
        assert_eq!(r2.base().as_usize(), r1.base().as_usize() + PAGE_SIZE);
        assert_eq!(a.free_ranges().len(), 1);
        assert_eq!(
            a.free_ranges()[0].base().as_usize(),
            REGION_START + 2 * PAGE_SIZE
        );
    }

    #[test]
    fn allocate_exact_match_consumes_whole_free_range() {
        let mut a: RangeAllocator<u32> = RangeAllocator::new(
            PageAlignedVirtualAddress::from_usize(REGION_START).unwrap(),
            VirtualAddress::new(REGION_START + 2 * PAGE_SIZE),
        );
        a.allocate(nz(2 * PAGE_SIZE), 0).unwrap();
        assert!(a.free_ranges().is_empty());
    }

    #[test]
    fn guard_page_is_not_handed_to_next_allocation() {
        let mut a = allocator();
        let guarded = a.allocate_guarded(nz(2 * PAGE_SIZE), 1, 0).unwrap();
        assert_eq!(guarded.base().as_usize(), REGION_START + PAGE_SIZE);
        assert_eq!(guarded.pages().get(), 2);

        let next = a.allocate(nz(PAGE_SIZE), 0).unwrap();
        assert_eq!(next.base().as_usize(), REGION_START + 3 * PAGE_SIZE);
    }

    #[test]
    fn guarded_allocation_needs_room_for_guard_pages() {
        let mut a: RangeAllocator<u32> = RangeAllocator::new(
            PageAlignedVirtualAddress::from_usize(REGION_START).unwrap(),
            VirtualAddress::new(REGION_START + 2 * PAGE_SIZE),
        );
        assert_eq!(
            a.allocate_guarded(nz(2 * PAGE_SIZE), 1, 0),
            Err(AllocateError::NotEnoughSpace)
        );

        a.allocate_guarded(nz(PAGE_SIZE), 1, 0).unwrap();
        assert!(a.free_ranges().is_empty());
    }

    #[test]
    fn free_returns_guard_pages_to_the_pool() {
        let mut a = allocator();
        let total = arena_pages(REGION_START, REGION_END);
        let first = a.allocate(nz(PAGE_SIZE), 0).unwrap();
        let guarded = a.allocate_guarded(nz(PAGE_SIZE), 1, 0).unwrap();
        assert_eq!(total_pages(&a), total);

        a.free(guarded.base(), nz(guarded.size_bytes())).unwrap();
        assert_eq!(total_pages(&a), total);
        assert_eq!(a.free_ranges().len(), 1);
        assert_eq!(
            a.free_ranges()[0].base().as_usize(),
            first.end_va().as_usize()
        );

        a.free(first.base(), nz(first.size_bytes())).unwrap();
        assert_eq!(a.free_ranges()[0].pages().get(), total);
    }

    #[test]
    fn free_unknown_base_returns_not_found() {
        let mut a = allocator();
        let bogus = PageAlignedVirtualAddress::from_usize(REGION_START + 16 * PAGE_SIZE).unwrap();
        assert_eq!(a.free(bogus, nz(PAGE_SIZE)), Err(RangeError::NotFound));
    }

    #[test]
    fn free_known_base_wrong_size_returns_not_found() {
        let mut a = allocator();
        let r = a.allocate(nz(2 * PAGE_SIZE), 0).unwrap();
        assert_eq!(a.free(r.base(), nz(PAGE_SIZE)), Err(RangeError::NotFound));
    }

    #[test]
    fn free_unaligned_size_rejected() {
        let mut a = allocator();
        let r = a.allocate(nz(PAGE_SIZE), 0).unwrap();
        assert_eq!(
            a.free(r.base(), nz(PAGE_SIZE + 1)),
            Err(RangeError::UnalignedSize)
        );
    }

    #[test]
    fn free_returns_tag_of_removed_region() {
        let mut a = allocator();
        let r = a.allocate(nz(PAGE_SIZE), 123).unwrap();
        let removed = a.free(r.base(), nz(r.size_bytes())).unwrap();
        assert_eq!(*removed.tag(), 123);
    }

    #[test]
    fn free_then_allocate_reuses_va() {
        let mut a = allocator();
        let r = a.allocate(nz(PAGE_SIZE), 0).unwrap();
        a.free(r.base(), nz(r.size_bytes())).unwrap();
        let again = a.allocate(nz(PAGE_SIZE), 0).unwrap();
        assert_eq!(again.base(), r.base());
    }

    #[test]
    fn free_coalesces_with_left_neighbor() {
        let mut a = allocator();
        let ra = a.allocate(nz(PAGE_SIZE), 0).unwrap();
        let rb = a.allocate(nz(PAGE_SIZE), 0).unwrap();
        // Сначала освобождается B. Получится отдельный free между A и хвостом арены.
        a.free(rb.base(), nz(rb.size_bytes())).unwrap();
        // free A: должен слиться вправо с диапазоном B (а тот в свою очередь
        // с хвостом арены) - итого один свободный диапазон.
        a.free(ra.base(), nz(ra.size_bytes())).unwrap();
        assert_eq!(a.free_ranges().len(), 1);
        assert_eq!(a.free_ranges()[0].base().as_usize(), REGION_START);
    }

    #[test]
    fn free_coalesces_with_right_neighbor() {
        let mut a = allocator();
        let ra = a.allocate(nz(PAGE_SIZE), 0).unwrap();
        let rb = a.allocate(nz(PAGE_SIZE), 0).unwrap();
        // free A первым -> coalesce справа невозможен (B ещё занят), но слева
        // тоже нет соседа: A на самом краю арены. Получаем отдельный free [A].
        a.free(ra.base(), nz(ra.size_bytes())).unwrap();
        // free B: соседство справа (хвост арены) и слева (только что освобождённый A).
        a.free(rb.base(), nz(rb.size_bytes())).unwrap();
        assert_eq!(a.free_ranges().len(), 1);
    }

    #[test]
    fn free_coalesces_both_sides() {
        let mut a = allocator();
        let ra = a.allocate(nz(PAGE_SIZE), 0).unwrap();
        let rb = a.allocate(nz(PAGE_SIZE), 0).unwrap();
        let rc = a.allocate(nz(PAGE_SIZE), 0).unwrap();
        a.free(ra.base(), nz(ra.size_bytes())).unwrap();
        a.free(rc.base(), nz(rc.size_bytes())).unwrap();
        a.free(rb.base(), nz(rb.size_bytes())).unwrap();
        assert_eq!(a.free_ranges().len(), 1);
        assert_eq!(a.free_ranges()[0].base().as_usize(), REGION_START);
        assert_eq!(
            a.free_ranges()[0].pages().get(),
            arena_pages(REGION_START, REGION_END)
        );
    }

    #[test]
    fn free_no_neighbor_inserts_isolated_range() {
        // Сценарий, где освобождаемый диапазон не касается ни одного из
        // существующих свободных. Возможен только при наличии "дыры"
        // занятых регионов вокруг - alloc A, alloc B, alloc C, alloc D, alloc E,
        // free B, free D -> между B и D остаётся занятый C, а далее E и хвост.
        // Освобождение C тогда коалесцится с обеими сторонами; здесь же
        // мы тестируем "изолированное" free B, при котором ни слева, ни справа
        // нет свободных соседей.
        let mut a = allocator();
        let _ra = a.allocate(nz(PAGE_SIZE), 0).unwrap();
        let rb = a.allocate(nz(PAGE_SIZE), 0).unwrap();
        let _rc = a.allocate(nz(PAGE_SIZE), 0).unwrap();
        let free_count_before = a.free_ranges().len();
        a.free(rb.base(), nz(rb.size_bytes())).unwrap();
        assert_eq!(a.free_ranges().len(), free_count_before + 1);
    }

    #[test]
    fn total_pages_invariant_holds() {
        let mut a = allocator();
        let total = arena_pages(REGION_START, REGION_END);
        assert_eq!(total_pages(&a), total);

        let r1 = a.allocate(nz(2 * PAGE_SIZE), 0).unwrap();
        assert_eq!(total_pages(&a), total);
        let r2 = a.allocate(nz(PAGE_SIZE), 0).unwrap();
        assert_eq!(total_pages(&a), total);
        let r3 = a.allocate(nz(4 * PAGE_SIZE), 0).unwrap();
        assert_eq!(total_pages(&a), total);
        a.free(r2.base(), nz(r2.size_bytes())).unwrap();
        assert_eq!(total_pages(&a), total);
        let r4 = a.allocate(nz(PAGE_SIZE), 0).unwrap();
        assert_eq!(total_pages(&a), total);
        a.free(r1.base(), nz(r1.size_bytes())).unwrap();
        assert_eq!(total_pages(&a), total);
        a.free(r3.base(), nz(r3.size_bytes())).unwrap();
        assert_eq!(total_pages(&a), total);
        a.free(r4.base(), nz(r4.size_bytes())).unwrap();
        assert_eq!(total_pages(&a), total);
        assert_eq!(a.free_ranges().len(), 1);
        assert_eq!(a.free_ranges()[0].pages().get(), total);
    }

    #[test]
    fn free_ranges_remain_sorted_after_random_ops() {
        let mut a = allocator();
        let r1 = a.allocate(nz(PAGE_SIZE), 0).unwrap();
        let r2 = a.allocate(nz(PAGE_SIZE), 0).unwrap();
        let r3 = a.allocate(nz(PAGE_SIZE), 0).unwrap();
        let r4 = a.allocate(nz(PAGE_SIZE), 0).unwrap();
        let r5 = a.allocate(nz(PAGE_SIZE), 0).unwrap();
        a.free(r3.base(), nz(r3.size_bytes())).unwrap();
        a.free(r1.base(), nz(r1.size_bytes())).unwrap();
        a.free(r5.base(), nz(r5.size_bytes())).unwrap();
        let _ = (r2, r4);
        for w in a.free_ranges().windows(2) {
            assert!(w[0].base().as_usize() < w[1].base().as_usize());
            assert!(w[0].end_va().as_usize() < w[1].base().as_usize());
        }
    }

    #[test]
    fn allocated_remains_sorted_after_random_ops() {
        let mut a = allocator();
        let r1 = a.allocate(nz(PAGE_SIZE), 0).unwrap();
        let r2 = a.allocate(nz(PAGE_SIZE), 0).unwrap();
        let r3 = a.allocate(nz(PAGE_SIZE), 0).unwrap();
        a.free(r2.base(), nz(r2.size_bytes())).unwrap();
        let r4 = a.allocate(nz(PAGE_SIZE), 0).unwrap();
        let _ = (r1, r3, r4);
        for w in a.allocated().windows(2) {
            assert!(w[0].base().as_usize() < w[1].base().as_usize());
        }
    }

    #[test]
    fn set_tag_updates_existing_region() {
        let mut a = allocator();
        let r = a.allocate(nz(PAGE_SIZE), 1).unwrap();
        let updated = a.set_tag(r.base(), nz(r.size_bytes()), 99).unwrap();
        assert_eq!(*updated.tag(), 99);
        assert_eq!(*a.lookup(r.base(), nz(r.size_bytes())).unwrap().tag(), 99);
    }

    #[test]
    fn set_tag_rejects_partial_match() {
        let mut a = allocator();
        let r = a.allocate(nz(2 * PAGE_SIZE), 0).unwrap();
        assert_eq!(
            a.set_tag(r.base(), nz(PAGE_SIZE), 5),
            Err(RangeError::NotFound)
        );
    }

    #[test]
    fn set_tag_unaligned_size_rejected() {
        let mut a = allocator();
        let r = a.allocate(nz(PAGE_SIZE), 0).unwrap();
        assert_eq!(
            a.set_tag(r.base(), nz(PAGE_SIZE + 1), 5),
            Err(RangeError::UnalignedSize)
        );
    }

    #[test]
    fn lookup_unaligned_size_rejected() {
        let mut a = allocator();
        let r = a.allocate(nz(PAGE_SIZE), 0).unwrap();
        assert_eq!(
            a.lookup(r.base(), nz(PAGE_SIZE + 1)),
            Err(RangeError::UnalignedSize)
        );
    }

    #[test]
    fn lookup_containing_finds_subrange_anywhere_in_region() {
        let mut a = allocator();
        a.allocate(nz(PAGE_SIZE), 1).unwrap();
        let r = a.allocate(nz(4 * PAGE_SIZE), 2).unwrap();
        a.allocate(nz(PAGE_SIZE), 3).unwrap();
        for (first_page, pages) in [(0, 1), (1, 2), (3, 1), (0, 4)] {
            let found = a
                .lookup_containing(r.base().add_blocks(first_page), nz(pages * PAGE_SIZE))
                .unwrap();
            assert_eq!(found.base(), r.base());
            assert_eq!(*found.tag(), 2);
        }
    }

    #[test]
    fn lookup_containing_rejects_range_outside_one_region() {
        let mut a = allocator();
        let guarded = a.allocate_guarded(nz(PAGE_SIZE), 1, 0).unwrap();
        let r = a.allocate(nz(2 * PAGE_SIZE), 0).unwrap();
        let free = r.base().add_blocks(2);
        assert_eq!(
            a.lookup_containing(r.base().add_blocks(1), nz(2 * PAGE_SIZE)),
            Err(RangeError::NotFound)
        );
        assert_eq!(
            a.lookup_containing(free, nz(PAGE_SIZE)),
            Err(RangeError::NotFound)
        );
        let guard_page = PageAlignedVirtualAddress::from_usize(REGION_START).unwrap();
        assert_eq!(guarded.base(), guard_page.add_blocks(1));
        assert_eq!(
            a.lookup_containing(guard_page, nz(PAGE_SIZE)),
            Err(RangeError::NotFound)
        );
        assert_eq!(
            a.lookup_containing(r.base(), nz(PAGE_SIZE + 1)),
            Err(RangeError::UnalignedSize)
        );
    }
}
