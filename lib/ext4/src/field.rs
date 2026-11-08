//! Поля little-endian в байтах структуры тома. Поле за концом среза даёт
//! [`Ext4Error::Corrupted`].

use crate::Ext4Error;

pub(crate) fn u8_at(bytes: &[u8], offset: usize) -> Result<u8, Ext4Error> {
    bytes.get(offset).copied().ok_or(Ext4Error::Corrupted)
}

pub(crate) fn u16_at(bytes: &[u8], offset: usize) -> Result<u16, Ext4Error> {
    array(bytes, offset).map(u16::from_le_bytes)
}

pub(crate) fn u32_at(bytes: &[u8], offset: usize) -> Result<u32, Ext4Error> {
    array(bytes, offset).map(u32::from_le_bytes)
}

fn array<const N: usize>(bytes: &[u8], offset: usize) -> Result<[u8; N], Ext4Error> {
    offset
        .checked_add(N)
        .and_then(|end| bytes.get(offset..end))
        .and_then(|field| field.try_into().ok())
        .ok_or(Ext4Error::Corrupted)
}
