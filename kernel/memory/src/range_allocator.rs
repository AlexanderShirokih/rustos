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
    /// Диапазон по запрошенному адресу не лежит внутри одного свободного диапазона арены.
    Occupied,
}

impl Display for AllocateError {
    fn fmt(&self, f: &mut Formatter<'_>) -> core::fmt::Result {
        match self {
            AllocateError::NotEnoughSpace => f.write_str("Range allocator arena exhausted"),
            AllocateError::UnalignedSize => f.write_str("Allocation size must be page-aligned"),
            AllocateError::OutOfSlots => f.write_str("Range allocator slot table is full"),
            AllocateError::Occupied => f.write_str("Requested range is not free"),
        }
    }
}

/// Ошибки операций над выданными диапазонами [`RangeAllocator`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RangeError {
    /// Нет выданного диапазона, который отвечает запросу: с той же базой и размером либо
    /// содержащего запрошенный поддиапазон.
    NotFound,
    /// Запрошенный размер не кратен размеру страницы.
    UnalignedSize,
    /// Таблице живых регионов не хватает места под остатки разрезанного диапазона.
    OutOfSlots,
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
            RangeError::OutOfSlots => f.write_str("Range allocator slot table is full"),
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

struct Replacement<Tag: Clone> {
    lo: usize,
    hi: usize,
    covering: core::ops::RangeInclusive<usize>,
    left: Option<AllocatedRange<Tag>>,
    middle: AllocatedRange<()>,
    right: Option<AllocatedRange<Tag>>,
}

impl<Tag: Clone> Replacement<Tag> {
    fn additional(&self) -> usize {
        let inserted = 1 + usize::from(self.left.is_some()) + usize::from(self.right.is_some());

        inserted.saturating_sub(self.hi - self.lo + 1)
    }
}

/// First-fit аллокатор VA-диапазонов. `free` принимает `base` и `size_bytes` в точности
/// как у выданного диапазона - иное сочетание отказывает [`RangeError::NotFound`].
/// Освобождённый диапазон сразу сливается с соседними свободными.
///
/// Выданный диапазон делится на части через [`split`](RangeAllocator::split) и
/// [`free_subrange`](RangeAllocator::free_subrange), а соседние выданные диапазоны
/// сливаются через [`merge_neighbors`](RangeAllocator::merge_neighbors). Несколько выданных
/// диапазонов подряд заменяет одним [`replace`](RangeAllocator::replace). Остатки
/// разрезания сохраняют тег исходного диапазона.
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

        Ok(self.insert_allocated(allocated))
    }

    /// Выдаёт диапазон `[base, base + size_bytes)`, который целиком лежит внутри одного
    /// свободного диапазона арены. Иначе - [`AllocateError::Occupied`].
    pub fn allocate_at(
        &mut self,
        base: PageAlignedVirtualAddress,
        size_bytes: NonZeroUsize,
        tag: Tag,
    ) -> Result<AllocatedRange<Tag>, AllocateError> {
        let pages = pages_of(size_bytes).ok_or(AllocateError::UnalignedSize)?;
        self.ensure_free_slot()?;
        let idx = self
            .free_index_containing(base, pages)
            .ok_or(AllocateError::Occupied)?;
        self.cut_free_range(idx, base, pages);

        Ok(self.insert_allocated(AllocatedRange {
            reserved_base: base,
            guard_pages: 0,
            base,
            pages,
            tag,
        }))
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
        match self.covering_indices(base, size_bytes)? {
            (first, last) if first == last => self.allocated.get(first).ok_or(RangeError::NotFound),
            _ => Err(RangeError::NotFound),
        }
    }

    /// Тег выданного диапазона с той же базой и размером для правки на месте.
    pub fn tag_mut(
        &mut self,
        base: PageAlignedVirtualAddress,
        size_bytes: NonZeroUsize,
    ) -> Result<&mut Tag, RangeError> {
        let idx = self.find_exact(base, size_bytes)?;
        let region = self.allocated.get_mut(idx).ok_or(RangeError::NotFound)?;

        Ok(&mut region.tag)
    }

    /// Отказывает так же, как [`split`](Self::split) того же поддиапазона, не меняя таблиц.
    /// Вызывающий проверяет место до затрат, которые нужны для тега поддиапазона.
    pub fn ensure_split_room(
        &self,
        base: PageAlignedVirtualAddress,
        size_bytes: NonZeroUsize,
    ) -> Result<(), RangeError> {
        let replacement = self.plan_within_one(base, size_bytes)?;

        self.ensure_room(replacement.additional())
    }

    /// Выделяет поддиапазон `[base, base + size_bytes)` выданного диапазона в отдельный
    /// диапазон с тегом `tag`. Защитные страницы исходного диапазона остаются у части с его
    /// базой. Остатки слева и справа требуют места в таблице, и при отказе таблицы не
    /// меняются.
    pub fn split(
        &mut self,
        base: PageAlignedVirtualAddress,
        size_bytes: NonZeroUsize,
        tag: Tag,
    ) -> Result<AllocatedRange<Tag>, RangeError> {
        let replacement = self.plan_within_one(base, size_bytes)?;
        self.ensure_room(replacement.additional())?;

        Ok(self.apply(replacement, tag))
    }

    /// Возвращает в арену поддиапазон `[base, base + size_bytes)` выданного диапазона.
    /// Остатки слева и справа требуют места в таблице сверх освобождённого диапазона, и
    /// при отказе таблицы не меняются.
    pub fn free_subrange(
        &mut self,
        base: PageAlignedVirtualAddress,
        size_bytes: NonZeroUsize,
    ) -> Result<(), RangeError> {
        let replacement = self.plan_within_one(base, size_bytes)?;
        self.ensure_room(replacement.additional().saturating_sub(1))?;

        let tag = self
            .allocated
            .get(replacement.lo)
            .ok_or(RangeError::NotFound)?
            .tag
            .clone();
        let idx = replacement.lo + usize::from(replacement.left.is_some());
        self.apply(replacement, tag);

        let removed = self.allocated.remove(idx);
        self.insert_free(
            removed.reserved_base,
            removed.pages.saturating_add(removed.guard_pages),
        );

        Ok(())
    }

    /// Сливает выданный диапазон с той же базой и размером с соседними вплотную
    /// диапазонами без защитных страниц, для тегов которых `mergeable` истинен. Итоговый
    /// диапазон получает тег левого из слитых.
    pub fn merge_neighbors(
        &mut self,
        base: PageAlignedVirtualAddress,
        size_bytes: NonZeroUsize,
        mergeable: impl Fn(&Tag) -> bool,
    ) -> Result<AllocatedRange<Tag>, RangeError> {
        let mut idx = self.find_exact(base, size_bytes)?;
        let right_idx = idx + 1;
        if let (Some(region), Some(right)) =
            (self.allocated.get(idx), self.allocated.get(right_idx))
            && adjacent_without_guard(region, right)
            && mergeable(&right.tag)
        {
            let right = self.allocated.remove(right_idx);
            if let Some(region) = self.allocated.get_mut(idx) {
                region.pages = region.pages.saturating_add(right.pages.get());
            }
        }
        if let Some(left_idx) = idx.checked_sub(1)
            && let (Some(left), Some(region)) =
                (self.allocated.get(left_idx), self.allocated.get(idx))
            && adjacent_without_guard(left, region)
            && mergeable(&left.tag)
        {
            let region = self.allocated.remove(idx);
            if let Some(left) = self.allocated.get_mut(left_idx) {
                left.pages = left.pages.saturating_add(region.pages.get());
            }
            idx = left_idx;
        }

        self.allocated.get(idx).cloned().ok_or(RangeError::NotFound)
    }

    /// Выданные диапазоны, которые вплотную покрывают `[base, base + size_bytes)`. Страница
    /// диапазона вне выданных диапазонов, в том числе защитная, даёт [`RangeError::NotFound`].
    pub fn covering(
        &self,
        base: PageAlignedVirtualAddress,
        size_bytes: NonZeroUsize,
    ) -> Result<&[AllocatedRange<Tag>], RangeError> {
        let (first, last) = self.covering_indices(base, size_bytes)?;

        self.allocated.get(first..=last).ok_or(RangeError::NotFound)
    }

    /// Выданные диапазоны, которые целиком лежат в `[base, base + size_bytes)`.
    pub fn within(
        &self,
        base: PageAlignedVirtualAddress,
        size_bytes: NonZeroUsize,
    ) -> &[AllocatedRange<Tag>] {
        let start = base.as_usize();
        let end = start.saturating_add(size_bytes.get());
        let first = self
            .allocated
            .partition_point(|r| r.base.as_usize() < start);
        let stop = self
            .allocated
            .partition_point(|r| r.end_va().as_usize() <= end);

        self.allocated
            .get(first..stop.max(first))
            .unwrap_or_default()
    }

    /// Отказывает так же, как [`replace`](Self::replace) того же диапазона, не меняя таблиц.
    pub fn ensure_replace_room(
        &self,
        base: PageAlignedVirtualAddress,
        size_bytes: NonZeroUsize,
        mergeable: impl Fn(&Tag) -> bool,
    ) -> Result<(), RangeError> {
        let replacement = self.plan_replacement(base, size_bytes, mergeable)?;

        self.ensure_room(replacement.additional())
    }

    /// Заменяет выданные диапазоны, которые вплотную покрывают `[base, base + size_bytes)`,
    /// одним диапазоном с тегом `tag`. Остатки краевых диапазонов сохраняют их теги. Новый
    /// диапазон сливается с остатками и соседними вплотную диапазонами без защитных страниц,
    /// для тегов которых `mergeable` истинен. Место в таблице считается по итогу слияния.
    ///
    /// `prepare` получает покрывающие диапазоны после проверки места и до изменения таблиц.
    /// Отказ проверки либо `prepare` таблицы не меняет.
    pub fn replace<E: From<RangeError>>(
        &mut self,
        base: PageAlignedVirtualAddress,
        size_bytes: NonZeroUsize,
        tag: Tag,
        mergeable: impl Fn(&Tag) -> bool,
        prepare: impl FnOnce(&[AllocatedRange<Tag>]) -> Result<(), E>,
    ) -> Result<AllocatedRange<Tag>, E> {
        let replacement = self.plan_replacement(base, size_bytes, mergeable)?;
        self.ensure_room(replacement.additional())?;
        prepare(
            self.allocated
                .get(replacement.covering.clone())
                .ok_or(RangeError::NotFound)?,
        )?;

        Ok(self.apply(replacement, tag))
    }

    fn covering_indices(
        &self,
        base: PageAlignedVirtualAddress,
        size_bytes: NonZeroUsize,
    ) -> Result<(usize, usize), RangeError> {
        pages_of(size_bytes).ok_or(RangeError::UnalignedSize)?;
        let start = base.as_usize();
        let end = start
            .checked_add(size_bytes.get())
            .ok_or(RangeError::NotFound)?;
        let first = self
            .allocated
            .partition_point(|r| r.base.as_usize() <= start)
            .checked_sub(1)
            .ok_or(RangeError::NotFound)?;
        let mut covered = self
            .allocated
            .get(first)
            .ok_or(RangeError::NotFound)?
            .end_va()
            .as_usize();
        if covered <= start {
            return Err(RangeError::NotFound);
        }

        let mut last = first;
        while covered < end {
            let next = self.allocated.get(last + 1).ok_or(RangeError::NotFound)?;
            // Защитные страницы лежат под базой диапазона, и его база дальше `covered`.
            if next.base.as_usize() != covered {
                return Err(RangeError::NotFound);
            }

            covered = next.end_va().as_usize();
            last += 1;
        }

        Ok((first, last))
    }

    fn plan_replacement(
        &self,
        base: PageAlignedVirtualAddress,
        size_bytes: NonZeroUsize,
        mergeable: impl Fn(&Tag) -> bool,
    ) -> Result<Replacement<Tag>, RangeError> {
        let (first_idx, last_idx) = self.covering_indices(base, size_bytes)?;
        let first = self.allocated.get(first_idx).ok_or(RangeError::NotFound)?;
        let last = self.allocated.get(last_idx).ok_or(RangeError::NotFound)?;
        let end = base.add_blocks(size_bytes.get() / PAGE_SIZE);
        let (mut lo, mut hi) = (first_idx, last_idx);
        let (mut start, mut finish) = (base, end);
        let (mut reserved_base, mut guard_pages) = (first.reserved_base, first.guard_pages);
        let mut left = NonZeroUsize::new((base.as_usize() - first.base.as_usize()) / PAGE_SIZE)
            .map(|pages| AllocatedRange {
                pages,
                ..first.clone()
            });
        let mut right = NonZeroUsize::new((last.end_va().as_usize() - end.as_usize()) / PAGE_SIZE)
            .map(|pages| AllocatedRange {
                reserved_base: end,
                guard_pages: 0,
                base: end,
                pages,
                tag: last.tag.clone(),
            });

        if left.is_some() {
            if mergeable(&first.tag) {
                start = first.base;
                left = None;
            } else {
                reserved_base = base;
                guard_pages = 0;
            }
        }

        if left.is_none()
            && guard_pages == 0
            && let Some(prev) = lo.checked_sub(1).and_then(|idx| self.allocated.get(idx))
            && prev.end_va().as_usize() == start.as_usize()
            && mergeable(&prev.tag)
        {
            lo -= 1;
            start = prev.base;
            reserved_base = prev.reserved_base;
            guard_pages = prev.guard_pages;
        }

        if right.is_some() && mergeable(&last.tag) {
            finish = last.base.add_blocks(last.pages.get());
            right = None;
        }

        if right.is_none()
            && let Some(next) = self.allocated.get(hi + 1)
            && next.guard_pages == 0
            && next.base.as_usize() == finish.as_usize()
            && mergeable(&next.tag)
        {
            hi += 1;
            finish = next.base.add_blocks(next.pages.get());
        }

        let pages = NonZeroUsize::new((finish.as_usize() - start.as_usize()) / PAGE_SIZE)
            .ok_or(RangeError::NotFound)?;

        Ok(Replacement {
            lo,
            hi,
            covering: first_idx..=last_idx,
            left,
            middle: AllocatedRange {
                reserved_base,
                guard_pages,
                base: start,
                pages,
                tag: (),
            },
            right,
        })
    }

    fn ensure_room(&self, additional: usize) -> Result<(), RangeError> {
        if self.allocated.len().saturating_add(additional) > self.capacity {
            return Err(RangeError::OutOfSlots);
        }

        Ok(())
    }

    fn plan_within_one(
        &self,
        base: PageAlignedVirtualAddress,
        size_bytes: NonZeroUsize,
    ) -> Result<Replacement<Tag>, RangeError> {
        self.lookup_containing(base, size_bytes)?;

        self.plan_replacement(base, size_bytes, |_| false)
    }

    fn apply(&mut self, replacement: Replacement<Tag>, tag: Tag) -> AllocatedRange<Tag> {
        let AllocatedRange {
            reserved_base,
            guard_pages,
            base,
            pages,
            ..
        } = replacement.middle;
        let middle = AllocatedRange {
            reserved_base,
            guard_pages,
            base,
            pages,
            tag,
        };
        let replaced = middle.clone();

        drop(
            self.allocated.splice(
                replacement.lo..=replacement.hi,
                [replacement.left, Some(middle), replacement.right]
                    .into_iter()
                    .flatten(),
            ),
        );

        replaced
    }

    fn free_index_containing(
        &self,
        base: PageAlignedVirtualAddress,
        pages: NonZeroUsize,
    ) -> Option<usize> {
        let start = base.as_usize();
        let end = start.checked_add(pages.get().checked_mul(PAGE_SIZE)?)?;
        let idx = self
            .free_ranges
            .partition_point(|r| r.base.as_usize() <= start)
            .checked_sub(1)?;
        let free = self.free_ranges.get(idx)?;

        (end <= free.end_va().as_usize()).then_some(idx)
    }

    fn cut_free_range(&mut self, idx: usize, base: PageAlignedVirtualAddress, pages: NonZeroUsize) {
        let Some(free) = self.free_ranges.get(idx).copied() else {
            return;
        };
        let end = base.add_blocks(pages.get());
        let left = NonZeroUsize::new((base.as_usize() - free.base.as_usize()) / PAGE_SIZE);
        let right = NonZeroUsize::new((free.end_va().as_usize() - end.as_usize()) / PAGE_SIZE)
            .map(|pages| FreeRange { base: end, pages });
        match (left, right) {
            (None, None) => {
                self.free_ranges.remove(idx);
            }
            (Some(left), right) => {
                if let Some(free) = self.free_ranges.get_mut(idx) {
                    free.pages = left;
                }
                if let Some(right) = right {
                    self.free_ranges.insert(idx + 1, right);
                }
            }
            (None, Some(right)) => {
                if let Some(free) = self.free_ranges.get_mut(idx) {
                    *free = right;
                }
            }
        }
    }

    fn insert_allocated(&mut self, allocated: AllocatedRange<Tag>) -> AllocatedRange<Tag> {
        let returned = allocated.clone();
        // Совпадение невозможно: диапазон был свободен.
        let pos = match self
            .allocated
            .binary_search_by_key(&allocated.base.as_usize(), |r| r.base.as_usize())
        {
            Ok(pos) | Err(pos) => pos,
        };
        self.allocated.insert(pos, allocated);

        returned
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

fn adjacent_without_guard<Tag: Clone>(
    left: &AllocatedRange<Tag>,
    right: &AllocatedRange<Tag>,
) -> bool {
    right.guard_pages == 0 && left.end_va().as_usize() == right.base.as_usize()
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
    fn tag_mut_updates_existing_region() {
        let mut a = allocator();
        let r = a.allocate(nz(PAGE_SIZE), 1).unwrap();
        *a.tag_mut(r.base(), nz(r.size_bytes())).unwrap() = 99;
        assert_eq!(*a.lookup(r.base(), nz(r.size_bytes())).unwrap().tag(), 99);
    }

    #[test]
    fn tag_mut_rejects_partial_match() {
        let mut a = allocator();
        let r = a.allocate(nz(2 * PAGE_SIZE), 0).unwrap();
        assert_eq!(
            a.tag_mut(r.base(), nz(PAGE_SIZE)).err(),
            Some(RangeError::NotFound)
        );
        assert_eq!(
            a.tag_mut(r.base(), nz(PAGE_SIZE + 1)).err(),
            Some(RangeError::UnalignedSize)
        );
    }

    fn page_va(page: usize) -> PageAlignedVirtualAddress {
        PageAlignedVirtualAddress::from_usize(REGION_START + page * PAGE_SIZE).unwrap()
    }

    fn layout_as_page_pages_tag(a: &RangeAllocator<u32>) -> Vec<(usize, usize, u32)> {
        a.allocated()
            .iter()
            .map(|r| {
                (
                    (r.base().as_usize() - REGION_START) / PAGE_SIZE,
                    r.pages().get(),
                    *r.tag(),
                )
            })
            .collect()
    }

    fn small_allocator(capacity: usize) -> RangeAllocator<u32> {
        RangeAllocator::with_capacity(
            PageAlignedVirtualAddress::from_usize(REGION_START).unwrap(),
            VirtualAddress::new(REGION_END),
            capacity,
        )
    }

    #[test]
    fn allocate_at_takes_range_inside_free_range() {
        let mut a = allocator();
        let r = a.allocate_at(page_va(2), nz(3 * PAGE_SIZE), 5).unwrap();
        assert_eq!(r.base(), page_va(2));
        assert_eq!(layout_as_page_pages_tag(&a), [(2, 3, 5)]);
        assert_eq!(a.free_ranges().len(), 2);
        assert_eq!(total_pages(&a), arena_pages(REGION_START, REGION_END));
        assert_eq!(a.allocate(nz(2 * PAGE_SIZE), 6).unwrap().base(), page_va(0));
        assert_eq!(a.allocate(nz(PAGE_SIZE), 7).unwrap().base(), page_va(5));
    }

    #[test]
    fn allocate_at_rejects_occupied_and_out_of_arena_ranges() {
        let mut a = allocator();
        a.allocate(nz(2 * PAGE_SIZE), 0).unwrap();
        assert_eq!(
            a.allocate_at(page_va(1), nz(2 * PAGE_SIZE), 1),
            Err(AllocateError::Occupied)
        );
        let last = PageAlignedVirtualAddress::from_usize(REGION_END - PAGE_SIZE).unwrap();
        assert_eq!(
            a.allocate_at(last, nz(2 * PAGE_SIZE), 1),
            Err(AllocateError::Occupied)
        );
        let below = PageAlignedVirtualAddress::from_usize(REGION_START - PAGE_SIZE).unwrap();
        assert_eq!(
            a.allocate_at(below, nz(PAGE_SIZE), 1),
            Err(AllocateError::Occupied)
        );
        assert_eq!(layout_as_page_pages_tag(&a), [(0, 2, 0)]);
    }

    #[test]
    fn split_carves_subrange_keeping_remainder_tags() {
        type Layout = &'static [(usize, usize, u32)];
        let cases: [(usize, usize, Layout); 4] = [
            (0, 1, &[(0, 1, 2), (1, 3, 1)]),
            (1, 2, &[(0, 1, 1), (1, 2, 2), (3, 1, 1)]),
            (3, 1, &[(0, 3, 1), (3, 1, 2)]),
            (0, 4, &[(0, 4, 2)]),
        ];
        for (offset, pages, expected) in cases {
            let mut a = allocator();
            a.allocate(nz(4 * PAGE_SIZE), 1).unwrap();
            let r = a.split(page_va(offset), nz(pages * PAGE_SIZE), 2).unwrap();
            assert_eq!(r.base(), page_va(offset));
            assert_eq!(layout_as_page_pages_tag(&a), expected);
            assert_eq!(total_pages(&a), arena_pages(REGION_START, REGION_END));
        }
    }

    #[test]
    fn split_without_room_for_remainders_leaves_tables_unchanged() {
        let mut a = small_allocator(2);
        a.allocate(nz(4 * PAGE_SIZE), 1).unwrap();
        let free_before = a.free_ranges().to_vec();
        assert_eq!(
            a.ensure_split_room(page_va(1), nz(PAGE_SIZE)),
            Err(RangeError::OutOfSlots)
        );
        assert_eq!(
            a.split(page_va(1), nz(PAGE_SIZE), 2),
            Err(RangeError::OutOfSlots)
        );
        assert_eq!(layout_as_page_pages_tag(&a), [(0, 4, 1)]);
        assert_eq!(a.free_ranges(), free_before);
        a.split(page_va(0), nz(PAGE_SIZE), 2).unwrap();
        assert_eq!(layout_as_page_pages_tag(&a), [(0, 1, 2), (1, 3, 1)]);
    }

    #[test]
    fn free_subrange_needs_room_only_for_extra_remainder() {
        let mut a = small_allocator(2);
        a.allocate(nz(4 * PAGE_SIZE), 1).unwrap();
        a.allocate(nz(PAGE_SIZE), 2).unwrap();
        let free_before = a.free_ranges().to_vec();
        assert_eq!(
            a.free_subrange(page_va(1), nz(PAGE_SIZE)),
            Err(RangeError::OutOfSlots)
        );
        assert_eq!(a.free_ranges(), free_before);

        a.free_subrange(page_va(4), nz(PAGE_SIZE)).unwrap();
        a.free_subrange(page_va(1), nz(2 * PAGE_SIZE)).unwrap();
        assert_eq!(layout_as_page_pages_tag(&a), [(0, 1, 1), (3, 1, 1)]);
        assert_eq!(total_pages(&a), arena_pages(REGION_START, REGION_END));
    }

    #[test]
    fn merge_neighbors_joins_both_sides() {
        let mut a = allocator();
        for page in 0..3 {
            a.allocate_at(page_va(page), nz(PAGE_SIZE), 0).unwrap();
        }
        let merged = a
            .merge_neighbors(page_va(1), nz(PAGE_SIZE), |tag| *tag == 0)
            .unwrap();
        assert_eq!(merged.base(), page_va(0));
        assert_eq!(layout_as_page_pages_tag(&a), [(0, 3, 0)]);
    }

    #[test]
    fn merge_neighbors_skips_rejected_and_guarded_neighbors() {
        let mut a = allocator();
        a.allocate_at(page_va(0), nz(PAGE_SIZE), 7).unwrap();
        a.allocate_at(page_va(1), nz(PAGE_SIZE), 0).unwrap();
        a.allocate_at(page_va(2), nz(PAGE_SIZE), 0).unwrap();
        a.allocate_guarded(nz(PAGE_SIZE), 1, 0).unwrap();
        a.merge_neighbors(page_va(1), nz(PAGE_SIZE), |tag| *tag == 0)
            .unwrap();
        assert_eq!(
            layout_as_page_pages_tag(&a),
            [(0, 1, 7), (1, 2, 0), (4, 1, 0)]
        );
    }

    const PREPARED: fn(&[AllocatedRange<u32>]) -> Result<(), RangeError> = |_| Ok(());

    fn allocator_with_layout(layout: &[(usize, usize, u32)]) -> RangeAllocator<u32> {
        let mut a = allocator();
        for &(page, pages, tag) in layout {
            a.allocate_at(page_va(page), nz(pages * PAGE_SIZE), tag)
                .unwrap();
        }
        a
    }

    #[test]
    fn replace_cuts_edge_ranges_keeping_their_tags() {
        type Layout = &'static [(usize, usize, u32)];
        let cases: [(usize, usize, Layout); 4] = [
            (2, 6, &[(0, 2, 1), (2, 6, 9), (8, 2, 3)]),
            (4, 2, &[(0, 4, 1), (4, 2, 9), (6, 4, 3)]),
            (
                1,
                2,
                &[(0, 1, 1), (1, 2, 9), (3, 1, 1), (4, 2, 2), (6, 4, 3)],
            ),
            (0, 10, &[(0, 10, 9)]),
        ];
        for (page, pages, expected) in cases {
            let mut a = allocator_with_layout(&[(0, 4, 1), (4, 2, 2), (6, 4, 3)]);
            let r = a
                .replace(page_va(page), nz(pages * PAGE_SIZE), 9, |_| false, PREPARED)
                .unwrap();
            assert_eq!(r.base(), page_va(page));
            assert_eq!(layout_as_page_pages_tag(&a), expected);
            assert_eq!(total_pages(&a), arena_pages(REGION_START, REGION_END));
        }
    }

    #[test]
    fn replace_merges_mergeable_remainders_and_neighbors() {
        let mut a = allocator_with_layout(&[(0, 2, 0), (2, 2, 1), (4, 2, 0), (6, 1, 0)]);
        let r = a
            .replace(page_va(1), nz(4 * PAGE_SIZE), 0, |tag| *tag == 0, PREPARED)
            .unwrap();
        assert_eq!(r.base(), page_va(0));
        assert_eq!(layout_as_page_pages_tag(&a), [(0, 7, 0)]);

        let mut a = allocator_with_layout(&[(0, 1, 0), (1, 2, 1), (3, 1, 0)]);
        a.replace(page_va(1), nz(2 * PAGE_SIZE), 0, |tag| *tag == 0, PREPARED)
            .unwrap();
        assert_eq!(layout_as_page_pages_tag(&a), [(0, 4, 0)]);
    }

    #[test]
    fn replace_keeps_guard_pages_of_first_range() {
        let mut a = allocator();
        let guarded = a.allocate_guarded(nz(2 * PAGE_SIZE), 1, 1).unwrap();
        a.replace(guarded.base(), nz(PAGE_SIZE), 2, |_| false, PREPARED)
            .unwrap();
        assert_eq!(layout_as_page_pages_tag(&a), [(1, 1, 2), (2, 1, 1)]);
        assert_eq!(total_pages(&a), arena_pages(REGION_START, REGION_END));
        a.free(guarded.base(), nz(PAGE_SIZE)).unwrap();
        assert_eq!(a.free_ranges().first().unwrap().base(), page_va(0));
    }

    #[test]
    fn covering_rejects_free_and_guard_pages() {
        let mut a = allocator_with_layout(&[(0, 1, 1), (1, 2, 2), (4, 1, 3)]);
        assert_eq!(a.covering(page_va(0), nz(3 * PAGE_SIZE)).unwrap().len(), 2);
        for (page, pages) in [(2, 2), (3, 1), (2, 3)] {
            assert_eq!(
                a.covering(page_va(page), nz(pages * PAGE_SIZE)),
                Err(RangeError::NotFound)
            );
        }
        let guarded = a.allocate_guarded(nz(PAGE_SIZE), 1, 4).unwrap();
        assert_eq!(guarded.base(), page_va(6));
        assert_eq!(
            a.covering(page_va(4), nz(3 * PAGE_SIZE)),
            Err(RangeError::NotFound)
        );
        assert_eq!(
            a.replace(page_va(4), nz(3 * PAGE_SIZE), 9, |_| false, PREPARED),
            Err(RangeError::NotFound)
        );
        assert_eq!(
            a.covering(page_va(0), nz(PAGE_SIZE + 1)),
            Err(RangeError::UnalignedSize)
        );
        let within: Vec<_> = a
            .within(page_va(1), nz(4 * PAGE_SIZE))
            .iter()
            .map(|r| *r.tag())
            .collect();
        assert_eq!(within, [2, 3]);
    }

    #[test]
    fn replace_counts_room_after_merging_and_prepares_before_change() {
        let mut a = small_allocator(3);
        a.allocate_at(page_va(0), nz(PAGE_SIZE), 7).unwrap();
        a.allocate_at(page_va(1), nz(2 * PAGE_SIZE), 1).unwrap();
        a.allocate_at(page_va(3), nz(PAGE_SIZE), 0).unwrap();
        let free_before = a.free_ranges().to_vec();
        assert_eq!(
            a.ensure_replace_room(page_va(2), nz(PAGE_SIZE), |_| false),
            Err(RangeError::OutOfSlots)
        );
        assert_eq!(
            a.replace(page_va(2), nz(PAGE_SIZE), 0, |_| false, PREPARED),
            Err(RangeError::OutOfSlots)
        );
        assert_eq!(
            a.replace(
                page_va(2),
                nz(PAGE_SIZE),
                0,
                |tag| *tag == 0,
                |_| { Err(RangeError::NotFound) }
            ),
            Err(RangeError::NotFound)
        );
        assert_eq!(
            layout_as_page_pages_tag(&a),
            [(0, 1, 7), (1, 2, 1), (3, 1, 0)]
        );
        assert_eq!(a.free_ranges(), free_before);

        a.replace(page_va(2), nz(PAGE_SIZE), 0, |tag| *tag == 0, PREPARED)
            .unwrap();
        assert_eq!(
            layout_as_page_pages_tag(&a),
            [(0, 1, 7), (1, 1, 1), (2, 2, 0)]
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
