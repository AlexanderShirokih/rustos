//! Generic-аллокатор переменных диапазонов виртуальных адресов.
//!
//! Управляет ареной и выдаёт из неё постранично выровненные диапазоны произвольной длины.
//! Освобождённые диапазоны возвращаются обратно в пул и автоматически сливаются с
//! соседними свободными - фрагментация ограничена сверху количеством
//! живых регионов.

use alloc::vec::Vec;
use core::{
    fmt::{Display, Formatter},
    num::NonZeroUsize,
};

use io::MemoryRange;

use crate::{PAGE_SIZE, page_round_up, virtual_address::PageAlignedVirtualAddress};

type Range = MemoryRange<PageAlignedVirtualAddress>;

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
    /// Нет выданного диапазона, который отвечает запросу: равного запрошенному либо
    /// содержащего его.
    NotFound,
    /// Таблице живых регионов не хватает места под остатки разрезанного диапазона.
    OutOfSlots,
}

impl Display for RangeError {
    fn fmt(&self, f: &mut Formatter<'_>) -> core::fmt::Result {
        match self {
            RangeError::NotFound => f.write_str("No allocated range matches the request"),
            RangeError::OutOfSlots => f.write_str("Range allocator slot table is full"),
        }
    }
}

/// Выданный диапазон. `reserved` кончается там же, где `range`, и начинается с его
/// защитных страниц.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AllocatedRange<Tag: Clone> {
    reserved: Range,
    range: Range,
    tag: Tag,
}

impl<Tag: Clone> AllocatedRange<Tag> {
    pub fn range(&self) -> MemoryRange<PageAlignedVirtualAddress> {
        self.range
    }

    pub fn tag(&self) -> &Tag {
        &self.tag
    }

    const fn unguarded(range: Range, tag: Tag) -> Self {
        Self {
            reserved: range,
            range,
            tag,
        }
    }

    fn from_bounds(
        reserved_start: PageAlignedVirtualAddress,
        start: PageAlignedVirtualAddress,
        end: PageAlignedVirtualAddress,
        tag: Tag,
    ) -> Option<Self> {
        Some(Self {
            reserved: MemoryRange::from_bounds(reserved_start, end)?,
            range: MemoryRange::from_bounds(start, end)?,
            tag,
        })
    }

    fn is_unguarded(&self) -> bool {
        self.reserved.start() == self.range.start()
    }

    fn absorb(&mut self, next: Range) {
        if let (Some(reserved), Some(range)) = (self.reserved.merge(&next), self.range.merge(&next))
        {
            self.reserved = reserved;
            self.range = range;
        }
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

struct LeftEdge<Tag: Clone> {
    lo: usize,
    reserved_start: PageAlignedVirtualAddress,
    start: PageAlignedVirtualAddress,
    left: Option<AllocatedRange<Tag>>,
}

struct RightEdge<Tag: Clone> {
    hi: usize,
    end: PageAlignedVirtualAddress,
    right: Option<AllocatedRange<Tag>>,
}

impl<Tag: Clone> Replacement<Tag> {
    fn additional(&self) -> usize {
        let inserted = 1 + usize::from(self.left.is_some()) + usize::from(self.right.is_some());

        inserted.saturating_sub(self.hi - self.lo + 1)
    }
}

/// First-fit аллокатор VA-диапазонов. `free` принимает диапазон, в точности равный
/// выданному - иной отказывает [`RangeError::NotFound`].
/// Освобождённый диапазон сразу сливается с соседними свободными.
///
/// Выданный диапазон делится на части через [`split`](RangeAllocator::split) и
/// [`free_subrange`](RangeAllocator::free_subrange), а соседние выданные диапазоны
/// сливаются через [`merge_neighbors`](RangeAllocator::merge_neighbors). Несколько выданных
/// диапазонов подряд заменяет одним [`replace`](RangeAllocator::replace). Остатки
/// разрезания сохраняют тег исходного диапазона.
pub struct RangeAllocator<Tag: Clone> {
    arena: Range,
    free_ranges: Vec<Range>,
    allocated: Vec<AllocatedRange<Tag>>,
    capacity: usize,
}

impl<Tag: Clone> RangeAllocator<Tag> {
    pub fn new(arena: MemoryRange<PageAlignedVirtualAddress>) -> Self {
        Self::with_capacity(arena, DEFAULT_LIVE_REGION_CAPACITY)
    }

    pub fn with_capacity(arena: MemoryRange<PageAlignedVirtualAddress>, capacity: usize) -> Self {
        let mut free_ranges = Vec::with_capacity(Self::preallocated_free_ranges(capacity));
        free_ranges.push(arena);

        Self {
            arena,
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

    const fn preallocated_free_ranges(capacity: usize) -> usize {
        let max_free_ranges = capacity.saturating_add(1);
        if max_free_ranges < DEFAULT_PREALLOCATED_FREE_RANGES {
            max_free_ranges
        } else {
            DEFAULT_PREALLOCATED_FREE_RANGES
        }
    }

    pub fn arena(&self) -> MemoryRange<PageAlignedVirtualAddress> {
        self.arena
    }

    pub fn live_count(&self) -> usize {
        self.allocated.len()
    }

    pub fn allocated(&self) -> &[AllocatedRange<Tag>] {
        &self.allocated
    }

    pub fn free_ranges(&self) -> &[MemoryRange<PageAlignedVirtualAddress>] {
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
        if page_round_up(size_bytes) != Some(size_bytes) {
            return Err(AllocateError::UnalignedSize);
        }
        let guard = guard_pages
            .checked_mul(PAGE_SIZE.get())
            .ok_or(AllocateError::NotEnoughSpace)?;
        self.ensure_free_slot()?;

        let (idx, (reserved, range)) = self
            .free_ranges
            .iter()
            .enumerate()
            .find_map(|(idx, free)| Some((idx, place_guarded(free, guard, size_bytes)?)))
            .ok_or(AllocateError::NotEnoughSpace)?;
        self.cut_free_range(idx, reserved);

        Ok(self.insert_allocated(AllocatedRange {
            reserved,
            range,
            tag,
        }))
    }

    /// Выдаёт `range`, который целиком лежит внутри одного свободного диапазона арены.
    /// Иначе - [`AllocateError::Occupied`].
    pub fn allocate_at(
        &mut self,
        range: MemoryRange<PageAlignedVirtualAddress>,
        tag: Tag,
    ) -> Result<AllocatedRange<Tag>, AllocateError> {
        self.ensure_free_slot()?;
        let idx = self
            .free_index_containing(range)
            .ok_or(AllocateError::Occupied)?;
        self.cut_free_range(idx, range);

        Ok(self.insert_allocated(AllocatedRange::unguarded(range, tag)))
    }

    pub fn free(
        &mut self,
        range: MemoryRange<PageAlignedVirtualAddress>,
    ) -> Result<AllocatedRange<Tag>, RangeError> {
        let idx = self.find_exact(range)?;
        let removed = self.allocated.remove(idx);
        self.insert_free(removed.reserved);

        Ok(removed)
    }

    pub fn lookup(
        &self,
        range: MemoryRange<PageAlignedVirtualAddress>,
    ) -> Result<&AllocatedRange<Tag>, RangeError> {
        let idx = self.find_exact(range)?;

        self.allocated.get(idx).ok_or(RangeError::NotFound)
    }

    /// Выданный диапазон, который без учёта своих защитных страниц целиком содержит
    /// `range`. Отсутствие такого диапазона даёт [`RangeError::NotFound`].
    pub fn lookup_containing(
        &self,
        range: MemoryRange<PageAlignedVirtualAddress>,
    ) -> Result<&AllocatedRange<Tag>, RangeError> {
        match self.covering_indices(range)? {
            (first, last) if first == last => self.allocated.get(first).ok_or(RangeError::NotFound),
            _ => Err(RangeError::NotFound),
        }
    }

    /// Тег выданного диапазона, равного `range`, для правки на месте.
    pub fn tag_mut(
        &mut self,
        range: MemoryRange<PageAlignedVirtualAddress>,
    ) -> Result<&mut Tag, RangeError> {
        let idx = self.find_exact(range)?;
        let region = self.allocated.get_mut(idx).ok_or(RangeError::NotFound)?;

        Ok(&mut region.tag)
    }

    /// Отказывает так же, как [`split`](Self::split) того же поддиапазона, не меняя таблиц.
    /// Вызывающий проверяет место до затрат, которые нужны для тега поддиапазона.
    pub fn ensure_split_room(
        &self,
        range: MemoryRange<PageAlignedVirtualAddress>,
    ) -> Result<(), RangeError> {
        let replacement = self.plan_within_one(range)?;

        self.ensure_room(replacement.additional())
    }

    /// Выделяет поддиапазон `range` выданного диапазона в отдельный диапазон с тегом
    /// `tag`. Защитные страницы исходного диапазона остаются у части с его базой. Остатки
    /// слева и справа требуют места в таблице, и при отказе таблицы не меняются.
    pub fn split(
        &mut self,
        range: MemoryRange<PageAlignedVirtualAddress>,
        tag: Tag,
    ) -> Result<AllocatedRange<Tag>, RangeError> {
        let replacement = self.plan_within_one(range)?;
        self.ensure_room(replacement.additional())?;

        Ok(self.apply(replacement, tag))
    }

    /// Возвращает в арену поддиапазон `range` выданного диапазона. Остатки слева и справа
    /// требуют места в таблице сверх освобождённого диапазона, и при отказе таблицы не
    /// меняются.
    pub fn free_subrange(
        &mut self,
        range: MemoryRange<PageAlignedVirtualAddress>,
    ) -> Result<(), RangeError> {
        let replacement = self.plan_within_one(range)?;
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
        self.insert_free(removed.reserved);

        Ok(())
    }

    /// Сливает выданный диапазон, равный `range`, с соседними вплотную диапазонами без
    /// защитных страниц, для тегов которых `mergeable` истинен. Итоговый диапазон получает
    /// тег левого из слитых.
    pub fn merge_neighbors(
        &mut self,
        range: MemoryRange<PageAlignedVirtualAddress>,
        mergeable: impl Fn(&Tag) -> bool,
    ) -> Result<AllocatedRange<Tag>, RangeError> {
        let mut idx = self.find_exact(range)?;
        let right_idx = idx + 1;
        if let (Some(region), Some(right)) =
            (self.allocated.get(idx), self.allocated.get(right_idx))
            && adjacent_without_guard(region, right)
            && mergeable(&right.tag)
        {
            let right = self.allocated.remove(right_idx);
            if let Some(region) = self.allocated.get_mut(idx) {
                region.absorb(right.range);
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
                left.absorb(region.range);
            }
            idx = left_idx;
        }

        self.allocated.get(idx).cloned().ok_or(RangeError::NotFound)
    }

    /// Выданные диапазоны, которые вплотную покрывают `range`. Страница `range` вне
    /// выданных диапазонов, в том числе защитная, даёт [`RangeError::NotFound`].
    pub fn covering(
        &self,
        range: MemoryRange<PageAlignedVirtualAddress>,
    ) -> Result<&[AllocatedRange<Tag>], RangeError> {
        let (first, last) = self.covering_indices(range)?;

        self.allocated.get(first..=last).ok_or(RangeError::NotFound)
    }

    /// Выданные диапазоны, которые целиком лежат в `range`.
    pub fn within(&self, range: MemoryRange<PageAlignedVirtualAddress>) -> &[AllocatedRange<Tag>] {
        let first = self
            .allocated
            .partition_point(|r| r.range.start() < range.start());
        let stop = self
            .allocated
            .partition_point(|r| r.range.end() <= range.end());

        self.allocated
            .get(first..stop.max(first))
            .unwrap_or_default()
    }

    /// Отказывает так же, как [`replace`](Self::replace) того же диапазона, не меняя таблиц.
    pub fn ensure_replace_room(
        &self,
        range: MemoryRange<PageAlignedVirtualAddress>,
        mergeable: impl Fn(&Tag) -> bool,
    ) -> Result<(), RangeError> {
        let replacement = self.plan_replacement(range, mergeable)?;

        self.ensure_room(replacement.additional())
    }

    /// Заменяет выданные диапазоны, которые вплотную покрывают `range`, одним диапазоном с
    /// тегом `tag`. Остатки краевых диапазонов сохраняют их теги. Новый диапазон сливается
    /// с остатками и соседними вплотную диапазонами без защитных страниц, для тегов
    /// которых `mergeable` истинен. Место в таблице считается по итогу слияния.
    ///
    /// `prepare` получает покрывающие диапазоны после проверки места и до изменения таблиц.
    /// Отказ проверки либо `prepare` таблицы не меняет.
    pub fn replace<E: From<RangeError>>(
        &mut self,
        range: MemoryRange<PageAlignedVirtualAddress>,
        tag: Tag,
        mergeable: impl Fn(&Tag) -> bool,
        prepare: impl FnOnce(&[AllocatedRange<Tag>]) -> Result<(), E>,
    ) -> Result<AllocatedRange<Tag>, E> {
        let replacement = self.plan_replacement(range, mergeable)?;
        self.ensure_room(replacement.additional())?;
        prepare(
            self.allocated
                .get(replacement.covering.clone())
                .ok_or(RangeError::NotFound)?,
        )?;

        Ok(self.apply(replacement, tag))
    }

    fn covering_indices(&self, range: Range) -> Result<(usize, usize), RangeError> {
        let first = self
            .allocated
            .partition_point(|r| r.range.start() <= range.start())
            .checked_sub(1)
            .ok_or(RangeError::NotFound)?;
        let mut covered = self
            .allocated
            .get(first)
            .ok_or(RangeError::NotFound)?
            .range
            .end();
        if covered <= range.start() {
            return Err(RangeError::NotFound);
        }

        let mut last = first;
        while covered < range.end() {
            let next = self.allocated.get(last + 1).ok_or(RangeError::NotFound)?;
            // Защитные страницы лежат под базой диапазона, и его база дальше `covered`.
            if next.range.start() != covered {
                return Err(RangeError::NotFound);
            }

            covered = next.range.end();
            last += 1;
        }

        Ok((first, last))
    }

    fn plan_replacement(
        &self,
        range: Range,
        mergeable: impl Fn(&Tag) -> bool,
    ) -> Result<Replacement<Tag>, RangeError> {
        let (first_idx, last_idx) = self.covering_indices(range)?;
        let left = self.plan_left_edge(first_idx, range.start(), &mergeable)?;
        let right = self.plan_right_edge(last_idx, range.end(), &mergeable)?;
        let middle = AllocatedRange::from_bounds(left.reserved_start, left.start, right.end, ())
            .ok_or(RangeError::NotFound)?;

        Ok(Replacement {
            lo: left.lo,
            hi: right.hi,
            covering: first_idx..=last_idx,
            left: left.left,
            middle,
            right: right.right,
        })
    }

    fn plan_left_edge(
        &self,
        first_idx: usize,
        start: PageAlignedVirtualAddress,
        mergeable: &impl Fn(&Tag) -> bool,
    ) -> Result<LeftEdge<Tag>, RangeError> {
        let first = self.allocated.get(first_idx).ok_or(RangeError::NotFound)?;
        let mut lo = first_idx;
        let (mut reserved_start, mut new_start) = (first.reserved.start(), start);
        let mut left = AllocatedRange::from_bounds(
            first.reserved.start(),
            first.range.start(),
            start,
            first.tag.clone(),
        );

        if left.is_some() {
            if mergeable(&first.tag) {
                new_start = first.range.start();
                left = None;
            } else {
                reserved_start = start;
            }
        }

        if left.is_none()
            && reserved_start == new_start
            && let Some(prev) = lo.checked_sub(1).and_then(|idx| self.allocated.get(idx))
            && prev.range.end() == new_start
            && mergeable(&prev.tag)
        {
            lo -= 1;
            new_start = prev.range.start();
            reserved_start = prev.reserved.start();
        }

        Ok(LeftEdge {
            lo,
            reserved_start,
            start: new_start,
            left,
        })
    }

    fn plan_right_edge(
        &self,
        last_idx: usize,
        end: PageAlignedVirtualAddress,
        mergeable: &impl Fn(&Tag) -> bool,
    ) -> Result<RightEdge<Tag>, RangeError> {
        let last = self.allocated.get(last_idx).ok_or(RangeError::NotFound)?;
        let mut hi = last_idx;
        let mut finish = end;
        let mut right = MemoryRange::from_bounds(end, last.range.end())
            .map(|part| AllocatedRange::unguarded(part, last.tag.clone()));

        if right.is_some() && mergeable(&last.tag) {
            finish = last.range.end();
            right = None;
        }

        if right.is_none()
            && let Some(next) = self.allocated.get(hi + 1)
            && next.is_unguarded()
            && next.range.start() == finish
            && mergeable(&next.tag)
        {
            hi += 1;
            finish = next.range.end();
        }

        Ok(RightEdge {
            hi,
            end: finish,
            right,
        })
    }

    fn ensure_room(&self, additional: usize) -> Result<(), RangeError> {
        if self.allocated.len().saturating_add(additional) > self.capacity {
            return Err(RangeError::OutOfSlots);
        }

        Ok(())
    }

    fn plan_within_one(&self, range: Range) -> Result<Replacement<Tag>, RangeError> {
        self.lookup_containing(range)?;

        self.plan_replacement(range, |_| false)
    }

    fn apply(&mut self, replacement: Replacement<Tag>, tag: Tag) -> AllocatedRange<Tag> {
        let middle = AllocatedRange {
            reserved: replacement.middle.reserved,
            range: replacement.middle.range,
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

    fn free_index_containing(&self, range: Range) -> Option<usize> {
        let idx = self
            .free_ranges
            .partition_point(|free| free.start() <= range.start())
            .checked_sub(1)?;

        self.free_ranges
            .get(idx)?
            .contains_range(&range)
            .then_some(idx)
    }

    fn cut_free_range(&mut self, idx: usize, range: Range) {
        let Some(free) = self.free_ranges.get(idx).copied() else {
            return;
        };
        let left = MemoryRange::from_bounds(free.start(), range.start());
        let right = MemoryRange::from_bounds(range.end(), free.end());

        drop(
            self.free_ranges
                .splice(idx..=idx, [left, right].into_iter().flatten()),
        );
    }

    fn insert_allocated(&mut self, allocated: AllocatedRange<Tag>) -> AllocatedRange<Tag> {
        let returned = allocated.clone();
        // Совпадение невозможно: диапазон был свободен.
        let pos = match self
            .allocated
            .binary_search_by_key(&allocated.range.start(), |r| r.range.start())
        {
            Ok(pos) | Err(pos) => pos,
        };
        self.allocated.insert(pos, allocated);

        returned
    }

    fn find_exact(&self, range: Range) -> Result<usize, RangeError> {
        let idx = self
            .allocated
            .binary_search_by_key(&range.start(), |r| r.range.start())
            .map_err(|_| RangeError::NotFound)?;
        let region = self.allocated.get(idx).ok_or(RangeError::NotFound)?;
        if region.range != range {
            return Err(RangeError::NotFound);
        }

        Ok(idx)
    }

    fn insert_free(&mut self, range: Range) {
        let pos = self
            .free_ranges
            .partition_point(|free| free.start() < range.start());
        let (mut lo, mut hi, mut merged) = (pos, pos, range);
        if let Some(left_idx) = pos.checked_sub(1)
            && let Some(joined) = self
                .free_ranges
                .get(left_idx)
                .and_then(|left| left.merge(&merged))
        {
            (lo, merged) = (left_idx, joined);
        }
        if let Some(joined) = self
            .free_ranges
            .get(pos)
            .and_then(|right| right.merge(&merged))
        {
            (hi, merged) = (pos + 1, joined);
        }

        drop(self.free_ranges.splice(lo..hi, [merged]));
    }
}

fn place_guarded(free: &Range, guard: usize, size_bytes: NonZeroUsize) -> Option<(Range, Range)> {
    let start = match NonZeroUsize::new(guard) {
        Some(guard) => MemoryRange::new(free.start(), guard)?.end(),
        None => free.start(),
    };
    let range = MemoryRange::new(start, size_bytes)?;
    let reserved = MemoryRange::from_bounds(free.start(), range.end())?;

    free.contains_range(&reserved).then_some((reserved, range))
}

fn adjacent_without_guard<Tag: Clone>(
    left: &AllocatedRange<Tag>,
    right: &AllocatedRange<Tag>,
) -> bool {
    right.is_unguarded() && left.range.end() == right.range.start()
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE_SIZE: usize = crate::PAGE_SIZE.get();
    const REGION_START: usize = 0x4000_0000;
    const REGION_END: usize = 0x8000_0000;

    fn span(start: usize, end: usize) -> MemoryRange<PageAlignedVirtualAddress> {
        MemoryRange::from_bounds(
            PageAlignedVirtualAddress::from_usize(start).unwrap(),
            PageAlignedVirtualAddress::from_usize(end).unwrap(),
        )
        .unwrap()
    }

    fn pages(first: usize, count: usize) -> MemoryRange<PageAlignedVirtualAddress> {
        MemoryRange::new(page_va(first), nz(count * PAGE_SIZE)).unwrap()
    }

    fn allocator() -> RangeAllocator<u32> {
        RangeAllocator::new(span(REGION_START, REGION_END))
    }

    fn nz(value: usize) -> NonZeroUsize {
        NonZeroUsize::new(value).expect("test value must be non-zero")
    }

    fn total_pages<Tag: Clone>(a: &RangeAllocator<Tag>) -> usize {
        let f: usize = a.free_ranges().iter().map(MemoryRange::page_count).sum();
        let l: usize = a.allocated().iter().map(|r| r.reserved.page_count()).sum();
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

        let small: RangeAllocator<u32> =
            RangeAllocator::with_capacity(span(REGION_START, REGION_END), 2);
        assert!(
            small.allocated.capacity() >= 2,
            "allocator should preallocate the requested small live-region limit"
        );
    }

    #[test]
    fn allocate_takes_from_single_free_range() {
        let mut a = allocator();
        let r = a.allocate(nz(2 * PAGE_SIZE), 7).unwrap();
        assert_eq!(r.range().start().as_usize(), REGION_START);
        assert_eq!(r.range().page_count(), 2);
        assert_eq!(*r.tag(), 7);
        assert_eq!(a.allocated().len(), 1);
        assert_eq!(a.free_ranges().len(), 1);
        assert_eq!(
            a.free_ranges()[0].start().as_usize(),
            REGION_START + 2 * PAGE_SIZE
        );
    }

    #[test]
    fn allocate_then_lookup_finds_region() {
        let mut a = allocator();
        let r = a.allocate(nz(PAGE_SIZE), 42).unwrap();
        let found = a.lookup(r.range()).unwrap();
        assert_eq!(found.range(), r.range());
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
        let mut a: RangeAllocator<u32> =
            RangeAllocator::new(span(REGION_START, REGION_START + 2 * PAGE_SIZE));
        a.allocate(nz(PAGE_SIZE), 0).unwrap();
        a.allocate(nz(PAGE_SIZE), 0).unwrap();
        assert_eq!(
            a.allocate(nz(PAGE_SIZE), 0),
            Err(AllocateError::NotEnoughSpace)
        );
    }

    #[test]
    fn allocate_returns_out_of_slots_when_capacity_reached() {
        let mut a: RangeAllocator<u32> =
            RangeAllocator::with_capacity(span(REGION_START, REGION_END), 2);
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
        a.free(rb.range()).unwrap();
        a.free(rd.range()).unwrap();
        assert_eq!(a.free_ranges().len(), 3);
        assert_eq!(a.free_ranges()[0].page_count(), 3);
        assert_eq!(a.free_ranges()[1].page_count(), 2);

        let new = a.allocate(nz(2 * PAGE_SIZE), 9).unwrap();
        assert_eq!(new.range().start(), rb.range().start());
    }

    #[test]
    fn allocate_smaller_than_free_range_splits_remainder() {
        let mut a = allocator();
        let r1 = a.allocate(nz(PAGE_SIZE), 0).unwrap();
        let r2 = a.allocate(nz(PAGE_SIZE), 0).unwrap();
        assert_eq!(
            r2.range().start().as_usize(),
            r1.range().start().as_usize() + PAGE_SIZE
        );
        assert_eq!(a.free_ranges().len(), 1);
        assert_eq!(
            a.free_ranges()[0].start().as_usize(),
            REGION_START + 2 * PAGE_SIZE
        );
    }

    #[test]
    fn allocate_exact_match_consumes_whole_free_range() {
        let mut a: RangeAllocator<u32> =
            RangeAllocator::new(span(REGION_START, REGION_START + 2 * PAGE_SIZE));
        a.allocate(nz(2 * PAGE_SIZE), 0).unwrap();
        assert!(a.free_ranges().is_empty());
    }

    #[test]
    fn guard_page_is_not_handed_to_next_allocation() {
        let mut a = allocator();
        let guarded = a.allocate_guarded(nz(2 * PAGE_SIZE), 1, 0).unwrap();
        assert_eq!(guarded.range().start().as_usize(), REGION_START + PAGE_SIZE);
        assert_eq!(guarded.range().page_count(), 2);

        let next = a.allocate(nz(PAGE_SIZE), 0).unwrap();
        assert_eq!(
            next.range().start().as_usize(),
            REGION_START + 3 * PAGE_SIZE
        );
    }

    #[test]
    fn guarded_allocation_needs_room_for_guard_pages() {
        let mut a: RangeAllocator<u32> =
            RangeAllocator::new(span(REGION_START, REGION_START + 2 * PAGE_SIZE));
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

        a.free(guarded.range()).unwrap();
        assert_eq!(total_pages(&a), total);
        assert_eq!(a.free_ranges().len(), 1);
        assert_eq!(
            a.free_ranges()[0].start().as_usize(),
            first.range().end().as_usize()
        );

        a.free(first.range()).unwrap();
        assert_eq!(a.free_ranges()[0].page_count(), total);
    }

    #[test]
    fn free_unknown_base_returns_not_found() {
        let mut a = allocator();
        let bogus = PageAlignedVirtualAddress::from_usize(REGION_START + 16 * PAGE_SIZE).unwrap();
        assert_eq!(
            a.free(MemoryRange::new(bogus, nz(PAGE_SIZE)).unwrap()),
            Err(RangeError::NotFound)
        );
    }

    #[test]
    fn free_known_base_wrong_size_returns_not_found() {
        let mut a = allocator();
        let r = a.allocate(nz(2 * PAGE_SIZE), 0).unwrap();
        let head = MemoryRange::new(r.range().start(), nz(PAGE_SIZE)).unwrap();
        assert_eq!(a.free(head), Err(RangeError::NotFound));
    }

    #[test]
    fn free_returns_tag_of_removed_region() {
        let mut a = allocator();
        let r = a.allocate(nz(PAGE_SIZE), 123).unwrap();
        let removed = a.free(r.range()).unwrap();
        assert_eq!(*removed.tag(), 123);
    }

    #[test]
    fn free_then_allocate_reuses_va() {
        let mut a = allocator();
        let r = a.allocate(nz(PAGE_SIZE), 0).unwrap();
        a.free(r.range()).unwrap();
        let again = a.allocate(nz(PAGE_SIZE), 0).unwrap();
        assert_eq!(again.range().start(), r.range().start());
    }

    #[test]
    fn free_coalesces_with_left_neighbor() {
        let mut a = allocator();
        let ra = a.allocate(nz(PAGE_SIZE), 0).unwrap();
        let rb = a.allocate(nz(PAGE_SIZE), 0).unwrap();
        // Сначала освобождается B. Получится отдельный free между A и хвостом арены.
        a.free(rb.range()).unwrap();
        // free A: должен слиться вправо с диапазоном B (а тот в свою очередь
        // с хвостом арены) - итого один свободный диапазон.
        a.free(ra.range()).unwrap();
        assert_eq!(a.free_ranges().len(), 1);
        assert_eq!(a.free_ranges()[0].start().as_usize(), REGION_START);
    }

    #[test]
    fn free_coalesces_with_right_neighbor() {
        let mut a = allocator();
        let ra = a.allocate(nz(PAGE_SIZE), 0).unwrap();
        let rb = a.allocate(nz(PAGE_SIZE), 0).unwrap();
        // free A первым -> coalesce справа невозможен (B ещё занят), но слева
        // тоже нет соседа: A на самом краю арены. Получаем отдельный free [A].
        a.free(ra.range()).unwrap();
        // free B: соседство справа (хвост арены) и слева (только что освобождённый A).
        a.free(rb.range()).unwrap();
        assert_eq!(a.free_ranges().len(), 1);
    }

    #[test]
    fn free_coalesces_both_sides() {
        let mut a = allocator();
        let ra = a.allocate(nz(PAGE_SIZE), 0).unwrap();
        let rb = a.allocate(nz(PAGE_SIZE), 0).unwrap();
        let rc = a.allocate(nz(PAGE_SIZE), 0).unwrap();
        a.free(ra.range()).unwrap();
        a.free(rc.range()).unwrap();
        a.free(rb.range()).unwrap();
        assert_eq!(a.free_ranges().len(), 1);
        assert_eq!(a.free_ranges()[0].start().as_usize(), REGION_START);
        assert_eq!(
            a.free_ranges()[0].page_count(),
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
        a.free(rb.range()).unwrap();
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
        a.free(r2.range()).unwrap();
        assert_eq!(total_pages(&a), total);
        let r4 = a.allocate(nz(PAGE_SIZE), 0).unwrap();
        assert_eq!(total_pages(&a), total);
        a.free(r1.range()).unwrap();
        assert_eq!(total_pages(&a), total);
        a.free(r3.range()).unwrap();
        assert_eq!(total_pages(&a), total);
        a.free(r4.range()).unwrap();
        assert_eq!(total_pages(&a), total);
        assert_eq!(a.free_ranges().len(), 1);
        assert_eq!(a.free_ranges()[0].page_count(), total);
    }

    #[test]
    fn free_ranges_remain_sorted_after_random_ops() {
        let mut a = allocator();
        let r1 = a.allocate(nz(PAGE_SIZE), 0).unwrap();
        let r2 = a.allocate(nz(PAGE_SIZE), 0).unwrap();
        let r3 = a.allocate(nz(PAGE_SIZE), 0).unwrap();
        let r4 = a.allocate(nz(PAGE_SIZE), 0).unwrap();
        let r5 = a.allocate(nz(PAGE_SIZE), 0).unwrap();
        a.free(r3.range()).unwrap();
        a.free(r1.range()).unwrap();
        a.free(r5.range()).unwrap();
        let _ = (r2, r4);
        for w in a.free_ranges().windows(2) {
            assert!(w[0].end() < w[1].start());
        }
    }

    #[test]
    fn allocated_remains_sorted_after_random_ops() {
        let mut a = allocator();
        let r1 = a.allocate(nz(PAGE_SIZE), 0).unwrap();
        let r2 = a.allocate(nz(PAGE_SIZE), 0).unwrap();
        let r3 = a.allocate(nz(PAGE_SIZE), 0).unwrap();
        a.free(r2.range()).unwrap();
        let r4 = a.allocate(nz(PAGE_SIZE), 0).unwrap();
        let _ = (r1, r3, r4);
        for w in a.allocated().windows(2) {
            assert!(w[0].range().start() < w[1].range().start());
        }
    }

    #[test]
    fn tag_mut_updates_existing_region() {
        let mut a = allocator();
        let r = a.allocate(nz(PAGE_SIZE), 1).unwrap();
        *a.tag_mut(r.range()).unwrap() = 99;
        assert_eq!(*a.lookup(r.range()).unwrap().tag(), 99);
    }

    #[test]
    fn tag_mut_rejects_partial_match() {
        let mut a = allocator();
        let r = a.allocate(nz(2 * PAGE_SIZE), 0).unwrap();
        let head = MemoryRange::new(r.range().start(), nz(PAGE_SIZE)).unwrap();
        assert_eq!(a.tag_mut(head).err(), Some(RangeError::NotFound));
    }

    fn page_va(page: usize) -> PageAlignedVirtualAddress {
        PageAlignedVirtualAddress::from_usize(REGION_START + page * PAGE_SIZE).unwrap()
    }

    fn layout_as_page_pages_tag(a: &RangeAllocator<u32>) -> Vec<(usize, usize, u32)> {
        a.allocated()
            .iter()
            .map(|r| {
                (
                    (r.range().start().as_usize() - REGION_START) / PAGE_SIZE,
                    r.range().page_count(),
                    *r.tag(),
                )
            })
            .collect()
    }

    fn small_allocator(capacity: usize) -> RangeAllocator<u32> {
        RangeAllocator::with_capacity(span(REGION_START, REGION_END), capacity)
    }

    #[test]
    fn allocate_at_takes_range_inside_free_range() {
        let mut a = allocator();
        let r = a.allocate_at(pages(2, 3), 5).unwrap();
        assert_eq!(r.range().start(), page_va(2));
        assert_eq!(layout_as_page_pages_tag(&a), [(2, 3, 5)]);
        assert_eq!(a.free_ranges().len(), 2);
        assert_eq!(total_pages(&a), arena_pages(REGION_START, REGION_END));
        assert_eq!(
            a.allocate(nz(2 * PAGE_SIZE), 6).unwrap().range().start(),
            page_va(0)
        );
        assert_eq!(
            a.allocate(nz(PAGE_SIZE), 7).unwrap().range().start(),
            page_va(5)
        );
    }

    #[test]
    fn allocate_at_rejects_occupied_and_out_of_arena_ranges() {
        let mut a = allocator();
        a.allocate(nz(2 * PAGE_SIZE), 0).unwrap();
        assert_eq!(a.allocate_at(pages(1, 2), 1), Err(AllocateError::Occupied));
        let last = PageAlignedVirtualAddress::from_usize(REGION_END - PAGE_SIZE).unwrap();
        assert_eq!(
            a.allocate_at(MemoryRange::new(last, nz(2 * PAGE_SIZE)).unwrap(), 1),
            Err(AllocateError::Occupied)
        );
        let below = PageAlignedVirtualAddress::from_usize(REGION_START - PAGE_SIZE).unwrap();
        assert_eq!(
            a.allocate_at(MemoryRange::new(below, nz(PAGE_SIZE)).unwrap(), 1),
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
        for (offset, count, expected) in cases {
            let mut a = allocator();
            a.allocate(nz(4 * PAGE_SIZE), 1).unwrap();
            let r = a.split(pages(offset, count), 2).unwrap();
            assert_eq!(r.range().start(), page_va(offset));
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
            a.ensure_split_room(pages(1, 1)),
            Err(RangeError::OutOfSlots)
        );
        assert_eq!(a.split(pages(1, 1), 2), Err(RangeError::OutOfSlots));
        assert_eq!(layout_as_page_pages_tag(&a), [(0, 4, 1)]);
        assert_eq!(a.free_ranges(), free_before);
        a.split(pages(0, 1), 2).unwrap();
        assert_eq!(layout_as_page_pages_tag(&a), [(0, 1, 2), (1, 3, 1)]);
    }

    #[test]
    fn free_subrange_needs_room_only_for_extra_remainder() {
        let mut a = small_allocator(2);
        a.allocate(nz(4 * PAGE_SIZE), 1).unwrap();
        a.allocate(nz(PAGE_SIZE), 2).unwrap();
        let free_before = a.free_ranges().to_vec();
        assert_eq!(a.free_subrange(pages(1, 1)), Err(RangeError::OutOfSlots));
        assert_eq!(a.free_ranges(), free_before);

        a.free_subrange(pages(4, 1)).unwrap();
        a.free_subrange(pages(1, 2)).unwrap();
        assert_eq!(layout_as_page_pages_tag(&a), [(0, 1, 1), (3, 1, 1)]);
        assert_eq!(total_pages(&a), arena_pages(REGION_START, REGION_END));
    }

    #[test]
    fn merge_neighbors_joins_both_sides() {
        let mut a = allocator();
        for page in 0..3 {
            a.allocate_at(pages(page, 1), 0).unwrap();
        }
        let merged = a.merge_neighbors(pages(1, 1), |tag| *tag == 0).unwrap();
        assert_eq!(merged.range().start(), page_va(0));
        assert_eq!(layout_as_page_pages_tag(&a), [(0, 3, 0)]);
    }

    #[test]
    fn merge_neighbors_skips_rejected_and_guarded_neighbors() {
        let mut a = allocator();
        a.allocate_at(pages(0, 1), 7).unwrap();
        a.allocate_at(pages(1, 1), 0).unwrap();
        a.allocate_at(pages(2, 1), 0).unwrap();
        a.allocate_guarded(nz(PAGE_SIZE), 1, 0).unwrap();
        a.merge_neighbors(pages(1, 1), |tag| *tag == 0).unwrap();
        assert_eq!(
            layout_as_page_pages_tag(&a),
            [(0, 1, 7), (1, 2, 0), (4, 1, 0)]
        );
    }

    const PREPARED: fn(&[AllocatedRange<u32>]) -> Result<(), RangeError> = |_| Ok(());

    fn allocator_with_layout(layout: &[(usize, usize, u32)]) -> RangeAllocator<u32> {
        let mut a = allocator();
        for &(page, count, tag) in layout {
            a.allocate_at(pages(page, count), tag).unwrap();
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
        for (page, count, expected) in cases {
            let mut a = allocator_with_layout(&[(0, 4, 1), (4, 2, 2), (6, 4, 3)]);
            let r = a
                .replace(pages(page, count), 9, |_| false, PREPARED)
                .unwrap();
            assert_eq!(r.range().start(), page_va(page));
            assert_eq!(layout_as_page_pages_tag(&a), expected);
            assert_eq!(total_pages(&a), arena_pages(REGION_START, REGION_END));
        }
    }

    #[test]
    fn replace_merges_mergeable_remainders_and_neighbors() {
        let mut a = allocator_with_layout(&[(0, 2, 0), (2, 2, 1), (4, 2, 0), (6, 1, 0)]);
        let r = a
            .replace(pages(1, 4), 0, |tag| *tag == 0, PREPARED)
            .unwrap();
        assert_eq!(r.range().start(), page_va(0));
        assert_eq!(layout_as_page_pages_tag(&a), [(0, 7, 0)]);

        let mut a = allocator_with_layout(&[(0, 1, 0), (1, 2, 1), (3, 1, 0)]);
        a.replace(pages(1, 2), 0, |tag| *tag == 0, PREPARED)
            .unwrap();
        assert_eq!(layout_as_page_pages_tag(&a), [(0, 4, 0)]);
    }

    #[test]
    fn replace_keeps_guard_pages_of_first_range() {
        let mut a = allocator();
        let guarded = a.allocate_guarded(nz(2 * PAGE_SIZE), 1, 1).unwrap();
        let head = MemoryRange::new(guarded.range().start(), nz(PAGE_SIZE)).unwrap();
        a.replace(head, 2, |_| false, PREPARED).unwrap();
        assert_eq!(layout_as_page_pages_tag(&a), [(1, 1, 2), (2, 1, 1)]);
        assert_eq!(total_pages(&a), arena_pages(REGION_START, REGION_END));
        a.free(head).unwrap();
        assert_eq!(a.free_ranges().first().unwrap().start(), page_va(0));
    }

    #[test]
    fn covering_rejects_free_and_guard_pages() {
        let mut a = allocator_with_layout(&[(0, 1, 1), (1, 2, 2), (4, 1, 3)]);
        assert_eq!(a.covering(pages(0, 3)).unwrap().len(), 2);
        for (page, count) in [(2, 2), (3, 1), (2, 3)] {
            assert_eq!(a.covering(pages(page, count)), Err(RangeError::NotFound));
        }
        let guarded = a.allocate_guarded(nz(PAGE_SIZE), 1, 4).unwrap();
        assert_eq!(guarded.range().start(), page_va(6));
        assert_eq!(a.covering(pages(4, 3)), Err(RangeError::NotFound));
        assert_eq!(
            a.replace(pages(4, 3), 9, |_| false, PREPARED),
            Err(RangeError::NotFound)
        );
        let within: Vec<_> = a.within(pages(1, 4)).iter().map(|r| *r.tag()).collect();
        assert_eq!(within, [2, 3]);
    }

    #[test]
    fn replace_counts_room_after_merging_and_prepares_before_change() {
        let mut a = small_allocator(3);
        a.allocate_at(pages(0, 1), 7).unwrap();
        a.allocate_at(pages(1, 2), 1).unwrap();
        a.allocate_at(pages(3, 1), 0).unwrap();
        let free_before = a.free_ranges().to_vec();
        assert_eq!(
            a.ensure_replace_room(pages(2, 1), |_| false),
            Err(RangeError::OutOfSlots)
        );
        assert_eq!(
            a.replace(pages(2, 1), 0, |_| false, PREPARED),
            Err(RangeError::OutOfSlots)
        );
        assert_eq!(
            a.replace(
                pages(2, 1),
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

        a.replace(pages(2, 1), 0, |tag| *tag == 0, PREPARED)
            .unwrap();
        assert_eq!(
            layout_as_page_pages_tag(&a),
            [(0, 1, 7), (1, 1, 1), (2, 2, 0)]
        );
    }

    #[test]
    fn lookup_containing_finds_subrange_anywhere_in_region() {
        let mut a = allocator();
        a.allocate(nz(PAGE_SIZE), 1).unwrap();
        let r = a.allocate(nz(4 * PAGE_SIZE), 2).unwrap();
        a.allocate(nz(PAGE_SIZE), 3).unwrap();
        for (first_page, count) in [(0, 1), (1, 2), (3, 1), (0, 4)] {
            let found = a.lookup_containing(pages(1 + first_page, count)).unwrap();
            assert_eq!(found.range().start(), r.range().start());
            assert_eq!(*found.tag(), 2);
        }
    }

    #[test]
    fn lookup_containing_rejects_range_outside_one_region() {
        let mut a = allocator();
        let guarded = a.allocate_guarded(nz(PAGE_SIZE), 1, 0).unwrap();
        let r = a.allocate(nz(2 * PAGE_SIZE), 0).unwrap();
        assert_eq!(r.range(), pages(2, 2));
        assert_eq!(a.lookup_containing(pages(3, 2)), Err(RangeError::NotFound));
        assert_eq!(a.lookup_containing(pages(4, 1)), Err(RangeError::NotFound));
        assert_eq!(guarded.range(), pages(1, 1));
        assert_eq!(a.lookup_containing(pages(0, 1)), Err(RangeError::NotFound));
    }
}
