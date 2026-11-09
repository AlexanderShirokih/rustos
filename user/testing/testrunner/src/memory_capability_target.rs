//! E2E проверка `CapabilityTarget::Memory` через типизированные обёртки
//! `Resource`/`MemoryRegion`/`Mapping` из EL0 и выдачи региона устройства по диапазону
//! сессией `Hardware`.

use core::num::NonZeroU64;

use bootstrap_abi::{DEVICE_RANGE_CLOSED, DEVICE_RANGE_INVALID};
use fdt::{
    devicetree::DeviceTree,
    devicetreeext::{NodeExt, PropExt, find_ram_regions, translate_window},
};
use io::MemoryRange;
use kernel_objects::{
    Error, Mapping, MemoryRegion, MmioWindow, ReadOnlyMapping, RegionInfo, RegionKind, Resource,
    WriteCombiningMapping,
};
use runtime::{MemoryAccess, MemoryProfile, UserMemFlags, process_create};
use syscall::{PageAlignedU64, SyscallError};

use crate::{boot_fdt::BootFdt, filesystem::LEAK_ROUNDS};

const PAGE_SIZE: u64 = syscall::PAGE_SIZE as u64;
const PATTERN: u64 = 0xDEAD_BEEF_CAFE_BABE;
const VIRTIO_MMIO: &str = "virtio,mmio";

fn virtio_pages() -> Option<MemoryRange<PageAlignedU64>> {
    let fdt = BootFdt::map();
    let tree = fdt.tree();
    let root = tree.root()?;
    let cells = root.cells_size().unwrap_or_default();

    root.children()
        .filter(|node| {
            node.prop("compatible")
                .and_then(PropExt::into_string_list_iter)
                .is_some_and(|mut compatible| compatible.any(|entry| entry == VIRTIO_MMIO))
        })
        .find_map(|node| node.prop("reg")?.try_as_reg(cells, 0))
        .and_then(|window| MemoryRange::enclosing(&window.into()))
}

fn interrupt_controller_pages(tree: &DeviceTree<'_>) -> MemoryRange<PageAlignedU64> {
    let controller = tree
        .root()
        .and_then(|root| root.references("interrupt-parent"))
        .and_then(|mut references| references.next().flatten())
        .expect("boot fdt names the interrupt controller of the root");
    let cells = controller
        .ancestors()
        .last()
        .and_then(NodeExt::cells_size)
        .unwrap_or_default();
    let window = controller
        .node()
        .prop("reg")
        .and_then(|reg| reg.try_as_reg(cells, 0))
        .and_then(|window| translate_window(controller.ancestors(), window))
        .expect("interrupt controller has a window");

    MemoryRange::enclosing(&window.into()).expect("controller window fits the address space")
}

fn bytes(start: u64, size: u64) -> MemoryRange<u64> {
    MemoryRange::new(start, NonZeroU64::new(size).expect("nonzero size")).expect("range fits u64")
}

fn first_page(pages: MemoryRange<PageAlignedU64>) -> MemoryRange<u64> {
    bytes(pages.start().get(), PAGE_SIZE)
}

fn acquire(window: MemoryRange<u64>) -> Option<MemoryRegion> {
    crate::hardware_session()
        .client()
        .acquire_device_memory(window)
        .wait()
        .ok()
        .map(MemoryRegion::from)
}

fn refusal(window: MemoryRange<u64>) -> Option<u32> {
    match crate::hardware_session()
        .client()
        .acquire_device_memory(window)
        .wait()
    {
        Err(ipc::CallError::Remote(code)) => Some(code),
        _ => None,
    }
}

#[test_harness::test]
fn memory_capability_target_map_and_inspect() {
    let resource = Resource::self_resource().expect("self metering resource");
    let region = resource
        .create_virtual(PAGE_SIZE, MemoryAccess::RW)
        .expect("region");

    let mapping = Mapping::new(region, PAGE_SIZE, UserMemFlags::ReadWrite).expect("map");

    let slot = usize::try_from(mapping.va()).expect("positive va fits usize") as *mut u64;
    // SAFETY: map выдал RW-маппинг размером PAGE_SIZE; запись и чтение первых
    // 8 байт лежат в его границах.
    unsafe {
        slot.write_volatile(PATTERN);
        test_harness::check_eq!(slot.read_volatile(), PATTERN);
    }

    let info = mapping.region().inspect().expect("inspect");
    test_harness::check_eq!(
        info,
        RegionInfo {
            range: bytes(0, PAGE_SIZE),
            kind: RegionKind::Virtual,
            profile: MemoryProfile::Cached,
            access: MemoryAccess::RW,
        }
    );
}

#[test_harness::test]
fn contiguous_region_reports_its_physical_base() {
    let resource = Resource::self_resource().expect("self metering resource");
    let region = resource
        .create_contiguous(2 * PAGE_SIZE, MemoryAccess::RW)
        .expect("contiguous region");

    let info = region.inspect().expect("inspect region");

    test_harness::check!(info.range.start() != 0);
}

#[test_harness::test]
fn a_write_combining_mapping_refuses_a_cached_region_and_returns_the_window() {
    let resource = Resource::self_resource().expect("self metering resource");

    for _ in 0..LEAK_ROUNDS {
        let window = MmioWindow {
            region: resource
                .create_virtual(PAGE_SIZE, MemoryAccess::RW)
                .expect("region"),
            bytes: bytes(0, PAGE_SIZE),
        };

        let refused = WriteCombiningMapping::new(window).expect_err("cached window refused");

        test_harness::check_eq!(refused.error, Error::Syscall(SyscallError::InvalidArgument));
        test_harness::check!(refused.region.region.inspect().is_ok());
    }
}

// Ядро отклоняет буфер syscall в отображении устройства. Кэшируемый доступ нарушает
// атрибуты этого отображения.
#[test_harness::test]
fn a_syscall_buffer_in_a_device_mapping_is_an_invalid_argument() {
    let Some(pages) = virtio_pages() else {
        test_harness::skip!("boot fdt describes no virtio,mmio device");
    };
    let window = acquire(pages.cast()).expect("device page granted");
    let page = window
        .slice(0, PAGE_SIZE, MemoryAccess::READ)
        .expect("first page of the window");
    let mapping = Mapping::new(page, PAGE_SIZE, UserMemFlags::ReadOnly).expect("map window");

    let base = usize::try_from(mapping.va()).expect("positive va fits usize") as *const u8;
    // SAFETY: маппинг разрешает чтение страницы окна на всё время жизни среза.
    // `process_create` передаёт ядру адрес и длину. Код EL0 не читает содержимое среза.
    let name = unsafe { core::slice::from_raw_parts(base, 8) };

    test_harness::check_eq!(
        process_create(name).map(drop),
        Err(SyscallError::InvalidArgument)
    );
}

#[test_harness::test]
fn a_device_page_is_granted_as_a_region_of_that_range() {
    let Some(pages) = virtio_pages() else {
        test_harness::skip!("boot fdt describes no virtio,mmio device");
    };

    let info = acquire(pages.cast())
        .expect("device page granted")
        .inspect()
        .expect("inspect device region");

    test_harness::check_eq!(info.range, pages.cast());
}

#[test_harness::test]
fn an_unaligned_range_is_invalid() {
    let Some(pages) = virtio_pages() else {
        test_harness::skip!("boot fdt describes no virtio,mmio device");
    };

    test_harness::check_eq!(
        refusal(bytes(pages.start().get() + 0x200, 0x200)),
        Some(DEVICE_RANGE_INVALID)
    );
}

#[test_harness::test]
fn a_repeated_request_gets_a_region_of_the_same_pages() {
    let Some(pages) = virtio_pages() else {
        test_harness::skip!("boot fdt describes no virtio,mmio device");
    };

    let first = acquire(pages.cast()).expect("first request granted");
    let second = acquire(pages.cast()).expect("second request granted");

    for region in [first, second] {
        let info = region.inspect().expect("inspect device region");
        test_harness::check_eq!(info.range.start(), pages.start().get());
    }
}

#[test_harness::test]
fn a_page_of_ram_is_closed() {
    let fdt = BootFdt::map();
    let tree = fdt.tree();
    let ram = find_ram_regions(&tree)
        .and_then(|mut ranges| ranges.next())
        .and_then(|range| MemoryRange::enclosing(&range.into()))
        .expect("boot fdt describes RAM");

    test_harness::check_eq!(refusal(first_page(ram)), Some(DEVICE_RANGE_CLOSED));
}

#[test_harness::test]
fn the_interrupt_controller_page_is_closed() {
    let fdt = BootFdt::map();
    let controller = interrupt_controller_pages(&fdt.tree());

    test_harness::check_eq!(refusal(first_page(controller)), Some(DEVICE_RANGE_CLOSED));
}

#[test_harness::test]
fn a_mapping_outlives_the_function_that_built_it() {
    let mapping = mapped_page();

    mapping.copy_in(&PATTERN.to_ne_bytes()).expect("write");
    let mut read = [0; 8];
    mapping.copy_out(&mut read).expect("read");

    test_harness::check_eq!(u64::from_ne_bytes(read), PATTERN);
}

#[test_harness::test]
fn a_mapping_returns_its_region_open() {
    let mapping = mapped_page();
    mapping.copy_in(&PATTERN.to_ne_bytes()).expect("write");

    let region = mapping.into_region();
    let remapped = Mapping::full(region, UserMemFlags::ReadOnly).expect("region maps again");
    let mut read = [0; 8];
    remapped.copy_out(&mut read).expect("read");

    test_harness::check_eq!(u64::from_ne_bytes(read), PATTERN);
}

#[test_harness::test]
fn mapping_and_releasing_an_own_region_does_not_exhaust_the_handle_table() {
    for _ in 0..LEAK_ROUNDS {
        drop(mapped_page());
    }
}

#[test_harness::test]
fn a_writable_region_refused_read_only_comes_back_mappable_for_writing() {
    let region = page_region();

    let refused = ReadOnlyMapping::new(region).expect_err("writable region refused");
    let writable = Mapping::full(refused.region, UserMemFlags::ReadWrite);

    test_harness::check_eq!(refused.error, Error::Syscall(SyscallError::AccessDenied));
    test_harness::check!(writable.is_ok());
}

#[test_harness::test]
fn a_refused_mapping_does_not_exhaust_the_handle_table() {
    for _ in 0..LEAK_ROUNDS {
        let refused = ReadOnlyMapping::new(page_region()).expect_err("writable region refused");

        test_harness::check_eq!(refused.error, Error::Syscall(SyscallError::AccessDenied));
    }
}

#[test_harness::test]
fn a_temporary_mapping_leaves_its_region_open() {
    let region = page_region();

    let first = Mapping::full(&region, UserMemFlags::ReadWrite).expect("first mapping");
    first.copy_in(&PATTERN.to_ne_bytes()).expect("write");
    drop(first);
    let second = Mapping::full(&region, UserMemFlags::ReadOnly).expect("second mapping");
    let mut read = [0; 8];
    second.copy_out(&mut read).expect("read");

    test_harness::check_eq!(u64::from_ne_bytes(read), PATTERN);
    test_harness::check!(region.inspect().is_ok());
}

fn page_region() -> MemoryRegion {
    Resource::self_resource()
        .expect("self metering resource")
        .create_virtual(PAGE_SIZE, MemoryAccess::RW)
        .expect("region")
}

fn mapped_page() -> Mapping {
    Mapping::full(page_region(), UserMemFlags::ReadWrite).expect("map")
}
