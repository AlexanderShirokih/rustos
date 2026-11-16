//! Куча `brk`, анонимные отображения, смена прав и снятие отображений гостя.
//!
//! Таблица раскладки и вызовы ядра меняются под одним замком. Область диапазона
//! проверяется до вызова ядра, и отказ ядра таблицу не меняет.

use alloc::{sync::Arc, vec::Vec};
use core::{num::NonZeroU64, ops::Range};

use ::linux_process::{Access, EACCES, ENODEV, MapFlags, Mapping, ProtectionError, errno};
use io::MemoryRange;
use kernel_objects::MemoryRegion;
use posix::Errno;
use runtime::{
    MemoryAccess, memory_allocate_at, memory_create_virtual, memory_map_at, memory_remap,
    memory_unmap,
};
use syscall::{PageAlignedU64, RemapFlags, SyscallError, UserMemFlags};

use crate::{
    layout::{self, Backing, Layout, MAPPING_AREA, PAGE_BYTES, Pages},
    memory,
};

const BRK_STEP_BYTES: u64 = 256 * 1024;

const EINVAL: u64 = errno(Errno::InvalidArgument);
const ENOMEM: u64 = errno(Errno::OutOfMemory);

pub(super) fn brk(address: u64) -> u64 {
    layout::with(|layout| {
        let (end, appeared) = move_break(layout, address);
        // Память шага выше прежней границы может хранить байты, записанные гостем до сокращения
        // кучи, и обнуляется под тем же замком раскладки.
        for bytes in appeared {
            memory::zero_range(layout, bytes.start, bytes.end - bytes.start);
        }

        end
    })
    .unwrap_or(0)
}

pub(super) fn mmap(address: u64, length: u64, prot: u64, flags: u64) -> Result<u64, u64> {
    let flags = MapFlags::from_bits(flags).ok_or(EINVAL)?;
    let access = Access::from_prot(prot).map_err(protection_errno)?;
    if flags.shared || !flags.anonymous {
        return Err(ENODEV);
    }
    if length == 0 {
        return Err(EINVAL);
    }
    let size = page_size(length).ok_or(ENOMEM)?;

    layout::with(|layout| {
        let pages = if flags.fixed {
            let pages = pages(address, size)?;
            layout.table.area(&pages).ok_or(ENOMEM)?;
            pages
        } else {
            layout.table.find_free(MAPPING_AREA, size).ok_or(ENOMEM)?
        };
        // Снятие до установки оставляет таблицу верной и при отказе установки.
        if flags.fixed {
            unmap(pages)?;
            record(layout, pages, Access::None, Backing::Reserve);
        }
        if let Some(user_flags) = layout::user_flags(access) {
            let backing = map_region(layout, pages, user_flags)?;
            record(layout, pages, access, backing);
        } else if !flags.fixed {
            record(layout, pages, access, Backing::Reserve);
        }

        Ok(pages.start().get())
    })
    .unwrap_or(Err(ENOMEM))
}

pub(super) fn munmap(address: u64, length: u64) -> Result<u64, u64> {
    let pages = page_size(length)
        .ok_or(EINVAL)
        .and_then(|size| pages(address, size))
        .map_err(|_| EINVAL)?;

    layout::with(|layout| {
        layout.table.area(&pages).ok_or(EINVAL)?;
        unmap(pages)?;
        drop(layout.table.remove(pages));

        Ok(0)
    })
    .unwrap_or(Err(ENOMEM))
}

pub(super) fn mprotect(address: u64, length: u64, prot: u64) -> Result<u64, u64> {
    let access = Access::from_prot(prot).map_err(protection_errno)?;
    if length == 0 {
        return PageAlignedU64::new(address).map(|_| 0).ok_or(EINVAL);
    }
    let pages = pages(address, page_size(length).ok_or(ENOMEM)?)?;

    layout::with(|layout| {
        let parts = layout.table.covering(pages).map_err(|_| ENOMEM)?;
        // Отказ части оставляет новые права у предыдущих частей, как в Linux.
        for part in parts {
            let backing = protect(layout, &part, access)?;
            record(layout, part.pages, access, backing);
        }

        Ok(0)
    })
    .unwrap_or(Err(ENOMEM))
}

fn move_break(layout: &mut Layout, address: u64) -> (u64, Vec<Range<u64>>) {
    let heap = &layout.heap;
    let (boundary, memory_end, written_end) = (heap.boundary, heap.memory_end, heap.written_end);
    let Some(top) = heap_top(heap.area, address) else {
        return (boundary, Vec::new());
    };
    let moved = match (
        MemoryRange::from_bounds(memory_end, top),
        MemoryRange::from_bounds(top, memory_end),
    ) {
        (Some(grown), _) => grow_heap(layout, grown),
        (_, Some(shrunk)) => unmap(shrunk)
            .map(|()| drop(layout.table.remove(shrunk)))
            .is_ok(),
        (None, None) => true,
    };
    if !moved {
        return (boundary, Vec::new());
    }
    layout.heap.boundary = address;
    layout.heap.memory_end = top;
    layout.heap.written_end = written_end.min(top.get()).max(address);
    // Прежняя память кучи под новой границей получает чтение и запись, как память кучи в
    // Linux. Выше `written_end` гость не писал под границей, и память там нулевая с выделения.
    let appeared = reopen(layout, boundary..address.min(memory_end.get()))
        .into_iter()
        .filter_map(|bytes| {
            let end = bytes.end.min(written_end);

            (bytes.start < end).then_some(bytes.start..end)
        })
        .collect();

    (address, appeared)
}

fn reopen(layout: &mut Layout, appeared: Range<u64>) -> Vec<Range<u64>> {
    let Some(pages) = MemoryRange::from_bounds(appeared.start, appeared.end)
        .and_then(|bytes| MemoryRange::enclosing(&bytes))
    else {
        return Vec::new();
    };
    let Ok(parts) = layout.table.remove(pages) else {
        return Vec::new();
    };
    let read_write = RemapFlags::Access(UserMemFlags::ReadWrite).raw();

    parts
        .into_iter()
        .filter_map(|part| {
            let opened =
                part.access == Access::ReadWrite || memory_remap(part.pages, read_write) >= 0;
            let access = if opened {
                Access::ReadWrite
            } else {
                part.access
            };
            let _ = layout.table.insert(part.pages, access, part.backing);

            opened.then(|| {
                part.pages.start().get().max(appeared.start)
                    ..part.pages.end().get().min(appeared.end)
            })
        })
        .collect()
}

fn heap_top(area: Pages, address: u64) -> Option<PageAlignedU64> {
    let start = area.start().get();
    let top = address
        .checked_sub(start)?
        .checked_next_multiple_of(BRK_STEP_BYTES)
        .and_then(|bytes| start.checked_add(bytes))?
        .min(area.end().get());

    PageAlignedU64::new(top).filter(|_| address <= area.end().get())
}

fn grow_heap(layout: &mut Layout, pages: Pages) -> bool {
    // Запись проверяет, что гость не занял адреса кучи своим отображением.
    if layout
        .table
        .insert(pages, Access::ReadWrite, Backing::Allocated)
        .is_err()
    {
        return false;
    }
    let allocated = memory_allocate_at(
        layout.resource.as_raw(),
        pages,
        UserMemFlags::ReadWrite.raw(),
    ) >= 0;
    if !allocated {
        drop(layout.table.remove(pages));
    }

    allocated
}

fn map_region(layout: &Layout, pages: Pages, flags: UserMemFlags) -> Result<Backing, u64> {
    // Маска шире отображения оставляет `mprotect` любую смену прав.
    let region = memory_create_virtual(
        layout.resource.as_raw(),
        pages.size().get(),
        MemoryAccess::RWX.raw(),
        0,
    )
    .map_err(|_| ENOMEM)?;
    let region = MemoryRegion::from(region);
    if memory_map_at(region.as_raw(), pages, flags.raw()) < 0 {
        return Err(ENOMEM);
    }

    Ok(Backing::Region {
        _handle: Arc::new(region),
    })
}

fn protect(layout: &Layout, part: &Mapping<Backing>, access: Access) -> Result<Backing, u64> {
    let flags = layout::user_flags(access);
    if let Backing::Reserve = part.backing {
        return match flags {
            Some(flags) => map_region(layout, part.pages, flags),
            None => Ok(Backing::Reserve),
        };
    }
    let flags = flags.map_or(RemapFlags::NoAccess, RemapFlags::Access);

    match memory_remap(part.pages, flags.raw()) {
        0.. => Ok(part.backing.clone()),
        // Права шире гранта отображения.
        error if error == SyscallError::InvalidArgument.as_return_value() => Err(EACCES),
        _ => Err(ENOMEM),
    }
}

fn unmap(pages: Pages) -> Result<(), u64> {
    if memory_unmap(pages) < 0 {
        return Err(ENOMEM);
    }

    Ok(())
}

fn record(layout: &mut Layout, pages: Pages, access: Access, backing: Backing) {
    // Область диапазона проверена до вызова ядра, и таблица принимает его без отказа.
    drop(layout.table.remove(pages));
    let _ = layout.table.insert(pages, access, backing);
}

fn page_size(length: u64) -> Option<NonZeroU64> {
    NonZeroU64::new(length.checked_next_multiple_of(PAGE_BYTES)?)
}

fn pages(address: u64, size: NonZeroU64) -> Result<Pages, u64> {
    let start = PageAlignedU64::new(address).ok_or(EINVAL)?;

    MemoryRange::new(start, size).ok_or(ENOMEM)
}

const fn protection_errno(error: ProtectionError) -> u64 {
    match error {
        ProtectionError::Unknown => EINVAL,
        ProtectionError::WriteExecute => EACCES,
    }
}
