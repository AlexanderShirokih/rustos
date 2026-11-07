//! Программа-фикстура снятия доступа. Фикстура отображает страницу стартового региона,
//! переводит её в `NoAccess` и читает. Чтение завершает процесс исключением ошибки доступа.
//! Возврат из `run`, в том числе при отказе отображения либо remap, даёт
//! `FAILED_EXIT_CODE`. Стартовый handle - регион одной страницы.
#![no_std]
#![no_main]

use kernel_objects::{Mapping, MemoryRegion};
use runtime::UserMemFlags;
use syscall::{PAGE_SIZE, RemapFlags};

mod failed;

use failed::Failed;

#[program_entry::process]
fn run(region: &MemoryRegion) -> Result<(), Failed> {
    let page = PAGE_SIZE as u64;
    let mapping = Mapping::new(region, page, UserMemFlags::ReadWrite).map_err(|_| Failed)?;
    mapping
        .remap(0, page, RemapFlags::NoAccess)
        .map_err(|_| Failed)?;
    let slot = usize::try_from(mapping.va()).map_err(|_| Failed)? as *const u64;

    // SAFETY: `slot` выровнен на страницу и указывает в отображение, которое `mapping`
    // снимает только в конце `run`. Страница переведена в `NoAccess`, ядро завершает процесс
    // на ошибке доступа, и чтение не возвращает значения.
    #[allow(unsafe_code)]
    unsafe {
        slot.read_volatile();
    }

    Err(Failed)
}
