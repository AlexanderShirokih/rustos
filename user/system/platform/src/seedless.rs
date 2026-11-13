//! Копия дерева устройства без засева `/chosen/rng-seed`. Засев подмешан в пул энтропии ядра,
//! и держателям сессий `Platform` он не выдаётся.

use core::ops::Range;

use fdt::devicetree::DeviceTree;
use kernel_objects::{Error, Mapping, MemoryRegion, Resource};
use syscall::{MemoryAccess, SyscallError, UserMemFlags};

pub(crate) struct SeedlessCopy {
    pub(crate) owner: MemoryRegion,
    pub(crate) view: MemoryRegion,
}

pub(crate) fn seedless_copy(pages: &[u8], offset: usize) -> Result<SeedlessCopy, Error> {
    let size =
        u64::try_from(pages.len()).map_err(|_| Error::Syscall(SyscallError::InvalidArgument))?;
    let region = Resource::self_resource()?.create_virtual(size, MemoryAccess::RW)?;
    let writer = Mapping::new(&region, size, UserMemFlags::ReadWrite)?;
    writer.copy_in(pages)?;
    if let Some(seed) = seed_range(pages, offset) {
        writer.zero_at(seed.start, seed.len())?;
    }
    drop(writer);
    let view = region.slice(0, size, MemoryAccess::READ)?;

    Ok(SeedlessCopy {
        owner: region,
        view,
    })
}

fn seed_range(pages: &[u8], offset: usize) -> Option<Range<usize>> {
    let tree = DeviceTree::from_bytes(pages.get(offset..)?).ok()?;
    let seed = tree.find("/chosen")?.prop("rng-seed")?.value();
    let start = seed.as_ptr().addr().checked_sub(pages.as_ptr().addr())?;

    Some(start..start + seed.len())
}
