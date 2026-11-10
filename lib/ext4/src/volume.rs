use alloc::{rc::Rc, vec, vec::Vec};
use core::ops::ControlFlow;

use crate::{
    BlockSource, Entry, Ext4Error, Inode, Kind,
    cache::BlockCache,
    directory, extent,
    field::u32_at,
    geometry::{
        Geometry, SUPERBLOCK_OFFSET, SUPERBLOCK_SIZE, WIDE_DESCRIPTOR_SIZE_MIN,
        source_block_size_supported,
    },
};

const INODE_TABLE_LO_FIELD: usize = 0x8;
const INODE_TABLE_HI_FIELD: usize = 0x28;

/// Открытый том ext4: источник блоков и геометрия тома.
pub struct Volume<S> {
    source: S,
    geometry: Geometry,
    cache: BlockCache,
}

impl<S: BlockSource> Volume<S> {
    /// Открывает том по суперблоку после проверки его признаков и геометрии.
    pub async fn open(source: S) -> Result<Self, Ext4Error> {
        let source_block_size = source.block_size();
        if !source_block_size_supported(source_block_size) {
            return Err(Ext4Error::Unsupported);
        }

        let superblock = read_superblock(&source, source_block_size).await?;
        let geometry = Geometry::parse(&superblock, source_block_size)?;

        Ok(Self {
            source,
            geometry,
            cache: BlockCache::new(),
        })
    }

    /// Число inode тома, оно же наибольший номер inode. Нумерация начинается с 1.
    pub fn inodes(&self) -> u32 {
        self.geometry.inodes
    }

    /// Читает inode с номером `number`. Номер вне диапазона от 1 до числа inode тома даёт
    /// [`Ext4Error::Corrupted`].
    pub async fn inode(&self, number: u32) -> Result<Inode, Ext4Error> {
        let index = number
            .checked_sub(1)
            .filter(|_| number <= self.geometry.inodes)
            .ok_or(Ext4Error::Corrupted)?;

        let table = self
            .inode_table(index / self.geometry.inodes_per_group)
            .await?;
        let offset =
            u64::from(index % self.geometry.inodes_per_group) * self.geometry.inode_size as u64;
        let (block, within) = self.split_offset(offset)?;

        let block = self.metadata_block(table + block).await?;
        let bytes = block
            .get(within..within + self.geometry.inode_size)
            .ok_or(Ext4Error::Corrupted)?;

        Inode::parse(bytes)
    }

    /// Читает содержимое файла `file` со смещения `offset` в `out` и возвращает число
    /// прочитанных байт. У конца файла оно меньше длины `out`, со смещения от размера файла и
    /// дальше равно нулю. Дыры и неинициализированные extents читаются нулями.
    pub async fn read(
        &self,
        file: &Inode,
        offset: u64,
        out: &mut [u8],
    ) -> Result<usize, Ext4Error> {
        if file.kind() == Kind::Directory {
            return Err(Ext4Error::IsADirectory);
        }

        self.read_content(file, offset, out).await
    }

    /// Ищет в каталоге `directory` запись с именем `name` и возвращает номер её inode.
    pub async fn find(&self, directory: &Inode, name: &[u8]) -> Result<Option<u32>, Ext4Error> {
        let mut found = None;

        self.entries(directory, 0, |entry| {
            if entry.name() == name {
                found = Some(entry.inode());

                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        })
        .await?;

        Ok(found)
    }

    /// Передаёт `visit` записи каталога `directory`, которые начинаются с позиции `from` и
    /// дальше, пока `visit` не прервёт обход. Позиция записи означает её смещение в каталоге,
    /// [`Entry::next`] даёт позицию продолжения после записи.
    pub async fn entries(
        &self,
        directory: &Inode,
        from: u64,
        visit: impl FnMut(Entry<'_>) -> ControlFlow<()>,
    ) -> Result<(), Ext4Error> {
        directory::walk(self, directory, from, visit).await
    }

    pub(crate) fn block_size(&self) -> usize {
        self.geometry.block_size
    }

    pub(crate) fn blocks(&self) -> u64 {
        self.geometry.blocks
    }

    pub(crate) fn block_buffer(&self) -> Vec<u8> {
        vec![0; self.geometry.block_size]
    }

    pub(crate) async fn read_blocks(&self, first: u64, out: &mut [u8]) -> Result<(), Ext4Error> {
        let count = (out.len() / self.geometry.block_size) as u64;
        if first
            .checked_add(count)
            .is_none_or(|end| end > self.geometry.blocks)
        {
            return Err(Ext4Error::Corrupted);
        }

        let lba = first
            .checked_mul(self.geometry.source_blocks_per_block)
            .ok_or(Ext4Error::Corrupted)?;

        Ok(self.source.read(lba, out).await?)
    }

    pub(crate) async fn metadata_block(&self, block: u64) -> Result<Rc<[u8]>, Ext4Error> {
        if let Some(bytes) = self.cache.get(block) {
            return Ok(bytes);
        }

        let mut buffer = self.block_buffer();
        self.read_blocks(block, &mut buffer).await?;

        let bytes = Rc::<[u8]>::from(buffer);
        self.cache.insert(block, Rc::clone(&bytes));

        Ok(bytes)
    }

    pub(crate) async fn read_content(
        &self,
        inode: &Inode,
        offset: u64,
        out: &mut [u8],
    ) -> Result<usize, Ext4Error> {
        let root = inode.extent_root()?;
        let available = inode.size().saturating_sub(offset);
        let len = usize::try_from(available)
            .unwrap_or(usize::MAX)
            .min(out.len());

        let block_size = self.geometry.block_size as u64;
        let mut done = 0;

        while done < len {
            let (logical, within) = self.split_offset(offset + done as u64)?;
            let run = extent::map(self, root, logical).await?;
            let run_bytes = run.blocks.saturating_mul(block_size) - within as u64;
            let chunk_len = usize::try_from(run_bytes)
                .unwrap_or(usize::MAX)
                .min(len - done);
            let chunk = out
                .get_mut(done..done + chunk_len)
                .ok_or(Ext4Error::Corrupted)?;

            match run.physical {
                Some(start) => self.read_bytes(start, within, chunk).await?,
                None => chunk.fill(0),
            }
            done += chunk_len;
        }

        Ok(len)
    }

    async fn inode_table(&self, group: u32) -> Result<u64, Ext4Error> {
        let (block, within) =
            self.split_offset(u64::from(group) * self.geometry.descriptor_size as u64)?;
        let block = self
            .metadata_block(self.geometry.descriptor_table + block)
            .await?;
        let descriptor = block
            .get(within..within + self.geometry.descriptor_size)
            .ok_or(Ext4Error::Corrupted)?;

        let mut table = u64::from(u32_at(descriptor, INODE_TABLE_LO_FIELD)?);
        if self.geometry.descriptor_size >= WIDE_DESCRIPTOR_SIZE_MIN {
            table |= u64::from(u32_at(descriptor, INODE_TABLE_HI_FIELD)?) << 32;
        }

        if table == 0
            || table
                .checked_add(self.geometry.inode_table_blocks)
                .is_none_or(|end| end > self.geometry.blocks)
        {
            return Err(Ext4Error::Corrupted);
        }

        Ok(table)
    }

    fn split_offset(&self, offset: u64) -> Result<(u64, usize), Ext4Error> {
        let block_size = self.geometry.block_size as u64;
        let within = usize::try_from(offset % block_size).map_err(|_| Ext4Error::Corrupted)?;

        Ok((offset / block_size, within))
    }

    async fn read_bytes(&self, first: u64, within: usize, out: &mut [u8]) -> Result<(), Ext4Error> {
        let Pieces { head, middle, tail } = split_blocks(self.geometry.block_size, within, out)?;
        let mut block = first;

        if !head.is_empty() {
            self.read_partial(block, within, head).await?;
            block += 1;
        }
        if !middle.is_empty() {
            self.read_blocks(block, middle).await?;
            block += (middle.len() / self.geometry.block_size) as u64;
        }
        if !tail.is_empty() {
            self.read_partial(block, 0, tail).await?;
        }

        Ok(())
    }

    async fn read_partial(
        &self,
        block: u64,
        within: usize,
        out: &mut [u8],
    ) -> Result<(), Ext4Error> {
        let mut buffer = self.block_buffer();
        self.read_blocks(block, &mut buffer).await?;

        let bytes = buffer
            .get(within..within + out.len())
            .ok_or(Ext4Error::Corrupted)?;
        out.copy_from_slice(bytes);

        Ok(())
    }
}

struct Pieces<'a> {
    head: &'a mut [u8],
    middle: &'a mut [u8],
    tail: &'a mut [u8],
}

fn split_blocks(block_size: usize, within: usize, out: &mut [u8]) -> Result<Pieces<'_>, Ext4Error> {
    let head_len = if within == 0 {
        0
    } else {
        (block_size - within).min(out.len())
    };

    let (head, rest) = out
        .split_at_mut_checked(head_len)
        .ok_or(Ext4Error::Corrupted)?;
    let whole = rest.len() - rest.len() % block_size;
    let (middle, tail) = rest
        .split_at_mut_checked(whole)
        .ok_or(Ext4Error::Corrupted)?;

    Ok(Pieces { head, middle, tail })
}

async fn read_superblock<S: BlockSource>(
    source: &S,
    source_block_size: u32,
) -> Result<Vec<u8>, Ext4Error> {
    let unit = u64::from(source_block_size);
    let first = SUPERBLOCK_OFFSET / unit;
    let end = (SUPERBLOCK_OFFSET + SUPERBLOCK_SIZE).div_ceil(unit);
    let len = usize::try_from((end - first) * unit).map_err(|_| Ext4Error::Corrupted)?;

    let mut bytes = vec![0; len];
    source.read(first, &mut bytes).await?;

    let start =
        usize::try_from(SUPERBLOCK_OFFSET - first * unit).map_err(|_| Ext4Error::Corrupted)?;

    Ok(bytes.get(start..).ok_or(Ext4Error::Corrupted)?.to_vec())
}
