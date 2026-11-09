use io::{Address, MemoryRange, Vec};

extern crate alloc;

use alloc::vec::Vec as AllocVec;

trait IntervalStorage<T>: Sized {
    type Iter<'a>: Iterator<Item = &'a T>
    where
        Self: 'a,
        T: 'a;

    fn new() -> Self;
    fn push(&mut self, value: T) -> Option<()>;
    fn iter(&self) -> Self::Iter<'_>;
}

impl<T, const N: usize> IntervalStorage<T> for Vec<T, N> {
    type Iter<'a>
        = io::vec::VecIter<'a, T>
    where
        T: 'a;

    fn new() -> Self {
        Vec::new()
    }

    fn push(&mut self, value: T) -> Option<()> {
        Vec::push(self, value)
    }

    fn iter(&self) -> Self::Iter<'_> {
        Vec::iter(self)
    }
}

impl<T> IntervalStorage<T> for AllocVec<T> {
    type Iter<'a>
        = core::slice::Iter<'a, T>
    where
        T: 'a;

    fn new() -> Self {
        AllocVec::new()
    }

    fn push(&mut self, value: T) -> Option<()> {
        AllocVec::push(self, value);
        Some(())
    }

    fn iter(&self) -> Self::Iter<'_> {
        self.as_slice().iter()
    }
}

/// Множество непересекающихся диапазонов адресов.
///
/// Интервалы хранятся отсортированными. При добавлении смежные
/// и пересекающиеся интервалы автоматически объединяются.
///
/// `N` - максимальное количество интервалов.
#[derive(Clone)]
pub struct StaticIntervalSet<A: Address, const N: usize> {
    ranges: Vec<MemoryRange<A>, N>,
}

#[derive(Clone)]
pub struct IntervalSet<A: Address> {
    ranges: AllocVec<MemoryRange<A>>,
}

impl<A: Address, const N: usize> StaticIntervalSet<A, N> {
    pub const fn new() -> Self {
        Self { ranges: Vec::new() }
    }
}

impl<A: Address> IntervalSet<A> {
    pub fn new() -> Self {
        Self {
            ranges: AllocVec::new(),
        }
    }
}

impl<A: Address, const N: usize> Default for StaticIntervalSet<A, N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<A: Address> Default for IntervalSet<A> {
    fn default() -> Self {
        Self::new()
    }
}

impl<A: Address, const N: usize> StaticIntervalSet<A, N> {
    pub fn len(&self) -> usize {
        self.ranges.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ranges.is_empty()
    }

    pub fn get(&self, index: usize) -> Option<&MemoryRange<A>> {
        self.ranges.get(index)
    }

    pub fn iter(&self) -> impl Iterator<Item = &MemoryRange<A>> {
        self.ranges.iter()
    }

    /// Добавляет диапазон `range`.
    ///
    /// Возвращает `None` при нехватке ёмкости.
    pub fn add(&mut self, range: MemoryRange<A>) -> Option<()> {
        add_impl(&mut self.ranges, range)
    }

    /// Удаляет диапазон `range`.
    ///
    /// Возвращает `None` при нехватке ёмкости (разрез может увеличить число интервалов).
    pub fn remove(&mut self, range: MemoryRange<A>) -> Option<()> {
        remove_impl(&mut self.ranges, range)
    }
}

impl<A: Address> IntervalSet<A> {
    pub fn len(&self) -> usize {
        self.ranges.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ranges.is_empty()
    }

    pub fn get(&self, index: usize) -> Option<&MemoryRange<A>> {
        self.ranges.get(index)
    }

    pub fn iter(&self) -> impl Iterator<Item = &MemoryRange<A>> {
        self.ranges.iter()
    }

    /// Добавляет диапазон `range`.
    pub fn add(&mut self, range: MemoryRange<A>) -> Option<()> {
        add_impl(&mut self.ranges, range)
    }

    /// Удаляет диапазон `range`.
    pub fn remove(&mut self, range: MemoryRange<A>) -> Option<()> {
        remove_impl(&mut self.ranges, range)
    }
}

fn add_impl<A, S>(ranges: &mut S, range: MemoryRange<A>) -> Option<()>
where
    A: Address,
    S: IntervalStorage<MemoryRange<A>>,
{
    let mut incoming = range;
    let mut out = S::new();
    let mut pending = true;

    // Хранимые интервалы упорядочены и не пересекаются. Каждый лежит строго слева от
    // `incoming`, касается его либо лежит строго справа. `incoming` встаёт перед первым
    // строго правым.
    for item in ranges.iter().copied() {
        if pending {
            if let Some(merged) = incoming.merge(&item) {
                incoming = merged;
                continue;
            }
            // Первый интервал строго правее incoming - его место здесь.
            if incoming.end() < item.start() {
                out.push(incoming)?;
                pending = false;
            }
        }
        out.push(item)?;
    }

    if pending {
        out.push(incoming)?;
    }

    *ranges = out;
    Some(())
}

fn remove_impl<A, S>(ranges: &mut S, cut: MemoryRange<A>) -> Option<()>
where
    A: Address,
    S: IntervalStorage<MemoryRange<A>>,
{
    let mut out = S::new();

    for r in ranges.iter().copied() {
        if !r.overlaps(&cut) {
            out.push(r)?;
            continue;
        }

        if let Some(left) = MemoryRange::from_bounds(r.start(), cut.start()) {
            out.push(left)?;
        }

        if let Some(right) = MemoryRange::from_bounds(cut.end(), r.end()) {
            out.push(right)?;
        }
    }

    *ranges = out;
    Some(())
}

impl<A: Address> FromIterator<MemoryRange<A>> for IntervalSet<A> {
    fn from_iter<T: IntoIterator<Item = MemoryRange<A>>>(iter: T) -> Self {
        Self {
            ranges: AllocVec::from_iter(iter),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn range(start: usize, end: usize) -> MemoryRange<usize> {
        MemoryRange::from_bounds(start, end).unwrap()
    }

    #[test]
    fn example_add_remove() {
        let mut s = StaticIntervalSet::<usize, 16>::new();
        s.add(range(1, 10)).unwrap();
        s.remove(range(3, 7)).unwrap();

        let expected = [range(1, 3), range(7, 10)];
        assert_eq!(s.len(), 2);
        assert_eq!(*s.get(0).unwrap(), expected[0]);
        assert_eq!(*s.get(1).unwrap(), expected[1]);
    }

    #[test]
    fn add_merges_adjacent() {
        let mut s = StaticIntervalSet::<usize, 16>::new();
        s.add(range(1, 3)).unwrap();
        s.add(range(3, 7)).unwrap();
        s.add(range(7, 10)).unwrap();

        assert_eq!(s.len(), 1);
        assert_eq!(*s.get(0).unwrap(), range(1, 10));
    }

    #[test]
    fn remove_middle_splits() {
        let mut s = StaticIntervalSet::<usize, 16>::new();
        s.add(range(0, 10)).unwrap();
        s.remove(range(4, 6)).unwrap();

        let expected = [range(0, 4), range(6, 10)];
        assert_eq!(s.len(), 2);
        assert_eq!(*s.get(0).unwrap(), expected[0]);
        assert_eq!(*s.get(1).unwrap(), expected[1]);
    }

    #[test]
    fn remove_full_clears() {
        let mut s = StaticIntervalSet::<usize, 16>::new();
        s.add(range(0, 10)).unwrap();
        s.remove(range(0, 10)).unwrap();
        assert!(s.is_empty());
    }

    #[test]
    fn reservations_subtract_overlapping_and_out_of_set() {
        let mut s = StaticIntervalSet::<usize, 16>::new();
        s.add(range(0x1000, 0x9000)).unwrap();
        s.remove(range(0x2000, 0x4000)).unwrap();
        s.remove(range(0x9000, 0xA000)).unwrap();
        s.remove(range(0x2_0000, 0x2_1000)).unwrap();

        let expected = [range(0x1000, 0x2000), range(0x4000, 0x9000)];
        assert_eq!(s.len(), 2);
        assert_eq!(*s.get(0).unwrap(), expected[0]);
        assert_eq!(*s.get(1).unwrap(), expected[1]);
    }

    #[test]
    fn capacity_overflow() {
        let mut s = StaticIntervalSet::<usize, 2>::new();
        assert!(s.add(range(0, 10)).is_some());
        assert!(s.add(range(20, 30)).is_some());
        // Третий интервал не поместится
        assert!(s.add(range(40, 50)).is_none());
    }

    #[test]
    fn dyn_add_remove() {
        let mut s = IntervalSet::<usize>::new();
        s.add(range(5, 12)).unwrap();
        s.remove(range(7, 9)).unwrap();

        let expected = [range(5, 7), range(9, 12)];
        assert_eq!(s.len(), 2);
        assert_eq!(*s.get(0).unwrap(), expected[0]);
        assert_eq!(*s.get(1).unwrap(), expected[1]);
    }

    #[test]
    fn dyn_merges_adjacent() {
        let mut s = IntervalSet::<usize>::new();
        s.add(range(1, 3)).unwrap();
        s.add(range(3, 8)).unwrap();
        s.add(range(8, 9)).unwrap();

        assert_eq!(s.len(), 1);
        assert_eq!(*s.get(0).unwrap(), range(1, 9));
    }
}
