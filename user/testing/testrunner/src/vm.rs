//! Проверка memory-syscall из EL0 по выданному VA и содержимому страниц.

use kernel_objects::{Error, Mapping, Resource};
use runtime::{FAILED_EXIT_CODE, MemoryAccess, SUCCESS_EXIT_CODE, UserMemFlags, memory_free};
use syscall::{RemapFlags, Rights, SyscallError};

use crate::fixture::{JOIN_TIMEOUT, spawn_entry};

const PAGE_SIZE: u64 = syscall::PAGE_SIZE as u64;
const PATTERN: u64 = 0xC0DE_F00D_DEAD_BEEF;
const NO_ACCESS_FIXTURE: &str = "/no-access-fixture/exec";
const CODE_RESULT: u32 = 0x2A5;
const MOVZ_X0_CODE_RESULT: u32 = 0xD280_0000 | (CODE_RESULT << 5);
const RET_INSTRUCTION: u32 = 0xD65F_03C0;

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
        memory_free(va, 3 * PAGE_SIZE),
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
