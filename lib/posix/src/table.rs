use alloc::vec::Vec;

use crate::Errno;

/// Таблица дескрипторов процесса с номерами от нуля до заданного предела.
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
        if self.limit == 0 {
            return Err(Errno::TooManyFiles);
        }

        self.insert_from(0, record)
    }

    /// Ставит запись под наименьший свободный номер не меньше `minimum` и возвращает номер.
    /// При отказе запись сбрасывается, а таблица остаётся прежней.
    ///
    /// Отказы:
    /// - [`Errno::InvalidArgument`] - граница не меньше предела таблицы.
    /// - [`Errno::TooManyFiles`] - от границы до предела нет свободного номера.
    /// - [`Errno::OutOfMemory`] - не удалось расширить таблицу.
    pub fn insert_from(&mut self, minimum: usize, record: T) -> Result<usize, Errno> {
        if minimum >= self.limit {
            return Err(Errno::InvalidArgument);
        }

        let number = self
            .slots
            .iter()
            .skip(minimum)
            .position(Option::is_none)
            .map_or(self.slots.len().max(minimum), |free| minimum + free);
        if number >= self.limit {
            return Err(Errno::TooManyFiles);
        }

        if number >= self.slots.len() {
            let missing = number - self.slots.len() + 1;
            self.slots
                .try_reserve(missing)
                .map_err(|_| Errno::OutOfMemory)?;
            self.slots.resize_with(number, || None);
            self.slots.push(Some(record));
        } else if let Some(slot) = self.slots.get_mut(number) {
            *slot = Some(record);
        }

        Ok(number)
    }

    /// Ставит запись под номер `number` и возвращает прежнюю запись этого номера, если она
    /// была. Вызывающий сам сбрасывает прежнюю запись. При отказе таблица остаётся прежней,
    /// переданная запись сбрасывается.
    ///
    /// Отказы:
    /// - [`Errno::BadDescriptor`] - номер не меньше предела таблицы.
    /// - [`Errno::OutOfMemory`] - не удалось расширить таблицу.
    pub fn replace(&mut self, number: usize, record: T) -> Result<Option<T>, Errno> {
        if number >= self.limit {
            return Err(Errno::BadDescriptor);
        }

        if let Some(slot) = self.slots.get_mut(number) {
            return Ok(slot.replace(record));
        }

        let missing = number - self.slots.len() + 1;
        self.slots
            .try_reserve(missing)
            .map_err(|_| Errno::OutOfMemory)?;
        self.slots.resize_with(number, || None);
        self.slots.push(Some(record));

        Ok(None)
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
        let mut empty = DescriptorTable::new(0);
        assert_eq!(empty.insert('a'), Err(Errno::TooManyFiles));

        let mut table = DescriptorTable::new(2);
        table.insert('a').unwrap();
        table.insert('b').unwrap();

        assert_eq!(table.insert('c'), Err(Errno::TooManyFiles));
        assert_eq!(table.get_mut(0).copied(), Ok('a'));
        assert_eq!(table.get_mut(1).copied(), Ok('b'));
        assert_eq!(table.get_mut(2).copied(), Err(Errno::BadDescriptor));
    }

    #[test]
    fn a_taken_number_is_replaced_and_the_old_record_returned() {
        let mut table = DescriptorTable::new(8);
        table.insert('a').unwrap();
        table.insert('b').unwrap();

        assert_eq!(table.replace(1, 'c'), Ok(Some('b')));
        assert_eq!(table.get_mut(1).copied(), Ok('c'));
        assert_eq!(table.get_mut(0).copied(), Ok('a'));
    }

    #[test]
    fn a_number_above_the_taken_ones_leaves_the_numbers_below_free() {
        let mut table = DescriptorTable::new(8);
        table.insert('a').unwrap();
        table.insert('b').unwrap();

        assert_eq!(table.replace(5, 'c'), Ok(None));
        assert_eq!(table.get_mut(5).copied(), Ok('c'));
        assert_eq!(table.insert('d'), Ok(2));
    }

    #[test]
    fn a_number_at_the_limit_is_a_bad_descriptor_and_keeps_the_table() {
        let mut table = DescriptorTable::new(4);
        table.insert('a').unwrap();

        assert_eq!(table.replace(4, 'b'), Err(Errno::BadDescriptor));
        assert_eq!(table.get_mut(0).copied(), Ok('a'));
        assert_eq!(table.insert('c'), Ok(1));
    }

    #[test]
    fn a_bound_of_ten_skips_the_taken_low_numbers() {
        let mut table = DescriptorTable::new(32);
        for record in ['a', 'b', 'c'] {
            table.insert(record).unwrap();
        }

        assert_eq!(table.insert_from(10, 'd'), Ok(10));
        assert_eq!(table.insert_from(10, 'e'), Ok(11));
        assert_eq!(table.insert('f'), Ok(3));
    }

    #[test]
    fn a_bound_takes_the_smallest_free_number_inside_the_table() {
        let mut table = DescriptorTable::new(8);
        for record in ['a', 'b', 'c', 'd'] {
            table.insert(record).unwrap();
        }
        table.remove(2);

        assert_eq!(table.insert_from(1, 'e'), Ok(2));
        assert_eq!(table.insert_from(3, 'f'), Ok(4));
    }

    #[test]
    fn a_bound_not_below_the_limit_is_an_invalid_argument() {
        let mut table = DescriptorTable::new(4);

        assert_eq!(table.insert_from(4, 'a'), Err(Errno::InvalidArgument));
        assert_eq!(table.insert_from(9, 'a'), Err(Errno::InvalidArgument));
        assert_eq!(table.insert('b'), Ok(0));
    }

    #[test]
    fn a_bound_without_a_free_number_below_the_limit_is_too_many_files() {
        let mut table = DescriptorTable::new(4);
        table.replace(2, 'a').unwrap();
        table.replace(3, 'b').unwrap();

        assert_eq!(table.insert_from(2, 'c'), Err(Errno::TooManyFiles));
        assert_eq!(table.get_mut(3).copied(), Ok('b'));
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
