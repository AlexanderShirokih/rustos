/// Номер `errno` вызова без реализации.
pub const ENOSYS: u64 = 38;

const SIGILL: u8 = 4;
const SIGTRAP: u8 = 5;
const SIGSEGV: u8 = 11;

const SIGNAL_EXIT_BASE: u8 = 128;

const AARCH64_EXIT: u64 = 93;
const AARCH64_EXIT_GROUP: u64 = 94;
const AARCH64_SET_TID_ADDRESS: u64 = 96;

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
    Exit,
    ExitGroup,
    SetTidAddress,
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
            AARCH64_EXIT => Some(Self::Exit),
            AARCH64_EXIT_GROUP => Some(Self::ExitGroup),
            AARCH64_SET_TID_ADDRESS => Some(Self::SetTidAddress),
            _ => None,
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn implemented_calls_follow_the_aarch64_numbers() {
        assert_eq!(Call::from_number(93), Some(Call::Exit));
        assert_eq!(Call::from_number(94), Some(Call::ExitGroup));
        assert_eq!(Call::from_number(96), Some(Call::SetTidAddress));
        assert_eq!(Call::from_number(172), None);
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
