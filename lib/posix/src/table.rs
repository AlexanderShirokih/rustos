use alloc::vec::Vec;

use crate::Errno;

/// Таблица дескрипторов процесса. Номер записи - наименьший свободный на момент вставки,
/// номера начинаются с нуля и не достигают предела таблицы.
///
/// Запись таблицы может быть любым типом. Замок над таблицей и смещение номеров задаёт
/// фронтенд.
pub struct DescriptorTable<T> {
    slots: Vec<Option<T>>,
    limit: usize,
}

impl<T> DescriptorTable<T> {
    /// Пустая таблица, номера которой меньше `limit`.
    pub const fn new(limit: usize) -> Self {
        Self {
            slots: Vec::new(),
            limit,
        }
    }

    /// Ставит запись под наименьший свободный номер и возвращает его. При отказе запись
    /// сбрасывается, а таблица остаётся прежней.
    pub fn insert(&mut self, record: T) -> Result<usize, Errno> {
        let number = self
            .slots
            .iter()
            .position(Option::is_none)
            .unwrap_or(self.slots.len());
        if number >= self.limit {
            return Err(Errno::TooManyFiles);
        }

        if let Some(slot) = self.slots.get_mut(number) {
            *slot = Some(record);
        } else {
            self.slots.try_reserve(1).map_err(|_| Errno::OutOfMemory)?;
            self.slots.push(Some(record));
        }

        Ok(number)
    }

    /// Запись под номером `number`.
    pub fn get_mut(&mut self, number: usize) -> Result<&mut T, Errno> {
        self.slots
            .get_mut(number)
            .and_then(Option::as_mut)
            .ok_or(Errno::BadDescriptor)
    }

    /// Снимает запись и освобождает её номер. Вызывающий сам сбрасывает запись, например
    /// после снятия замка таблицы.
    pub fn remove(&mut self, number: usize) -> Option<T> {
        self.slots.get_mut(number).and_then(Option::take)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_freed_number_is_taken_again() {
        let mut table = DescriptorTable::new(8);
        for record in ['a', 'b', 'c'] {
            table.insert(record).unwrap();
        }

        assert_eq!(table.remove(1), Some('b'));
        assert_eq!(table.insert('d'), Ok(1));
        assert_eq!(table.insert('e'), Ok(3));
    }

    #[test]
    fn a_full_table_refuses_and_keeps_its_records() {
        let mut table = DescriptorTable::new(2);
        table.insert('a').unwrap();
        table.insert('b').unwrap();

        assert_eq!(table.insert('c'), Err(Errno::TooManyFiles));
        assert_eq!(table.get_mut(0).copied(), Ok('a'));
        assert_eq!(table.get_mut(1).copied(), Ok('b'));
        assert_eq!(table.get_mut(2).copied(), Err(Errno::BadDescriptor));
    }

    #[test]
    fn a_free_number_is_a_bad_descriptor() {
        let mut table = DescriptorTable::new(8);
        table.insert('a').unwrap();
        table.remove(0);

        assert_eq!(table.get_mut(0).copied(), Err(Errno::BadDescriptor));
        assert_eq!(table.remove(0), None);
    }
}
