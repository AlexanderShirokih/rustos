//! Маппер памяти для тестов ядра на хосте. Рабочий код его не использует.
//!
//! [`PageMapper`] держит отображённые страницы в словаре вместе с их байтами и [`MemFlags`] и
//! записывает каждую успешную операцию в журнал [`Call`]. [`PageMapperFactory`] выдаёт такие
//! мапперы с различными корнями таблиц и общим журналом.

use alloc::{
    boxed::Box,
    collections::BTreeMap,
    sync::{Arc, Weak},
    vec,
    vec::Vec,
};
use core::{
    any::Any,
    sync::atomic::{AtomicUsize, Ordering},
};

use io::MemoryRange;
use spin::Mutex;

use crate::{
    MemFlags,
    mem_flags::AccessMode,
    memory_mapper::{
        AddressSpaceFactory, AddressSpaceHandle, AddressSpaceTag, AsCreateError, MemoryMapper,
        MemoryMappingError, MemoryRemappingError, MemoryUnmappingError, UserCopyError,
    },
    physical_address::{PageAlignedAddress, PhysicalAddress},
    virtual_address::{PageAlignedVirtualAddress, VirtualAddress},
};

const PAGE_SIZE: usize = crate::PAGE_SIZE.get();

/// Успешная операция [`PageMapper`] с аргументами вызова.
#[derive(Clone)]
pub enum Call {
    Map(MapCall),
    MapExact(MapExactCall),
    Unmap(UnmapCall),
    Remap {
        va: usize,
        size: usize,
        flags: MemFlags,
    },
    ZeroOwnedFrame {
        pa: usize,
    },
}

#[derive(Clone)]
pub struct MapCall {
    pub va: usize,
    pub page_count: usize,
    pub init: Vec<u8>,
    pub flags: MemFlags,
}

#[derive(Clone)]
pub struct MapExactCall {
    pub va: usize,
    pub pa: usize,
    pub size: usize,
    pub flags: MemFlags,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UnmapCall {
    pub va: usize,
    pub size: usize,
}

/// Маппер, который держит страницы адресного пространства в памяти хоста.
///
/// Операции отказывают так же, как маппер ядра: повторное отображение, снятие и перемаппинг
/// неотображённой страницы, копирование без user-прав. Страница `map_exact` читается как
/// занулённая.
pub struct PageMapper {
    root: PhysicalAddress,
    pages: Mutex<BTreeMap<usize, Page>>,
    journal: Arc<Mutex<Vec<Call>>>,
    map_budget: AtomicUsize,
    map_exact_budget: AtomicUsize,
}

struct Page {
    bytes: Box<[u8]>,
    flags: MemFlags,
}

/// Фабрика [`PageMapper`] с общим журналом и учётом освобождённых мапперов.
///
/// Корень таблиц `n`-го маппера равен `BASE_ROOT_PA + n * PAGE_SIZE`.
pub struct PageMapperFactory {
    mappers: Mutex<Vec<Weak<PageMapper>>>,
    journal: Arc<Mutex<Vec<Call>>>,
    map_exact_budget: usize,
}

impl PageMapper {
    #[must_use]
    pub fn new() -> Self {
        Self::with_root(PhysicalAddress::new(0), Arc::default())
    }

    /// Маппер с одним отображением, заданным аргументами [`MemoryMapper::map`].
    pub fn with_mapping(
        va: usize,
        page_count: usize,
        init: &[u8],
        flags: MemFlags,
    ) -> Result<Arc<Self>, MemoryMappingError> {
        let range = PageAlignedVirtualAddress::from_usize(va)
            .zip(core::num::NonZeroUsize::new(
                page_count.saturating_mul(PAGE_SIZE),
            ))
            .and_then(|(va, size)| MemoryRange::new(va, size))
            .ok_or(MemoryMappingError::VirtualMappingError)?;
        let mapper = Self::new();
        mapper.map(range, init, flags)?;
        Ok(Arc::new(mapper))
    }

    fn with_root(root: PhysicalAddress, journal: Arc<Mutex<Vec<Call>>>) -> Self {
        Self {
            root,
            pages: Mutex::new(BTreeMap::new()),
            journal,
            map_budget: AtomicUsize::new(usize::MAX),
            map_exact_budget: AtomicUsize::new(usize::MAX),
        }
    }

    /// Журнал успешных операций в порядке вызова.
    pub fn calls(&self) -> Vec<Call> {
        self.journal.lock().clone()
    }

    pub fn maps(&self) -> Vec<MapCall> {
        maps(&self.journal.lock())
    }

    pub fn map_exacts(&self) -> Vec<MapExactCall> {
        self.journal
            .lock()
            .iter()
            .filter_map(|call| match call {
                Call::MapExact(call) => Some(call.clone()),
                _ => None,
            })
            .collect()
    }

    pub fn unmaps(&self) -> Vec<UnmapCall> {
        self.journal
            .lock()
            .iter()
            .filter_map(|call| match call {
                Call::Unmap(call) => Some(*call),
                _ => None,
            })
            .collect()
    }

    /// PA фреймов, переданных в `zero_owned_frame`.
    pub fn zeroed_frames(&self) -> Vec<usize> {
        self.journal
            .lock()
            .iter()
            .filter_map(|call| match call {
                Call::ZeroOwnedFrame { pa } => Some(*pa),
                _ => None,
            })
            .collect()
    }

    /// После `count` успешных вызовов `map` отказывает [`MemoryMappingError::OutOfMemory`].
    pub fn fail_map_after(&self, count: usize) {
        self.map_budget.store(count, Ordering::Relaxed);
    }

    /// После `count` успешных вызовов `map_exact` отказывает
    /// [`MemoryMappingError::OutOfMemory`].
    pub fn fail_map_exact_after(&self, count: usize) {
        self.map_exact_budget.store(count, Ordering::Relaxed);
    }

    fn insert(
        &self,
        range: MemoryRange<PageAlignedVirtualAddress>,
        init: &[u8],
        flags: MemFlags,
        budget: &AtomicUsize,
    ) -> Result<(), MemoryMappingError> {
        let base = range.start().as_usize();

        let mut pages = self.pages.lock();
        if pages.range(base..range.end().as_usize()).next().is_some() {
            return Err(MemoryMappingError::AlreadyMapped);
        }
        if !spend(budget) {
            return Err(MemoryMappingError::OutOfMemory);
        }

        for page_base in range.pages().map(|page| page.as_usize()) {
            let mut bytes = vec![0u8; PAGE_SIZE].into_boxed_slice();
            let source = init.get(page_base - base..).unwrap_or_default();
            for (target, byte) in bytes.iter_mut().zip(source) {
                *target = *byte;
            }
            pages.insert(page_base, Page { bytes, flags });
        }
        Ok(())
    }

    fn user_page(
        pages: &BTreeMap<usize, Page>,
        va: VirtualAddress,
        offset: usize,
        write: bool,
    ) -> Result<(usize, usize), UserCopyError> {
        let address = va
            .as_usize()
            .checked_add(offset)
            .ok_or(UserCopyError::NotMapped)?;
        let page_base = address - address % PAGE_SIZE;
        let page = pages.get(&page_base).ok_or(UserCopyError::NotMapped)?;

        let allowed = match user_copy_access(page.flags) {
            AccessMode::None => false,
            AccessMode::Readonly => !write,
            AccessMode::Writable => true,
        };
        if !allowed {
            return Err(UserCopyError::AccessDenied);
        }
        Ok((page_base, address % PAGE_SIZE))
    }

    fn record(&self, call: Call) {
        self.journal.lock().push(call);
    }
}

impl Default for PageMapper {
    fn default() -> Self {
        Self::new()
    }
}

impl MemoryMapper for PageMapper {
    fn map(
        &self,
        range: MemoryRange<PageAlignedVirtualAddress>,
        init: &[u8],
        flags: MemFlags,
    ) -> Result<(), MemoryMappingError> {
        if init.len() > range.size().get() {
            return Err(MemoryMappingError::InitExceedsMapping);
        }

        self.insert(range, init, flags, &self.map_budget)?;
        self.record(Call::Map(MapCall {
            va: range.start().as_usize(),
            page_count: range.page_count(),
            init: init.to_vec(),
            flags,
        }));
        Ok(())
    }

    fn map_exact(
        &self,
        source: MemoryRange<PageAlignedVirtualAddress>,
        target_address: PageAlignedAddress,
        mem_flags: MemFlags,
    ) -> Result<(), MemoryMappingError> {
        self.insert(source, &[], mem_flags, &self.map_exact_budget)?;
        self.record(Call::MapExact(MapExactCall {
            va: source.start().as_usize(),
            pa: target_address.as_usize(),
            size: source.size().get(),
            flags: mem_flags,
        }));
        Ok(())
    }

    fn unmap(
        &self,
        range: MemoryRange<PageAlignedVirtualAddress>,
    ) -> Result<(), MemoryUnmappingError> {
        let mut pages = self.pages.lock();
        for page in range.pages() {
            pages
                .remove(&page.as_usize())
                .ok_or(MemoryUnmappingError::NotMapped)?;
        }
        drop(pages);

        self.record(Call::Unmap(UnmapCall {
            va: range.start().as_usize(),
            size: range.size().get(),
        }));
        Ok(())
    }

    fn remap(
        &self,
        range: MemoryRange<PageAlignedVirtualAddress>,
        new_flags: MemFlags,
    ) -> Result<(), MemoryRemappingError> {
        let mut pages = self.pages.lock();
        for page in range.pages() {
            pages
                .get_mut(&page.as_usize())
                .ok_or(MemoryRemappingError::NotMapped)?
                .flags = new_flags;
        }
        drop(pages);

        self.record(Call::Remap {
            va: range.start().as_usize(),
            size: range.size().get(),
            flags: new_flags,
        });
        Ok(())
    }

    fn activate_handle(&self) -> AddressSpaceHandle {
        AddressSpaceHandle::new(self.root, AddressSpaceTag::NONE)
    }

    fn zero_owned_frame(&self, pa: PageAlignedAddress) {
        self.record(Call::ZeroOwnedFrame { pa: pa.as_usize() });
    }

    fn copy_user_in(&self, va: VirtualAddress, dst: &mut [u8]) -> Result<(), UserCopyError> {
        let pages = self.pages.lock();
        for (offset, target) in dst.iter_mut().enumerate() {
            let (page_base, index) = Self::user_page(&pages, va, offset, false)?;
            *target = pages
                .get(&page_base)
                .and_then(|page| page.bytes.get(index))
                .copied()
                .ok_or(UserCopyError::NotMapped)?;
        }
        Ok(())
    }

    fn copy_user_out(&self, va: VirtualAddress, src: &[u8]) -> Result<(), UserCopyError> {
        let mut pages = self.pages.lock();
        for (offset, byte) in src.iter().enumerate() {
            let (page_base, index) = Self::user_page(&pages, va, offset, true)?;
            *pages
                .get_mut(&page_base)
                .and_then(|page| page.bytes.get_mut(index))
                .ok_or(UserCopyError::NotMapped)? = *byte;
        }
        Ok(())
    }

    fn as_any(&self) -> &(dyn Any + 'static) {
        self
    }
}

impl PageMapperFactory {
    pub const BASE_ROOT_PA: usize = 0x10_0000;

    #[must_use]
    pub fn new() -> Self {
        Self::with_map_exact_budget(usize::MAX)
    }

    /// Фабрика, мапперы которой отказывают в каждом `map_exact`.
    #[must_use]
    pub fn failing_map_exact() -> Self {
        Self::with_map_exact_budget(0)
    }

    fn with_map_exact_budget(map_exact_budget: usize) -> Self {
        Self {
            mappers: Mutex::new(Vec::new()),
            journal: Arc::default(),
            map_exact_budget,
        }
    }

    pub fn created(&self) -> usize {
        self.mappers.lock().len()
    }

    pub fn released(&self) -> usize {
        self.mappers
            .lock()
            .iter()
            .filter(|mapper| mapper.strong_count() == 0)
            .count()
    }

    /// Журнал успешных операций всех выданных мапперов в порядке вызова.
    pub fn calls(&self) -> Vec<Call> {
        self.journal.lock().clone()
    }

    pub fn maps(&self) -> Vec<MapCall> {
        maps(&self.journal.lock())
    }
}

impl Default for PageMapperFactory {
    fn default() -> Self {
        Self::new()
    }
}

impl AddressSpaceFactory for PageMapperFactory {
    fn create_user(&self) -> Result<Arc<dyn MemoryMapper + Send + Sync>, AsCreateError> {
        let mut mappers = self.mappers.lock();
        let root = mappers
            .len()
            .checked_mul(PAGE_SIZE)
            .and_then(|offset| offset.checked_add(Self::BASE_ROOT_PA))
            .ok_or(AsCreateError::OutOfMemory)?;

        let mapper = Arc::new(PageMapper::with_root(
            PhysicalAddress::new(root),
            self.journal.clone(),
        ));
        mapper.fail_map_exact_after(self.map_exact_budget);
        mappers.push(Arc::downgrade(&mapper));
        Ok(mapper)
    }
}

fn maps(journal: &[Call]) -> Vec<MapCall> {
    journal
        .iter()
        .filter_map(|call| match call {
            Call::Map(call) => Some(call.clone()),
            _ => None,
        })
        .collect()
}

fn spend(budget: &AtomicUsize) -> bool {
    budget
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |left| match left {
            0 => None,
            usize::MAX => Some(usize::MAX),
            left => Some(left - 1),
        })
        .is_ok()
}

fn user_copy_access(flags: MemFlags) -> AccessMode {
    match flags {
        MemFlags::Cached(owners) => owners.user.access,
        // Ядро копирует байты пользователя только через кэшируемую линейную карту.
        MemFlags::WriteCombining(_) | MemFlags::Device(_) => AccessMode::None,
    }
}
