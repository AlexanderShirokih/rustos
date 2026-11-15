use alloc::{rc::Rc, vec, vec::Vec};
use core::{cell::RefCell, ops::ControlFlow};

use crate::{
    BlockSource, DeviceError, Entry, Ext4Error, Inode, Kind,
    cache::BlockCache,
    directory, extent,
    field::u32_at,
    geometry::{
        Geometry, SUPERBLOCK_OFFSET, SUPERBLOCK_SIZE, WIDE_DESCRIPTOR_SIZE_MIN,
        source_block_size_supported,
    },
    source::Target,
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

    /// Копирует в начало `target` содержимое файла `file` со смещения `offset`, не больше `len`
    /// байт, и возвращает число скопированных байт. У конца файла оно меньше `len`, со смещения
    /// от размера файла и дальше равно нулю. Дыры и неинициализированные extents приёмник
    /// получает нулями.
    pub async fn read_to<T: Target<S::Buffer> + ?Sized>(
        &self,
        file: &Inode,
        offset: u64,
        len: usize,
        target: &T,
    ) -> Result<usize, Ext4Error> {
        if file.kind() == Kind::Directory {
            return Err(Ext4Error::IsADirectory);
        }

        let root = file.extent_root()?;
        let available = file.size().saturating_sub(offset);
        let len = usize::try_from(available).unwrap_or(usize::MAX).min(len);
        let block_size = self.geometry.block_size as u64;
        let mut done = 0;

        while done < len {
            let (logical, within) = self.split_offset(offset + done as u64)?;
            let run = extent::map(self, root, logical).await?;
            let run_bytes = run.blocks.saturating_mul(block_size) - within as u64;
            let chunk_len = usize::try_from(run_bytes)
                .unwrap_or(usize::MAX)
                .min(len - done);

            match run.physical {
                Some(start) => {
                    self.read_span(start, within, chunk_len, target, done)
                        .await?;
                }
                None => target.zero(done, chunk_len)?,
            }
            done += chunk_len;
        }

        Ok(len)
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

    async fn read_span<T: Target<S::Buffer> + ?Sized>(
        &self,
        first: u64,
        within: usize,
        len: usize,
        target: &T,
        at: usize,
    ) -> Result<(), Ext4Error> {
        let blocks = (within + len).div_ceil(self.geometry.block_size) as u64;
        if first
            .checked_add(blocks)
            .is_none_or(|end| end > self.geometry.blocks)
        {
            return Err(Ext4Error::Corrupted);
        }

        let lba = first
            .checked_mul(self.geometry.source_blocks_per_block)
            .ok_or(Ext4Error::Corrupted)?;

        Ok(self.source.read_to(lba, within, len, target, at).await?)
    }
}

impl<S: BlockSource<Buffer = [u8]>> Volume<S> {
    /// Читает содержимое файла `file` со смещения `offset` в `out` по правилам
    /// [`Self::read_to`].
    pub async fn read(
        &self,
        file: &Inode,
        offset: u64,
        out: &mut [u8],
    ) -> Result<usize, Ext4Error> {
        let len = out.len();

        self.read_to(file, offset, len, &SliceTarget(RefCell::new(out)))
            .await
    }
}

struct SliceTarget<'a>(RefCell<&'a mut [u8]>);

impl Target<[u8]> for SliceTarget<'_> {
    fn put(&self, at: usize, from: &[u8], skip: usize, len: usize) -> Result<(), DeviceError> {
        let bytes = skip
            .checked_add(len)
            .and_then(|end| from.get(skip..end))
            .ok_or(DeviceError)?;
        let mut out = self.0.borrow_mut();
        at.checked_add(len)
            .and_then(|end| out.get_mut(at..end))
            .ok_or(DeviceError)?
            .copy_from_slice(bytes);

        Ok(())
    }

    fn zero(&self, at: usize, len: usize) -> Result<(), DeviceError> {
        let mut out = self.0.borrow_mut();
        at.checked_add(len)
            .and_then(|end| out.get_mut(at..end))
            .ok_or(DeviceError)?
            .fill(0);

        Ok(())
    }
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
