//! Замер пустого системного вызова и вызова Linux, который ядро доставляет обработчику
//! исключений потока. Обработчик сразу пишет результат в `x0` и возвращает поток.

use core::arch::{asm, naked_asm};

use runtime::{ipc_buffer_addr, process_exit, thread_exception_return};
use syscall::UserExceptionFrame;

use crate::{
    bench::nanos_per_op, exception_delivery::RETURN_FAILED_EXIT_CODE, exception_handler::Handler,
};

const ROUNDS: u64 = 4096;
const WINDOWS: usize = 8;
const LINUX_GETPID: u64 = 172;

#[unsafe(naked)]
extern "C" fn handler_entry() -> ! {
    naked_asm!("b {handle}", handle = sym handle)
}

extern "C" fn handle(frame: *mut UserExceptionFrame) -> ! {
    // SAFETY: ядро передаёт в x0 адрес кадра на стеке обработчика, кадр принадлежит
    // обработчику до возврата.
    let frame = unsafe { &mut *frame };
    frame.regs[0] = 0;

    // SAFETY: кадр описывает поток, прерванный `svc #0`, и `pc` кадра уже указывает за
    // инструкцию вызова.
    unsafe { thread_exception_return(frame) };
    process_exit(RETURN_FAILED_EXIT_CODE)
}

fn linux_call() {
    // SAFETY: `svc #0` уходит в обработчик, который меняет только `x0`, объявленный
    // изменяемым, и возвращает поток за инструкцию вызова.
    unsafe {
        asm!(
            "svc #0",
            inout("x0") 0u64 => _,
            in("x8") LINUX_GETPID,
            options(nostack),
        );
    }
}

fn fastest_window(mut operation: impl FnMut()) -> u64 {
    (0..WINDOWS)
        .map(|_| nanos_per_op(ROUNDS, &mut operation))
        // Минимум отсекает окна, в которые вклинились прерывания и другие потоки.
        .min()
        .unwrap_or(u64::MAX)
}

#[test_harness::test(bench)]
fn bench_exception_call() {
    let native = fastest_window(|| {
        ipc_buffer_addr();
    });
    let _handler = Handler::register(handler_entry);
    let linux = fastest_window(linux_call);

    test_harness::report!("exception call native_ns_per_op={native} linux_ns_per_op={linux}");
}
