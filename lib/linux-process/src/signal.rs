//! Номера и наборы сигналов Linux, действия, альтернативный стек и коды источника `siginfo`.

use core::num::NonZeroU8;

/// Номер `errno` при обращении к отсутствующему процессу или потоку.
pub const ESRCH: u64 = 3;

/// Наименьший размер альтернативного стека в UAPI ядра Linux на AArch64 (`MINSIGSTKSZ`).
pub const MINSIGSTKSZ: u64 = 5120;

/// Флаг действия `SA_ONSTACK`.
pub const SA_ONSTACK: u64 = 0x0800_0000;

/// Флаг действия `SA_NODEFER`.
pub const SA_NODEFER: u64 = 0x4000_0000;

/// Флаг действия `SA_RESETHAND`.
pub const SA_RESETHAND: u64 = 0x8000_0000;

/// Код источника сигнала от `kill` (`SI_USER`).
pub const SI_USER: i32 = 0;

/// Код источника сигнала от `tkill` и `tgkill` (`SI_TKILL`).
pub const SI_TKILL: i32 = -6;

/// Код `SIGSEGV` для адреса вне отображений гостя (`SEGV_MAPERR`).
pub const SEGV_MAPERR: i32 = 1;

/// Код `SIGSEGV` для нарушения прав отображения (`SEGV_ACCERR`).
pub const SEGV_ACCERR: i32 = 2;

/// Код `SIGILL` для неизвестной инструкции (`ILL_ILLOPC`).
pub const ILL_ILLOPC: i32 = 1;

/// Код `SIGTRAP` для инструкции точки останова (`TRAP_BRKPT`).
pub const TRAP_BRKPT: i32 = 1;

/// Код `SI_KERNEL` для прочих синхронных исключений.
pub const SI_KERNEL: i32 = 128;

const SIGNAL_EXIT_BASE: u8 = 128;
const SIGNAL_COUNT: u64 = 64;
const UNBLOCKABLE_BITS: u64 = (1 << 8) | (1 << 18);

const SIG_DFL: u64 = 0;
const SIG_IGN: u64 = 1;

const SS_ONSTACK: i32 = 1;
const SS_DISABLE: i32 = 2;

/// Номер сигнала от 1 до 64.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Signal(NonZeroU8);

/// Набор сигналов в раскладке `sigset_t` ядра Linux.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SignalSet(u64);

/// Обработка сигнала.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Disposition {
    #[default]
    Default,
    Ignore,
    Handler(u64),
}

/// Действие сигнала в раскладке `struct k_sigaction` AArch64.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Action {
    pub disposition: Disposition,
    pub flags: u64,
    pub restorer: u64,
    pub mask: SignalSet,
}

/// Действие сигнала без обработчика.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DefaultAction {
    Terminate,
    Discard,
}

/// Способ смены маски в `rt_sigprocmask`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaskHow {
    Block,
    Unblock,
    Set,
}

/// Альтернативный стек сигналов потока.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AltStack {
    pub base: u64,
    pub size: u64,
    pub disabled: bool,
}

/// Отказ разбора `stack_t` в `sigaltstack`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AltStackError {
    /// Неизвестный флаг в `ss_flags`.
    Flags,
    /// Размер активного стека меньше [`MINSIGSTKSZ`].
    TooSmall,
}

/// Сведения `siginfo_t` для кадра сигнала.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SignalInfo {
    pub signal: Signal,
    pub code: i32,
    pub detail: InfoDetail,
}

/// Адрес ошибки либо отправитель в `siginfo_t`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InfoDetail {
    Sender { pid: i32 },
    Address(u64),
}

const fn nonzero_signal(number: u8) -> Signal {
    let Some(nonzero) = NonZeroU8::new(number) else {
        unreachable!()
    };
    Signal(nonzero)
}

impl Signal {
    pub const SIGILL: Self = nonzero_signal(4);
    pub const SIGTRAP: Self = nonzero_signal(5);
    pub const SIGKILL: Self = nonzero_signal(9);
    pub const SIGSEGV: Self = nonzero_signal(11);
    pub const SIGSTOP: Self = nonzero_signal(19);

    /// Сигнал по номеру от 1 до 64.
    #[allow(clippy::cast_possible_truncation)]
    pub const fn from_number(number: u64) -> Option<Self> {
        if number == 0 || number > SIGNAL_COUNT {
            return None;
        }
        match NonZeroU8::new(number as u8) {
            Some(nonzero) => Some(Self(nonzero)),
            None => None,
        }
    }

    /// Номер сигнала от 1 до 64.
    pub const fn number(self) -> u8 {
        self.0.get()
    }

    /// Индекс сигнала от 0 до 63.
    pub const fn index(self) -> usize {
        (self.0.get() - 1) as usize
    }

    /// Код выхода процесса, завершённого этим сигналом (`128 + номер`).
    pub const fn exit_code(self) -> u8 {
        SIGNAL_EXIT_BASE + self.0.get()
    }

    /// `SIGKILL` и `SIGSTOP` не блокируются и не меняют действие.
    pub const fn is_unblockable(self) -> bool {
        matches!(self.0.get(), 9 | 19)
    }

    /// Действие по умолчанию.
    pub const fn default_action(self) -> DefaultAction {
        match self.0.get() {
            17 | 18 | 23 | 28 => DefaultAction::Discard,
            _ => DefaultAction::Terminate,
        }
    }
}

impl SignalSet {
    pub const BYTES: usize = 8;
    pub const EMPTY: Self = Self(0);

    pub const fn from_bits(bits: u64) -> Self {
        Self(bits)
    }

    pub const fn bits(self) -> u64 {
        self.0
    }

    pub const fn decode(bytes: &[u8; Self::BYTES]) -> Self {
        Self(u64::from_le_bytes(*bytes))
    }

    pub const fn encode(self) -> [u8; Self::BYTES] {
        self.0.to_le_bytes()
    }

    pub const fn contains(self, signal: Signal) -> bool {
        self.0 & (1_u64 << (signal.number() - 1)) != 0
    }

    pub const fn insert(&mut self, signal: Signal) {
        self.0 |= 1_u64 << (signal.number() - 1);
    }

    pub const fn remove(&mut self, signal: Signal) {
        self.0 &= !(1_u64 << (signal.number() - 1));
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub const fn without(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }

    /// Снимает `SIGKILL` и `SIGSTOP`.
    pub const fn blockable(self) -> Self {
        Self(self.0 & !UNBLOCKABLE_BITS)
    }

    /// Младший сигнал набора.
    pub fn lowest(self) -> Option<Signal> {
        Signal::from_number(u64::from(self.0.trailing_zeros()) + 1)
    }
}

impl Action {
    pub const BYTES: usize = 32;

    pub fn decode(bytes: &[u8; Self::BYTES]) -> Self {
        let (words, _) = bytes.as_chunks::<8>();
        let &[handler, flags, restorer, mask] = words else {
            return Self::default();
        };
        let [handler, flags, restorer, mask] =
            [handler, flags, restorer, mask].map(u64::from_le_bytes);
        let disposition = match handler {
            SIG_DFL => Disposition::Default,
            SIG_IGN => Disposition::Ignore,
            address => Disposition::Handler(address),
        };
        Self {
            disposition,
            flags,
            restorer,
            mask: SignalSet::from_bits(mask).blockable(),
        }
    }

    pub fn encode(&self) -> [u8; Self::BYTES] {
        let handler = match self.disposition {
            Disposition::Default => SIG_DFL,
            Disposition::Ignore => SIG_IGN,
            Disposition::Handler(address) => address,
        };
        let mut bytes = [0; Self::BYTES];
        let (words, _) = bytes.as_chunks_mut::<8>();
        for (slot, value) in
            words
                .iter_mut()
                .zip([handler, self.flags, self.restorer, self.mask.bits()])
        {
            *slot = value.to_le_bytes();
        }
        bytes
    }
}

impl MaskHow {
    pub fn from_raw(how: u64) -> Option<Self> {
        match how & u64::from(u32::MAX) {
            0 => Some(Self::Block),
            1 => Some(Self::Unblock),
            2 => Some(Self::Set),
            _ => None,
        }
    }
}

impl Default for AltStack {
    fn default() -> Self {
        Self::DISABLED
    }
}

impl AltStack {
    pub const BYTES: usize = 24;
    pub const DISABLED: Self = Self {
        base: 0,
        size: 0,
        disabled: true,
    };

    /// Лежит ли указатель стека внутри активного альтернативного стека (`base < sp <= top`).
    pub const fn contains(self, sp: u64) -> bool {
        if self.disabled || sp <= self.base {
            return false;
        }
        sp - self.base <= self.size
    }

    /// Вершина активного альтернативного стека.
    pub const fn top(self) -> Option<u64> {
        if self.disabled {
            None
        } else {
            self.base.checked_add(self.size)
        }
    }

    /// Разбор `stack_t` в `sigaltstack`. Флаг `SS_ONSTACK` во входных битах игнорируется,
    /// прочие неизвестные флаги дают [`AltStackError::Flags`].
    pub fn decode(bytes: &[u8; Self::BYTES]) -> Result<Self, AltStackError> {
        let (words, _) = bytes.as_chunks::<8>();
        let &[base, flags_word, size] = words else {
            return Err(AltStackError::Flags);
        };
        let [base, flags_word, size] = [base, flags_word, size].map(u64::from_le_bytes);
        #[allow(clippy::cast_possible_truncation)]
        let flags = (flags_word as u32).cast_signed() & !SS_ONSTACK;
        if flags & !SS_DISABLE != 0 {
            return Err(AltStackError::Flags);
        }
        if flags & SS_DISABLE != 0 {
            return Ok(Self::DISABLED);
        }
        if size < MINSIGSTKSZ {
            return Err(AltStackError::TooSmall);
        }
        Ok(Self {
            base,
            size,
            disabled: false,
        })
    }

    pub fn encode(self, on_stack: bool) -> [u8; Self::BYTES] {
        let mut flags = if self.disabled { SS_DISABLE } else { 0 };
        if on_stack {
            flags |= SS_ONSTACK;
        }
        let flags_word = u64::from(flags.cast_unsigned());
        let mut bytes = [0; Self::BYTES];
        let (words, _) = bytes.as_chunks_mut::<8>();
        for (slot, value) in words.iter_mut().zip([self.base, flags_word, self.size]) {
            *slot = value.to_le_bytes();
        }
        bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signal_numbers_masks_and_default_actions() {
        assert_eq!(Signal::from_number(0), None);
        assert_eq!(Signal::from_number(65), None);
        assert_eq!(Signal::from_number(1).map(Signal::number), Some(1));
        assert_eq!(Signal::from_number(64).map(Signal::number), Some(64));

        let usr1 = Signal::from_number(10).unwrap();
        let usr2 = Signal::from_number(12).unwrap();
        assert!(Signal::SIGKILL.is_unblockable() && Signal::SIGSTOP.is_unblockable());
        assert!(!usr1.is_unblockable() && usr1.index() == 9);

        assert_eq!(
            Signal::from_number(17).unwrap().default_action(),
            DefaultAction::Discard
        );
        assert_eq!(
            Signal::from_number(18).unwrap().default_action(),
            DefaultAction::Discard
        );
        let tstp = Signal::from_number(20).unwrap();
        assert_eq!(tstp.default_action(), DefaultAction::Terminate);
        assert_eq!(usr1.default_action(), DefaultAction::Terminate);
        assert_eq!(tstp.exit_code(), 148);

        assert_eq!(SignalSet::EMPTY.lowest(), None);
        let mut set = SignalSet::EMPTY;
        set.insert(Signal::SIGKILL);
        set.insert(Signal::SIGSTOP);
        set.insert(usr2);
        set.insert(usr1);
        let masked = set.blockable();
        assert!(!masked.contains(Signal::SIGKILL) && !masked.contains(Signal::SIGSTOP));
        assert_eq!(masked.lowest(), Some(usr1));

        let mut single = SignalSet::EMPTY;
        single.insert(usr1);
        assert_eq!(masked.union(single).without(single).lowest(), Some(usr2));
        set.remove(usr1);
        assert!(!set.contains(usr1));
    }

    #[test]
    fn action_and_altstack_round_trip_and_validation() {
        let mut mask = SignalSet::EMPTY;
        mask.insert(Signal::from_number(10).unwrap());
        mask.insert(Signal::from_number(64).unwrap());
        for action in [
            Action::default(),
            Action {
                disposition: Disposition::Ignore,
                flags: 0x0400_0000,
                restorer: 0x4000_1000,
                mask,
            },
            Action {
                disposition: Disposition::Handler(0x5500_2000),
                flags: SA_ONSTACK | SA_NODEFER | SA_RESETHAND,
                restorer: 0x5500_3000,
                mask,
            },
        ] {
            assert_eq!(Action::decode(&action.encode()), action);
        }

        let mut raw = [0_u8; AltStack::BYTES];
        raw[..8].copy_from_slice(&0x7000_0000_u64.to_le_bytes());
        raw[16..24].copy_from_slice(&(MINSIGSTKSZ - 1).to_le_bytes());
        assert_eq!(AltStack::decode(&raw), Err(AltStackError::TooSmall));

        raw[8..12].copy_from_slice(&0x40_i32.to_le_bytes());
        raw[16..24].copy_from_slice(&MINSIGSTKSZ.to_le_bytes());
        assert_eq!(AltStack::decode(&raw), Err(AltStackError::Flags));

        raw[8..12].copy_from_slice(&0_i32.to_le_bytes());
        let stack = AltStack::decode(&raw).unwrap();
        assert!(!stack.contains(0x7000_0000));
        assert!(stack.contains(0x7000_0001));
        assert!(stack.contains(0x7000_0000 + MINSIGSTKSZ));
        assert!(!stack.contains(0x7000_0000 + MINSIGSTKSZ + 1));
        assert_eq!(stack.top(), Some(0x7000_0000 + MINSIGSTKSZ));
        assert_eq!(AltStack::DISABLED.top(), None);

        let on_bytes = stack.encode(true);
        assert_eq!(AltStack::decode(&on_bytes), Ok(stack));
        assert_eq!(
            i32::from_le_bytes(on_bytes[8..12].try_into().unwrap()),
            SS_ONSTACK
        );
        assert_eq!(
            AltStack::decode(&AltStack::DISABLED.encode(false)),
            Ok(AltStack::DISABLED)
        );
        assert_eq!(
            [0, 1, 2, 3].map(MaskHow::from_raw),
            [
                Some(MaskHow::Block),
                Some(MaskHow::Unblock),
                Some(MaskHow::Set),
                None,
            ]
        );
    }
}
