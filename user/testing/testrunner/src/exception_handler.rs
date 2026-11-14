//! Обработчик исключений тестового потока со стеком в куче. Обработчик снимается вместе со
//! значением [`Handler`].

use alloc::{vec, vec::Vec};

use runtime::thread_exception_handler_set;
use syscall::UserExceptionHandler;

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
        let registration =
            UserExceptionHandler::new(entry as *const () as u64, handler.stack_top(), handler.tls)
                .expect("aligned handler entry and stack top");

        // SAFETY: стек принадлежит `Handler` и освобождается после снятия обработчика в
        // `drop`, а вход обработчика не возвращается по контракту `entry`.
        let registered = unsafe { thread_exception_handler_set(Some(&registration)) };
        assert_eq!(registered, 0, "register the exception handler");

        handler
    }

    pub(crate) fn stack_top(&self) -> u64 {
        self.stack.as_ptr_range().end as u64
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

pub(crate) fn thread_pointer() -> u64 {
    u64::try_from(runtime::thread_pointer()).expect("thread pointer fits u64")
}
