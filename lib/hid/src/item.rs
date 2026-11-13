//! Элементы дескриптора по префиксу с размером данных, типом и тегом. Элемент, тега которого
//! разбор не применяет, пропускается.

use crate::{ParseError, ReportKind};

const LONG_ITEM_PREFIX: u8 = 0xFE;
const DATA_BYTES_MAX: usize = 4;
const DATA_SIZE_MASK: u8 = 0x03;

#[rustfmt::skip]
const TAG_PREFIXES: [TagPrefix; 17] = [
    TagPrefix { prefix: 0x80, tag: Tag::Main(MainTag::Field(ReportKind::Input)) },
    TagPrefix { prefix: 0x90, tag: Tag::Main(MainTag::Field(ReportKind::Output)) },
    TagPrefix { prefix: 0xB0, tag: Tag::Main(MainTag::Field(ReportKind::Feature)) },
    TagPrefix { prefix: 0xA0, tag: Tag::Main(MainTag::Collection) },
    TagPrefix { prefix: 0xC0, tag: Tag::Main(MainTag::EndCollection) },
    TagPrefix { prefix: 0x04, tag: Tag::Global(GlobalTag::UsagePage) },
    TagPrefix { prefix: 0x14, tag: Tag::Global(GlobalTag::LogicalMinimum) },
    TagPrefix { prefix: 0x24, tag: Tag::Global(GlobalTag::LogicalMaximum) },
    TagPrefix { prefix: 0x74, tag: Tag::Global(GlobalTag::ReportSize) },
    TagPrefix { prefix: 0x84, tag: Tag::Global(GlobalTag::ReportId) },
    TagPrefix { prefix: 0x94, tag: Tag::Global(GlobalTag::ReportCount) },
    TagPrefix { prefix: 0xA4, tag: Tag::Global(GlobalTag::Push) },
    TagPrefix { prefix: 0xB4, tag: Tag::Global(GlobalTag::Pop) },
    TagPrefix { prefix: 0x08, tag: Tag::Local(LocalTag::Usage) },
    TagPrefix { prefix: 0x18, tag: Tag::Local(LocalTag::UsageMinimum) },
    TagPrefix { prefix: 0x28, tag: Tag::Local(LocalTag::UsageMaximum) },
    TagPrefix { prefix: 0xA8, tag: Tag::Local(LocalTag::Delimiter) },
];

struct TagPrefix {
    prefix: u8,
    tag: Tag,
}

#[derive(Clone, Copy)]
pub(crate) enum Tag {
    Main(MainTag),
    Global(GlobalTag),
    Local(LocalTag),
}

#[derive(Clone, Copy)]
pub(crate) enum MainTag {
    Field(ReportKind),
    Collection,
    EndCollection,
}

#[derive(Clone, Copy)]
pub(crate) enum GlobalTag {
    UsagePage,
    LogicalMinimum,
    LogicalMaximum,
    ReportSize,
    ReportId,
    ReportCount,
    Push,
    Pop,
}

#[derive(Clone, Copy)]
pub(crate) enum LocalTag {
    Usage,
    UsageMinimum,
    UsageMaximum,
    Delimiter,
}

pub(crate) struct Item {
    pub(crate) tag: Tag,
    pub(crate) data: Data,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct Data {
    bytes: [u8; DATA_BYTES_MAX],
    len: usize,
}

pub(crate) struct Items<'a> {
    rest: &'a [u8],
}

impl Item {
    fn new(prefix: u8, bytes: &[u8]) -> Option<Self> {
        let code = prefix & !DATA_SIZE_MASK;
        let tag = TAG_PREFIXES
            .iter()
            .find(|entry| entry.prefix == code)
            .map(|entry| entry.tag)?;
        let mut data = Data {
            len: bytes.len(),
            ..Data::default()
        };
        data.bytes.get_mut(..bytes.len())?.copy_from_slice(bytes);

        Some(Self { tag, data })
    }
}

impl Data {
    pub(crate) fn unsigned(self) -> u32 {
        u32::from_le_bytes(self.bytes)
    }

    pub(crate) fn signed(self) -> i32 {
        let [b0, b1, b2, b3] = self.bytes;

        match self.len {
            1 => i8::from_le_bytes([b0]).into(),
            2 => i16::from_le_bytes([b0, b1]).into(),
            _ => i32::from_le_bytes([b0, b1, b2, b3]),
        }
    }

    pub(crate) fn is_extended(self) -> bool {
        self.len == DATA_BYTES_MAX
    }
}

impl<'a> Items<'a> {
    pub(crate) fn new(bytes: &'a [u8]) -> Self {
        Self { rest: bytes }
    }

    fn truncate(&mut self) -> ParseError {
        self.rest = &[];

        ParseError::Truncated
    }
}

impl Iterator for Items<'_> {
    type Item = Result<Item, ParseError>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let (&prefix, rest) = self.rest.split_first()?;
            let Some((bytes, after)) =
                data_len(prefix, rest).and_then(|len| rest.split_at_checked(len))
            else {
                return Some(Err(self.truncate()));
            };
            self.rest = after;
            if let Some(item) = Item::new(prefix, bytes) {
                return Some(Ok(item));
            }
        }
    }
}

fn data_len(prefix: u8, rest: &[u8]) -> Option<usize> {
    if prefix == LONG_ITEM_PREFIX {
        return rest.first().map(|&len| 2 + usize::from(len));
    }

    Some(match prefix & DATA_SIZE_MASK {
        3 => DATA_BYTES_MAX,
        len => usize::from(len),
    })
}
