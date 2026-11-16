//! Раскладка адресов гостя из областей, внутри которых обработчик размещает его память, и
//! записей с правами.

use alloc::vec::Vec;
use core::{num::NonZeroU64, ops::Range};

use io::MemoryRange;
use syscall::PageAlignedU64;

use crate::Access;

type Pages = MemoryRange<PageAlignedU64>;

/// Диапазон гостя с правами и тем, что держит его память.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mapping<B> {
    pub pages: Pages,
    pub access: Access,
    pub backing: B,
}

/// Отказ операции над [`MappingTable`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MappingError {
    /// Диапазон не лежит целиком в одной области гостя.
    OutsideArea,
    /// Диапазон пересекает запись.
    Occupied,
    /// В диапазоне есть адрес без записи.
    Unmapped,
}

/// Диапазоны гостя с правами внутри областей гостя. Записи не пересекаются, соседние записи
/// с равными правами не сливаются, и запись соответствует одному отображению ядра либо
/// диапазону без памяти. Часть записи, которую выдают [`remove`](Self::remove) и
/// [`covering`](Self::covering), получает копию `backing`.
#[derive(Debug)]
pub struct MappingTable<B> {
    areas: Vec<Pages>,
    entries: Vec<Mapping<B>>,
}

impl<B: Clone> Mapping<B> {
    fn part(&self, pages: Pages) -> Self {
        Self {
            pages,
            access: self.access,
            backing: self.backing.clone(),
        }
    }

    fn clipped(&self, pages: &Pages) -> Option<Self> {
        self.pages
            .intersection(pages)
            .map(|common| self.part(common))
    }
}

impl<B: Clone> MappingTable<B> {
    /// Пустая таблица с областями `areas`, вне которых она ничего не принимает.
    pub fn new(areas: &[Pages]) -> Self {
        Self {
            areas: areas.to_vec(),
            entries: Vec::new(),
        }
    }

    /// Номер области, в которой целиком лежит `pages`.
    pub fn area(&self, pages: &Pages) -> Option<usize> {
        self.areas
            .iter()
            .position(|area| area.contains_range(pages))
    }

    pub fn insert(&mut self, pages: Pages, access: Access, backing: B) -> Result<(), MappingError> {
        self.area(&pages).ok_or(MappingError::OutsideArea)?;
        let index = self
            .entries
            .partition_point(|entry| entry.pages.end() <= pages.start());
        if self
            .entries
            .get(index)
            .is_some_and(|entry| entry.pages.overlaps(&pages))
        {
            return Err(MappingError::Occupied);
        }
        self.entries.insert(
            index,
            Mapping {
                pages,
                access,
                backing,
            },
        );

        Ok(())
    }

    fn overlapping(&self, pages: &Pages) -> Range<usize> {
        let start = self
            .entries
            .partition_point(|entry| entry.pages.end() <= pages.start());
        let end = self
            .entries
            .partition_point(|entry| entry.pages.start() < pages.end());

        start..end.max(start)
    }

    /// Убирает записи диапазона, разрезая их на его границах, и возвращает убранные части.
    /// Адреса без записей в диапазоне допустимы.
    pub fn remove(&mut self, pages: Pages) -> Result<Vec<Mapping<B>>, MappingError> {
        self.area(&pages).ok_or(MappingError::OutsideArea)?;
        let overlapping = self.overlapping(&pages);
        let start = overlapping.start;
        let mut removed = Vec::with_capacity(overlapping.len());
        let mut rests = Vec::new();
        for entry in self.entries.drain(overlapping) {
            let below = MemoryRange::from_bounds(entry.pages.start(), pages.start());
            let above = MemoryRange::from_bounds(pages.end(), entry.pages.end());
            rests.extend(below.into_iter().chain(above).map(|rest| entry.part(rest)));
            removed.extend(entry.clipped(&pages));
        }
        self.entries.splice(start..start, rests);

        Ok(removed)
    }

    /// Части записей внутри диапазона по возрастанию адресов.
    pub fn covering(&self, pages: Pages) -> Result<Vec<Mapping<B>>, MappingError> {
        self.area(&pages).ok_or(MappingError::OutsideArea)?;
        let parts: Vec<Mapping<B>> = self
            .entries
            .get(self.overlapping(&pages))
            .unwrap_or_default()
            .iter()
            .filter_map(|entry| entry.clipped(&pages))
            .collect();
        let mut next = pages.start();
        for part in &parts {
            if part.pages.start() != next {
                return Err(MappingError::Unmapped);
            }
            next = part.pages.end();
        }

        if next == pages.end() {
            Ok(parts)
        } else {
            Err(MappingError::Unmapped)
        }
    }

    /// Свободный от записей диапазон размера `size` в области номер `area`, старшие адреса
    /// первыми.
    pub fn find_free(&self, area: usize, size: NonZeroU64) -> Option<Pages> {
        let area = self.areas.get(area)?;
        let mut top = area.end();
        for entry in self
            .entries
            .iter()
            .rev()
            .filter(|entry| area.contains_range(&entry.pages))
        {
            if top.get().checked_sub(entry.pages.end().get())? >= size.get() {
                break;
            }
            top = entry.pages.start();
        }
        let start = PageAlignedU64::new(top.get().checked_sub(size.get())?)?;

        MemoryRange::new(start, size).filter(|pages| area.contains_range(pages))
    }

    /// Есть ли в таблице запись, в которую попадает `address`, включая запись с правами
    /// [`Access::None`].
    pub fn contains_address(&self, address: u64) -> bool {
        let index = self
            .entries
            .partition_point(|entry| entry.pages.end().get() <= address);
        self.entries
            .get(index)
            .is_some_and(|entry| entry.pages.start().get() <= address)
    }

    /// Лежит ли каждый байт диапазона в записи, права которой дают чтение, а при `write` -
    /// запись.
    pub fn allows(&self, address: u64, length: u64, write: bool) -> bool {
        let Some(end) = address.checked_add(length) else {
            return false;
        };
        let mut next = address;
        let first = self
            .entries
            .partition_point(|entry| entry.pages.end().get() <= address);
        for entry in self.entries.get(first..).unwrap_or_default() {
            if next >= end {
                break;
            }
            if entry.pages.start().get() > next || !permits(entry.access, write) {
                return false;
            }
            next = entry.pages.end().get();
        }

        next >= end
    }
}

const fn permits(access: Access, write: bool) -> bool {
    match access {
        Access::None => false,
        Access::Read | Access::ReadExecute => !write,
        Access::ReadWrite => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pages(start: u64, end: u64) -> Pages {
        MemoryRange::from_bounds(
            PageAlignedU64::new(start).unwrap(),
            PageAlignedU64::new(end).unwrap(),
        )
        .unwrap()
    }

    fn size(bytes: u64) -> NonZeroU64 {
        NonZeroU64::new(bytes).unwrap()
    }

    fn table() -> MappingTable<u8> {
        MappingTable::new(&[pages(0x1_0000, 0x2_0000), pages(0x10_0000, 0x20_0000)])
    }

    fn mapping(start: u64, end: u64, access: Access, backing: u8) -> Mapping<u8> {
        Mapping {
            pages: pages(start, end),
            access,
            backing,
        }
    }

    #[test]
    fn insertion_outside_the_areas_or_over_an_entry_is_refused() {
        let mut table = table();
        table
            .insert(pages(0x1_0000, 0x1_2000), Access::ReadWrite, 1)
            .unwrap();

        assert_eq!(
            table.insert(pages(0x2_0000, 0x2_1000), Access::Read, 2),
            Err(MappingError::OutsideArea)
        );
        assert_eq!(
            table.insert(pages(0x1_f000, 0x10_1000), Access::Read, 2),
            Err(MappingError::OutsideArea)
        );
        assert_eq!(
            table.insert(pages(0x1_1000, 0x1_3000), Access::Read, 2),
            Err(MappingError::Occupied)
        );
        assert_eq!(
            table.covering(pages(0x1_2000, 0x1_3000)),
            Err(MappingError::Unmapped)
        );
    }

    #[test]
    fn removing_the_middle_of_an_entry_leaves_two_parts() {
        let mut table = table();
        table
            .insert(pages(0x1_0000, 0x1_3000), Access::ReadWrite, 1)
            .unwrap();

        assert_eq!(
            table.remove(pages(0x1_1000, 0x1_2000)),
            Ok(vec![mapping(0x1_1000, 0x1_2000, Access::ReadWrite, 1)])
        );
        assert_eq!(
            table.covering(pages(0x1_0000, 0x1_1000)),
            Ok(vec![mapping(0x1_0000, 0x1_1000, Access::ReadWrite, 1)])
        );
        assert_eq!(
            table.covering(pages(0x1_2000, 0x1_3000)),
            Ok(vec![mapping(0x1_2000, 0x1_3000, Access::ReadWrite, 1)])
        );
        assert_eq!(
            table.covering(pages(0x1_0000, 0x1_3000)),
            Err(MappingError::Unmapped)
        );
        assert_eq!(
            table.remove(pages(0x2_0000, 0x2_1000)),
            Err(MappingError::OutsideArea)
        );
    }

    #[test]
    fn covering_gives_the_parts_of_adjacent_entries_and_refuses_a_hole() {
        let mut table = table();
        table
            .insert(pages(0x1_0000, 0x1_2000), Access::Read, 1)
            .unwrap();
        table
            .insert(pages(0x1_2000, 0x1_4000), Access::ReadWrite, 2)
            .unwrap();
        table
            .insert(pages(0x1_5000, 0x1_6000), Access::None, 3)
            .unwrap();

        assert_eq!(
            table.covering(pages(0x1_1000, 0x1_3000)),
            Ok(vec![
                mapping(0x1_1000, 0x1_2000, Access::Read, 1),
                mapping(0x1_2000, 0x1_3000, Access::ReadWrite, 2),
            ])
        );
        assert_eq!(
            table.covering(pages(0x1_3000, 0x1_6000)),
            Err(MappingError::Unmapped)
        );
    }

    #[test]
    fn free_space_is_taken_from_the_top_and_reused_after_removal() {
        let mut table = table();
        let first = table.find_free(1, size(0x4000)).unwrap();
        assert_eq!(first, pages(0x1f_c000, 0x20_0000));
        table.insert(first, Access::ReadWrite, 1).unwrap();
        let second = table.find_free(1, size(0x1000)).unwrap();
        assert_eq!(second, pages(0x1f_b000, 0x1f_c000));
        table.insert(second, Access::ReadWrite, 2).unwrap();

        table.remove(pages(0x1f_d000, 0x1f_e000)).unwrap();

        assert_eq!(
            table.find_free(1, size(0x1000)),
            Some(pages(0x1f_d000, 0x1f_e000))
        );
        assert_eq!(
            table.find_free(1, size(0x2000)),
            Some(pages(0x1f_9000, 0x1f_b000))
        );
        assert_eq!(table.find_free(1, size(0x10_0000)), None);
        assert_eq!(table.find_free(2, size(0x1000)), None);
    }

    #[test]
    fn access_needs_every_byte_inside_entries_with_the_right() {
        let mut table = table();
        table
            .insert(pages(0x1_0000, 0x1_1000), Access::ReadWrite, 1)
            .unwrap();
        table
            .insert(pages(0x1_1000, 0x1_2000), Access::Read, 2)
            .unwrap();
        table
            .insert(pages(0x1_2000, 0x1_3000), Access::None, 3)
            .unwrap();

        assert!(table.allows(0x1_0ff0, 0x20, false));
        assert!(!table.allows(0x1_0ff0, 0x20, true));
        assert!(!table.allows(0x1_1ff0, 0x20, false));
        assert!(!table.allows(0x1_2ff0, 0x20, false));
        assert!(table.contains_address(0x1_0000));
        assert!(table.contains_address(0x1_2fff));
        assert!(!table.contains_address(0x1_3000));
        assert!(!table.contains_address(0));
        assert!(!table.allows(0, 8, false));
        assert!(!table.allows(u64::MAX, 2, false));
    }
}
