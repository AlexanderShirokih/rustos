use alloc::sync::Arc;

use drivers_common::{
    BootServices, RuntimeDriverRegistry,
    services::{interrupts::IrqLineSpan, mmio::MmioService},
};
use io::{MemoryRange, PageAddress};
use memory::{
    frame_allocator::{FrameAllocator, FrameCount},
    memory_mapper::{AddressSpaceFactory, MemoryMapper},
    physical_address::{PageAlignedAddress, PhysicalAddress},
    virtual_address::PageAlignedVirtualAddress,
};
use spin::Mutex;

use crate::{device_memory::DeviceMemoryRule, services::mmio::MmioServiceImpl, syscall_bridge};

/// Образ userland из initrd. Начало `phys` приходит от загрузчика и на страницу не выровнено.
#[derive(Clone, Copy)]
pub struct UserlandImage {
    pub bytes: &'static [u8],
    /// Физический диапазон байт `bytes`.
    pub phys: MemoryRange<PhysicalAddress>,
}

/// DTB от загрузчика. Его байты зарезервированы раскладкой на весь срок ядра, начало приходит
/// от загрузчика и на страницу не выровнено.
#[derive(Clone, Copy)]
pub struct BootDtb {
    bytes: MemoryRange<PhysicalAddress>,
    rng_seed: Option<&'static [u8]>,
}

impl BootDtb {
    pub fn new(bytes: MemoryRange<PhysicalAddress>, rng_seed: Option<&'static [u8]>) -> Self {
        Self { bytes, rng_seed }
    }

    /// Засев генератора случайных чисел из `/chosen/rng-seed`.
    pub fn rng_seed(&self) -> Option<&'static [u8]> {
        self.rng_seed
    }

    /// Страницы под выдачу блоба userspace. `None`, если граница страницы над концом блоба
    /// не представима.
    pub fn pages(&self) -> Option<MemoryRange<PageAlignedAddress>> {
        MemoryRange::enclosing(&self.bytes)
    }

    /// Смещение первого байта блоба от начала его страниц.
    pub fn offset(&self) -> usize {
        let start = self.bytes.start();

        start.as_usize() - PageAlignedAddress::page_down(start).as_usize()
    }
}

/// Аллокатор фреймов физической памяти в двух представлениях, выделения фреймов и их счёта.
#[derive(Clone, Copy)]
pub struct PhysicalFrames {
    pub allocator: &'static (dyn FrameAllocator + Send + Sync),
    pub count: &'static (dyn FrameCount + Send + Sync),
}

pub struct KernelContext {
    services: BootServices,
    kernel_arena: Arc<MmioServiceImpl>,
    driver_registry: Mutex<RuntimeDriverRegistry>,
    address_space_factory: &'static (dyn AddressSpaceFactory + Send + Sync),
    frame_count: &'static (dyn FrameCount + Send + Sync),
    userland_image: Option<UserlandImage>,
    device_memory: &'static dyn DeviceMemoryRule,
    dtb: BootDtb,
}

impl KernelContext {
    pub fn new(
        memory_mapper: &'static (dyn MemoryMapper + Send + Sync),
        address_space_factory: &'static (dyn AddressSpaceFactory + Send + Sync),
        frames: PhysicalFrames,
        mmio_arena: MemoryRange<PageAlignedVirtualAddress>,
        userland_image: Option<UserlandImage>,
        device_memory: &'static dyn DeviceMemoryRule,
        dtb: BootDtb,
    ) -> KernelContext {
        // Публикуем глобальные слоты для модулей без KernelContext.
        syscall_bridge::install_address_space_factory(address_space_factory);
        syscall_bridge::install_frame_allocator(frames.allocator);

        let kernel_arena = Arc::new(MmioServiceImpl::new(memory_mapper, mmio_arena));
        let mmio_service: Arc<dyn MmioService> = kernel_arena.clone();

        Self {
            services: BootServices::with_mmio(mmio_service),
            kernel_arena,
            driver_registry: Mutex::new(RuntimeDriverRegistry::new()),
            address_space_factory,
            frame_count: frames.count,
            userland_image,
            device_memory,
            dtb,
        }
    }

    pub(crate) fn kernel_arena(&self) -> &MmioServiceImpl {
        &self.kernel_arena
    }

    /// Фабрика user-AS, переданная в `new`.
    pub fn address_space_factory(&self) -> &'static (dyn AddressSpaceFactory + Send + Sync) {
        self.address_space_factory
    }

    /// Счёт фреймов аллокатора физической памяти, переданный в `new`.
    pub fn frame_count(&self) -> &'static (dyn FrameCount + Send + Sync) {
        self.frame_count
    }

    /// Образ userland из initrd, если загрузчик его передал.
    pub fn userland_image(&self) -> Option<UserlandImage> {
        self.userland_image
    }

    /// Правило допуска диапазона, по которому ядро выдаёт регионы устройств держателю
    /// `Hardware`.
    pub fn device_memory(&self) -> &'static dyn DeviceMemoryRule {
        self.device_memory
    }

    /// Полоса линий прерываний, которую контроллер платформы отдаёт наружу.
    /// `None` до установки сервиса прерываний.
    pub fn assignable_irq_lines(&mut self) -> Option<IrqLineSpan> {
        self.with_runtime_state(|services, _| {
            services
                .require_interrupts()
                .ok()
                .map(|interrupts| interrupts.assignable_lines())
        })
    }

    /// DTB от загрузчика.
    pub fn dtb(&self) -> BootDtb {
        self.dtb
    }

    pub fn with_runtime_state<R>(
        &mut self,
        map: impl FnOnce(&mut BootServices, &mut RuntimeDriverRegistry) -> R,
    ) -> R {
        map(&mut self.services, self.driver_registry.get_mut())
    }
}
