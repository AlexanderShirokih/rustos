//! Программа-фикстура исключения, которое не достаётся обработчику потока. Режим из
//! стартового региона выбирает исключение. Процесс завершается кодом необработанного
//! исключения, а собственный код выхода фикстуры указывает путь, на котором процесс выжил.
#![no_std]
#![no_main]

use core::{
    arch::{asm, naked_asm},
    sync::atomic::Ordering::Relaxed,
};

use kernel_objects::MemoryRegion;
use runtime::{ExitCode, UserMemFlags, memory_map, process_exit, thread_exception_handler_set};
use syscall::{PAGE_SIZE, SyscallError, USER_VA_END, UserExceptionHandler};

mod exception_fixture_protocol;

use exception_fixture_protocol::{
    ExceptionOrder, FAULT_IN_HANDLER, FAULT_WITHOUT_HANDLER, HANDLER_RETURNED_EXIT_CODE,
    MAP_FAILED_EXIT_CODE, REGISTER_FAILED_EXIT_CODE, SURVIVED_EXIT_CODE, SVC_ZERO_IN_HANDLER,
    UNKNOWN_MODE_EXIT_CODE, UNMAPPED_HANDLER_STACK,
};

const HANDLER_STACK_VECTORS: usize = 1024;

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
    let faulting = faulting_handler as *const () as u64;
    let svc_zero_entry = svc_zero_handler as *const () as u64;

    let handler = match order.mode.load(Relaxed) {
        FAULT_WITHOUT_HANDLER => {
            read_unmapped();
            return ExitCode::from(SURVIVED_EXIT_CODE);
        }
        FAULT_IN_HANDLER => UserExceptionHandler::new(faulting, stack_top, 0),
        SVC_ZERO_IN_HANDLER => UserExceptionHandler::new(svc_zero_entry, stack_top, 0),
        UNMAPPED_HANDLER_STACK => UserExceptionHandler::new(svc_zero_entry, USER_VA_END, 0),
        _ => return ExitCode::from(UNKNOWN_MODE_EXIT_CODE),
    };
    if handler.is_none_or(|handler| register(&handler) != 0) {
        return ExitCode::from(REGISTER_FAILED_EXIT_CODE);
    }
    svc_zero();

    ExitCode::from(SURVIVED_EXIT_CODE)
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

extern "C" fn handler_survived() -> ! {
    process_exit(u64::from(HANDLER_RETURNED_EXIT_CODE))
}
