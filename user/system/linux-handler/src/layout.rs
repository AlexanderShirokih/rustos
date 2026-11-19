//! Раскладка памяти гостя из таблицы отображений, кучи `brk` и ресурса, с которого гость
//! получает память.
//!
//! Закрытие handle региона снимает его отображение. Части одного отображения в таблице делят
//! handle, и он закрывается вместе с последней частью. Handle исполняемого сегмента образа
//! держит ещё область заглушек, и он остаётся открытым до конца процесса.

use alloc::{sync::Arc, vec::Vec};

use ::linux_process::{Access, Mapping, MappingError, MappingTable};
use io::MemoryRange;
use kernel_objects::{MemoryRegion, Resource};
use spin::{Mutex, Once};
use syscall::{PAGE_SIZE, PageAlignedU64, UserMemFlags};

use crate::stubs::Stubs;

pub(crate) const PAGE_BYTES: u64 = PAGE_SIZE as u64;

pub(crate) type Pages = MemoryRange<PageAlignedU64>;
pub(crate) const MAPPING_AREA: usize = 3;

static LAYOUT: Once<Mutex<Layout>> = Once::new();
#[derive(Clone)]
pub(crate) enum Backing {
    Reserve,
    Allocated,
    Region { handle: Arc<MemoryRegion> },
}
#[derive(Clone, Copy)]
pub(crate) struct Areas {
    pub(crate) program: Pages,
    pub(crate) stack: Pages,
    pub(crate) heap: Pages,
    pub(crate) mappings: Pages,
}

pub(crate) struct Layout {
    pub(crate) table: MappingTable<Backing>,
    pub(crate) resource: Resource,
    pub(crate) heap: Heap,
    pub(crate) stubs: Stubs,
}
pub(crate) struct Heap {
    pub(crate) area: Pages,
    pub(crate) boundary: u64,
    pub(crate) memory_end: PageAlignedU64,
    pub(crate) written_end: u64,
}
pub(crate) fn install(
    resource: Resource,
    areas: Areas,
    placed: Vec<Mapping<Backing>>,
    stubs: Stubs,
) -> Result<(), MappingError> {
    let mut table = MappingTable::new(&[areas.program, areas.stack, areas.heap, areas.mappings]);
    for mapping in placed {
        table.insert(mapping.pages, mapping.access, mapping.backing)?;
    }
    let heap = Heap {
        boundary: areas.heap.start().get(),
        memory_end: areas.heap.start(),
        written_end: areas.heap.start().get(),
        area: areas.heap,
    };
    LAYOUT.call_once(|| {
        Mutex::new(Layout {
            table,
            resource,
            heap,
            stubs,
        })
    });

    Ok(())
}
pub(crate) fn with<T>(operation: impl FnOnce(&mut Layout) -> T) -> Option<T> {
    LAYOUT.get().map(|layout| operation(&mut layout.lock()))
}

pub(crate) fn allows(address: u64, length: u64, write: bool) -> bool {
    with(|layout| layout.table.allows(address, length, write)).unwrap_or(false)
}

pub(crate) fn contains(address: u64) -> bool {
    with(|layout| layout.table.contains_address(address)).unwrap_or(false)
}
pub(crate) const fn user_flags(access: Access) -> Option<UserMemFlags> {
    match access {
        Access::None => None,
        Access::Read => Some(UserMemFlags::ReadOnly),
        Access::ReadWrite => Some(UserMemFlags::ReadWrite),
        Access::ReadExecute => Some(UserMemFlags::ReadExecute),
    }
}
