//! Общая для ядра и userspace часть syscall-ABI: номера операций, коды отказа, права,
//! раскладки структур, которые стороны передают друг другу.
//!
//! [`SyscallOp`] называет номер операции, [`SyscallError`] - код отказа, [`Rights`] - права
//! capability, [`Handle`] - номер в таблице процесса вместе с меткой вида объекта из
//! [`kind`]. [`IpcBuffer`] задаёт раскладку буфера IPC потока, [`UserImageDescAbi`] и
//! [`UserSegmentAbi`] - раскладку образа процесса при запуске, [`UserExceptionFrame`] -
//! кадр исключения на стеке обработчика исключений потока.
//!
//! Крейт не делает системных вызовов и не зависит от архитектуры. Обёртки вызовов лежат в
//! `syscall-user`, разбор со стороны ядра - в `syscall-kernel`.

#![cfg_attr(not(test), no_std)]
#![feature(const_cmp, const_trait_impl)]

mod error;
mod exception_frame;
mod exception_handler;
mod flags;
mod handle;
mod ipc_buffer;
mod irq;
pub mod kind;
mod memory;
mod priority;
mod process_name;
mod profile;
mod resource;
mod rights;
mod signal;
mod spawn_abi;
mod syscallop;
mod timeout;

pub use error::{SYSCALL_RETURN_TIMEOUT, SyscallError};
pub use exception_frame::{USER_EXCEPTION_FRAME_SIZE, UserExceptionFrame, UserExceptionKind};
pub use exception_handler::{UserExceptionHandler, UserFrameAddress};
pub use flags::{
    InvalidUserMemFlags, MEMORY_ALLOCATE_GUARD_PAGE, MEMORY_MAP_AT, MEMORY_MAP_REPLACE,
    MEMORY_REGION_CONTIGUOUS, MEMORY_REGION_WRITE_COMBINING, RemapFlags, UserMemFlags,
};
pub use handle::{HANDLE_TABLE_CAPACITY, Handle, RawHandle, WAIT_MANY_MAX_COUNT, WaitItem};
pub use ipc_buffer::{
    DecodedTag, IPC_BUFFER_DATA_MAX, IPC_BUFFER_MAX_CAPS, IpcBuffer, decode_tag, encode_tag,
};
pub use irq::IrqTrigger;
pub use kind::{ObjectKind, WaitableKind};
pub use memory::{MemoryAccess, PAGE_SIZE, PageAlignedU64, USER_VA_END};
pub use priority::Priority;
pub use process_name::ProcessName;
pub use profile::{InvalidMemoryProfile, MemoryProfile};
pub use resource::MAX_RESOURCE_DEPTH;
pub use rights::Rights;
pub use signal::{READABLE, SIGNALED, WakeCount};
pub use spawn_abi::{
    MAX_PROCESS_NAME_LEN, MAX_SEGMENTS_PER_IMG, SEGMENT_ABI_VERSION, USER_IMAGE_DESC_SIZE,
    USER_SEGMENT_SIZE, UserImageDescAbi, UserSegmentAbi, decode_image_desc, decode_segment,
    encode_image_desc, encode_segment,
};
pub use syscallop::SyscallOp;
pub use timeout::{PORT_TIMEOUT_INFINITE, PORT_TIMEOUT_POLL, Timeout};
