use posix::Errno;

/// Номер `errno` вызова без реализации.
pub const ENOSYS: u64 = 38;

/// Номер `errno` указателя вне памяти процесса.
pub const EFAULT: u64 = 14;

/// Номер `errno` пути длиннее предела.
pub const ENAMETOOLONG: u64 = 36;

/// Номер `errno` операции терминала над объектом, который терминалом не является.
pub const ENOTTY: u64 = 25;

/// Предел элементов `iovec` одного вызова.
pub const IO_VECTORS_MAX: usize = 1024;

const SIGILL: u8 = 4;
const SIGTRAP: u8 = 5;
const SIGSEGV: u8 = 11;

const SIGNAL_EXIT_BASE: u8 = 128;

const AARCH64_IOCTL: u64 = 29;
const AARCH64_OPENAT: u64 = 56;
const AARCH64_CLOSE: u64 = 57;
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
const AARCH64_NANOSLEEP: u64 = 101;
const AARCH64_CLOCK_GETTIME: u64 = 113;
const AARCH64_CLOCK_GETRES: u64 = 114;
const AARCH64_CLOCK_NANOSLEEP: u64 = 115;
const AARCH64_GETTIMEOFDAY: u64 = 169;
const AARCH64_BRK: u64 = 214;
const AARCH64_MUNMAP: u64 = 215;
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
    Ioctl,
    Openat,
    Close,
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
    Nanosleep,
    ClockGettime,
    ClockGetres,
    ClockNanosleep,
    Gettimeofday,
    Getrandom,
    Brk,
    Munmap,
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
            AARCH64_IOCTL => Some(Self::Ioctl),
            AARCH64_OPENAT => Some(Self::Openat),
            AARCH64_CLOSE => Some(Self::Close),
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
            AARCH64_NANOSLEEP => Some(Self::Nanosleep),
            AARCH64_CLOCK_GETTIME => Some(Self::ClockGettime),
            AARCH64_CLOCK_GETRES => Some(Self::ClockGetres),
            AARCH64_CLOCK_NANOSLEEP => Some(Self::ClockNanosleep),
            AARCH64_GETTIMEOFDAY => Some(Self::Gettimeofday),
            AARCH64_BRK => Some(Self::Brk),
            AARCH64_MUNMAP => Some(Self::Munmap),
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
    /// Номер сигнала Linux.
    pub const fn signal(self) -> u8 {
        match self {
            Self::MemoryAccess | Self::Other => SIGSEGV,
            Self::UndefinedInstruction => SIGILL,
            Self::Breakpoint => SIGTRAP,
        }
    }

    /// Код выхода процесса, завершённого сигналом исключения.
    pub const fn exit_code(self) -> u8 {
        SIGNAL_EXIT_BASE + self.signal()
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn implemented_calls_follow_the_aarch64_numbers() {
        assert_eq!(Call::from_number(93), Some(Call::Exit));
        assert_eq!(Call::from_number(94), Some(Call::ExitGroup));
        assert_eq!(Call::from_number(96), Some(Call::SetTidAddress));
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
        assert_eq!(Call::from_number(169), Some(Call::Gettimeofday));
        assert_eq!(Call::from_number(214), Some(Call::Brk));
        assert_eq!(Call::from_number(215), Some(Call::Munmap));
        assert_eq!(Call::from_number(222), Some(Call::Mmap));
        assert_eq!(Call::from_number(226), Some(Call::Mprotect));
        assert_eq!(Call::from_number(278), Some(Call::Getrandom));
        assert_eq!(Call::from_number(56), Some(Call::Openat));
        assert_eq!(Call::from_number(62), Some(Call::Lseek));
        assert_eq!(Call::from_number(79), Some(Call::Newfstatat));
        assert_eq!(Call::from_number(80), Some(Call::Fstat));
        assert_eq!(Call::from_number(172), None);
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
        .map(Fault::exit_code);

        assert_eq!(codes, [139, 132, 133, 139]);
    }
}
