//! Проверка memory-syscall из EL0 по выданному VA и содержимому страниц.

use core::num::NonZeroU64;

use io::MemoryRange;
use kernel_objects::{Error, Mapping, Resource};
use runtime::{
    FAILED_EXIT_CODE, MemoryAccess, SUCCESS_EXIT_CODE, UserMemFlags, memory_allocate,
    memory_allocate_at, memory_free, memory_map_at, memory_remap, memory_reserve, memory_unmap,
};
use syscall::{MEMORY_MAP_REPLACE, PageAlignedU64, RemapFlags, Rights, SyscallError};

use crate::fixture::{JOIN_TIMEOUT, spawn_entry};

const PAGE_SIZE: u64 = syscall::PAGE_SIZE as u64;
const PATTERN: u64 = 0xC0DE_F00D_DEAD_BEEF;
const NO_ACCESS_FIXTURE: &str = "/no-access-fixture/exec";
const CODE_RESULT: u32 = 0x2A5;
const MOVZ_X0_CODE_RESULT: u32 = 0xD280_0000 | (CODE_RESULT << 5);
const RET_INSTRUCTION: u32 = 0xD65F_03C0;
const SPAN_SIZE: u64 = 16 * PAGE_SIZE;

#[test_harness::test]
fn allocate_write_then_remap_readonly() {
    let resource = Resource::self_resource().expect("self metering resource");
    let mapping = resource
        .allocate(PAGE_SIZE, UserMemFlags::ReadWrite)
        .expect("allocate one page");

    let slot = usize::try_from(mapping.va()).expect("positive va fits usize") as *mut u64;
    // SAFETY: allocate выдал RW-страницу PAGE_SIZE байт; 8-байтные доступы по
    // её базе лежат в границах, а другие владельцы отсутствуют.
    unsafe {
        slot.write_volatile(PATTERN);
        test_harness::check_eq!(slot.read_volatile(), PATTERN);
    }

    mapping
        .remap(UserMemFlags::ReadOnly)
        .expect("remap to read-only");

    // SAFETY: ReadOnly сохраняет право чтения по тому же VA.
    unsafe {
        test_harness::check_eq!(slot.read_volatile(), PATTERN);
    }
}

#[test_harness::test]
fn allocate_free_reuses_va() {
    let resource = Resource::self_resource().expect("self metering resource");

    let first = resource
        .allocate(PAGE_SIZE, UserMemFlags::ReadWrite)
        .expect("first allocate");
    let va = first.va();

    let slot = usize::try_from(va).expect("positive va fits usize") as *mut u64;
    // SAFETY: см. `allocate_write_then_remap_readonly`.
    unsafe {
        slot.write_volatile(PATTERN);
    }

    first.free().expect("free the first region");

    let second = resource
        .allocate(PAGE_SIZE, UserMemFlags::ReadWrite)
        .expect("second allocate");
    test_harness::check_eq!(second.va(), va);

    // SAFETY: см. выше.
    unsafe {
        test_harness::check_eq!(slot.read_volatile(), 0);
    }
}

#[test_harness::test]
fn partial_remap_sets_segment_rights_in_one_mapping() {
    let resource = Resource::self_resource().expect("self metering resource");
    let region = resource
        .create_virtual(3 * PAGE_SIZE, MemoryAccess::RWX)
        .expect("create code region");
    let mapping =
        Mapping::new(region, 3 * PAGE_SIZE, UserMemFlags::ReadWrite).expect("map code region");
    let va = mapping.va();
    let base = usize::try_from(va).expect("positive va fits usize");
    let code = base as *mut u32;
    let data = (base + syscall::PAGE_SIZE) as *mut u64;
    let tail = (base + 2 * syscall::PAGE_SIZE) as *mut u64;
    // SAFETY: маппинг RW на три страницы принадлежит тесту. Каждый адрес лежит в начале
    // своей страницы и выровнен для записи.
    unsafe {
        code.write_volatile(MOVZ_X0_CODE_RESULT);
        code.add(1).write_volatile(RET_INSTRUCTION);
        data.write_volatile(PATTERN);
    }

    mapping
        .remap(0, PAGE_SIZE, UserMemFlags::ReadExecute)
        .expect("remap code page");
    mapping
        .remap(PAGE_SIZE, PAGE_SIZE, UserMemFlags::ReadOnly)
        .expect("remap data page");
    // SAFETY: первая страница исполняема и содержит функцию `extern "C" fn() -> u64`, которая
    // записывает `CODE_RESULT` в `x0` и возвращается. Remap в `ReadExecute` подготовил
    // страницу к выборке инструкций.
    let function = unsafe { core::mem::transmute::<*mut u32, extern "C" fn() -> u64>(code) };
    test_harness::check_eq!(function(), u64::from(CODE_RESULT));
    // SAFETY: вторая страница доступна на чтение, третья - на запись.
    unsafe {
        test_harness::check_eq!(data.read_volatile(), PATTERN);
        tail.write_volatile(!PATTERN);
    }
    test_harness::check_eq!(
        mapping.remap(2 * PAGE_SIZE, 2 * PAGE_SIZE, UserMemFlags::ReadOnly),
        Err(Error::Syscall(SyscallError::NotFound))
    );

    mapping
        .remap(2 * PAGE_SIZE, PAGE_SIZE, RemapFlags::NoAccess)
        .expect("remove access from the tail page");
    mapping
        .remap(2 * PAGE_SIZE, PAGE_SIZE, UserMemFlags::ReadWrite)
        .expect("restore access to the tail page");
    // SAFETY: третья страница снова доступна на чтение и запись.
    unsafe {
        test_harness::check_eq!(tail.read_volatile(), !PATTERN);
    }

    drop(mapping);
    test_harness::check_eq!(
        memory_free(pages(va, 3 * PAGE_SIZE)),
        SyscallError::NotFound.as_return_value()
    );
}

#[test_harness::test]
fn read_of_no_access_page_terminates_process() {
    let resource = Resource::self_resource().expect("self metering resource");
    let region = resource
        .create_virtual(PAGE_SIZE, MemoryAccess::RW)
        .expect("create fixture region");
    let lease = region
        .duplicate(Rights::READ | Rights::WRITE | Rights::TRANSFER, None)
        .expect("region for the fixture");
    let process = spawn_entry(NO_ACCESS_FIXTURE, lease);

    process.join(JOIN_TIMEOUT).expect("fixture terminates");
    let exit_code = process.exit_code().expect("exit code").cast_signed();
    test_harness::check!(![SUCCESS_EXIT_CODE, FAILED_EXIT_CODE].contains(&exit_code));
}

pub(crate) fn pages(va: u64, size: u64) -> MemoryRange<PageAlignedU64> {
    let start = PageAlignedU64::new(va).expect("va on a page boundary");

    MemoryRange::new(start, NonZeroU64::new(size).expect("nonzero size")).expect("whole pages")
}

fn returned_va(ret: i64, call: &str) -> u64 {
    u64::try_from(ret).unwrap_or_else(|_| panic!("{call} failed: {ret}"))
}

fn read_first_word(va: u64) -> u64 {
    let slot = usize::try_from(va).expect("va fits usize") as *const u64;

    // SAFETY: вызывающий передаёт базу страницы, отображённой тестом с правом чтения;
    // 8-байтный доступ по ней выровнен и лежит в границах страницы.
    unsafe { slot.read_volatile() }
}

fn write_and_read_back_first_word(va: u64, value: u64) {
    let slot = usize::try_from(va).expect("va fits usize") as *mut u64;
    // SAFETY: вызывающий передаёт базу RW-страницы, отображённой тестом; 8-байтный доступ по
    // ней выровнен и лежит в границах страницы.
    unsafe {
        slot.write_volatile(value);
        test_harness::check_eq!(slot.read_volatile(), value);
    }
}

#[test_harness::test]
fn reserve_lays_out_image_span_by_address() {
    let resource = Resource::self_resource().expect("self metering resource");
    let raw = returned_va(
        memory_reserve(pages(0, 2 * SPAN_SIZE)),
        "reserve with slack",
    );
    let span = raw.next_multiple_of(SPAN_SIZE);
    if span > raw {
        test_harness::check_eq!(memory_free(pages(raw, span - raw)), 0);
    }
    let slack_end = raw + 2 * SPAN_SIZE;
    if slack_end > span + SPAN_SIZE {
        test_harness::check_eq!(
            memory_free(pages(span + SPAN_SIZE, slack_end - span - SPAN_SIZE)),
            0
        );
    }
    test_harness::check_eq!(memory_free(pages(span + SPAN_SIZE / 2, SPAN_SIZE / 2)), 0);
    test_harness::check_eq!(
        memory_reserve(pages(span + SPAN_SIZE / 2, SPAN_SIZE / 2)),
        i64::try_from(span + SPAN_SIZE / 2).expect("va fits i64")
    );

    let text = resource
        .create_virtual(2 * PAGE_SIZE, MemoryAccess::RW)
        .expect("create text region");
    let text_va = returned_va(
        memory_map_at(
            text.as_raw(),
            pages(span, 2 * PAGE_SIZE),
            UserMemFlags::ReadWrite.raw(),
        ),
        "map text",
    );
    let data_va = span + 4 * PAGE_SIZE;
    test_harness::check_eq!(
        returned_va(
            memory_allocate_at(
                resource.as_raw(),
                pages(data_va, PAGE_SIZE),
                UserMemFlags::ReadWrite.raw()
            ),
            "allocate data",
        ),
        data_va
    );
    test_harness::check_eq!(text_va, span);
    write_and_read_back_first_word(text_va + PAGE_SIZE, PATTERN);
    write_and_read_back_first_word(data_va, !PATTERN);
    test_harness::check_eq!(memory_free(pages(data_va, PAGE_SIZE)), 0);
    test_harness::check_eq!(
        memory_allocate_at(
            resource.as_raw(),
            pages(data_va, PAGE_SIZE),
            UserMemFlags::ReadWrite.raw()
        ),
        i64::try_from(data_va).expect("va fits i64")
    );
    test_harness::check_eq!(
        memory_remap(
            pages(span + 2 * PAGE_SIZE, PAGE_SIZE),
            UserMemFlags::ReadOnly.raw()
        ),
        SyscallError::NotFound.as_return_value()
    );

    let heap_va = span + 8 * PAGE_SIZE;
    for page in 0..2 {
        let va = heap_va + page * PAGE_SIZE;
        test_harness::check_eq!(
            returned_va(
                memory_allocate_at(
                    resource.as_raw(),
                    pages(va, PAGE_SIZE),
                    UserMemFlags::ReadWrite.raw()
                ),
                "grow heap",
            ),
            va
        );
        write_and_read_back_first_word(va, PATTERN + page);
    }
    test_harness::check_eq!(
        memory_free(pages(text_va, PAGE_SIZE)),
        SyscallError::NotFound.as_return_value()
    );

    for (va, size) in [
        (text_va, 2 * PAGE_SIZE),
        (data_va, PAGE_SIZE),
        (heap_va, PAGE_SIZE),
        (heap_va + PAGE_SIZE, PAGE_SIZE),
    ] {
        test_harness::check_eq!(memory_free(pages(va, size)), 0);
    }
    drop(text);
    test_harness::check_eq!(memory_free(pages(span, SPAN_SIZE)), 0);
    test_harness::check_eq!(
        memory_reserve(pages(span, SPAN_SIZE)),
        i64::try_from(span).expect("va fits i64")
    );
    test_harness::check_eq!(memory_free(pages(span, SPAN_SIZE)), 0);
}

#[test_harness::test]
fn unmap_splits_mapping_and_replace_swaps_segment() {
    let resource = Resource::self_resource().expect("self metering resource");
    let budget = resource
        .split(4 * PAGE_SIZE)
        .expect("budget for four pages");
    let flags = UserMemFlags::ReadWrite.raw();
    let base = returned_va(
        memory_allocate(budget.as_raw(), 4 * PAGE_SIZE, flags),
        "allocate four pages",
    );
    for page in 0..4 {
        write_and_read_back_first_word(base + page * PAGE_SIZE, PATTERN + page);
    }

    test_harness::check_eq!(memory_unmap(pages(base + PAGE_SIZE, 2 * PAGE_SIZE)), 0);
    test_harness::check_eq!(read_first_word(base), PATTERN);
    test_harness::check_eq!(read_first_word(base + 3 * PAGE_SIZE), PATTERN + 3);
    test_harness::check_eq!(
        memory_allocate(budget.as_raw(), PAGE_SIZE, flags),
        SyscallError::ResourceExhausted.as_return_value()
    );

    let hole = base + PAGE_SIZE;
    test_harness::check_eq!(
        returned_va(
            memory_allocate_at(resource.as_raw(), pages(hole, PAGE_SIZE), flags),
            "allocate in the hole",
        ),
        hole
    );
    write_and_read_back_first_word(hole, !PATTERN);
    test_harness::check_eq!(
        returned_va(
            memory_allocate_at(
                resource.as_raw(),
                pages(hole, 2 * PAGE_SIZE),
                flags | MEMORY_MAP_REPLACE
            ),
            "replace the hole segment",
        ),
        hole
    );
    test_harness::check_eq!(read_first_word(hole), 0);
    test_harness::check_eq!(read_first_word(hole + PAGE_SIZE), 0);

    test_harness::check_eq!(memory_free(pages(base, PAGE_SIZE)), 0);
    test_harness::check_eq!(memory_free(pages(base + 3 * PAGE_SIZE, PAGE_SIZE)), 0);
    let refilled = returned_va(
        memory_allocate(budget.as_raw(), 4 * PAGE_SIZE, flags),
        "allocate the returned budget",
    );
    test_harness::check_eq!(memory_free(pages(refilled, 4 * PAGE_SIZE)), 0);
    test_harness::check_eq!(memory_free(pages(hole, 2 * PAGE_SIZE)), 0);
    test_harness::check_eq!(memory_free(pages(hole, 2 * PAGE_SIZE)), 0);
}
