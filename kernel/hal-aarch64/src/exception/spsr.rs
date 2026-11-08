//! `SPSR_EL1` сохранённого контекста исключения.

use core::fmt;

const MODE_MASK: u64 = 0xF;
const NZCV_MASK: u64 = 0xF000_0000;

#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Spsr(u64);

impl Spsr {
    pub(crate) const EL0T: Self = Self(0);

    pub(crate) const fn el0t_with_flags(pstate: u64) -> Self {
        Self(pstate & NZCV_MASK)
    }

    #[cfg(feature = "kernel-tests")]
    pub(crate) const fn from_raw(raw: u64) -> Self {
        Self(raw)
    }

    pub(crate) const fn raw(self) -> u64 {
        self.0
    }

    pub(crate) const fn originates_from_el0(self) -> bool {
        self.0 & MODE_MASK == 0
    }
}

impl fmt::LowerHex for Spsr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::LowerHex::fmt(&self.0, f)
    }
}
