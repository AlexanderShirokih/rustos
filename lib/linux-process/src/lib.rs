//! ABI Linux-гостя на AArch64, по которому обработчик персональности размещает и исполняет
//! программу.
//!
//! [`decode`] проверяет программу без аллокации и отдаёт [`LinuxProgram`] с размещением,
//! протяжённостью, точкой входа, адресом таблицы программных заголовков и сегментами с байтами и
//! правами. Модель хранит адреса файла. При размещении [`Placement::Relocatable`] обработчик
//! выбирает базу через [`aligned_load`] и прибавляет её к ним. Программу с интерпретатором
//! `PT_INTERP`, сегмент с записью и исполнением, исполняемый стек и сегменты на общей странице
//! разбор отвергает.
//!
//! [`write_initial_stack`] собирает начальный стек с `argv`, `envp` и auxv. Номера вызовов,
//! `errno` и сигналы синхронных исключений задают [`Call`], [`errno`] и [`Fault`]. Структуры
//! аргументов вызовов крейт переводит из байтов памяти гостя и обратно.
#![cfg_attr(not(test), no_std)]

extern crate alloc;

mod abi;
mod files;
mod load;
mod mapping;
mod mmap;
mod program;
mod stack;
mod time;

pub use abi::{
    Call, EFAULT, ENAMETOOLONG, ENOSYS, ENOTTY, Fault, IO_VECTORS_MAX, IoVector, auxv, errno,
};
pub use files::{
    AT_EMPTY_PATH, AT_SYMLINK_NOFOLLOW, Device, NodeClass, Opening, Stat, is_current_directory,
    open_options, whence,
};
pub use load::{AlignedLoad, aligned_load};
pub use mapping::{Mapping, MappingError, MappingTable};
pub use mmap::{EACCES, ENODEV, MapFlags, ProtectionError};
pub use program::{
    Access, LinuxProgram, LinuxProgramError, LoadSegment, Placement, ProgramTable, decode,
};
pub use stack::{StackError, StackInput, write_initial_stack};
pub use time::{
    Clock, GETRANDOM_BYTES_MAX, GRND_INSECURE, GRND_NONBLOCK, GRND_RANDOM, TIMER_ABSTIME, Timespec,
    Timeval,
};
