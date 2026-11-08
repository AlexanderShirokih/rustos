//! Дерево extents переводит логический блок содержимого inode в участок физических блоков.

use alloc::rc::Rc;

use crate::{
    BlockSource, Ext4Error, Volume,
    field::{u16_at, u32_at},
    inode::EXTENT_ROOT_SIZE,
};

const MAGIC: u16 = 0xF30A;
const HEADER_SIZE: usize = 12;
const ENTRY_SIZE: usize = 12;
const DEPTH_MAX: u16 = 5;
const INITIALIZED_LEN_MAX: u16 = 32768;

pub(crate) struct Run {
    pub(crate) blocks: u64,
    pub(crate) physical: Option<u64>,
}

struct Header {
    entries: usize,
    depth: u16,
}

impl Header {
    fn parse(node: &[u8]) -> Result<Self, Ext4Error> {
        if u16_at(node, 0)? != MAGIC {
            return Err(Ext4Error::Corrupted);
        }

        let entries = usize::from(u16_at(node, 2)?);
        let max = usize::from(u16_at(node, 4)?);
        let depth = u16_at(node, 6)?;
        let capacity = node.len().saturating_sub(HEADER_SIZE) / ENTRY_SIZE;
        if entries > max || max > capacity || depth > DEPTH_MAX {
            return Err(Ext4Error::Corrupted);
        }

        Ok(Self { entries, depth })
    }

    fn entries<'a>(&self, node: &'a [u8]) -> Result<&'a [[u8; ENTRY_SIZE]], Ext4Error> {
        let (entries, _) = node
            .get(HEADER_SIZE..HEADER_SIZE + self.entries * ENTRY_SIZE)
            .ok_or(Ext4Error::Corrupted)?
            .as_chunks::<ENTRY_SIZE>();

        Ok(entries)
    }
}

pub(crate) async fn map<S: BlockSource>(
    volume: &Volume<S>,
    root: &[u8; EXTENT_ROOT_SIZE],
    logical: u64,
) -> Result<Run, Ext4Error> {
    let mut node: Rc<[u8]> = Rc::from(root.as_slice());
    let mut expected_depth = None;
    let mut next_subtree = u64::MAX;

    loop {
        let header = Header::parse(&node)?;
        if expected_depth.is_some_and(|depth| depth != header.depth) {
            return Err(Ext4Error::Corrupted);
        }

        let entries = header.entries(&node)?;
        if header.depth == 0 {
            return leaf(volume, entries, logical, next_subtree);
        }

        let Some(child) = child(entries, logical, &mut next_subtree)? else {
            return Ok(Run {
                blocks: next_subtree - logical,
                physical: None,
            });
        };

        node = volume.metadata_block(child).await?;
        expected_depth = Some(header.depth - 1);
    }
}

fn child(
    entries: &[[u8; ENTRY_SIZE]],
    logical: u64,
    next_subtree: &mut u64,
) -> Result<Option<u64>, Ext4Error> {
    let mut child = None;

    for entry in entries {
        let first = u64::from(u32_at(entry, 0)?);
        if first > logical {
            *next_subtree = (*next_subtree).min(first);
            break;
        }
        child = Some(u64::from(u16_at(entry, 8)?) << 32 | u64::from(u32_at(entry, 4)?));
    }

    Ok(child)
}

fn leaf<S: BlockSource>(
    volume: &Volume<S>,
    entries: &[[u8; ENTRY_SIZE]],
    logical: u64,
    next_subtree: u64,
) -> Result<Run, Ext4Error> {
    for entry in entries {
        let first = u64::from(u32_at(entry, 0)?);
        if logical < first {
            return Ok(Run {
                blocks: first.min(next_subtree) - logical,
                physical: None,
            });
        }

        let (len, initialized) = length(u16_at(entry, 4)?);
        if logical >= first + len {
            continue;
        }

        let start = start(volume, entry, len)?;
        let skipped = logical - first;
        return Ok(Run {
            blocks: len - skipped,
            physical: initialized.then_some(start + skipped),
        });
    }

    Ok(Run {
        blocks: next_subtree - logical,
        physical: None,
    })
}

fn length(raw: u16) -> (u64, bool) {
    if raw > INITIALIZED_LEN_MAX {
        (u64::from(raw - INITIALIZED_LEN_MAX), false)
    } else {
        (u64::from(raw), true)
    }
}

fn start<S: BlockSource>(
    volume: &Volume<S>,
    entry: &[u8; ENTRY_SIZE],
    len: u64,
) -> Result<u64, Ext4Error> {
    let start = u64::from(u16_at(entry, 6)?) << 32 | u64::from(u32_at(entry, 8)?);
    if start
        .checked_add(len)
        .is_none_or(|end| end > volume.blocks())
    {
        return Err(Ext4Error::Corrupted);
    }

    Ok(start)
}
