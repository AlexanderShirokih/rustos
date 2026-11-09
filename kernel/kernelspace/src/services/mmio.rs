use alloc::{boxed::Box, format, sync::Arc};
use core::num::NonZeroUsize;

use drivers_common::services::mmio::{CleanupCallback, MmioBound, MmioMapError, MmioService};
use io::MemoryRange;
use kbase::{LockCell, MutexCell};
use memory::{
    AccessMask, MemFlags, MemoryRegion,
    mem_flags::{AccessMode, CachedPermission, Executable, Owners, UncachedPermission},
    memory_mapper::MemoryMapper,
    physical_address::{PageAlignedAddress, PhysicalAddress},
    range_allocator::RangeAllocator,
    virtual_address::PageAlignedVirtualAddress,
};

pub(crate) type KernelMmioVaAllocator = MutexCell<RangeAllocator<()>>;

pub(crate) struct MmioServiceImpl {
    memory_mapper: &'static (dyn MemoryMapper + Send + Sync),
    va_allocator: Arc<KernelMmioVaAllocator>,
}

impl MmioServiceImpl {
    pub(crate) fn new(
        memory_mapper: &'static (dyn MemoryMapper + Send + Sync),
        arena: MemoryRange<PageAlignedVirtualAddress>,
    ) -> Self {
        Self {
            memory_mapper,
            va_allocator: Arc::new(MutexCell::new(RangeAllocator::new(arena))),
        }
    }

    pub(crate) fn memory_mapper(&self) -> &'static (dyn MemoryMapper + Send + Sync) {
        self.memory_mapper
    }

    pub(crate) fn map_cached(
        &self,
        region: &MemoryRegion,
    ) -> Result<PageAlignedVirtualAddress, MmioMapError> {
        let range = self.allocate_va(region.size_bytes())?;
        let flags = MemFlags::Cached(Owners::kernel(CachedPermission {
            access: AccessMode::Writable,
            executable: Executable::NotAllowed,
        }));

        if let Err(err) = region.install(self.memory_mapper, range.start(), flags) {
            self.free_va(range);
            return Err(MmioMapError(format!("Mapping error: {err}")));
        }

        Ok(range.start())
    }

    fn allocate_va(
        &self,
        size: NonZeroUsize,
    ) -> Result<MemoryRange<PageAlignedVirtualAddress>, MmioMapError> {
        self.va_allocator
            .with_lock(|alloc| alloc.allocate(size, ()))
            .map(|range| range.range())
            .map_err(|err| MmioMapError(format!("VA arena: {err}")))
    }

    fn free_va(&self, range: MemoryRange<PageAlignedVirtualAddress>) {
        let _ = self.va_allocator.with_lock(|alloc| alloc.free(range));
    }
}

impl MmioService for MmioServiceImpl {
    fn map_mmio(
        &self,
        address: MemoryRange<PhysicalAddress>,
        permissions: Owners<UncachedPermission>,
    ) -> Result<MmioBound, MmioMapError> {
        // Смещения регистров отсчитываются от базы окна, а отображение начинается с границы
        // страницы.
        PageAlignedAddress::new(address.start())
            .ok_or_else(|| MmioMapError("Mmio address is not aligned to 4K boundary".into()))?;
        let target = MemoryRange::<PageAlignedAddress>::enclosing(&address)
            .ok_or_else(|| MmioMapError("Mmio region end overflows the address space".into()))?;
        let source = self.allocate_va(target.size())?;

        let region = Arc::new(MemoryRegion::create_physical_device(
            target,
            access_mask_for_device(permissions),
        ));

        if let Err(err) = region.install(
            self.memory_mapper,
            source.start(),
            MemFlags::Device(permissions),
        ) {
            self.free_va(source);
            return Err(MmioMapError(format!("Mapping error: {err}")));
        }

        let mapper = self.memory_mapper;
        let va_allocator = self.va_allocator.clone();
        let cleanup: Box<CleanupCallback> =
            Box::new(move |mapping: MemoryRange<PageAlignedVirtualAddress>| {
                let _ = region.uninstall(mapper, mapping.start());
                let _ = va_allocator.with_lock(|alloc| alloc.free(mapping));
            });

        Ok(MmioBound::new(address, source, cleanup))
    }
}

fn access_mask_for_device(permissions: Owners<UncachedPermission>) -> AccessMask {
    match (permissions.kernel.access, permissions.user.access) {
        (AccessMode::Writable, _) | (_, AccessMode::Writable) => AccessMask::RW,
        (AccessMode::Readonly, _) | (_, AccessMode::Readonly) => AccessMask::R,
        _ => AccessMask::NONE,
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use memory::{
        PAGE_SIZE,
        testing::{Call, MapExactCall, PageMapper, UnmapCall},
    };

    use super::*;

    const ARENA_BASE: usize = 0xffff_fffc_0000_0000;
    const ARENA_SIZE: usize = 0x1_0000_0000;

    fn arena() -> MemoryRange<PageAlignedVirtualAddress> {
        MemoryRange::new(
            PageAlignedVirtualAddress::from_usize(ARENA_BASE).unwrap(),
            NonZeroUsize::new(ARENA_SIZE).unwrap(),
        )
        .unwrap()
    }

    fn window(base: usize, size: usize) -> MemoryRange<PhysicalAddress> {
        MemoryRange::new(PhysicalAddress::new(base), NonZeroUsize::new(size).unwrap()).unwrap()
    }

    fn make_service(mapper: &'static PageMapper) -> MmioServiceImpl {
        MmioServiceImpl::new(mapper, arena())
    }

    #[test]
    fn map_mmio_allocates_va_from_arena_independent_of_pa() {
        let mapper = Box::leak(Box::new(PageMapper::new()));
        let service = make_service(mapper);

        let address = window(0x0c17_0000, 0x1000);
        let bound = service
            .map_mmio(
                address,
                Owners::<UncachedPermission>::kernel(UncachedPermission::writable()),
            )
            .expect("mmio mapping must succeed");

        let calls = mapper.calls();
        assert_eq!(calls.len(), 1);
        let Call::MapExact(MapExactCall {
            va,
            pa,
            size,
            flags,
        }) = calls[0].clone()
        else {
            panic!("mmio mapping must use map_exact");
        };

        assert_eq!(va, ARENA_BASE, "first MMIO VA must equal arena base");
        assert_eq!(pa, 0x0c17_0000);
        assert_eq!(size, 0x1000);
        match flags {
            MemFlags::Device(owners) => match owners.kernel.access {
                AccessMode::Writable => {}
                _ => panic!("kernel MMIO mapping must remain writable"),
            },
            MemFlags::Cached(_) | MemFlags::WriteCombining(_) => {
                panic!("mmio mapping must use device flags")
            }
        }
        drop(bound);

        assert_eq!(
            mapper.unmaps(),
            [UnmapCall {
                va: ARENA_BASE,
                size: 0x1000
            }]
        );
    }

    #[test]
    fn map_mmio_rounds_sub_page_size_up_to_page() {
        let mapper = Box::leak(Box::new(PageMapper::new()));
        let service = make_service(mapper);

        let address = window(0x0c16_f000, 0x200);
        let bound = service
            .map_mmio(
                address,
                Owners::<UncachedPermission>::kernel(UncachedPermission::writable()),
            )
            .expect("mmio mapping must succeed");

        let maps = mapper.map_exacts();
        assert_eq!(maps.len(), 1);
        assert_eq!(
            maps[0].size,
            PAGE_SIZE.get(),
            "sub-page MMIO must round up to 4K"
        );

        drop(bound);

        let unmaps = mapper.unmaps();
        assert_eq!(unmaps.len(), 1);
        assert_eq!(unmaps[0].size, PAGE_SIZE.get());
    }

    #[test]
    fn map_mmio_returns_va_to_arena_after_unbind() {
        let mapper = Box::leak(Box::new(PageMapper::new()));
        let service = make_service(mapper);

        let address = window(0x0c17_0000, 0x1000);
        let first = service
            .map_mmio(
                address,
                Owners::<UncachedPermission>::kernel(UncachedPermission::writable()),
            )
            .expect("first mmio mapping must succeed");
        drop(first);

        let second = service
            .map_mmio(
                address,
                Owners::<UncachedPermission>::kernel(UncachedPermission::writable()),
            )
            .expect("second mmio mapping must reuse freed VA");

        let maps = mapper.map_exacts();
        assert_eq!(maps.len(), 2);
        assert_eq!(
            maps[1].va, ARENA_BASE,
            "freed VA must be reused for the next allocation"
        );
        drop(second);
    }

    fn user_owners(access: AccessMode) -> Owners<UncachedPermission> {
        Owners {
            kernel: UncachedPermission::default(),
            user: UncachedPermission { access },
        }
    }

    #[test]
    fn map_mmio_rolls_back_va_when_install_fails() {
        let mapper = Box::leak(Box::new(PageMapper::new()));
        mapper.fail_map_exact_after(0);
        let service = MmioServiceImpl::new(mapper, arena());

        let address = window(0x0c17_0000, 0x1000);
        let perms = Owners::<UncachedPermission>::kernel(UncachedPermission::writable());

        let Err(err) = service.map_mmio(address, perms) else {
            panic!("install must fail");
        };
        assert!(format!("{err}").contains("Mapping error"));

        // Откат вернул VA в арену. Следующая попытка снова выделяет тот же стартовый VA.
        assert!(
            service.map_mmio(address, perms).is_err(),
            "install must fail again"
        );
        let remaining = service.va_allocator.with_lock(|alloc| {
            alloc
                .lookup(
                    MemoryRange::new(
                        PageAlignedVirtualAddress::from_usize(ARENA_BASE).unwrap(),
                        PAGE_SIZE,
                    )
                    .unwrap(),
                )
                .map(|_| ())
        });
        assert_eq!(
            remaining,
            Err(memory::range_allocator::RangeError::NotFound),
            "no VA must remain reserved after rolled-back installs"
        );
    }

    #[test]
    fn map_mmio_rejects_unaligned_address() {
        let mapper = Box::leak(Box::new(PageMapper::new()));
        let service = make_service(mapper);
        // 0x0c17_0001 не выровнен на 4К.
        let address = window(0x0c17_0001, 0x1000);
        let Err(err) = service.map_mmio(
            address,
            Owners::<UncachedPermission>::kernel(UncachedPermission::writable()),
        ) else {
            panic!("unaligned MMIO base must be rejected");
        };
        assert!(format!("{err}").contains("not aligned"));
        assert!(mapper.calls().is_empty());
    }

    #[test]
    fn access_mask_for_device_covers_kernel_user_readonly_and_none() {
        // Любой Writable (kernel или user) -> RW.
        assert_eq!(
            access_mask_for_device(Owners::<UncachedPermission>::kernel(
                UncachedPermission::writable()
            ))
            .bits(),
            AccessMask::RW.bits()
        );
        assert_eq!(
            access_mask_for_device(user_owners(AccessMode::Writable)).bits(),
            AccessMask::RW.bits()
        );
        // Readonly без Writable -> R.
        assert_eq!(
            access_mask_for_device(Owners::<UncachedPermission>::kernel(
                UncachedPermission::readonly()
            ))
            .bits(),
            AccessMask::R.bits()
        );
        assert_eq!(
            access_mask_for_device(user_owners(AccessMode::Readonly)).bits(),
            AccessMask::R.bits()
        );
        // Ни Writable, ни Readonly (оба None) -> NONE.
        assert_eq!(
            access_mask_for_device(user_owners(AccessMode::None)).bits(),
            AccessMask::NONE.bits()
        );
    }
}
