//! Образы ext4, которые создаёт `cargo xtask test`, источник блоков над образом в памяти и
//! смещения полей образа для правки его копии.

#![allow(
    dead_code,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unwrap_used
)]

use core::{
    cell::Cell,
    future::Future,
    pin::{Pin, pin},
    task::{Context, Poll, Waker},
};
use std::{env, fs, path::PathBuf, rc::Rc};

use ext4::{BlockSource, DeviceError, Inode, Volume};

pub(crate) const ROOT: u32 = 2;
pub(crate) const SUPERBLOCK: usize = 1024;
pub(crate) const INODES_COUNT: usize = SUPERBLOCK;
pub(crate) const BLOCKS_COUNT: usize = SUPERBLOCK + 0x4;
pub(crate) const FIRST_DATA_BLOCK: usize = SUPERBLOCK + 0x14;
pub(crate) const LOG_BLOCK_SIZE: usize = SUPERBLOCK + 0x18;
pub(crate) const BLOCKS_PER_GROUP: usize = SUPERBLOCK + 0x20;
pub(crate) const INODES_PER_GROUP: usize = SUPERBLOCK + 0x28;
pub(crate) const REVISION: usize = SUPERBLOCK + 0x4C;
pub(crate) const INODE_SIZE: usize = SUPERBLOCK + 0x58;
pub(crate) const FEATURE_INCOMPAT: usize = SUPERBLOCK + 0x60;
pub(crate) const DESCRIPTOR_SIZE: usize = SUPERBLOCK + 0xFE;
pub(crate) const BLOCKS_COUNT_HI: usize = SUPERBLOCK + 0x150;
pub(crate) const INCOMPAT_FILETYPE: u32 = 0x2;
pub(crate) const INCOMPAT_RECOVER: u32 = 0x4;
pub(crate) const INCOMPAT_64BIT: u32 = 0x80;
pub(crate) const INCOMPAT_INLINE_DATA: u32 = 0x8000;
pub(crate) const DESCRIPTOR_INODE_TABLE_LO: usize = 0x8;
pub(crate) const DESCRIPTOR_INODE_TABLE_HI: usize = 0x28;
pub(crate) const INODE_SIZE_LO: usize = 0x4;
pub(crate) const INODE_FLAGS: usize = 0x20;
pub(crate) const INODE_EXTENT_ROOT: usize = 0x28;
pub(crate) const FLAG_INDEX: u32 = 0x1000;
pub(crate) const FLAG_EXTENTS: u32 = 0x8_0000;
pub(crate) const EXTENT_HEADER_ENTRIES: usize = 2;
pub(crate) const EXTENT_HEADER_MAX: usize = 4;
pub(crate) const EXTENT_HEADER_DEPTH: usize = 6;
pub(crate) const FIRST_INDEX_BLOCK: usize = 12;
pub(crate) const FIRST_INDEX_CHILD: usize = 12 + 4;
pub(crate) const FIRST_EXTENT_LEN: usize = 12 + 4;
pub(crate) const FIRST_EXTENT_START: usize = 12 + 8;

pub(crate) struct MemorySource {
    bytes: Vec<u8>,
    block_size: u32,
    reads: Rc<Cell<usize>>,
    yielding: bool,
}

impl MemorySource {
    pub(crate) fn new(bytes: Vec<u8>, block_size: u32) -> Self {
        Self {
            bytes,
            block_size,
            reads: Rc::default(),
            yielding: false,
        }
    }

    pub(crate) fn reads(&self) -> Rc<Cell<usize>> {
        Rc::clone(&self.reads)
    }

    pub(crate) fn yielding(self) -> Self {
        Self {
            yielding: true,
            ..self
        }
    }
}

#[derive(Default)]
struct YieldOnce {
    yielded: bool,
}

impl Future for YieldOnce {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.yielded {
            return Poll::Ready(());
        }

        self.yielded = true;
        cx.waker().wake_by_ref();

        Poll::Pending
    }
}

#[allow(clippy::unused_async_trait_impl)]
impl BlockSource for MemorySource {
    fn block_size(&self) -> u32 {
        self.block_size
    }

    async fn read(&self, lba: u64, out: &mut [u8]) -> Result<(), DeviceError> {
        self.reads.set(self.reads.get() + 1);
        if self.yielding {
            YieldOnce::default().await;
        }

        let start = usize::try_from(lba)
            .ok()
            .and_then(|lba| lba.checked_mul(self.block_size as usize))
            .ok_or(DeviceError)?;
        let bytes = start
            .checked_add(out.len())
            .and_then(|end| self.bytes.get(start..end))
            .ok_or(DeviceError)?;

        out.copy_from_slice(bytes);

        Ok(())
    }
}

pub(crate) fn complete<F: Future>(future: F) -> F::Output {
    match pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(output) => output,
        Poll::Pending => panic!("a volume operation over a memory source did not complete at once"),
    }
}

pub(crate) fn fixtures() -> PathBuf {
    PathBuf::from(
        env::var_os("MOLECULAR_EXT4_FIXTURES")
            .expect("MOLECULAR_EXT4_FIXTURES is not set: run the tests with `cargo xtask test`"),
    )
}

pub(crate) fn source_tree() -> PathBuf {
    fixtures().join("tree")
}

pub(crate) fn image(name: &str) -> Vec<u8> {
    let path = fixtures().join(name);
    fs::read(&path).unwrap_or_else(|error| {
        panic!(
            "{}: {error}; the ext4 test images come from `cargo xtask test`",
            path.display()
        )
    })
}

pub(crate) fn open(image: Vec<u8>) -> Volume<MemorySource> {
    complete(Volume::open(MemorySource::new(image, 512))).expect("the test image opens")
}

pub(crate) fn lookup(volume: &Volume<MemorySource>, path: &str) -> (u32, Inode) {
    let mut number = ROOT;

    for name in path.split('/').filter(|name| !name.is_empty()) {
        let directory = complete(volume.inode(number)).unwrap();
        number = complete(volume.find(&directory, name.as_bytes()))
            .unwrap()
            .unwrap_or_else(|| panic!("{path}: no entry {name}"));
    }

    (number, complete(volume.inode(number)).unwrap())
}

pub(crate) fn read_all(volume: &Volume<MemorySource>, file: &Inode) -> Vec<u8> {
    let mut bytes = vec![0; usize::try_from(file.size()).unwrap()];

    assert_eq!(
        complete(volume.read(file, 0, &mut bytes)).unwrap(),
        bytes.len()
    );

    bytes
}

pub(crate) fn u16_at(image: &[u8], offset: usize) -> usize {
    usize::from(u16::from_le_bytes([image[offset], image[offset + 1]]))
}

pub(crate) fn u32_at(image: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(image[offset..offset + 4].try_into().unwrap())
}

pub(crate) fn set_u16(image: &mut [u8], offset: usize, value: u16) {
    image[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
}

pub(crate) fn set_u32(image: &mut [u8], offset: usize, value: u32) {
    image[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

pub(crate) fn block_size(image: &[u8]) -> usize {
    1024 << u32_at(image, LOG_BLOCK_SIZE)
}

pub(crate) fn descriptor_offset(image: &[u8], group: usize) -> usize {
    let block_size = block_size(image);
    let descriptor_size = if u32_at(image, FEATURE_INCOMPAT) & INCOMPAT_64BIT == 0 {
        32
    } else {
        u16_at(image, DESCRIPTOR_SIZE)
    };

    (SUPERBLOCK / block_size + 1) * block_size + group * descriptor_size
}

pub(crate) fn inode_offset(image: &[u8], number: u32) -> usize {
    let inodes_per_group = u32_at(image, INODES_PER_GROUP);
    let inode_size = u16_at(image, INODE_SIZE);
    let group = ((number - 1) / inodes_per_group) as usize;
    let table = u32_at(
        image,
        descriptor_offset(image, group) + DESCRIPTOR_INODE_TABLE_LO,
    ) as usize;

    table * block_size(image) + ((number - 1) % inodes_per_group) as usize * inode_size
}
