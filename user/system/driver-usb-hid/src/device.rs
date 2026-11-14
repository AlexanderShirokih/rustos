//! Дескриптор устройства по полям входных отчётов и перевод отчётов в команды.

use alloc::{format, string::String, vec::Vec};
use core::ops::RangeInclusive;

use hid::{Change, Field, ParseError, ReportDescriptor, ReportKind};
use input_abi::{
    AxisDecl, AxisList, Binding, Command, DeviceDescriptor, KEYS_MAX, KeyList, RecordsError, Usage,
};
use usb_abi::InterfaceInfo;

const KEYBOARD_PAGE: u16 = 0x07;
const BUTTON_PAGE: u16 = 0x09;
const KEYBOARD_KEYS: RangeInclusive<u16> = 0x04..=0xE7;
const KEYBOARD_ERRORS: RangeInclusive<u16> = 0x01..=0x03;

const WHEEL: Usage = Usage::new(0x01, 0x38);
const HORIZONTAL_WHEEL: Usage = Usage::new(0x0C, 0x238);
const AXIS_USAGES: [Usage; 4] = [Usage::X, Usage::Y, WHEEL, HORIZONTAL_WHEEL];

const ARRAY_VALUES_MAX: i64 = 1 << u16::BITS;

/// Отказ построения устройства.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DescribeError {
    /// Дескриптор отчётов не разбирается.
    Parse(ParseError),
    /// Входные отчёты не дают ни клавиши, ни оси.
    Unsupported,
}

/// Устройство ввода по интерфейсу HID: дескриптор, место его клавиш и осей в отчётах и прежние
/// отчёты.
pub struct Device {
    name: String,
    binding: Binding,
    keys: KeyList,
    axes: AxisList,
    no_contact_axes: AxisList,
    fields: Vec<Field>,
    key_usages: Vec<Usage>,
    key_elements: Vec<KeyElement>,
    axis_elements: Vec<AxisElement>,
    arrays: Vec<ArrayField>,
    reports: Vec<Report>,
}

struct KeyElement {
    field: usize,
    index: u16,
    key: u16,
}

struct AxisElement {
    field: usize,
    index: u16,
    relative: bool,
}

struct ArrayField {
    field: usize,
    previous: Vec<u8>,
}

struct Report {
    id: Option<u8>,
    previous: Vec<u8>,
}

impl Device {
    /// Строит устройство интерфейса `info` по дескриптору отчётов `descriptor`.
    ///
    /// Имя - `USB HID vvvv:pppp` по Vendor ID и Product ID. Клавиши - usage 07:04-07:E7 и
    /// страницы кнопок непостоянных входных полей по возрастанию, в пределе [`KEYS_MAX`]. Оси -
    /// X, Y, колесо и горизонтальное колесо переменных непостоянных входных полей в порядке
    /// полей и без повтора usage: относительные у поля с признаком Relative, иначе абсолютные с
    /// логическим диапазоном поля. Привязка - `Screen` при абсолютных X и Y.
    ///
    /// Отказы:
    /// - `Parse` - дескриптор отчётов не разбирается;
    /// - `Unsupported` - входные отчёты не дают ни клавиши, ни оси.
    pub fn describe(info: InterfaceInfo, descriptor: &[u8]) -> Result<Self, DescribeError> {
        let parsed = ReportDescriptor::parse(descriptor).map_err(DescribeError::Parse)?;
        let fields = parsed.fields().to_vec();
        let inputs = || {
            fields
                .iter()
                .enumerate()
                .filter(|(_, field)| field.kind == ReportKind::Input && !field.flags.constant)
        };

        let mut key_usages: Vec<Usage> = inputs()
            .flat_map(|(_, field)| field_usages(field))
            .filter(|usage| is_key(*usage))
            .collect();
        key_usages.sort_unstable();
        key_usages.dedup();
        key_usages.truncate(KEYS_MAX);

        let mut keys = KeyList::new();
        for usage in &key_usages {
            keys.push(*usage).map_err(|_| DescribeError::Unsupported)?;
        }

        let key_of = |usage| {
            key_usages
                .binary_search(&usage)
                .ok()
                .and_then(|key| u16::try_from(key).ok())
        };

        let mut key_elements = Vec::new();
        let mut axis_elements = Vec::new();
        let mut arrays = Vec::new();
        let mut axes = AxisList::new();
        let mut declared: Vec<(Usage, bool)> = Vec::new();
        for (position, field) in inputs() {
            if !field.flags.variable {
                if field_usages(field).any(|usage| key_of(usage).is_some()) {
                    let bytes = parsed.report_bytes(ReportKind::Input, field.report);
                    arrays.push(ArrayField {
                        field: position,
                        previous: alloc::vec![0; bytes],
                    });
                }
                continue;
            }

            for index in 0..field.count {
                let Some(usage) = field.usage(index) else {
                    continue;
                };
                if let Some(key) = key_of(usage) {
                    key_elements.push(KeyElement {
                        field: position,
                        index,
                        key,
                    });
                }

                let relative = field.flags.relative;
                let decl = if relative {
                    AxisDecl::relative(usage)
                } else {
                    AxisDecl::absolute(usage, *field.logical.start(), *field.logical.end())
                };
                if AXIS_USAGES.contains(&usage)
                    && !declared.iter().any(|(known, _)| *known == usage)
                    && axes.push(decl).is_ok()
                {
                    declared.push((usage, relative));
                    axis_elements.push(AxisElement {
                        field: position,
                        index,
                        relative,
                    });
                }
            }
        }

        if key_usages.is_empty() && axis_elements.is_empty() {
            return Err(DescribeError::Unsupported);
        }

        let absolute = |usage| declared.contains(&(usage, false));
        let binding = if absolute(Usage::X) && absolute(Usage::Y) {
            Binding::Screen
        } else {
            Binding::None
        };

        let reports = input_reports(&parsed);

        Ok(Self {
            name: format!("USB HID {:04x}:{:04x}", info.vendor_id, info.product_id),
            binding,
            keys,
            axes,
            no_contact_axes: AxisList::new(),
            fields,
            key_usages,
            key_elements,
            axis_elements,
            arrays,
            reports,
        })
    }

    /// Имя устройства.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Дескриптор устройства. `None`, если имя длиннее предела модели.
    pub fn descriptor(&self) -> Option<DeviceDescriptor<'_>> {
        DeviceDescriptor::new(
            &self.name,
            self.binding,
            &self.keys,
            &self.axes,
            0,
            &self.no_contact_axes,
        )
    }

    /// Длина в байтах наибольшего входного отчёта вместе с байтом идентификатора.
    pub fn report_bytes(&self) -> usize {
        self.reports
            .iter()
            .map(|report| report.previous.len())
            .max()
            .unwrap_or(0)
    }

    /// Переводит входной отчёт `report` в команду по изменениям относительно прежнего отчёта
    /// того же идентификатора.
    ///
    /// Элемент клавиши переменного поля даёт нажатие при переходе в ненулевое значение и
    /// отпускание при переходе в нуль, поле-массив - нажатия и отпускания своих usage
    /// относительно последнего отчёта без ошибки клавиатуры в этом поле. Относительная ось даёт
    /// ненулевое значение, абсолютная - изменённое. `None` - отчёт не изменил состояние
    /// устройства, его идентификатор неизвестен либо он короче своего отчёта.
    ///
    /// Отказы:
    /// - `Full` - команда отчёта не помещается в сообщение.
    pub fn translate(&mut self, report: &[u8]) -> Result<Option<Command>, RecordsError> {
        let id = if self.reports.iter().any(|known| known.id.is_some()) {
            report.first().copied()
        } else {
            None
        };
        let Some(known) = self.reports.iter_mut().find(|known| known.id == id) else {
            return Ok(None);
        };
        let Some(current) = report.get(..known.previous.len()) else {
            return Ok(None);
        };

        let previous = &known.previous;
        let fields = &self.fields;
        let in_report = |position: usize| fields.get(position).filter(|field| field.report == id);

        let mut command = Command::new();
        for (axis, element) in (0..).zip(&self.axis_elements) {
            let Some(field) = in_report(element.field) else {
                continue;
            };
            let value = field.value(current, element.index);
            let changed = if element.relative {
                value.filter(|value| *value != 0)
            } else {
                value.filter(|value| Some(*value) != field.value(previous, element.index))
            };
            if let Some(value) = changed {
                command.axis(axis, i64::from(value))?;
            }
        }

        for element in &self.key_elements {
            let Some(field) = in_report(element.field) else {
                continue;
            };
            let pressed = |report| field.value(report, element.index).is_some_and(|v| v != 0);
            match (pressed(previous), pressed(current)) {
                (false, true) => command.press(element.key)?,
                (true, false) => command.release(element.key)?,
                _ => continue,
            };
        }

        for array in &mut self.arrays {
            let Some(field) = in_report(array.field) else {
                continue;
            };
            if keyboard_error(field, current) {
                continue;
            }

            for change in field.changes(&array.previous, current) {
                let (Change::Pressed(usage) | Change::Released(usage)) = change;
                let Some(key) = self
                    .key_usages
                    .binary_search(&usage)
                    .ok()
                    .and_then(|key| u16::try_from(key).ok())
                else {
                    continue;
                };
                match change {
                    Change::Pressed(_) => command.press(key)?,
                    Change::Released(_) => command.release(key)?,
                };
            }
            array.previous.copy_from_slice(current);
        }

        known.previous.copy_from_slice(current);
        Ok((!command.as_bytes().is_empty()).then_some(command))
    }
}

fn input_reports(parsed: &ReportDescriptor) -> Vec<Report> {
    let mut reports: Vec<Report> = Vec::new();
    for field in parsed.fields() {
        if field.kind == ReportKind::Input && reports.iter().all(|r| r.id != field.report) {
            let bytes = parsed.report_bytes(ReportKind::Input, field.report);
            reports.push(Report {
                id: field.report,
                previous: alloc::vec![0; bytes],
            });
        }
    }

    reports
}

fn field_usages(field: &Field) -> impl Iterator<Item = Usage> + '_ {
    let variable = field
        .flags
        .variable
        .then(|| (0..field.count).filter_map(|index| field.usage(index)));

    let start = i64::from(*field.logical.start());
    let end = i64::from(*field.logical.end()).min(start + ARRAY_VALUES_MAX - 1);
    let array = (!field.flags.variable).then(|| {
        (start..=end)
            .filter_map(|value| i32::try_from(value).ok())
            .filter_map(|value| field.usage_of(value))
    });

    variable
        .into_iter()
        .flatten()
        .chain(array.into_iter().flatten())
}

fn keyboard_error(field: &Field, report: &[u8]) -> bool {
    (0..field.count)
        .filter_map(|index| field.value(report, index))
        .filter_map(|value| field.usage_of(value))
        .any(|usage| usage.page == KEYBOARD_PAGE && KEYBOARD_ERRORS.contains(&usage.id))
}

fn is_key(usage: Usage) -> bool {
    usage.page == KEYBOARD_PAGE && KEYBOARD_KEYS.contains(&usage.id) || usage.page == BUTTON_PAGE
}
