//! Место поля в отчёте, usage его элементов и чтение значений.

use alloc::vec::Vec;
use core::ops::RangeInclusive;

use input_abi::Usage;

use crate::ParseError;

const KEYBOARD_PAGE: u16 = 0x07;
const KEYBOARD_ERROR_USAGES: RangeInclusive<u16> = 0x01..=0x03;
const ELEMENT_BYTES_MAX: usize = 5;

/// Вид отчёта по главному элементу дескриптора.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReportKind {
    Input,
    Output,
    Feature,
}

/// Признаки главного элемента поля.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FieldFlags {
    /// Поле не содержит данных, например выравнивание.
    pub constant: bool,
    /// Элемент содержит значение своего usage. Без признака поле - массив, и значение элемента
    /// выбирает usage.
    pub variable: bool,
    /// Значение - приращение величины.
    pub relative: bool,
}

/// Изменение usage поля-массива между двумя отчётами.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    /// Usage есть в текущем отчёте и нет в прежнем.
    Pressed(Usage),
    /// Usage есть в прежнем отчёте и нет в текущем.
    Released(Usage),
}

/// Поле отчёта, которое объявил один главный элемент дескриптора.
#[derive(Debug, Clone)]
pub struct Field {
    pub kind: ReportKind,
    /// Идентификатор отчёта, если дескриптор их объявляет.
    pub report: Option<u8>,
    /// Смещение первого элемента в битах от начала отчёта.
    pub offset: u32,
    /// Размер элемента в битах, от 1 до 32.
    pub size: u8,
    /// Число элементов, не меньше одного.
    pub count: u16,
    pub logical: RangeInclusive<i32>,
    pub flags: FieldFlags,
    /// Usage ближайшей объемлющей прикладной коллекции.
    pub application: Option<Usage>,
    pub(crate) usages: Vec<UsageSpan>,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct UsageSpan {
    page: u16,
    min: u16,
    max: u16,
}

impl FieldFlags {
    pub(crate) fn new(bits: u32) -> Self {
        Self {
            constant: bits & 0x1 != 0,
            variable: bits & 0x2 != 0,
            relative: bits & 0x4 != 0,
        }
    }
}

impl Field {
    /// Usage элемента `index` переменного поля. Элементы сверх числа usage берут последний.
    pub fn usage(&self, index: u16) -> Option<Usage> {
        if index >= self.count {
            return None;
        }
        let last = self
            .usages
            .iter()
            .fold(0u32, |total, span| total.saturating_add(span.len()))
            .checked_sub(1)?;

        self.nth_usage(u32::from(index).min(last))
    }

    /// Usage, который обозначает значение `value` элемента поля-массива.
    pub fn usage_of(&self, value: i32) -> Option<Usage> {
        if !self.logical.contains(&value) {
            return None;
        }
        let index = i64::from(value) - i64::from(*self.logical.start());

        self.nth_usage(u32::try_from(index).ok()?)
    }

    /// Значение элемента `index` из отчёта `report`, переданного вместе с байтом идентификатора.
    ///
    /// Значение знаково расширяется, если логический диапазон начинается с отрицательного числа.
    /// Отчёт короче поля и индекс вне числа элементов дают `None`.
    pub fn value(&self, report: &[u8], index: u16) -> Option<i32> {
        if index >= self.count || !self.covers(report) {
            return None;
        }

        let size = u64::from(self.size);
        let start = u64::from(self.offset) + size * u64::from(index);
        let bytes = report.get(usize::try_from(start / 8).ok()?..)?;
        let raw = bytes
            .iter()
            .take(ELEMENT_BYTES_MAX)
            .rev()
            .fold(0u64, |raw, &byte| raw << 8 | u64::from(byte));
        let raw = u32::try_from((raw >> (start % 8)) & ((1 << size) - 1)).ok()?;
        if *self.logical.start() >= 0 {
            return i32::try_from(raw).ok();
        }
        let unused = 32 - u32::from(self.size);

        Some(i32::from_ne_bytes((raw << unused).to_ne_bytes()) >> unused)
    }

    /// Изменения usage поля-массива между отчётами `previous` и `current`, сначала нажатия.
    ///
    /// Переменное поле и отчёт короче поля изменений не дают. Отчёт, в котором клавиатура
    /// сообщает об ошибке (ErrorRollOver, POSTFail, ErrorUndefined), не даёт изменений, и
    /// состояние клавиш остаётся прежним.
    pub fn changes<'a>(
        &'a self,
        previous: &'a [u8],
        current: &'a [u8],
    ) -> impl Iterator<Item = Change> + 'a {
        let active = !self.flags.variable
            && self.covers(previous)
            && self.covers(current)
            && !self.usages_in(current).any(is_keyboard_error);
        let pressed = self
            .usages_in(current)
            .filter(move |usage| !self.usages_in(previous).any(|other| other == *usage))
            .map(Change::Pressed);
        let released = self
            .usages_in(previous)
            .filter(move |usage| !self.usages_in(current).any(|other| other == *usage))
            .map(Change::Released);

        active
            .then(|| pressed.chain(released))
            .into_iter()
            .flatten()
    }

    pub(crate) fn end(&self) -> u32 {
        self.offset + u32::from(self.size) * u32::from(self.count)
    }

    fn covers(&self, report: &[u8]) -> bool {
        u64::try_from(report.len()).is_ok_and(|len| len.saturating_mul(8) >= u64::from(self.end()))
    }

    fn usages_in<'a>(&'a self, report: &'a [u8]) -> impl Iterator<Item = Usage> + 'a {
        (0..self.count)
            .filter_map(move |index| self.value(report, index))
            .filter_map(|value| self.usage_of(value))
    }

    fn nth_usage(&self, mut index: u32) -> Option<Usage> {
        for span in &self.usages {
            if let Some(usage) = span.get(index) {
                return Some(usage).filter(|usage| usage.id != 0);
            }
            index -= span.len();
        }

        None
    }
}

impl UsageSpan {
    pub(crate) fn new(min: Usage, max: Usage) -> Result<Self, ParseError> {
        if max.id < min.id {
            return Err(ParseError::Malformed);
        }

        Ok(Self {
            page: min.page,
            min: min.id,
            max: max.id,
        })
    }

    fn len(self) -> u32 {
        u32::from(self.max - self.min) + 1
    }

    fn get(self, index: u32) -> Option<Usage> {
        let id = u16::try_from(u32::from(self.min).checked_add(index)?).ok()?;

        (id <= self.max).then(|| Usage::new(self.page, id))
    }
}

fn is_keyboard_error(usage: Usage) -> bool {
    usage.page == KEYBOARD_PAGE && KEYBOARD_ERROR_USAGES.contains(&usage.id)
}
