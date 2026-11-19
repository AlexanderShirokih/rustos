//! System Control Register (SCTLR).
//!
//! Управляет MMU, кэшами, проверками выравнивания и доступом EL0 к инструкциям кэша и ожидания.
//! Ядро пишет регистр целиком на входе CPU и при включении трансляции.

use core::arch::naked_asm;

use crate::{
    combine_bits,
    memory::regs::common::{EL1, ExceptionLevel},
    write_sysreg,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SctlrBit {
    Mmu,
    DCache,
    StackAlignment,
    UserStackAlignment,
    ICache,
    UserZeroBlock,
    UserCacheType,
    UserWaitForInterrupt,
    UserWaitForEvent,
    UserCacheMaintenance,
}

impl SctlrBit {
    pub(crate) const fn position(self) -> u32 {
        match self {
            SctlrBit::Mmu => 0,
            SctlrBit::DCache => 2,
            SctlrBit::StackAlignment => 3,
            SctlrBit::UserStackAlignment => 4,
            SctlrBit::ICache => 12,
            SctlrBit::UserZeroBlock => 14,
            SctlrBit::UserCacheType => 15,
            SctlrBit::UserWaitForInterrupt => 16,
            SctlrBit::UserWaitForEvent => 18,
            SctlrBit::UserCacheMaintenance => 26,
        }
    }

    const fn encode(self) -> u64 {
        1 << self.position()
    }
}

const RESERVED_ONE: u64 =
    1 << 7 | 1 << 8 | 1 << 11 | 1 << 20 | 1 << 22 | 1 << 23 | 1 << 28 | 1 << 29;

/// Тело голой процедуры, которое переходит на `on` при включённой трансляции адресов этого CPU
/// и на `off` при выключенной. Портит `x3`, остальные регистры и стек не трогает.
#[macro_export]
macro_rules! branch_by_translation {
    (on = $on:path, off = $off:path $(,)?) => {
        ::core::arch::naked_asm!(
            "mrs x3, sctlr_el1",
            "tbz x3, #{translation}, 2f",
            "b {on}",
            "2:",
            "b {off}",
            translation = const $crate::memory::regs::sctlr::SctlrBit::Mmu.position(),
            on = sym $on,
            off = sym $off,
        )
    };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SctlrBits(u64);

impl SctlrBits {
    const BEFORE_TRANSLATION: SctlrBits = SctlrBits(
        // Архитектура резервирует эти биты единицей на CPU без расширения, дающего биту
        // смысл. Ядро этими расширениями не пользуется и пишет единицу на любом CPU.
        RESERVED_ONE
            | combine_bits!(&[
                SctlrBit::StackAlignment,
                SctlrBit::UserStackAlignment,
                SctlrBit::UserZeroBlock,
                SctlrBit::UserCacheType,
                SctlrBit::UserWaitForInterrupt,
                SctlrBit::UserWaitForEvent,
                SctlrBit::UserCacheMaintenance,
            ]),
    );

    pub(crate) const WITH_TRANSLATION: SctlrBits = SctlrBits(
        Self::BEFORE_TRANSLATION.0
            | combine_bits!(&[SctlrBit::Mmu, SctlrBit::DCache, SctlrBit::ICache]),
    );

    #[cfg(feature = "kernel-tests")]
    pub(crate) const fn raw(self) -> u64 {
        self.0
    }
}

const _: () = assert!(
    SctlrBits::BEFORE_TRANSLATION.0 >> 32 == 0,
    "write_before_translation loads the value with two 16-bit moves"
);

#[unsafe(naked)]
pub(crate) unsafe extern "C" fn write_before_translation() {
    // Вход CPU вызывает процедуру инструкцией `bl` до появления стека. Процедура портит только
    // `x0` и `x30`.
    naked_asm!(
        "movz   x0, #{low}",
        "movk   x0, #{high}, lsl #16",
        "msr    sctlr_el1, x0",
        "isb",
        "ret",
        low = const SctlrBits::BEFORE_TRANSLATION.0 & 0xFFFF,
        high = const SctlrBits::BEFORE_TRANSLATION.0 >> 16,
    )
}

pub(crate) struct SystemControlRegister<EL: ExceptionLevel> {
    _phantom: core::marker::PhantomData<EL>,
}

impl SystemControlRegister<EL1> {
    #[cfg(feature = "kernel-tests")]
    pub(crate) fn read() -> SctlrBits {
        // SAFETY: Чтение SCTLR_EL1 допустимо на EL1 и не меняет состояние.
        SctlrBits(unsafe { crate::read_sysreg!(sctlr_el1) })
    }

    pub(crate) fn enable_translation() {
        // SAFETY: запись SCTLR_EL1 допустима на EL1. Значение включает трансляцию, и
        // `Mmu::enable` пишет его после таблиц, TCR_EL1 и MAIR_EL1.
        unsafe { write_sysreg!(sctlr_el1, SctlrBits::WITH_TRANSLATION.0) };
    }
}
