//! Разбор дескриптора отчётов в поля по глобальному и локальному состоянию и коллекциям.

use alloc::vec::Vec;
use core::ops::RangeInclusive;

use input_abi::Usage;

use crate::{
    field::{Field, FieldFlags, ReportKind, UsageSpan},
    item::{Data, GlobalTag, Item, Items, LocalTag, MainTag, Tag},
};

/// Наибольшая глубина стека глобального состояния.
pub const PUSH_DEPTH_MAX: usize = 8;
const FIELDS_MAX: usize = 256;
const COLLECTION_DEPTH_MAX: usize = 16;
const REPORT_BITS_MAX: u64 = 4096 * 8;
const ELEMENT_BITS_MAX: u8 = 32;
const APPLICATION_COLLECTION: u32 = 0x01;
const REPORT_ID_BITS: u32 = u8::BITS;

/// Отказ разбора дескриптора.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseError {
    /// Данные элемента выходят за конец дескриптора.
    Truncated,
    /// Нарушена структура дескриптора.
    Malformed,
    /// Число полей, глубина стека или коллекций либо длина отчёта больше предела библиотеки.
    TooLarge,
}

/// Поля отчётов устройства.
#[derive(Debug)]
pub struct ReportDescriptor {
    fields: Vec<Field>,
}

#[derive(Clone, Copy, Default)]
struct Globals {
    usage_page: u16,
    logical_minimum: i32,
    logical_maximum: Data,
    report_size: u8,
    report_id: Option<u8>,
    report_count: u16,
}

#[derive(Clone, Copy)]
struct LocalUsage {
    page: Option<u16>,
    id: u16,
}

#[derive(Clone, Copy)]
struct LocalRange {
    minimum: LocalUsage,
    maximum: LocalUsage,
}

#[derive(Default)]
struct Locals {
    usages: Vec<LocalRange>,
    minimum: Option<LocalUsage>,
    maximum: Option<LocalUsage>,
    delimiter: Option<usize>,
}

#[derive(Default)]
struct Parser {
    globals: Globals,
    stack: Vec<Globals>,
    locals: Locals,
    collections: Vec<Option<Usage>>,
    fields: Vec<Field>,
    with_ids: Option<bool>,
}

impl ReportDescriptor {
    /// Разбирает дескриптор отчётов `bytes`.
    ///
    /// Поле создаётся на каждый главный элемент Input, Output и Feature с ненулевыми размером и
    /// числом элементов. Длинные элементы, физические величины и единицы пропускаются, из набора
    /// альтернативных usage берётся первый. Usage Page берёт младшие 16 бит данных, Report ID -
    /// младшие 8 бит, диапазон usage - страницу Usage Minimum. Logical Maximum, который в знаковом
    /// прочтении меньше неотрицательного Logical Minimum, читается беззнаково.
    ///
    /// Разбор отказывает в следующих случаях:
    /// - [`ParseError::Truncated`] - данные элемента выходят за конец дескриптора;
    /// - [`ParseError::Malformed`] - Pop без Push, End Collection без Collection, незакрытая
    ///   коллекция, Usage Maximum меньше Usage Minimum, Report ID 0, поля с идентификатором и без
    ///   него в одном дескрипторе, размер элемента больше 32 бит;
    /// - [`ParseError::TooLarge`] - число полей, глубина стека или коллекций либо длина отчёта
    ///   больше предела библиотеки.
    pub fn parse(bytes: &[u8]) -> Result<Self, ParseError> {
        let mut parser = Parser::default();
        for item in Items::new(bytes) {
            parser.apply(item?)?;
        }
        if !parser.collections.is_empty() {
            return Err(ParseError::Malformed);
        }

        Ok(Self {
            fields: parser.fields,
        })
    }

    pub fn fields(&self) -> &[Field] {
        &self.fields
    }

    /// Длина в байтах отчёта вида `kind` с идентификатором `report`, вместе с байтом
    /// идентификатора. Отчёт без полей имеет длину 0.
    pub fn report_bytes(&self, kind: ReportKind, report: Option<u8>) -> usize {
        self.fields
            .iter()
            .filter(|field| field.kind == kind && field.report == report)
            .map(Field::end)
            .max()
            .map_or(0, |end| end.div_ceil(8) as usize)
    }
}

impl Globals {
    fn logical(&self) -> RangeInclusive<i32> {
        let signed = self.logical_maximum.signed();
        let maximum = if self.logical_minimum >= 0 && signed < self.logical_minimum {
            i32::try_from(self.logical_maximum.unsigned()).unwrap_or(signed)
        } else {
            signed
        };

        self.logical_minimum..=maximum
    }
}

impl LocalUsage {
    fn new(data: Data) -> Self {
        let [id0, id1, page0, page1] = data.unsigned().to_le_bytes();

        Self {
            page: data
                .is_extended()
                .then(|| u16::from_le_bytes([page0, page1])),
            id: u16::from_le_bytes([id0, id1]),
        }
    }

    fn resolve(self, page: u16) -> Usage {
        Usage::new(self.page.unwrap_or(page), self.id)
    }
}

impl Locals {
    fn add(&mut self, minimum: LocalUsage, maximum: LocalUsage) {
        if self
            .delimiter
            .is_none_or(|start| self.usages.len() == start)
        {
            self.usages.push(LocalRange { minimum, maximum });
        }
    }

    fn add_bound(&mut self, minimum: Option<LocalUsage>, maximum: Option<LocalUsage>) {
        if let (Some(minimum), Some(maximum)) = (minimum, maximum) {
            self.minimum = None;
            self.maximum = None;
            self.add(minimum, maximum);
        } else {
            self.minimum = minimum;
            self.maximum = maximum;
        }
    }

    fn apply(&mut self, tag: LocalTag, data: Data) {
        let usage = LocalUsage::new(data);
        match tag {
            LocalTag::Usage => self.add(usage, usage),
            LocalTag::UsageMinimum => self.add_bound(Some(usage), self.maximum),
            LocalTag::UsageMaximum => self.add_bound(self.minimum, Some(usage)),
            LocalTag::Delimiter => {
                self.delimiter = (data.unsigned() != 0).then_some(self.usages.len());
            }
        }
    }

    fn spans(&self, page: u16) -> Result<Vec<UsageSpan>, ParseError> {
        self.usages
            .iter()
            .map(|range| UsageSpan::new(range.minimum.resolve(page), range.maximum.resolve(page)))
            .collect()
    }
}

impl Parser {
    fn apply(&mut self, Item { tag, data }: Item) -> Result<(), ParseError> {
        match tag {
            Tag::Main(tag) => {
                let locals = core::mem::take(&mut self.locals);
                self.main(tag, data, &locals)
            }
            Tag::Global(tag) => self.global(tag, data),
            Tag::Local(tag) => {
                self.locals.apply(tag, data);
                Ok(())
            }
        }
    }

    fn main(&mut self, tag: MainTag, data: Data, locals: &Locals) -> Result<(), ParseError> {
        match tag {
            MainTag::Field(kind) => self.field(kind, data, locals),
            MainTag::Collection => self.open_collection(data, locals),
            MainTag::EndCollection => self
                .collections
                .pop()
                .map(drop)
                .ok_or(ParseError::Malformed),
        }
    }

    fn global(&mut self, tag: GlobalTag, data: Data) -> Result<(), ParseError> {
        let globals = &mut self.globals;
        match tag {
            GlobalTag::UsagePage => globals.usage_page = usage_page(data),
            GlobalTag::LogicalMinimum => globals.logical_minimum = data.signed(),
            GlobalTag::LogicalMaximum => globals.logical_maximum = data,
            GlobalTag::ReportSize => globals.report_size = report_size(data)?,
            GlobalTag::ReportId => globals.report_id = Some(report_id(data)?),
            GlobalTag::ReportCount => globals.report_count = report_count(data)?,
            GlobalTag::Push if self.stack.len() >= PUSH_DEPTH_MAX => {
                return Err(ParseError::TooLarge);
            }
            GlobalTag::Push => self.stack.push(*globals),
            GlobalTag::Pop => *globals = self.stack.pop().ok_or(ParseError::Malformed)?,
        }

        Ok(())
    }

    fn open_collection(&mut self, data: Data, locals: &Locals) -> Result<(), ParseError> {
        if self.collections.len() >= COLLECTION_DEPTH_MAX {
            return Err(ParseError::TooLarge);
        }
        let enclosing = self.collections.last().copied().flatten();
        let application = if data.unsigned() == APPLICATION_COLLECTION {
            locals
                .usages
                .first()
                .map(|range| range.minimum.resolve(self.globals.usage_page))
        } else {
            enclosing
        };
        self.collections.push(application);

        Ok(())
    }

    fn field(&mut self, kind: ReportKind, data: Data, locals: &Locals) -> Result<(), ParseError> {
        let globals = self.globals;
        if globals.report_size == 0 || globals.report_count == 0 {
            return Ok(());
        }

        let with_id = globals.report_id.is_some();
        if *self.with_ids.get_or_insert(with_id) != with_id {
            return Err(ParseError::Malformed);
        }
        let usages = locals.spans(globals.usage_page)?;
        if self.fields.len() >= FIELDS_MAX {
            return Err(ParseError::TooLarge);
        }

        let offset = self.next_offset(kind, globals.report_id);
        let end =
            u64::from(offset) + u64::from(globals.report_size) * u64::from(globals.report_count);
        if end > REPORT_BITS_MAX {
            return Err(ParseError::TooLarge);
        }
        self.fields.push(Field {
            kind,
            report: globals.report_id,
            offset,
            size: globals.report_size,
            count: globals.report_count,
            logical: globals.logical(),
            flags: FieldFlags::new(data.unsigned()),
            application: self.collections.last().copied().flatten(),
            usages,
        });

        Ok(())
    }

    fn next_offset(&self, kind: ReportKind, id: Option<u8>) -> u32 {
        let first = if id.is_some() { REPORT_ID_BITS } else { 0 };

        self.fields
            .iter()
            .rev()
            .find(|field| field.kind == kind && field.report == id)
            .map_or(first, Field::end)
    }
}

fn report_id(data: Data) -> Result<u8, ParseError> {
    let [id, ..] = data.unsigned().to_le_bytes();

    Some(id).filter(|&id| id != 0).ok_or(ParseError::Malformed)
}

fn usage_page(data: Data) -> u16 {
    let [low, high, ..] = data.unsigned().to_le_bytes();

    u16::from_le_bytes([low, high])
}

fn report_size(data: Data) -> Result<u8, ParseError> {
    u8::try_from(data.unsigned())
        .ok()
        .filter(|&size| size <= ELEMENT_BITS_MAX)
        .ok_or(ParseError::Malformed)
}

fn report_count(data: Data) -> Result<u16, ParseError> {
    u16::try_from(data.unsigned()).map_err(|_| ParseError::TooLarge)
}
