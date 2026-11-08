use crate::{
    Ext4Error,
    field::{u16_at, u32_at},
};

const MODE_FIELD: usize = 0x0;
const SIZE_LO_FIELD: usize = 0x4;
const FLAGS_FIELD: usize = 0x20;
const EXTENT_ROOT_FIELD: usize = 0x28;
const SIZE_HIGH_FIELD: usize = 0x6C;

pub(crate) const EXTENT_ROOT_SIZE: usize = 60;

const MODE_TYPE_MASK: u16 = 0xF000;
const MODE_FILE: u16 = 0x8000;
const MODE_DIRECTORY: u16 = 0x4000;

const FLAG_ENCRYPT: u32 = 0x800;
const FLAG_EXTENTS: u32 = 0x8_0000;

/// Вид узла.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Обычный файл.
    File,
    /// Каталог.
    Directory,
    /// Символическая ссылка, устройство, канал или сокет.
    Other,
}

/// Inode тома: вид, размер и корень дерева extents содержимого.
#[derive(Debug, Clone)]
pub struct Inode {
    kind: Kind,
    size: u64,
    flags: u32,
    extent_root: [u8; EXTENT_ROOT_SIZE],
}

impl Inode {
    pub(crate) fn parse(bytes: &[u8]) -> Result<Self, Ext4Error> {
        let kind = match u16_at(bytes, MODE_FIELD)? & MODE_TYPE_MASK {
            MODE_FILE => Kind::File,
            MODE_DIRECTORY => Kind::Directory,
            _ => Kind::Other,
        };
        let size = u64::from(u32_at(bytes, SIZE_HIGH_FIELD)?) << 32
            | u64::from(u32_at(bytes, SIZE_LO_FIELD)?);
        let extent_root = bytes
            .get(EXTENT_ROOT_FIELD..EXTENT_ROOT_FIELD + EXTENT_ROOT_SIZE)
            .and_then(|root| root.try_into().ok())
            .ok_or(Ext4Error::Corrupted)?;

        Ok(Self {
            kind,
            size,
            flags: u32_at(bytes, FLAGS_FIELD)?,
            extent_root,
        })
    }

    /// Вид узла по полю режима.
    pub fn kind(&self) -> Kind {
        self.kind
    }

    /// Размер содержимого в байтах.
    pub fn size(&self) -> u64 {
        self.size
    }

    pub(crate) fn extent_root(&self) -> Result<&[u8; EXTENT_ROOT_SIZE], Ext4Error> {
        if self.flags & FLAG_EXTENTS == 0 || self.flags & FLAG_ENCRYPT != 0 {
            return Err(Ext4Error::Unsupported);
        }

        Ok(&self.extent_root)
    }
}
