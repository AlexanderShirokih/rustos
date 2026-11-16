//! Флаги создания потока `clone`, операции `futex` и код прерывания ожидания.

/// Номер `errno` ожидания, прерванного сигналом.
pub const EINTR: u64 = 4;

/// Флаг `futex` для синхронизации внутри адресного пространства процесса.
pub const FUTEX_PRIVATE_FLAG: u64 = 128;

/// Флаг `futex` для срока по часам реального времени.
pub const FUTEX_CLOCK_REALTIME: u64 = 256;

const CLONE_VM: u64 = 0x0000_0100;
const CLONE_FS: u64 = 0x0000_0200;
const CLONE_FILES: u64 = 0x0000_0400;
const CLONE_SIGHAND: u64 = 0x0000_0800;
const CLONE_THREAD: u64 = 0x0001_0000;
const CLONE_SYSVSEM: u64 = 0x0004_0000;
const CLONE_SETTLS: u64 = 0x0008_0000;
const CLONE_PARENT_SETTID: u64 = 0x0010_0000;
const CLONE_CHILD_CLEARTID: u64 = 0x0020_0000;
const CLONE_DETACHED: u64 = 0x0040_0000;
const CLONE_CHILD_SETTID: u64 = 0x0100_0000;

const THREAD_REQUIRED_FLAGS: u64 = CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SIGHAND | CLONE_THREAD;
const THREAD_ALLOWED_FLAGS: u64 = THREAD_REQUIRED_FLAGS
    | CLONE_SYSVSEM
    | CLONE_SETTLS
    | CLONE_PARENT_SETTID
    | CLONE_CHILD_CLEARTID
    | CLONE_DETACHED
    | CLONE_CHILD_SETTID;

const FUTEX_CMD_MASK: u64 = !(FUTEX_PRIVATE_FLAG | FUTEX_CLOCK_REALTIME);

/// Разобранные флаги создания потока в `clone`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CloneFlags(u64);

/// Операция `futex`, которую исполняет обработчик.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FutexOperation {
    Wait,
    WaitBitset { realtime: bool },
    Wake,
    WakeBitset,
    Requeue,
    CmpRequeue,
}

impl CloneFlags {
    /// Разбирает флаги потока из аргумента `clone`. `None` означает отсутствие любого из
    /// обязательных флагов потока либо неизвестный бит.
    pub const fn from_bits(bits: u64) -> Option<Self> {
        if bits & THREAD_REQUIRED_FLAGS != THREAD_REQUIRED_FLAGS {
            return None;
        }
        if bits & !THREAD_ALLOWED_FLAGS != 0 {
            return None;
        }

        Some(Self(bits))
    }

    pub const fn set_tls(self) -> bool {
        self.0 & CLONE_SETTLS != 0
    }

    pub const fn parent_set_tid(self) -> bool {
        self.0 & CLONE_PARENT_SETTID != 0
    }

    pub const fn child_set_tid(self) -> bool {
        self.0 & CLONE_CHILD_SETTID != 0
    }

    pub const fn child_clear_tid(self) -> bool {
        self.0 & CLONE_CHILD_CLEARTID != 0
    }
}

impl FutexOperation {
    /// Разбирает операцию и флаги из младших 32 бит аргумента `futex`. `None` означает
    /// операцию или комбинацию флагов без реализации.
    pub const fn decode(raw: u64) -> Option<Self> {
        let word = raw & (u32::MAX as u64);
        let realtime = word & FUTEX_CLOCK_REALTIME != 0;
        match word & FUTEX_CMD_MASK {
            0 if !realtime => Some(Self::Wait),
            1 if !realtime => Some(Self::Wake),
            3 if !realtime => Some(Self::Requeue),
            4 if !realtime => Some(Self::CmpRequeue),
            9 => Some(Self::WaitBitset { realtime }),
            10 if !realtime => Some(Self::WakeBitset),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MUSL_THREAD_FLAGS: u64 = CLONE_VM
        | CLONE_FS
        | CLONE_FILES
        | CLONE_SIGHAND
        | CLONE_THREAD
        | CLONE_SYSVSEM
        | CLONE_SETTLS
        | CLONE_PARENT_SETTID
        | CLONE_CHILD_CLEARTID
        | CLONE_DETACHED;

    #[test]
    fn musl_thread_flags_are_accepted_and_non_thread_sets_are_refused() {
        let musl = CloneFlags::from_bits(MUSL_THREAD_FLAGS).unwrap();
        assert!(musl.set_tls() && musl.parent_set_tid() && musl.child_clear_tid());
        assert!(!musl.child_set_tid());

        let child_set = CloneFlags::from_bits(THREAD_REQUIRED_FLAGS | CLONE_CHILD_SETTID).unwrap();
        assert!(child_set.child_set_tid());
        assert!(
            !child_set.set_tls() && !child_set.parent_set_tid() && !child_set.child_clear_tid()
        );
        // `fork` вызывает `clone(SIGCHLD, 0)`.
        assert_eq!(CloneFlags::from_bits(0x11), None);
        assert_eq!(
            CloneFlags::from_bits(MUSL_THREAD_FLAGS & !CLONE_THREAD),
            None
        );
        assert_eq!(CloneFlags::from_bits(THREAD_REQUIRED_FLAGS | 0x11), None);
    }

    #[test]
    fn futex_operations_ignore_private_flag_and_reject_pi_and_wake_op() {
        for private in [0, FUTEX_PRIVATE_FLAG] {
            assert_eq!(FutexOperation::decode(private), Some(FutexOperation::Wait));
            assert_eq!(
                FutexOperation::decode(0x1 | private),
                Some(FutexOperation::Wake)
            );
            assert_eq!(
                FutexOperation::decode(0x3 | private),
                Some(FutexOperation::Requeue)
            );
            assert_eq!(
                FutexOperation::decode(0x4 | private),
                Some(FutexOperation::CmpRequeue)
            );
            assert_eq!(
                FutexOperation::decode(0x9 | private),
                Some(FutexOperation::WaitBitset { realtime: false })
            );
            assert_eq!(
                FutexOperation::decode(0x9 | private | FUTEX_CLOCK_REALTIME),
                Some(FutexOperation::WaitBitset { realtime: true })
            );
            assert_eq!(
                FutexOperation::decode(0xa | private),
                Some(FutexOperation::WakeBitset)
            );
        }

        assert_eq!(FutexOperation::decode(FUTEX_CLOCK_REALTIME), None);
        for unsupported in [2, 5, 6, 7, 8, 11, 12, 99] {
            assert_eq!(FutexOperation::decode(unsupported), None);
            assert_eq!(
                FutexOperation::decode(unsupported | FUTEX_PRIVATE_FLAG),
                None
            );
        }
    }
}
