use posix::Errno;

use crate::{
    ILL_ILLOPC, InfoDetail, SEGV_ACCERR, SEGV_MAPERR, SI_KERNEL, Signal, SignalInfo, TRAP_BRKPT,
};

/// Номер `errno` вызова без реализации.
pub const ENOSYS: u64 = 38;

/// Номер `errno` указателя вне памяти процесса.
pub const EFAULT: u64 = 14;

/// Номер `errno` пути длиннее предела.
pub const ENAMETOOLONG: u64 = 36;

/// Номер `errno` операции терминала над объектом, который терминалом не является.
pub const ENOTTY: u64 = 25;

/// Номер `errno` результата, который не поместился в буфер вызывающего.
pub const ERANGE: u64 = 34;

/// Опция `prctl`: задать имя процесса.
pub const PR_SET_NAME: u64 = 15;

/// Опция `prctl`: прочитать имя процесса.
pub const PR_GET_NAME: u64 = 16;

/// Размер имени процесса (`comm`) вместе с завершающим нулём.
pub const COMM_BYTES: usize = 16;

/// Предел элементов `iovec` одного вызова.
pub const IO_VECTORS_MAX: usize = 1024;

const AARCH64_GETCWD: u64 = 17;
const AARCH64_DUP3: u64 = 24;
const AARCH64_FCNTL: u64 = 25;
const AARCH64_IOCTL: u64 = 29;
const AARCH64_MKDIRAT: u64 = 34;
const AARCH64_UNLINKAT: u64 = 35;
const AARCH64_OPENAT: u64 = 56;
const AARCH64_CLOSE: u64 = 57;
const AARCH64_GETDENTS64: u64 = 61;
const AARCH64_LSEEK: u64 = 62;
const AARCH64_READ: u64 = 63;
const AARCH64_WRITE: u64 = 64;
const AARCH64_READV: u64 = 65;
const AARCH64_WRITEV: u64 = 66;
const AARCH64_NEWFSTATAT: u64 = 79;
const AARCH64_FSTAT: u64 = 80;
const AARCH64_EXIT: u64 = 93;
const AARCH64_EXIT_GROUP: u64 = 94;
const AARCH64_SET_TID_ADDRESS: u64 = 96;
const AARCH64_FUTEX: u64 = 98;
const AARCH64_NANOSLEEP: u64 = 101;
const AARCH64_CLOCK_GETTIME: u64 = 113;
const AARCH64_CLOCK_GETRES: u64 = 114;
const AARCH64_CLOCK_NANOSLEEP: u64 = 115;
const AARCH64_SCHED_YIELD: u64 = 124;
const AARCH64_KILL: u64 = 129;
const AARCH64_TKILL: u64 = 130;
const AARCH64_TGKILL: u64 = 131;
const AARCH64_SIGALTSTACK: u64 = 132;
const AARCH64_RT_SIGACTION: u64 = 134;
const AARCH64_RT_SIGPROCMASK: u64 = 135;
const AARCH64_RT_SIGPENDING: u64 = 136;
const AARCH64_RT_SIGRETURN: u64 = 139;
const AARCH64_GETTIMEOFDAY: u64 = 169;
const AARCH64_GETPID: u64 = 172;
const AARCH64_PRCTL: u64 = 167;
const AARCH64_GETPPID: u64 = 173;
const AARCH64_GETUID: u64 = 174;
const AARCH64_GETEUID: u64 = 175;
const AARCH64_GETGID: u64 = 176;
const AARCH64_GETEGID: u64 = 177;
const AARCH64_GETTID: u64 = 178;
const AARCH64_BRK: u64 = 214;
const AARCH64_MUNMAP: u64 = 215;
const AARCH64_CLONE: u64 = 220;
const AARCH64_MMAP: u64 = 222;
const AARCH64_MPROTECT: u64 = 226;
const AARCH64_GETRANDOM: u64 = 278;

/// Теги вектора auxv.
pub mod auxv {
    pub const AT_NULL: u64 = 0;
    pub const AT_PHDR: u64 = 3;
    pub const AT_PHENT: u64 = 4;
    pub const AT_PHNUM: u64 = 5;
    pub const AT_PAGESZ: u64 = 6;
    pub const AT_BASE: u64 = 7;
    pub const AT_ENTRY: u64 = 9;
    pub const AT_UID: u64 = 11;
    pub const AT_EUID: u64 = 12;
    pub const AT_GID: u64 = 13;
    pub const AT_EGID: u64 = 14;
    pub const AT_HWCAP: u64 = 16;
    pub const AT_CLKTCK: u64 = 17;
    pub const AT_SECURE: u64 = 23;
    pub const AT_RANDOM: u64 = 25;
    pub const AT_EXECFN: u64 = 31;

    /// Биты `FP` и `ASIMD` в `AT_HWCAP`.
    pub const HWCAP_FP_ASIMD: u64 = 0b11;
}

/// Вызов Linux, который исполняет обработчик.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Call {
    Getcwd,
    Dup3,
    Fcntl,
    Ioctl,
    Mkdirat,
    Unlinkat,
    Openat,
    Close,
    Getdents64,
    Lseek,
    Read,
    Write,
    Readv,
    Writev,
    Newfstatat,
    Fstat,
    Exit,
    ExitGroup,
    SetTidAddress,
    Futex,
    Nanosleep,
    ClockGettime,
    ClockGetres,
    ClockNanosleep,
    SchedYield,
    Kill,
    Tkill,
    Tgkill,
    Sigaltstack,
    RtSigaction,
    RtSigprocmask,
    RtSigpending,
    RtSigreturn,
    Gettimeofday,
    Getpid,
    Prctl,
    Getppid,
    Getuid,
    Geteuid,
    Getgid,
    Getegid,
    Gettid,
    Getrandom,
    Brk,
    Munmap,
    Clone,
    Mmap,
    Mprotect,
}

/// Элемент `iovec` с адресом и длиной буфера гостя.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IoVector {
    pub base: u64,
    pub length: u64,
}

/// Синхронное исключение гостя, кроме вызова.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// Обращение к памяти данных либо выборка инструкции.
    MemoryAccess,
    UndefinedInstruction,
    Breakpoint,
    /// Прочие классы исключений.
    Other,
}

impl Call {
    /// Вызов по номеру из таблицы AArch64. `None` означает вызов без реализации.
    pub const fn from_number(number: u64) -> Option<Self> {
        match number {
            AARCH64_GETCWD => Some(Self::Getcwd),
            AARCH64_DUP3 => Some(Self::Dup3),
            AARCH64_FCNTL => Some(Self::Fcntl),
            AARCH64_IOCTL => Some(Self::Ioctl),
            AARCH64_MKDIRAT => Some(Self::Mkdirat),
            AARCH64_UNLINKAT => Some(Self::Unlinkat),
            AARCH64_OPENAT => Some(Self::Openat),
            AARCH64_CLOSE => Some(Self::Close),
            AARCH64_GETDENTS64 => Some(Self::Getdents64),
            AARCH64_LSEEK => Some(Self::Lseek),
            AARCH64_READ => Some(Self::Read),
            AARCH64_WRITE => Some(Self::Write),
            AARCH64_READV => Some(Self::Readv),
            AARCH64_WRITEV => Some(Self::Writev),
            AARCH64_NEWFSTATAT => Some(Self::Newfstatat),
            AARCH64_FSTAT => Some(Self::Fstat),
            AARCH64_EXIT => Some(Self::Exit),
            AARCH64_EXIT_GROUP => Some(Self::ExitGroup),
            AARCH64_SET_TID_ADDRESS => Some(Self::SetTidAddress),
            AARCH64_FUTEX => Some(Self::Futex),
            AARCH64_NANOSLEEP => Some(Self::Nanosleep),
            AARCH64_CLOCK_GETTIME => Some(Self::ClockGettime),
            AARCH64_CLOCK_GETRES => Some(Self::ClockGetres),
            AARCH64_CLOCK_NANOSLEEP => Some(Self::ClockNanosleep),
            AARCH64_SCHED_YIELD => Some(Self::SchedYield),
            AARCH64_KILL => Some(Self::Kill),
            AARCH64_TKILL => Some(Self::Tkill),
            AARCH64_TGKILL => Some(Self::Tgkill),
            AARCH64_SIGALTSTACK => Some(Self::Sigaltstack),
            AARCH64_RT_SIGACTION => Some(Self::RtSigaction),
            AARCH64_RT_SIGPROCMASK => Some(Self::RtSigprocmask),
            AARCH64_RT_SIGPENDING => Some(Self::RtSigpending),
            AARCH64_RT_SIGRETURN => Some(Self::RtSigreturn),
            AARCH64_GETTIMEOFDAY => Some(Self::Gettimeofday),
            AARCH64_GETPID => Some(Self::Getpid),
            AARCH64_PRCTL => Some(Self::Prctl),
            AARCH64_GETPPID => Some(Self::Getppid),
            AARCH64_GETUID => Some(Self::Getuid),
            AARCH64_GETEUID => Some(Self::Geteuid),
            AARCH64_GETGID => Some(Self::Getgid),
            AARCH64_GETEGID => Some(Self::Getegid),
            AARCH64_GETTID => Some(Self::Gettid),
            AARCH64_BRK => Some(Self::Brk),
            AARCH64_MUNMAP => Some(Self::Munmap),
            AARCH64_CLONE => Some(Self::Clone),
            AARCH64_MMAP => Some(Self::Mmap),
            AARCH64_MPROTECT => Some(Self::Mprotect),
            AARCH64_GETRANDOM => Some(Self::Getrandom),
            _ => None,
        }
    }
}

impl IoVector {
    /// Размер элемента в памяти гостя.
    pub const BYTES: usize = 16;

    /// Элементы массива `iovec` из байтов гостя. Неполный хвост массива отбрасывается.
    pub fn decode_all(bytes: &[u8]) -> impl Iterator<Item = Self> + '_ {
        let (elements, _) = bytes.as_chunks::<{ Self::BYTES }>();

        elements.iter().filter_map(|element| {
            let (base, rest) = element.split_first_chunk()?;
            let (length, _) = rest.split_first_chunk()?;

            Some(Self {
                base: u64::from_le_bytes(*base),
                length: u64::from_le_bytes(*length),
            })
        })
    }
}

impl Fault {
    /// Сигнал Linux для этого исключения.
    pub const fn linux_signal(self) -> Signal {
        match self {
            Self::MemoryAccess | Self::Other => Signal::SIGSEGV,
            Self::UndefinedInstruction => Signal::SIGILL,
            Self::Breakpoint => Signal::SIGTRAP,
        }
    }

    /// Сведения `siginfo_t` синхронного исключения. `mapped` означает, что адрес ошибки
    /// попадает в запись таблицы отображений гостя.
    pub const fn signal_info(self, pc: u64, far: u64, mapped: bool) -> SignalInfo {
        let (code, address) = match self {
            Self::MemoryAccess => {
                let code = if mapped { SEGV_ACCERR } else { SEGV_MAPERR };
                (code, far)
            }
            Self::UndefinedInstruction => (ILL_ILLOPC, pc),
            Self::Breakpoint => (TRAP_BRKPT, pc),
            Self::Other => (SI_KERNEL, 0),
        };

        SignalInfo {
            signal: self.linux_signal(),
            code,
            detail: InfoDetail::Address(address),
        }
    }
}

/// Номер `errno` Linux для вида ошибки POSIX.
pub const fn errno(error: Errno) -> u64 {
    match error {
        Errno::NotPermitted => 1,
        Errno::NotFound => 2,
        Errno::Io => 5,
        Errno::BadDescriptor => 9,
        Errno::Again => 11,
        Errno::OutOfMemory => 12,
        Errno::Busy => 16,
        Errno::Exists => 17,
        Errno::CrossDevice => 18,
        Errno::NotADirectory => 20,
        Errno::IsADirectory => 21,
        Errno::InvalidArgument => 22,
        Errno::TooManyFiles => 24,
        Errno::NoSpace => 28,
        Errno::IllegalSeek => 29,
        Errno::ReadOnly => 30,
        Errno::Deadlock => 35,
        Errno::NoSystem => ENOSYS,
        Errno::NotEmpty => 39,
        Errno::NotSupported => 95,
        Errno::NotConnected => 107,
        Errno::TimedOut => 110,
    }
}

pub(crate) fn put(bytes: &mut [u8], offset: usize, field: &[u8]) {
    if let Some(target) = bytes.get_mut(offset..offset + field.len()) {
        target.copy_from_slice(field);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn implemented_calls_follow_the_aarch64_numbers() {
        assert_eq!(Call::from_number(93), Some(Call::Exit));
        assert_eq!(Call::from_number(94), Some(Call::ExitGroup));
        assert_eq!(Call::from_number(96), Some(Call::SetTidAddress));
        assert_eq!(Call::from_number(98), Some(Call::Futex));
        assert_eq!(Call::from_number(29), Some(Call::Ioctl));
        assert_eq!(Call::from_number(57), Some(Call::Close));
        assert_eq!(Call::from_number(63), Some(Call::Read));
        assert_eq!(Call::from_number(64), Some(Call::Write));
        assert_eq!(Call::from_number(65), Some(Call::Readv));
        assert_eq!(Call::from_number(66), Some(Call::Writev));
        assert_eq!(Call::from_number(101), Some(Call::Nanosleep));
        assert_eq!(Call::from_number(113), Some(Call::ClockGettime));
        assert_eq!(Call::from_number(114), Some(Call::ClockGetres));
        assert_eq!(Call::from_number(115), Some(Call::ClockNanosleep));
        assert_eq!(Call::from_number(124), Some(Call::SchedYield));
        assert_eq!(Call::from_number(129), Some(Call::Kill));
        assert_eq!(Call::from_number(130), Some(Call::Tkill));
        assert_eq!(Call::from_number(131), Some(Call::Tgkill));
        assert_eq!(Call::from_number(132), Some(Call::Sigaltstack));
        assert_eq!(Call::from_number(134), Some(Call::RtSigaction));
        assert_eq!(Call::from_number(135), Some(Call::RtSigprocmask));
        assert_eq!(Call::from_number(136), Some(Call::RtSigpending));
        assert_eq!(Call::from_number(139), Some(Call::RtSigreturn));
        assert_eq!(Call::from_number(169), Some(Call::Gettimeofday));
        assert_eq!(Call::from_number(172), Some(Call::Getpid));
        assert_eq!(Call::from_number(178), Some(Call::Gettid));
        assert_eq!(Call::from_number(214), Some(Call::Brk));
        assert_eq!(Call::from_number(215), Some(Call::Munmap));
        assert_eq!(Call::from_number(220), Some(Call::Clone));
        assert_eq!(Call::from_number(222), Some(Call::Mmap));
        assert_eq!(Call::from_number(226), Some(Call::Mprotect));
        assert_eq!(Call::from_number(278), Some(Call::Getrandom));
        assert_eq!(Call::from_number(56), Some(Call::Openat));
        assert_eq!(Call::from_number(62), Some(Call::Lseek));
        assert_eq!(Call::from_number(79), Some(Call::Newfstatat));
        assert_eq!(Call::from_number(80), Some(Call::Fstat));
        let added = [
            (17, Call::Getcwd),
            (24, Call::Dup3),
            (25, Call::Fcntl),
            (34, Call::Mkdirat),
            (35, Call::Unlinkat),
            (61, Call::Getdents64),
            (167, Call::Prctl),
            (173, Call::Getppid),
            (174, Call::Getuid),
            (175, Call::Geteuid),
            (176, Call::Getgid),
            (177, Call::Getegid),
        ];
        for (number, call) in added {
            assert_eq!(Call::from_number(number), Some(call));
        }
        assert_eq!(Call::from_number(133), None);
    }

    #[test]
    fn errors_of_standard_streams_carry_linux_numbers() {
        assert_eq!(errno(Errno::BadDescriptor), 9);
        assert_eq!(errno(Errno::InvalidArgument), 22);
        assert_eq!(errno(Errno::NoSystem), 38);
    }

    #[test]
    fn io_vectors_are_read_as_address_then_length() {
        let mut bytes = [0; 2 * IoVector::BYTES];
        bytes[..8].copy_from_slice(&0x1000_u64.to_le_bytes());
        bytes[8..16].copy_from_slice(&5_u64.to_le_bytes());
        bytes[16..24].copy_from_slice(&0x2000_u64.to_le_bytes());
        bytes[24..].copy_from_slice(&7_u64.to_le_bytes());

        let vectors: Vec<IoVector> = IoVector::decode_all(&bytes).collect();

        assert_eq!(
            vectors,
            [
                IoVector {
                    base: 0x1000,
                    length: 5
                },
                IoVector {
                    base: 0x2000,
                    length: 7
                },
            ]
        );
    }

    #[test]
    fn faults_exit_with_the_code_of_their_linux_signal() {
        let codes = [
            Fault::MemoryAccess,
            Fault::UndefinedInstruction,
            Fault::Breakpoint,
            Fault::Other,
        ]
        .map(|fault| fault.linux_signal().exit_code());

        assert_eq!(codes, [139, 132, 133, 139]);
        let checks = [
            (
                Fault::MemoryAccess,
                false,
                Signal::SIGSEGV,
                SEGV_MAPERR,
                0x800,
            ),
            (
                Fault::MemoryAccess,
                true,
                Signal::SIGSEGV,
                SEGV_ACCERR,
                0x800,
            ),
            (
                Fault::UndefinedInstruction,
                false,
                Signal::SIGILL,
                ILL_ILLOPC,
                0x400,
            ),
            (Fault::Breakpoint, false, Signal::SIGTRAP, TRAP_BRKPT, 0x400),
            (Fault::Other, true, Signal::SIGSEGV, SI_KERNEL, 0),
        ];
        for (fault, mapped, signal, code, address) in checks {
            assert_eq!(
                fault.signal_info(0x400, 0x800, mapped),
                SignalInfo {
                    signal,
                    code,
                    detail: InfoDetail::Address(address),
                }
            );
        }
    }
}
