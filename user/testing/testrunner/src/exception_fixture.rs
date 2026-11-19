//! Программа-фикстура исключения, которое не достаётся обработчику потока. Режим из
//! стартового региона выбирает исключение. Процесс завершается кодом необработанного
//! исключения, а собственный код выхода фикстуры указывает путь, на котором процесс выжил.
#![no_std]
#![no_main]

use core::{
    arch::{asm, naked_asm},
    num::NonZeroU64,
    sync::atomic::{AtomicBool, Ordering::Relaxed},
};

use io::MemoryRange;
use kernel_objects::{MemoryRegion, Resource};
use runtime::{
    ExitCode, UserMemFlags, memory_allocate_at, memory_map, memory_reserve, process_exit,
    thread_exception_handler_set, thread_exception_return,
};
use syscall::{
    PAGE_SIZE, PageAlignedU64, SyscallError, USER_VA_END, UserExceptionFrame, UserExceptionHandler,
};

mod exception_fixture_protocol;

use exception_fixture_protocol::{
    ExceptionOrder, FAULT_IN_HANDLER, FAULT_ON_HANDLER_STACK, FAULT_WITHOUT_HANDLER,
    HANDLER_RETURNED_EXIT_CODE, MAP_FAILED_EXIT_CODE, REGISTER_FAILED_EXIT_CODE,
    RETURN_ONTO_HANDLER_STACK, SURVIVED_EXIT_CODE, SVC_ZERO_AT_HANDLER_STACK_TOP,
    SVC_ZERO_IN_HANDLER, UNKNOWN_MODE_EXIT_CODE, UNMAPPED_HANDLER_STACK,
    WRITE_TO_HANDLER_STACK_GUARD,
};

const HANDLER_STACK_VECTORS: usize = 1024;
const PAGE_BYTES: u64 = PAGE_SIZE as u64;
const STACK_ALIGN: u64 = 16;

static RETURNED_ONTO_STACK: AtomicBool = AtomicBool::new(false);

#[repr(C, align(16))]
struct HandlerStack([u128; HANDLER_STACK_VECTORS]);

#[program_entry::process]
fn run(order: &MemoryRegion) -> ExitCode {
    let Some(order) = map_order(order) else {
        return ExitCode::from(MAP_FAILED_EXIT_CODE);
    };
    // Процесс завершается внутри `run`, и стек обработчика остаётся в кадре `run` до конца.
    let mut stack = HandlerStack([0; HANDLER_STACK_VECTORS]);
    let stack_top = stack.0.as_mut_ptr_range().end as u64;
    let stack_bytes = size_of::<HandlerStack>() as u64;
    let faulting = faulting_handler as *const () as u64;
    let svc_zero_entry = svc_zero_handler as *const () as u64;
    let surviving = handler_survived as *const () as u64;
    let returning = returning_handler as *const () as u64;

    let mode = order.mode.load(Relaxed);
    let handler = match mode {
        FAULT_WITHOUT_HANDLER => {
            read_unmapped();
            return ExitCode::from(SURVIVED_EXIT_CODE);
        }
        FAULT_IN_HANDLER => UserExceptionHandler::new(faulting, stack_top, stack_bytes, 0),
        SVC_ZERO_IN_HANDLER => UserExceptionHandler::new(svc_zero_entry, stack_top, stack_bytes, 0),
        UNMAPPED_HANDLER_STACK => {
            UserExceptionHandler::new(svc_zero_entry, USER_VA_END, stack_bytes, 0)
        }
        FAULT_ON_HANDLER_STACK | SVC_ZERO_AT_HANDLER_STACK_TOP => {
            UserExceptionHandler::new(surviving, stack_top, stack_bytes, 0)
        }
        WRITE_TO_HANDLER_STACK_GUARD => guarded_page_top()
            .and_then(|page_top| UserExceptionHandler::new(surviving, page_top, 2 * PAGE_BYTES, 0)),
        RETURN_ONTO_HANDLER_STACK => {
            UserExceptionHandler::new(returning, stack_top, stack_bytes, 0)
        }
        _ => return ExitCode::from(UNKNOWN_MODE_EXIT_CODE),
    };
    let Some(handler) = handler.filter(|handler| register(handler) == 0) else {
        return ExitCode::from(REGISTER_FAILED_EXIT_CODE);
    };
    match mode {
        FAULT_ON_HANDLER_STACK => read_unmapped_at(handler.stack_top() - STACK_ALIGN),
        SVC_ZERO_AT_HANDLER_STACK_TOP => svc_zero_at(handler.stack_top()),
        WRITE_TO_HANDLER_STACK_GUARD => write_at(handler.stack_top() - PAGE_BYTES - STACK_ALIGN),
        _ => svc_zero(),
    }

    ExitCode::from(SURVIVED_EXIT_CODE)
}

fn guarded_page_top() -> Option<u64> {
    let resource = Resource::self_resource().ok()?;
    let reserved = u64::try_from(memory_reserve(pages(0, 2 * PAGE_BYTES)?)).ok()?;
    let page = reserved.checked_add(PAGE_BYTES)?;
    if memory_allocate_at(
        resource.as_raw(),
        pages(page, PAGE_BYTES)?,
        UserMemFlags::ReadWrite.raw(),
    ) < 0
    {
        return None;
    }

    page.checked_add(PAGE_BYTES)
}

fn pages(start: u64, bytes: u64) -> Option<MemoryRange<PageAlignedU64>> {
    MemoryRange::new(PageAlignedU64::new(start)?, NonZeroU64::new(bytes)?)
}

fn map_order(order: &MemoryRegion) -> Option<&'static ExceptionOrder> {
    let va = memory_map(
        order.as_raw(),
        PAGE_SIZE as u64,
        UserMemFlags::ReadWrite.raw(),
    );
    if SyscallError::from_return(va).is_some() {
        return None;
    }
    let address = usize::try_from(va).ok()?;
    // SAFETY: `address` - база RW-маппинга в страницу, заказ лежит в его начале, а маппинг
    // не снимается до конца процесса.
    #[allow(unsafe_code)]
    let order = unsafe { &*(address as *const ExceptionOrder) };

    Some(order)
}

fn register(handler: &UserExceptionHandler) -> i64 {
    // SAFETY: стек обработчика принадлежит `run` и не освобождается до завершения процесса,
    // а обработчики фикстуры не возвращаются.
    #[allow(unsafe_code)]
    let registered = unsafe { thread_exception_handler_set(Some(handler)) };

    registered
}

fn read_unmapped() {
    // SAFETY: адрес лежит за пределом адресного пространства EL0, и чтение завершается
    // исключением. Регистр результата объявлен изменяемым.
    #[allow(unsafe_code)]
    unsafe {
        asm!(
            "ldr {value}, [{address}]",
            address = in(reg) USER_VA_END,
            value = out(reg) _,
            options(nostack, readonly),
        );
    };
}

fn read_unmapped_at(sp: u64) {
    // SAFETY: чтение завершается исключением, и ядро завершает процесс. Если исключение
    // досталось обработчику, процесс завершает он.
    #[allow(unsafe_code)]
    unsafe {
        asm!(
            "mov sp, {sp}",
            "ldr {value}, [{address}]",
            sp = in(reg) sp,
            address = in(reg) USER_VA_END,
            value = out(reg) _,
        );
    };
}

fn svc_zero_at(sp: u64) {
    // SAFETY: блок возвращает `sp` после вызова. С `sp` в стеке обработчика ядро вызов не
    // доставляет и завершает процесс.
    #[allow(unsafe_code)]
    unsafe {
        asm!(
            "mov {saved}, sp",
            "mov sp, {sp}",
            "svc #0",
            "mov sp, {saved}",
            saved = out(reg) _,
            sp = in(reg) sp,
            lateout("x0") _,
        );
    };
}

fn write_at(sp: u64) {
    // SAFETY: запись идёт в неотображённую страницу под стеком обработчика и завершается
    // исключением, после которого процесс не продолжается.
    #[allow(unsafe_code)]
    unsafe {
        asm!("mov sp, {sp}", "str xzr, [sp]", sp = in(reg) sp);
    };
}

fn svc_zero() {
    // SAFETY: `svc #0` у потока с обработчиком ядро доставляет обработчику, который не
    // возвращается. Без обработчика вызов меняет только x0.
    #[allow(unsafe_code)]
    unsafe {
        asm!("svc #0", lateout("x0") _, options(nostack));
    };
}

extern "C" fn faulting_handler() -> ! {
    read_unmapped();
    process_exit(u64::from(HANDLER_RETURNED_EXIT_CODE))
}

#[allow(unsafe_code)]
#[unsafe(naked)]
extern "C" fn svc_zero_handler() -> ! {
    naked_asm!("svc #0", "b {exit}", exit = sym handler_survived)
}

extern "C" fn returning_handler(frame: *mut UserExceptionFrame) -> ! {
    if RETURNED_ONTO_STACK.swap(true, Relaxed) {
        process_exit(u64::from(HANDLER_RETURNED_EXIT_CODE))
    }
    // SAFETY: ядро передаёт в x0 адрес кадра на стеке обработчика, кадр принадлежит
    // обработчику до возврата.
    #[allow(unsafe_code)]
    let frame = unsafe { &mut *frame };
    frame.sp = core::ptr::from_ref(frame) as u64;
    frame.pc = svc_zero_handler as *const () as u64;

    // SAFETY: кадр возобновляет поток на `svc_zero_handler` с `sp` в стеке обработчика.
    #[allow(unsafe_code)]
    unsafe {
        thread_exception_return(frame)
    };
    process_exit(u64::from(HANDLER_RETURNED_EXIT_CODE))
}

extern "C" fn handler_survived() -> ! {
    process_exit(u64::from(HANDLER_RETURNED_EXIT_CODE))
}
