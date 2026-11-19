//! Обработчик исключений тестового потока со стеком в куче. Обработчик снимается вместе со
//! значением [`Handler`].

use alloc::{vec, vec::Vec};
use core::{arch::naked_asm, mem::offset_of};

use runtime::thread_exception_handler_set;
use syscall::{UserExceptionFrame, UserExceptionHandler};

const HANDLER_STACK_VECTORS: usize = 1024;

pub(crate) struct Handler {
    stack: Vec<u128>,
    tls: u64,
}

impl Handler {
    pub(crate) fn register(entry: extern "C" fn() -> !) -> Self {
        let handler = Self {
            stack: vec![0u128; HANDLER_STACK_VECTORS],
            tls: thread_pointer(),
        };
        let registration = UserExceptionHandler::new(
            entry as *const () as u64,
            handler.stack_top(),
            handler.stack_bytes(),
            handler.tls,
        )
        .expect("aligned handler entry and stack");

        // SAFETY: стек принадлежит `Handler` и освобождается после снятия обработчика в
        // `drop`, а вход обработчика не возвращается по контракту `entry`.
        let registered = unsafe { thread_exception_handler_set(Some(&registration)) };
        assert_eq!(registered, 0, "register the exception handler");

        handler
    }

    pub(crate) fn stack_top(&self) -> u64 {
        self.stack.as_ptr_range().end as u64
    }

    pub(crate) fn stack_bottom(&self) -> u64 {
        self.stack.as_ptr() as u64
    }

    pub(crate) fn stack_bytes(&self) -> u64 {
        size_of_val(self.stack.as_slice()) as u64
    }

    pub(crate) const fn tls(&self) -> u64 {
        self.tls
    }
}

impl Drop for Handler {
    fn drop(&mut self) {
        // SAFETY: нулевой вход снимает обработчик, память ядру не передаётся.
        let removed = unsafe { thread_exception_handler_set(None) };
        assert_eq!(removed, 0, "remove the exception handler");
    }
}

#[unsafe(naked)]
pub(crate) extern "C" fn leave_handling(frame: *const UserExceptionFrame) -> ! {
    naked_asm!(
        // Поток выходит из обработки без входа в ядро. Из кадра загружаются `x19`-`x30`, `sp`
        // и `pc`, остальные регистры место исключения объявляет изменяемыми.
        "ldp x19, x20, [x0, #{saved}]",
        "ldp x21, x22, [x0, #{saved} + 16]",
        "ldp x23, x24, [x0, #{saved} + 32]",
        "ldp x25, x26, [x0, #{saved} + 48]",
        "ldp x27, x28, [x0, #{saved} + 64]",
        "ldp x29, x30, [x0, #{saved} + 80]",
        "ldr x9, [x0, #{sp}]",
        "ldr x10, [x0, #{pc}]",
        "mov sp, x9",
        "br x10",
        saved = const offset_of!(UserExceptionFrame, regs) + 19 * size_of::<u64>(),
        sp = const offset_of!(UserExceptionFrame, sp),
        pc = const offset_of!(UserExceptionFrame, pc),
    )
}

pub(crate) fn thread_pointer() -> u64 {
    u64::try_from(runtime::thread_pointer()).expect("thread pointer fits u64")
}
