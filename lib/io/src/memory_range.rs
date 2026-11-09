//! Диапазон адресов: непустой полуинтервал `[start, end)` с представимым концом.

use core::num::{NonZeroU64, NonZeroUsize};

const _: () = assert!(size_of::<usize>() == size_of::<u64>());

/// Адрес, от которого строится диапазон.
pub trait Address: Copy + Ord {
    /// Ненулевой размер диапазона.
    type Size: Copy;

    /// Адрес `self + size`. `None`, если сумма не представима типом или не сохраняет его
    /// инвариант.
    fn checked_add(self, size: Self::Size) -> Option<Self>;

    /// Размер от `self` до `end`. `None` при `end <= self`.
    fn size_to(self, end: Self) -> Option<Self::Size>;
}

/// Адрес, кратный странице `PAGE`.
pub trait PageAddress: Address {
    /// Адрес без выравнивания того же пространства.
    type Unaligned: Address<Size = Self::Size>;

    /// Размер страницы.
    const PAGE: Self::Size;

    /// Начало страницы, содержащей `address`.
    fn page_down(address: Self::Unaligned) -> Self;

    /// Ближайшая граница страницы не ниже `address`. `None`, если она не представима.
    fn page_up(address: Self::Unaligned) -> Option<Self>;

    /// Число страниц в `size`, кратном странице.
    fn page_count(size: Self::Size) -> usize;
}

/// Непустой полуинтервал адресов `[start, end)`. Конец представим типом адреса.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct MemoryRange<A: Address> {
    start: A,
    end: A,
    size: A::Size,
}

/// Начала страниц диапазона по возрастанию.
#[derive(Clone, Debug)]
pub struct Pages<A: PageAddress> {
    next: A,
    end: A,
}

impl<A: Address> MemoryRange<A> {
    /// Диапазон из начала и размера. `None`, если конец не представим.
    pub fn new(start: A, size: A::Size) -> Option<Self> {
        let end = start.checked_add(size)?;

        Some(Self { start, end, size })
    }

    /// Диапазон из начала и конца. `None` при `end <= start`.
    pub fn from_bounds(start: A, end: A) -> Option<Self> {
        let size = start.size_to(end)?;

        Some(Self { start, end, size })
    }

    pub fn start(&self) -> A {
        self.start
    }

    pub fn end(&self) -> A {
        self.end
    }

    pub fn size(&self) -> A::Size {
        self.size
    }

    pub fn contains(&self, address: A) -> bool {
        self.start <= address && address < self.end
    }

    pub fn contains_range(&self, other: &Self) -> bool {
        self.start <= other.start && other.end <= self.end
    }

    pub fn overlaps(&self, other: &Self) -> bool {
        self.start < other.end && other.start < self.end
    }

    /// Тот же диапазон в адресном типе `B`. `From` переводит адрес в `B` с сохранением порядка
    /// и расстояний между адресами.
    pub fn cast<B: Address<Size = A::Size> + From<A>>(self) -> MemoryRange<B> {
        MemoryRange {
            start: B::from(self.start),
            end: B::from(self.end),
            size: self.size,
        }
    }

    /// Общая часть диапазонов. `None`, если они не пересекаются.
    pub fn intersection(&self, other: &Self) -> Option<Self> {
        Self::from_bounds(self.start.max(other.start), self.end.min(other.end))
    }

    /// Наименьший диапазон, содержащий оба. `None`, если между диапазонами есть зазор.
    pub fn merge(&self, other: &Self) -> Option<Self> {
        if self.end < other.start || other.end < self.start {
            return None;
        }

        Self::from_bounds(self.start.min(other.start), self.end.max(other.end))
    }
}

impl<A: PageAddress> MemoryRange<A> {
    /// Наименьший диапазон целых страниц, содержащий `bytes`. `None`, если граница
    /// страницы над концом `bytes` не представима.
    pub fn enclosing(bytes: &MemoryRange<A::Unaligned>) -> Option<Self> {
        let start = A::page_down(bytes.start());
        let end = A::page_up(bytes.end())?;

        Self::from_bounds(start, end)
    }

    pub fn page_count(&self) -> usize {
        A::page_count(self.size)
    }

    pub fn pages(&self) -> Pages<A> {
        Pages {
            next: self.start,
            end: self.end,
        }
    }
}

impl From<MemoryRange<usize>> for MemoryRange<u64> {
    fn from(range: MemoryRange<usize>) -> Self {
        // `usize` 64-битный (утверждение выше), поэтому приведения точны. Размер не меньше
        // единицы, и `MIN + (size - 1)` равен ему без насыщения.
        let size = NonZeroU64::MIN.saturating_add(range.size.get() as u64 - 1);

        Self {
            start: range.start as u64,
            end: range.end as u64,
            size,
        }
    }
}

impl<A: PageAddress> Iterator for Pages<A> {
    type Item = A;

    fn next(&mut self) -> Option<A> {
        if self.next >= self.end {
            return None;
        }

        let page = self.next;
        // Начало страницы ниже конца, поэтому следующая граница не выше конца и представима.
        self.next = page.checked_add(A::PAGE).unwrap_or(self.end);

        Some(page)
    }
}

impl Address for u64 {
    type Size = NonZeroU64;

    fn checked_add(self, size: NonZeroU64) -> Option<Self> {
        u64::checked_add(self, size.get())
    }

    fn size_to(self, end: Self) -> Option<NonZeroU64> {
        NonZeroU64::new(end.checked_sub(self)?)
    }
}

impl Address for usize {
    type Size = NonZeroUsize;

    fn checked_add(self, size: NonZeroUsize) -> Option<Self> {
        usize::checked_add(self, size.get())
    }

    fn size_to(self, end: Self) -> Option<NonZeroUsize> {
        NonZeroUsize::new(end.checked_sub(self)?)
    }
}
