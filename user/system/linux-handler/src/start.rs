//! Размещение гостя по блоку запуска, его стеки и первый вход в программу.
#![allow(unsafe_code)]

use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::num::NonZeroU64;

use ::linux_process::{
    Access, LinuxProgram, LoadSegment, Mapping, Placement, StackInput, aligned_load, auxv,
    write_initial_stack,
};
use io::MemoryRange;
use kernel_objects::{MemoryRegion, Port, ReadOnlyMapping, Resource};
use linux_personality_abi::{LaunchBlock, linux_process};
use runtime::{
    MemoryAccess, PortTransport, UserMemFlags, memory_allocate_at, memory_create_virtual,
    memory_free, memory_map_at, memory_remap, memory_reserve, random,
};
use syscall::{PageAlignedU64, UserExceptionHandler};

use crate::{
    arch::{self, GuestFrame},
    comm, descriptors, guest,
    layout::{self, Areas, Backing, PAGE_BYTES, Pages},
    stubs::{self, Stubs, Text},
    threads,
};

const GUEST_STACK_BYTES: u64 = 1024 * 1024;
const BRK_RESERVE_BYTES: u64 = 1024 * 1024 * 1024;
const MMAP_RESERVE_BYTES: u64 = 64 * 1024 * 1024 * 1024;
const HANDLER_STACK_BYTES: u64 = 64 * 1024;
const CLOCK_TICKS_PER_SECOND: u64 = 100;

pub(crate) const USER_ID: u64 = 0;
pub(crate) const GROUP_ID: u64 = 0;

pub(crate) struct Failed;

pub(crate) fn enter(server: &Port) -> Failed {
    let frame = match launch(server) {
        Ok(frame) => frame,
        Err(failed) => return failed,
    };
    arch::resume(&frame);

    Failed
}

fn launch(server: &Port) -> Result<GuestFrame, Failed> {
    let resource = Resource::self_resource().map_err(|_| Failed)?;
    let client = linux_process::Client::new(PortTransport::new(server.as_raw()));
    let region = client.start().wait().map_err(|_| Failed)?;
    // Блок и программа заимствуют отображение до входа в гостя, а вход не возвращается.
    let mapping: &'static ReadOnlyMapping = Box::leak(Box::new(
        ReadOnlyMapping::new(MemoryRegion::from(region)).map_err(|_| Failed)?,
    ));
    let block = LaunchBlock::decode(mapping.as_bytes()).ok_or(Failed)?;
    let program = ::linux_process::decode(block.program()).map_err(|_| Failed)?;

    let (base, mut placed, stub_area) = place(&resource, &program)?;
    let stubs = Stubs::create(&resource, stub_area, texts(&placed)).ok_or(Failed)?;
    let (sp, stack) = guest_stack(&resource, &block, &program, base)?;
    placed.push(Mapping {
        pages: stack,
        access: Access::ReadWrite,
        backing: Backing::Allocated,
    });
    let areas = Areas {
        program: shifted(program.span(), base)?,
        stack,
        heap: reserve(BRK_RESERVE_BYTES)?,
        mappings: reserve(MMAP_RESERVE_BYTES)?,
    };
    comm::install(block.path());
    descriptors::open_standard().map_err(|_| Failed)?;
    threads::install_main(block.pid()).map_err(|()| Failed)?;
    guest::install(server.as_raw(), block.pid());
    register(&resource)?;
    layout::install(resource, areas, placed, stubs).map_err(|_| Failed)?;

    let entry = base.checked_add(program.entry()).ok_or(Failed)?;

    Ok(arch::initial_frame(entry, sp))
}

fn place(
    resource: &Resource,
    program: &LinuxProgram<'_>,
) -> Result<(u64, Vec<Mapping<Backing>>, Pages), Failed> {
    let Placement::Relocatable { align } = program.placement() else {
        return Err(Failed);
    };
    let base = reserve_at_aligned_base(program.span(), align)?;
    let mut placed = Vec::new();
    for segment in program.segments() {
        placed.extend(map_segment(resource, &segment, base)?);
    }
    let stub_area = pages(
        shifted(program.span(), base)?.end().get(),
        stubs::AREA_BYTES,
    )?;

    Ok((base, placed, stub_area))
}

fn texts(placed: &[Mapping<Backing>]) -> Vec<Text> {
    placed
        .iter()
        .filter(|mapping| mapping.access == Access::ReadExecute)
        .filter_map(|mapping| match &mapping.backing {
            Backing::Region { handle } => Some(Text {
                pages: mapping.pages,
                region: handle.clone(),
            }),
            Backing::Reserve | Backing::Allocated => None,
        })
        .collect()
}

fn reserve_at_aligned_base(span: Pages, align: u64) -> Result<u64, Failed> {
    // Резерв образа продолжается областью заглушек, и переход с места образа достаёт до неё.
    let size = span
        .size()
        .get()
        .checked_add(stubs::AREA_BYTES)
        .ok_or(Failed)?;
    let reserved_bytes = size
        .checked_add(align.checked_sub(PAGE_BYTES).ok_or(Failed)?)
        .ok_or(Failed)?;
    let reserved = reserve(reserved_bytes)?;
    let load = aligned_load(
        reserved.start().get(),
        reserved_bytes,
        span.start().get(),
        size,
        align,
    )
    .ok_or(Failed)?;
    release(reserved.start().get(), load.head_bytes);
    release(load.tail_start, load.tail_bytes);

    Ok(load.base)
}

fn map_segment(
    resource: &Resource,
    segment: &LoadSegment<'_>,
    base: u64,
) -> Result<Option<Mapping<Backing>>, Failed> {
    let (Some(pages), Some(flags)) = (segment.pages, layout::user_flags(segment.access)) else {
        return Ok(None);
    };
    let pages = shifted(pages, base)?;
    let region = memory_create_virtual(
        resource.as_raw(),
        pages.size().get(),
        region_mask(flags).raw(),
        0,
    )
    .map_err(|_| Failed)?;
    let region = MemoryRegion::from(region);
    if memory_map_at(region.as_raw(), pages, UserMemFlags::ReadWrite.raw()) < 0 {
        return Err(Failed);
    }
    let target = base.checked_add(segment.bytes_va).ok_or(Failed)?;
    // SAFETY: страницы сегмента только что отображены RW, а `linux_process::decode` проверил,
    // что байты сегмента лежат внутри его страниц.
    unsafe {
        core::ptr::copy_nonoverlapping(
            segment.bytes.as_ptr(),
            target as *mut u8,
            segment.bytes.len(),
        );
    }
    if flags != UserMemFlags::ReadWrite && memory_remap(pages, flags.raw()) < 0 {
        return Err(Failed);
    }

    Ok(Some(Mapping {
        pages,
        access: segment.access,
        backing: Backing::Region {
            handle: Arc::new(region),
        },
    }))
}

fn guest_stack(
    resource: &Resource,
    block: &LaunchBlock<'_>,
    program: &LinuxProgram<'_>,
    base: u64,
) -> Result<(u64, Pages), Failed> {
    let stack = guarded_stack_bottom(resource, GUEST_STACK_BYTES)?;
    // `argv[0]` - путь программы, за ним аргументы блока.
    let arguments: Vec<&[u8]> = core::iter::once(block.path())
        .chain(block.arguments().iter())
        .collect();
    let environment: Vec<&[u8]> = block.environment().iter().collect();
    let entry = base.checked_add(program.entry()).ok_or(Failed)?;
    let mut vector = Vec::new();
    if let Some(table) = program.program_table() {
        vector.extend([
            (auxv::AT_PHDR, base.checked_add(table.va).ok_or(Failed)?),
            (auxv::AT_PHENT, u64::from(table.entry_size)),
            (auxv::AT_PHNUM, u64::from(table.count)),
        ]);
    }
    vector.extend([
        (auxv::AT_PAGESZ, PAGE_BYTES),
        // Программа без интерпретатора получает нулевую базу интерпретатора, и `rcrt1` ищет
        // свою базу по `PT_DYNAMIC`.
        (auxv::AT_BASE, 0),
        (auxv::AT_ENTRY, entry),
        (auxv::AT_UID, USER_ID),
        (auxv::AT_EUID, USER_ID),
        (auxv::AT_GID, GROUP_ID),
        (auxv::AT_EGID, GROUP_ID),
        (auxv::AT_SECURE, 0),
        (auxv::AT_HWCAP, auxv::HWCAP_FP_ASIMD),
        (auxv::AT_CLKTCK, CLOCK_TICKS_PER_SECOND),
    ]);
    let mut random_bytes = [0; 16];
    random::fill_bytes(&mut random_bytes);

    let length = usize::try_from(GUEST_STACK_BYTES).map_err(|_| Failed)?;
    // SAFETY: `guarded_stack_bottom` вернул RW-отображение размером `GUEST_STACK_BYTES`, и на эту
    // память не ссылается никто другой.
    let memory = unsafe { core::slice::from_raw_parts_mut(stack as *mut u8, length) };
    let input = StackInput {
        arguments: &arguments,
        environment: &environment,
        vector: &vector,
        random: random_bytes,
        path: block.path(),
    };

    let sp = write_initial_stack(memory, stack, &input).map_err(|_| Failed)?;

    Ok((sp, pages(stack, GUEST_STACK_BYTES)?))
}

fn register(resource: &Resource) -> Result<(), Failed> {
    let bottom = guarded_stack_bottom(resource, HANDLER_STACK_BYTES)?;
    let top = bottom.checked_add(HANDLER_STACK_BYTES).ok_or(Failed)?;
    // Стек регистрируется вместе с охранной страницей под ним. Переполнение оставляет `sp` в
    // обработке, и ядро завершает процесс, не записывая кадр поверх живого стека.
    let handler = UserExceptionHandler::new(
        arch::handler_entry as *const () as u64,
        top,
        HANDLER_STACK_BYTES.checked_add(PAGE_BYTES).ok_or(Failed)?,
        u64::try_from(runtime::thread_pointer()).map_err(|_| Failed)?,
    )
    .ok_or(Failed)?;

    if !arch::install_call_slot(top, handler.tls()) {
        return Err(Failed);
    }
    // SAFETY: стек обработчика отображён до конца процесса, а вход не возвращается.
    if unsafe { runtime::thread_exception_handler_set(Some(&handler)) } != 0 {
        return Err(Failed);
    }

    Ok(())
}

fn guarded_stack_bottom(resource: &Resource, bytes: u64) -> Result<u64, Failed> {
    let reserved = reserve(bytes.checked_add(PAGE_BYTES).ok_or(Failed)?)?;
    let bottom = reserved
        .start()
        .get()
        .checked_add(PAGE_BYTES)
        .ok_or(Failed)?;
    let pages = pages(bottom, bytes)?;
    if memory_allocate_at(resource.as_raw(), pages, UserMemFlags::ReadWrite.raw()) < 0 {
        return Err(Failed);
    }

    Ok(bottom)
}

fn reserve(bytes: u64) -> Result<Pages, Failed> {
    let start = memory_reserve(pages(0, bytes)?);
    let start = u64::try_from(start).map_err(|_| Failed)?;

    pages(start, bytes)
}

fn release(start: u64, bytes: u64) {
    if let Ok(pages) = pages(start, bytes) {
        let _ = memory_free(pages);
    }
}

fn pages(start: u64, bytes: u64) -> Result<Pages, Failed> {
    let start = PageAlignedU64::new(start).ok_or(Failed)?;
    let size = NonZeroU64::new(bytes).ok_or(Failed)?;

    MemoryRange::new(start, size).ok_or(Failed)
}

fn shifted(pages: Pages, base: u64) -> Result<Pages, Failed> {
    self::pages(
        pages.start().get().checked_add(base).ok_or(Failed)?,
        pages.size().get(),
    )
}

fn region_mask(flags: UserMemFlags) -> MemoryAccess {
    match flags {
        UserMemFlags::ReadWrite | UserMemFlags::ReadOnly => MemoryAccess::RW,
        UserMemFlags::ReadExecute => MemoryAccess::RWX,
    }
}
