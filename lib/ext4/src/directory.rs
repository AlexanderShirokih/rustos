//! Линейный обход записей каталога. Узлы индекса htree и хвост контрольной суммы блока
//! записаны записями с inode 0, и обход их пропускает.

use alloc::rc::Rc;
use core::ops::{ControlFlow, Range};

use crate::{
    BlockSource, Ext4Error, Inode, Kind, Volume, extent,
    field::{u8_at, u16_at, u32_at},
};

const HEADER_SIZE: usize = 8;
const ENTRY_SIZE_MIN: usize = 12;
const ENTRY_ALIGN: usize = 4;

const FILE_TYPE_FILE: u8 = 1;
const FILE_TYPE_DIRECTORY: u8 = 2;

/// Запись каталога.
#[derive(Debug, Clone, Copy)]
pub struct Entry<'a> {
    inode: u32,
    kind: Kind,
    name: &'a [u8],
    next: u64,
}

impl<'a> Entry<'a> {
    /// Номер inode записи.
    pub fn inode(&self) -> u32 {
        self.inode
    }

    /// Вид узла по типу, записанному в записи.
    pub fn kind(&self) -> Kind {
        self.kind
    }

    /// Имя записи без требования кодировки.
    pub fn name(&self) -> &'a [u8] {
        self.name
    }

    /// Позиция продолжения обхода после этой записи.
    pub fn next(&self) -> u64 {
        self.next
    }
}

struct Mapped {
    blocks: Range<u64>,
    first_physical: u64,
}

struct Record<'a> {
    len: usize,
    inode: u32,
    kind: Kind,
    name: &'a [u8],
}

pub(crate) async fn walk<S: BlockSource>(
    volume: &Volume<S>,
    directory: &Inode,
    from: u64,
    mut visit: impl FnMut(Entry<'_>) -> ControlFlow<()>,
) -> Result<(), Ext4Error> {
    if directory.kind() != Kind::Directory {
        return Err(Ext4Error::NotADirectory);
    }

    let block_size = volume.block_size() as u64;
    let mut logical = from / block_size;
    let mut mapped = None;

    loop {
        let base = logical
            .checked_mul(block_size)
            .ok_or(Ext4Error::Corrupted)?;
        if base >= directory.size() {
            return Ok(());
        }

        let physical = physical_block(volume, directory, logical, &mut mapped).await?;
        let block = whole_block(volume, directory, base, physical).await?;
        if visit_block(&block, base, from, &mut visit)?.is_break() {
            return Ok(());
        }

        logical += 1;
    }
}

async fn physical_block<S: BlockSource>(
    volume: &Volume<S>,
    directory: &Inode,
    logical: u64,
    mapped: &mut Option<Mapped>,
) -> Result<u64, Ext4Error> {
    let run = match mapped.take().filter(|run| run.blocks.contains(&logical)) {
        Some(run) => run,
        None => map(volume, directory, logical).await?,
    };
    let physical = run.first_physical + (logical - run.blocks.start);
    *mapped = Some(run);

    Ok(physical)
}

async fn whole_block<S: BlockSource>(
    volume: &Volume<S>,
    directory: &Inode,
    base: u64,
    physical: u64,
) -> Result<Rc<[u8]>, Ext4Error> {
    if directory.size() - base < volume.block_size() as u64 {
        return Err(Ext4Error::Corrupted);
    }

    volume.metadata_block(physical).await
}

async fn map<S: BlockSource>(
    volume: &Volume<S>,
    directory: &Inode,
    logical: u64,
) -> Result<Mapped, Ext4Error> {
    let run = extent::map(volume, directory.extent_root()?, logical).await?;

    Ok(Mapped {
        blocks: logical..logical + run.blocks,
        first_physical: run.physical.ok_or(Ext4Error::Corrupted)?,
    })
}

fn visit_block(
    block: &[u8],
    base: u64,
    from: u64,
    visit: &mut impl FnMut(Entry<'_>) -> ControlFlow<()>,
) -> Result<ControlFlow<()>, Ext4Error> {
    let mut offset = 0;

    while offset < block.len() {
        let record = record(block, offset)?;
        let position = base + offset as u64;
        if record.inode != 0 && position >= from {
            let entry = Entry {
                inode: record.inode,
                kind: record.kind,
                name: record.name,
                next: position + record.len as u64,
            };
            if visit(entry).is_break() {
                return Ok(ControlFlow::Break(()));
            }
        }

        offset += record.len;
    }

    Ok(ControlFlow::Continue(()))
}

fn record(block: &[u8], offset: usize) -> Result<Record<'_>, Ext4Error> {
    let (len, name_len) = record_len(block, offset)?;

    Ok(Record {
        len,
        inode: u32_at(block, offset)?,
        kind: kind(u8_at(block, offset + 7)?),
        name: block
            .get(offset + HEADER_SIZE..offset + HEADER_SIZE + name_len)
            .ok_or(Ext4Error::Corrupted)?,
    })
}

fn record_len(block: &[u8], offset: usize) -> Result<(usize, usize), Ext4Error> {
    let len = usize::from(u16_at(block, offset + 4)?);
    let name_len = usize::from(u8_at(block, offset + 6)?);
    if len < ENTRY_SIZE_MIN
        || len % ENTRY_ALIGN != 0
        || offset + len > block.len()
        || HEADER_SIZE + name_len > len
    {
        return Err(Ext4Error::Corrupted);
    }

    Ok((len, name_len))
}

fn kind(file_type: u8) -> Kind {
    match file_type {
        FILE_TYPE_FILE => Kind::File,
        FILE_TYPE_DIRECTORY => Kind::Directory,
        _ => Kind::Other,
    }
}
