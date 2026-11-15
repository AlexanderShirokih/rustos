#![no_main]

//! Открывает том ext4 над входными байтами с блоком источника 512 байт, обходит его каталоги
//! от корня и читает начало каждого узла, который не является каталогом. Каждый inode
//! обходится один раз. Общий бюджет байт, которые проходят обход каталогов и чтение, и предел
//! глубины ограничивают работу над одним входом.

use core::ops::ControlFlow;
use std::collections::BTreeSet;

use ext4::{BlockSource, DeviceError, Kind, Target, Volume};
use ipc_test::complete;
use libfuzzer_sys::fuzz_target;

const SOURCE_BLOCK_SIZE: u32 = 512;
const ROOT: u32 = 2;
const DEPTH_MAX: usize = 8;
const READ_MAX: usize = 64 * 1024;
const WORK_MAX: u64 = 16 * 1024 * 1024;
const INODE_WORK: u64 = 4096;

struct InputSource<'a>(&'a [u8]);

#[allow(clippy::unused_async_trait_impl)]
impl BlockSource for InputSource<'_> {
    type Buffer = [u8];

    fn block_size(&self) -> u32 {
        SOURCE_BLOCK_SIZE
    }

    async fn read(&self, lba: u64, out: &mut [u8]) -> Result<(), DeviceError> {
        out.copy_from_slice(self.span(lba, 0, out.len())?);

        Ok(())
    }

    async fn read_to<T: Target<[u8]> + ?Sized>(
        &self,
        lba: u64,
        skip: usize,
        len: usize,
        target: &T,
        at: usize,
    ) -> Result<(), DeviceError> {
        target.put(at, self.span(lba, skip, len)?, 0, len)
    }
}

impl InputSource<'_> {
    fn span(&self, lba: u64, skip: usize, len: usize) -> Result<&[u8], DeviceError> {
        let start = usize::try_from(lba)
            .ok()
            .and_then(|lba| lba.checked_mul(SOURCE_BLOCK_SIZE as usize))
            .and_then(|start| start.checked_add(skip))
            .ok_or(DeviceError)?;

        start
            .checked_add(len)
            .and_then(|end| self.0.get(start..end))
            .ok_or(DeviceError)
    }
}

fuzz_target!(|data: &[u8]| {
    let Ok(volume) = complete(Volume::open(InputSource(data))) else {
        return;
    };

    let mut buffer = vec![0; READ_MAX];
    let mut pending = vec![(ROOT, 0)];
    let mut visited = BTreeSet::new();
    let mut work: u64 = 0;

    while let Some((number, depth)) = pending.pop() {
        if !visited.insert(number) {
            continue;
        }

        // Чтение inode читает блок дескрипторов групп и блок таблицы inode. Каталог проходят
        // перечисление и поиск, файл читается не дальше `READ_MAX`.
        work = work.saturating_add(INODE_WORK);
        if work > WORK_MAX {
            break;
        }

        let Ok(inode) = complete(volume.inode(number)) else {
            continue;
        };

        let directory = inode.kind() == Kind::Directory;
        work = work.saturating_add(if directory {
            inode.size().saturating_mul(2)
        } else {
            inode.size().min(READ_MAX as u64)
        });
        if work > WORK_MAX {
            break;
        }

        if !directory {
            let _ = complete(volume.read(&inode, 0, &mut buffer));
            continue;
        }
        if depth == DEPTH_MAX {
            continue;
        }

        let _ = complete(volume.entries(&inode, 0, |entry| {
            if entry.name() != b"." && entry.name() != b".." {
                pending.push((entry.inode(), depth + 1));
            }

            ControlFlow::Continue(())
        }));
        let _ = complete(volume.find(&inode, b"lost+found"));
    }
});
