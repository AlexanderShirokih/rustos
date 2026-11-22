//! ABI Linux-гостя, по которому обработчик персональности размещает и исполняет программу.
//!
//! [`decode`] проверяет программу без аллокации и отдаёт [`LinuxProgram`] с размещением,
//! протяжённостью, точкой входа, адресом таблицы программных заголовков и сегментами с байтами и
//! правами. Модель хранит адреса файла. При размещении [`Placement::Relocatable`] обработчик
//! выбирает базу через [`aligned_load`] и прибавляет её к ним. Программу с интерпретатором
//! `PT_INTERP`, сегмент с записью и исполнением, исполняемый стек и сегменты на общей странице
//! разбор отвергает.
//!
//! [`write_initial_stack`] собирает начальный стек с `argv`, `envp` и auxv, а модуль [`aarch64`]
//! хранит раскладку кадра сигнала `rt_sigframe` AArch64. Номера вызовов, `errno`, сигналы и
//! исключения задают [`Call`], [`errno`], [`Signal`] и [`Fault`]. Структуры аргументов вызовов
//! крейт переводит из байтов памяти гостя и обратно.
#![cfg_attr(not(test), no_std)]

extern crate alloc;

pub mod aarch64;
mod abi;
mod files;
mod load;
mod mapping;
mod mmap;
mod program;
mod signal;
mod stack;
mod stub;
mod thread;
mod time;

pub use abi::{
    COMM_BYTES, Call, EFAULT, ENAMETOOLONG, ENOSYS, ENOTTY, ERANGE, Fault, IO_VECTORS_MAX,
    IoVector, PR_GET_NAME, PR_SET_NAME, auxv, errno,
};
pub use files::{
    AT_EMPTY_PATH, AT_REMOVEDIR, AT_SYMLINK_NOFOLLOW, Device, Dirent, DirentKind, F_DUPFD,
    F_DUPFD_CLOEXEC, F_GETFD, F_GETFL, F_SETFD, FD_CLOEXEC, NodeClass, O_CLOEXEC, Opening, Stat,
    dup3_close_on_exec, is_current_directory, open_options, status_flags, whence,
};
pub use load::{AlignedLoad, aligned_load};
pub use mapping::{Mapping, MappingError, MappingTable};
pub use mmap::{EACCES, ENODEV, MapFlags, ProtectionError};
pub use program::{
    Access, LinuxProgram, LinuxProgramError, LoadSegment, Placement, ProgramTable, decode,
};
pub use signal::{
    Action, AltStack, AltStackError, DefaultAction, Disposition, ESRCH, ILL_ILLOPC, InfoDetail,
    MINSIGSTKSZ, MaskHow, SA_NODEFER, SA_ONSTACK, SA_RESETHAND, SEGV_ACCERR, SEGV_MAPERR,
    SI_KERNEL, SI_TKILL, SI_USER, Signal, SignalInfo, SignalSet, TRAP_BRKPT,
};
pub use stack::{StackError, StackInput, write_initial_stack};
pub use stub::{
    RETURN_BRANCH_OFFSET, STUB_BYTES, STUB_STACK_BYTES, STUB_WORDS, SUPERVISOR_CALL, branch,
    branch_target, call_stub,
};
pub use thread::{CloneFlags, EINTR, FUTEX_CLOCK_REALTIME, FUTEX_PRIVATE_FLAG, FutexOperation};
pub use time::{
    Clock, GETRANDOM_BYTES_MAX, GRND_INSECURE, GRND_NONBLOCK, GRND_RANDOM, TIMER_ABSTIME, Timespec,
    Timeval,
};
