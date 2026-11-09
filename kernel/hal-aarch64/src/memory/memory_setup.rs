//! Поэтапная настройка памяти ядра.
//!
//! Фазы: Early -> Installed -> Prepared -> Enabled.

use alloc::boxed::Box;
use core::num::NonZeroUsize;

use hal_aarch64_paging::{
    level::L0,
    linear_map::{LinearMap, LinearMapError},
    mapper::PageMapper,
    page_table::PageTable,
    preset::Heap,
};
use io::{MemoryRange, Vec as StaticVec};
use kbase::{LockCell, MutexCell, NoLockCell, interval_set::StaticIntervalSet};
use memory::{
    FrameBitmap,
    bump_allocator::BumpAllocator,
    frame::Frame,
    frame_allocator::{
        FrameAllocator, FrameCount, FrameError, MAX_REGIONS, PhysicalFrameAllocator,
        ReserveFrameError,
    },
    kernel_vm_allocator::HeapAllocator,
    memory_mapper::{AddressSpaceFactory, MemoryMapper, MemoryMappingError},
    physical_address::{PageAlignedAddress, PhysicalAddress},
    virtual_address::PageAlignedVirtualAddress,
};
use spin::Once;

use crate::memory::{
    address_space_factory::FrameAllocatorImpl,
    asid,
    global_allocator::GLOBAL_ALLOCATOR,
    layout::{MAX_MEMORY_REGIONS, MemoryLayout, MemoryRegion, RegionTag, TooManyMemoryRegions},
    memory_mapper::{Aarch64MemoryMapper, AddressSpaceKind, FrameTableAlloc},
    mmu::{Mmu, NormalDualSpaceConfig},
    regs::{common::EL1, dcache::DataCache, id_aa64mmfr0::IdAa64Mmfr0},
};

pub(crate) type BootFrameAllocator = PhysicalFrameAllocator<NoLockCell<FrameBitmap>>;

const PRE_MMU_FRAME_RUNS_MAX: usize = MAX_REGIONS + 1;

type MutexPageMapper<'a, FA> = MutexCell<PageMapper<FrameTableAlloc<'a, FA>>>;
type NoLockPageMapper<'a, FA> = NoLockCell<PageMapper<FrameTableAlloc<'a, FA>>>;
type NoLockAarch64MemoryMapper<'a, FA> = Aarch64MemoryMapper<'a, FA, NoLockPageMapper<'a, FA>>;
type KernelMemoryMapper =
    Aarch64MemoryMapper<'static, FrameAllocatorImpl, MutexPageMapper<'static, FrameAllocatorImpl>>;

static KERNEL_MEMORY_MAPPER: Once<KernelMemoryMapper> = Once::new();

static LINEAR_MAP: Once<LinearMap> = Once::new();

static FRAME_ALLOCATOR: Once<FrameAllocatorImpl> = Once::new();

#[cfg(feature = "kernel-tests")]
pub(crate) fn frame_allocator() -> Option<&'static FrameAllocatorImpl> {
    FRAME_ALLOCATOR.get()
}

#[cfg(feature = "kernel-tests")]
pub(crate) fn linear_map() -> Option<&'static LinearMap> {
    LINEAR_MAP.get()
}

pub(crate) struct Early {
    bump_allocator: BumpAllocator,
    free_regions: StaticIntervalSet<PageAlignedAddress, MAX_MEMORY_REGIONS>,
    layout: MemoryLayout,
}

pub(crate) struct Installed {
    free_regions: StaticIntervalSet<PageAlignedAddress, MAX_MEMORY_REGIONS>,
    layout: MemoryLayout,
}

pub(crate) struct MemoryManagerResult {
    pub memory_mapper: &'static (dyn MemoryMapper + Send + Sync),
    pub address_space_factory: Box<dyn AddressSpaceFactory + Send + Sync>,
    pub frame_allocator: &'static (dyn FrameAllocator + Send + Sync),
    /// Тот же аллокатор фреймов как источник счёта фреймов.
    pub frame_count: &'static (dyn FrameCount + Send + Sync),
}

pub(crate) struct PageTableRoots {
    pub lower_pa: PageAlignedAddress,
    pub higher_pa: PageAlignedAddress,
    pub lower_ptr: *mut PageTable<L0>,
    pub higher_ptr: *mut PageTable<L0>,
}

struct PreMmuFrames {
    allocator: &'static BootFrameAllocator,
    issued: NoLockCell<StaticIntervalSet<PageAlignedAddress, PRE_MMU_FRAME_RUNS_MAX>>,
}

pub(crate) struct Prepared {
    roots: PageTableRoots,
    frames: PreMmuFrames,
    all_regions: StaticVec<MemoryRegion, MAX_MEMORY_REGIONS>,
    bump: MemoryRange<PageAlignedAddress>,
}

pub(crate) struct Enabled {
    /// Корневые таблицы.
    pub roots: PageTableRoots,
    /// Аллокатор фреймов (физический адрес, был Box::leak в bump-памяти).
    pub frame_allocator: &'static BootFrameAllocator,
}

pub(crate) struct KernelWindows {
    /// Линейная карта физической памяти.
    pub linear: MemoryRange<PageAlignedVirtualAddress>,
    /// Куча ядра.
    pub heap: MemoryRange<PageAlignedVirtualAddress>,
    /// Отображения MMIO ядра.
    pub mmio: MemoryRange<PageAlignedVirtualAddress>,
}

pub(crate) struct MemorySetup<Stage> {
    /// Текущее состояние.
    pub state: Stage,
}

impl PreMmuFrames {
    fn new(allocator: &'static BootFrameAllocator) -> Self {
        Self {
            allocator,
            issued: NoLockCell::new(StaticIntervalSet::new()),
        }
    }

    fn issue(&self, first: Frame, count: usize) -> Option<Frame> {
        let start = first.page_address();
        let end = first.add(count).page_address();

        let issued = MemoryRange::from_bounds(start, end).and_then(|range| {
            self.issued
                .with_lock(|issued| issued.add(range))
                .map(|()| range)
        });
        let Some(range) = issued else {
            for index in 0..count {
                let _ = self.allocator.deallocate_frame(first.add(index));
            }
            return None;
        };

        // SAFETY: MMU выключен, и ядро в только что выданные фреймы не писало.
        unsafe {
            DataCache::<EL1>::invalidate_range_to_coherency(&range);
        }

        Some(first)
    }
}

impl FrameAllocator for PreMmuFrames {
    fn reserve_frames_exact(
        &self,
        range: MemoryRange<PageAlignedAddress>,
    ) -> Result<Frame, ReserveFrameError> {
        self.allocator.reserve_frames_exact(range)
    }

    fn allocate_frame(&self) -> Option<Frame> {
        let frame = self.allocator.allocate_frame()?;
        self.issue(frame, 1)
    }

    fn allocate_frames(&self, count: NonZeroUsize) -> Option<Frame> {
        let first = self.allocator.allocate_frames(count)?;
        self.issue(first, count.get())
    }

    fn deallocate_frame(&self, frame: Frame) -> Result<(), FrameError> {
        self.allocator.deallocate_frame(frame)
    }

    fn is_allocated(&self, frame: Frame) -> bool {
        self.allocator.is_allocated(frame)
    }
}

impl MemorySetup<Early> {
    pub(crate) fn create(layout: MemoryLayout) -> Result<MemorySetup<Early>, MemorySetupError> {
        let free_regions = layout
            .free_heap_regions()
            .map_err(|()| MemorySetupError::OutOfMemory)?;

        // Находим самую большую свободную область
        let largest =
            Self::get_largest_region(&free_regions).map_err(|()| MemorySetupError::OutOfMemory)?;

        let bump_allocator = Self::create_bump_allocator(*largest);

        Ok(Self {
            state: Early {
                bump_allocator,
                free_regions,
                layout,
            },
        })
    }

    pub(crate) fn install(self) -> MemorySetup<Installed> {
        GLOBAL_ALLOCATOR.set_bump(self.state.bump_allocator);

        MemorySetup::<Installed> {
            state: Installed {
                layout: self.state.layout,
                free_regions: self.state.free_regions,
            },
        }
    }

    fn get_largest_region(
        free_regions: &StaticIntervalSet<PageAlignedAddress, MAX_MEMORY_REGIONS>,
    ) -> Result<&MemoryRange<PageAlignedAddress>, ()> {
        free_regions
            .iter()
            .max_by_key(|range| range.size())
            .ok_or(())
    }

    fn create_bump_allocator(range: MemoryRange<PageAlignedAddress>) -> BumpAllocator {
        BumpAllocator::new(range)
    }
}

impl MemorySetup<Installed> {
    pub(crate) fn prepare(self) -> Result<MemorySetup<Prepared>, MemorySetupError> {
        let Installed {
            layout,
            free_regions,
        } = self.state;

        let free_heap_regions_iter = free_regions.iter().copied();

        let frame_allocator = Box::leak(Box::new(
            PhysicalFrameAllocator::new(free_heap_regions_iter)
                .map_err(MemorySetupError::FrameAllocatorInit)?,
        ));

        let bump = Self::reserve_bump(frame_allocator)?;

        let frames = PreMmuFrames::new(frame_allocator);

        // Выделяем страницы под корень таблиц страниц
        let lower_root_pa = frames
            .allocate_frame()
            .map(|frame| frame.page_address())
            .ok_or(MemorySetupError::OutOfMemory)?;

        let higher_root_pa = frames
            .allocate_frame()
            .map(|frame| frame.page_address())
            .ok_or(MemorySetupError::OutOfMemory)?;

        let all_regions = Self::mapped_regions(&layout, free_regions, bump)?;

        let roots = PageTableRoots {
            lower_pa: lower_root_pa,
            higher_pa: higher_root_pa,
            lower_ptr: Self::create_root_table(lower_root_pa),
            higher_ptr: Self::create_root_table(higher_root_pa),
        };

        Ok(MemorySetup::<Prepared> {
            state: Prepared {
                roots,
                frames,
                all_regions,
                bump,
            },
        })
    }

    fn reserve_bump(
        frame_allocator: &BootFrameAllocator,
    ) -> Result<MemoryRange<PageAlignedAddress>, MemorySetupError> {
        GLOBAL_ALLOCATOR.set_freeze();

        // SAFETY: bump инициализирован и заморожен, конкурентный доступ отсутствует
        let bump_used = unsafe { GLOBAL_ALLOCATOR.with_bump(|bump| bump.used()) }
            .ok_or(MemorySetupError::OutOfMemory)?;
        let bump = MemoryRange::<PageAlignedAddress>::enclosing(&bump_used)
            .ok_or(MemorySetupError::OutOfMemory)?;

        frame_allocator
            .reserve_frames_exact(bump)
            .map_err(|_| MemorySetupError::OutOfMemory)?;

        Ok(bump)
    }

    fn mapped_regions(
        layout: &MemoryLayout,
        mut free_regions: StaticIntervalSet<PageAlignedAddress, MAX_MEMORY_REGIONS>,
        bump: MemoryRange<PageAlignedAddress>,
    ) -> Result<StaticVec<MemoryRegion, MAX_MEMORY_REGIONS>, MemorySetupError> {
        free_regions
            .remove(bump)
            .ok_or(MemorySetupError::OutOfMemory)?;

        let mut all_regions: StaticVec<MemoryRegion, MAX_MEMORY_REGIONS> = StaticVec::new();
        for range in free_regions.iter() {
            all_regions
                .push(MemoryRegion {
                    tag: RegionTag::Heap,
                    range: *range,
                    flags: Heap::flags(),
                })
                .ok_or(MemorySetupError::OutOfMemory)?;
        }

        layout
            .push_mapped_non_heap_regions(&mut all_regions)
            .map_err(|TooManyMemoryRegions| MemorySetupError::OutOfMemory)?;

        all_regions
            .push(MemoryRegion {
                tag: RegionTag::Other,
                range: bump,
                flags: Heap::flags(),
            })
            .ok_or(MemorySetupError::OutOfMemory)?;

        Ok(all_regions)
    }
}

impl MemorySetup<Prepared> {
    pub(crate) fn enable(
        self,
        higher_half_base: PageAlignedVirtualAddress,
    ) -> Result<MemorySetup<Enabled>, MemorySetupError> {
        let Prepared {
            roots,
            frames,
            all_regions,
            bump,
        } = self.state;
        Self::linear_map_impl(&frames, &roots, &all_regions, higher_half_base)?;

        Self::drop_stale_cache_lines(&frames, bump);

        // Включение Memory Management Unit (MMU)
        Mmu::<EL1>::enable(&NormalDualSpaceConfig::new(
            roots.lower_pa.as_physical_address(),
            roots.higher_pa.as_physical_address(),
        ));

        // Аллокатор ASID один на систему, и настраивает его только boot CPU;
        // через `Mmu::enable` проходит каждый. Настройка идёт после включения
        // MMU: до него запись легла бы мимо кэша.
        asid::init_global(IdAa64Mmfr0::asid_width());

        Ok(MemorySetup::<Enabled> {
            state: Enabled {
                roots,
                frame_allocator: frames.allocator,
            },
        })
    }

    fn drop_stale_cache_lines(frames: &PreMmuFrames, bump: MemoryRange<PageAlignedAddress>) {
        // SAFETY: MMU ещё выключен. Строки арены сброшены до первой записи.
        unsafe {
            DataCache::<EL1>::invalidate_range_to_coherency(&bump);
        }

        frames.issued.with_lock(|issued| {
            for range in issued.iter() {
                // SAFETY: MMU ещё выключен. Строки фреймов сброшены при выдаче.
                unsafe {
                    DataCache::<EL1>::invalidate_range_to_coherency(range);
                }
            }
        });
    }

    fn linear_map_impl<FA: FrameAllocator>(
        frame_allocator: &FA,
        roots: &PageTableRoots,
        all_regions: &StaticVec<MemoryRegion, MAX_MEMORY_REGIONS>,
        higher_half_base: PageAlignedVirtualAddress,
    ) -> Result<(), MemorySetupError> {
        let lower_half_mapper = NoLockAarch64MemoryMapper::new_with_offset(
            frame_allocator,
            roots.lower_ptr,
            0,
            AddressSpaceKind::Kernel,
        );
        let higher_half_mapper = NoLockAarch64MemoryMapper::new_with_offset(
            frame_allocator,
            roots.higher_ptr,
            0,
            AddressSpaceKind::Kernel,
        );

        Self::map_higher_half_impl(&higher_half_mapper, all_regions, higher_half_base)?;

        // Identity mapping - нужен только для перехода сразу после включения MMU
        let identity_regions = all_regions
            .iter()
            .filter(|region| !region.is_heap())
            .copied();

        Self::map_identity_impl(&lower_half_mapper, identity_regions)?;

        Ok(())
    }

    fn map_higher_half_impl<FA: FrameAllocator>(
        mapper: &NoLockAarch64MemoryMapper<'_, FA>,
        all_regions: &StaticVec<MemoryRegion, MAX_MEMORY_REGIONS>,
        higher_half_base: PageAlignedVirtualAddress,
    ) -> Result<(), MemorySetupError> {
        let higher_half_base_usize = higher_half_base.as_usize();

        for region in all_regions {
            let va = MemoryRange::new(
                region.virtual_start(higher_half_base_usize),
                region.range.size(),
            )
            .ok_or(MemorySetupError::MappingFailed(
                MemoryMappingError::VirtualMappingError,
            ))?;
            mapper
                .map_exact_impl(va, region.range.start(), region.flags)
                .map_err(MemorySetupError::MappingFailed)?;
        }

        Ok(())
    }

    fn map_identity_impl<FA: FrameAllocator>(
        mapper: &NoLockAarch64MemoryMapper<FA>,
        identity_regions: impl Iterator<Item = MemoryRegion>,
    ) -> Result<(), MemorySetupError> {
        for region in identity_regions {
            let start = region.range.start();
            let bootstrap_va = MemoryRange::new(
                PageAlignedVirtualAddress::identity(start),
                region.range.size(),
            )
            .ok_or(MemorySetupError::MappingFailed(
                MemoryMappingError::VirtualMappingError,
            ))?;
            mapper
                .map_exact_impl(bootstrap_va, start, region.flags)
                .map_err(MemorySetupError::MappingFailed)?;
        }

        Ok(())
    }
}

impl MemorySetup<Enabled> {
    pub(crate) fn switch_to_heap_allocator(
        higher_root_pa: PageAlignedAddress,
        frame_allocator_phys: PhysicalAddress,
        higher_half_base: PageAlignedVirtualAddress,
        windows: &KernelWindows,
    ) -> Result<MemoryManagerResult, LinearMapError> {
        let fa_virt = Self::adopt_frame_allocator(frame_allocator_phys, higher_half_base);

        let higher_ptr_phys =
            PageAlignedVirtualAddress::identity(higher_root_pa).as_ptr::<PageTable<L0>>();
        // SAFETY: `higher_ptr_phys` - валидный указатель на PageTable<L0> в higher-half
        // identity-region. Сдвиг на `higher_half_base` корректен, потому что страница принадлежит
        // замапленному региону.
        let higher_ptr_rel = unsafe { higher_ptr_phys.byte_add(higher_half_base.as_usize()) };

        // Слот статический: `set_heap` идёт при global allocator в PHASE_FROZEN,
        // и положить mapper в Box в этот момент уже нельзя.
        let kernel_mapper: &'static KernelMemoryMapper = KERNEL_MEMORY_MAPPER.call_once(|| {
            Aarch64MemoryMapper::new_with_offset(
                fa_virt,
                higher_ptr_rel,
                higher_half_base.as_usize(),
                AddressSpaceKind::Kernel,
            )
        });

        // Инициализация кучи и MMIO ещё не началась, поэтому их окна пусты.
        let linear_map: &'static LinearMap =
            LINEAR_MAP.try_call_once(|| kernel_mapper.capture_linear_map(windows.linear))?;

        let allocator = HeapAllocator::new(
            kernel_mapper as &'static (dyn MemoryMapper + Send + Sync),
            windows.heap,
        );
        GLOBAL_ALLOCATOR.set_heap(allocator);

        let address_space_factory = Box::new(
            crate::memory::address_space_factory::Aarch64AddressSpaceFactory::new(
                fa_virt,
                higher_half_base,
                linear_map,
            ),
        );

        // SAFETY: `primary_main` получает управление после прыжка в higher half. DAIF замаскирован
        // со входа в ядро и до этой точки не снимается.
        unsafe { Mmu::<EL1>::disable_lower_half() };

        Ok(MemoryManagerResult {
            memory_mapper: kernel_mapper,
            address_space_factory,
            frame_allocator: fa_virt,
            frame_count: fa_virt,
        })
    }

    fn adopt_frame_allocator(
        frame_allocator_phys: PhysicalAddress,
        higher_half_base: PageAlignedVirtualAddress,
    ) -> &'static FrameAllocatorImpl {
        let boot_ptr = (frame_allocator_phys.as_usize() + higher_half_base.as_usize())
            as *const BootFrameAllocator;

        // SAFETY: `frame_allocator_phys` указывает на `Box::leak`-нутый в
        // bump-памяти аллокатор, а PA + higher_half_base - его виртуальный
        // адрес в линейном отображении TTBR1. Чтение забирает владение: bump-
        // память под ним зарезервирована и больше никем не читается, а сам
        // физический адрес дальше по загрузке не передаётся.
        let boot = unsafe { boot_ptr.read() };

        // SAFETY: MMU включён, отображение PA->VA линейно со сдвигом
        // `higher_half_base`; вызов идёт до первого обращения к аллокатору.
        unsafe {
            boot.relocate_inner_pointers_by_offset(higher_half_base.as_usize());
        }

        // Аллокатор размещён в статике. Куча ядра строится поверх него.
        FRAME_ALLOCATOR.call_once(|| boot.into_locked())
    }
}

impl<Any> MemorySetup<Any> {
    fn create_root_table(root: PageAlignedAddress) -> *mut PageTable<L0> {
        let va = PageAlignedVirtualAddress::identity(root);
        let ptr = va.as_ptr::<PageTable<L0>>();

        // SAFETY: `root` - свежевыделенный фрейм, доступный через identity-mapping pre-MMU и
        // эксклюзивно принадлежащий вызывающему. Запись пустой PageTable инициализирует все entries
        // в Invalid.
        unsafe {
            *ptr = PageTable::new();
        }

        ptr
    }
}

#[derive(Debug)]
pub(crate) enum MemorySetupError {
    OutOfMemory,
    #[allow(dead_code)]
    MappingFailed(memory::memory_mapper::MemoryMappingError),
    #[allow(dead_code)]
    FrameAllocatorInit(memory::frame_allocator::FrameAllocatorInitError),
}
