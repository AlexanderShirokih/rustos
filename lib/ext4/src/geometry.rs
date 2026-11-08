//! Геометрия тома из суперблока: размер блока, число блоков и групп, размеры inode и
//! дескрипторов групп.

use crate::{
    Ext4Error,
    field::{u16_at, u32_at},
};

pub(crate) const SUPERBLOCK_OFFSET: u64 = 1024;
pub(crate) const SUPERBLOCK_SIZE: u64 = 1024;
const MAGIC: u16 = 0xEF53;

const INODES_COUNT_FIELD: usize = 0x0;
const BLOCKS_COUNT_LO_FIELD: usize = 0x4;
const FIRST_DATA_BLOCK_FIELD: usize = 0x14;
const LOG_BLOCK_SIZE_FIELD: usize = 0x18;
const BLOCKS_PER_GROUP_FIELD: usize = 0x20;
const INODES_PER_GROUP_FIELD: usize = 0x28;
const MAGIC_FIELD: usize = 0x38;
const REVISION_FIELD: usize = 0x4C;
const INODE_SIZE_FIELD: usize = 0x58;
const FEATURE_INCOMPAT_FIELD: usize = 0x60;
const DESCRIPTOR_SIZE_FIELD: usize = 0xFE;
const BLOCKS_COUNT_HI_FIELD: usize = 0x150;

const INCOMPAT_FILETYPE: u32 = 0x2;
const INCOMPAT_RECOVER: u32 = 0x4;
const INCOMPAT_EXTENTS: u32 = 0x40;
const INCOMPAT_64BIT: u32 = 0x80;
const INCOMPAT_FLEX_BG: u32 = 0x200;
const INCOMPAT_CSUM_SEED: u32 = 0x2000;
const INCOMPAT_SUPPORTED: u32 =
    INCOMPAT_FILETYPE | INCOMPAT_EXTENTS | INCOMPAT_64BIT | INCOMPAT_FLEX_BG | INCOMPAT_CSUM_SEED;

const SOURCE_BLOCK_SIZE_MIN: u32 = 512;
const BLOCK_SIZE_MIN: u32 = 1024;
const BLOCK_SIZE_MAX: u32 = 4096;
const LOG_BLOCK_SIZE_MAX: u32 = BLOCK_SIZE_MAX.ilog2() - BLOCK_SIZE_MIN.ilog2();
const NARROW_DESCRIPTOR_SIZE: usize = 32;
pub(crate) const WIDE_DESCRIPTOR_SIZE_MIN: usize = 64;
const WIDE_DESCRIPTOR_SIZE_MAX: usize = 1024;
const REVISION_0_INODE_SIZE: usize = 128;

pub(crate) struct Geometry {
    pub(crate) block_size: usize,
    pub(crate) source_blocks_per_block: u64,
    pub(crate) blocks: u64,
    pub(crate) inodes: u32,
    pub(crate) inodes_per_group: u32,
    pub(crate) inode_size: usize,
    pub(crate) inode_table_blocks: u64,
    pub(crate) descriptor_table: u64,
    pub(crate) descriptor_size: usize,
}

impl Geometry {
    pub(crate) fn parse(superblock: &[u8], source_block_size: u32) -> Result<Self, Ext4Error> {
        magic(superblock)?;

        let wide = incompat(superblock)? & INCOMPAT_64BIT != 0;
        let volume_block_size = volume_block_size(superblock, source_block_size)?;
        let block_size = volume_block_size as usize;
        let descriptor_size = descriptor_size(superblock, wide)?;
        let blocks = blocks(superblock, wide)?;

        let inodes_per_group = u32_at(superblock, INODES_PER_GROUP_FIELD)?;
        let inodes = inodes(superblock, blocks, inodes_per_group)?;
        let inode_size = inode_size(superblock, block_size)?;

        Ok(Self {
            block_size,
            source_blocks_per_block: u64::from(volume_block_size / source_block_size),
            blocks,
            inodes,
            inodes_per_group,
            inode_size,
            inode_table_blocks: (u64::from(inodes_per_group) * inode_size as u64)
                .div_ceil(u64::from(volume_block_size)),
            // Таблица дескрипторов групп занимает блоки сразу за блоком суперблока.
            descriptor_table: SUPERBLOCK_OFFSET / u64::from(volume_block_size) + 1,
            descriptor_size,
        })
    }
}

pub(crate) fn source_block_size_supported(size: u32) -> bool {
    (SOURCE_BLOCK_SIZE_MIN..=BLOCK_SIZE_MAX).contains(&size) && size.is_power_of_two()
}

fn magic(superblock: &[u8]) -> Result<(), Ext4Error> {
    if u16_at(superblock, MAGIC_FIELD)? != MAGIC {
        return Err(Ext4Error::NotExt4);
    }

    Ok(())
}

fn incompat(superblock: &[u8]) -> Result<u32, Ext4Error> {
    let incompat = u32_at(superblock, FEATURE_INCOMPAT_FIELD)?;
    if incompat & INCOMPAT_RECOVER != 0 {
        return Err(Ext4Error::NeedsRecovery);
    }
    if incompat & !INCOMPAT_SUPPORTED != 0 || incompat & INCOMPAT_FILETYPE == 0 {
        return Err(Ext4Error::Unsupported);
    }

    Ok(incompat)
}

fn volume_block_size(superblock: &[u8], source_block_size: u32) -> Result<u32, Ext4Error> {
    let log_block_size = u32_at(superblock, LOG_BLOCK_SIZE_FIELD)?;
    if log_block_size > LOG_BLOCK_SIZE_MAX {
        return Err(Ext4Error::Unsupported);
    }

    let size = BLOCK_SIZE_MIN << log_block_size;
    if size < source_block_size {
        return Err(Ext4Error::Unsupported);
    }

    Ok(size)
}

fn descriptor_size(superblock: &[u8], wide: bool) -> Result<usize, Ext4Error> {
    if !wide {
        return Ok(NARROW_DESCRIPTOR_SIZE);
    }

    let size = usize::from(u16_at(superblock, DESCRIPTOR_SIZE_FIELD)?);
    if size < WIDE_DESCRIPTOR_SIZE_MIN || !size.is_power_of_two() || size > WIDE_DESCRIPTOR_SIZE_MAX
    {
        return Err(Ext4Error::Corrupted);
    }

    Ok(size)
}

fn blocks(superblock: &[u8], wide: bool) -> Result<u64, Ext4Error> {
    let low = u64::from(u32_at(superblock, BLOCKS_COUNT_LO_FIELD)?);
    if !wide {
        return Ok(low);
    }

    Ok(u64::from(u32_at(superblock, BLOCKS_COUNT_HI_FIELD)?) << 32 | low)
}

fn inodes(superblock: &[u8], blocks: u64, inodes_per_group: u32) -> Result<u32, Ext4Error> {
    let first_data_block = u64::from(u32_at(superblock, FIRST_DATA_BLOCK_FIELD)?);
    let blocks_per_group = u32_at(superblock, BLOCKS_PER_GROUP_FIELD)?;
    if blocks_per_group == 0 || inodes_per_group == 0 || first_data_block >= blocks {
        return Err(Ext4Error::Corrupted);
    }

    let groups = (blocks - first_data_block).div_ceil(u64::from(blocks_per_group));
    let inodes = u32_at(superblock, INODES_COUNT_FIELD)?;
    if u64::from(inodes.div_ceil(inodes_per_group)) > groups {
        return Err(Ext4Error::Corrupted);
    }

    Ok(inodes)
}

fn inode_size(superblock: &[u8], block_size: usize) -> Result<usize, Ext4Error> {
    let size = if u32_at(superblock, REVISION_FIELD)? == 0 {
        REVISION_0_INODE_SIZE
    } else {
        usize::from(u16_at(superblock, INODE_SIZE_FIELD)?)
    };
    if size < REVISION_0_INODE_SIZE || !size.is_power_of_two() || size > block_size {
        return Err(Ext4Error::Corrupted);
    }

    Ok(size)
}
