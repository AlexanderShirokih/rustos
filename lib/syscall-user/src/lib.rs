//! Сторона userspace у syscall-ABI: обёртки системных вызовов, доступ к IPC-буферу потока,
//! монотонные часы и транспорт ipc-контрактов поверх port.
//!
//! Крейт не хранит состояния процесса, и две его сборки в одном процессе равнозначны. Он
//! линкуется и внутрь стандартной библиотеки, и в программу, взявшую его прямой зависимостью.
//! Ловушка системного вызова есть только под RustOS на aarch64. На остальных таргетах
//! возвращающие обёртки отдают код `BadSyscall`, а [`thread_exit`] и [`process_exit`]
//! крутят пустой цикл, и крейт собирается для линтов и хостовых тестов.

#![no_std]
#![allow(unsafe_code)]

pub mod clock;
mod delivery;
mod ipc_buffer;
mod issued;
mod port_transport;
mod svc;

pub use delivery::{Delivery, ReceivedSession};
pub use ipc;
pub use ipc_buffer::ipc_buffer_ptr;
pub use issued::IssuedHandle;
pub use port_transport::{PortTransport, take_call, take_outcome, take_send};
pub use svc::{
    entropy_draw, entropy_mix, handle_close, handle_duplicate, ipc_buffer_addr, irq_ack, irq_mint,
    memory_allocate, memory_allocate_at, memory_create_virtual, memory_free, memory_map,
    memory_map_at, memory_region_inspect, memory_remap, memory_reserve, memory_slice, memory_unmap,
    pending_take, port_call, port_call_async, port_create, port_recv, port_reply, port_send,
    port_send_async, process_create, process_exit, process_exit_code, process_load_image,
    process_resource_self, process_self, process_start, process_terminate, resource_split,
    signal_create, signal_set, signal_wait_many, signal_wait_one, thread_create,
    thread_exception_handler_set, thread_exception_return, thread_exit, thread_exit_code,
    thread_interrupt, thread_self, thread_terminate, thread_yield,
};
pub use syscall;
