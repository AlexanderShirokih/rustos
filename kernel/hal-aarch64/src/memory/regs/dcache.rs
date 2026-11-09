//! Кэш данных: обслуживание диапазонов по адресу.

use core::arch::asm;

use io::{Address, MemoryRange};
use memory::{physical_address::PhysicalAddress, virtual_address::VirtualAddress};

use crate::memory::regs::common::{EL1, ExceptionLevel};

pub(crate) struct DataCache<EL: ExceptionLevel> {
    _phantom: core::marker::PhantomData<EL>,
}

impl DataCache<EL1> {
    // SAFETY: MMU выключен, и адрес операнда `dc` равен физическому. Диапазон принадлежит ядру, и
    // содержимое его грязных строк отбрасывать допустимо.
    pub(crate) unsafe fn invalidate_range_to_coherency<A: Address + Into<PhysicalAddress>>(
        range: &MemoryRange<A>,
    ) {
        let start = range.start().into().as_usize();
        let end = range.end().into().as_usize();
        let line = Self::line_size();
        let mut address = start & !(line - 1);

        while address < end {
            // SAFETY: `dc ivac` принимает один регистровый операнд с адресом,
            // не модифицирует регистры и разрешена на EL1.
            unsafe { asm!("dc ivac, {}", in(reg) address, options(nostack, preserves_flags)) };
            address += line;
        }

        // SAFETY: `dsb sy` - общесистемный барьер без операндов, дожидается
        // завершения обслуживания кэша.
        unsafe { asm!("dsb sy", options(nostack, preserves_flags)) };
    }

    pub(crate) fn clean_range_to_coherency<A: Address + Into<VirtualAddress>>(
        range: &MemoryRange<A>,
    ) {
        let start = range.start().into().as_usize();
        let end = range.end().into().as_usize();
        let line = Self::line_size();
        let mut address = start & !(line - 1);

        while address < end {
            // SAFETY: `dc cvac` принимает один регистровый операнд с адресом,
            // не модифицирует регистры и разрешена на EL1.
            unsafe { asm!("dc cvac, {}", in(reg) address, options(nostack, preserves_flags)) };
            address += line;
        }

        // SAFETY: `dsb sy` - общесистемный барьер без операндов, дожидается
        // завершения обслуживания кэша.
        unsafe { asm!("dsb sy", options(nostack, preserves_flags)) };
    }

    fn line_size() -> usize {
        let ctr: u64;
        // SAFETY: CTR_EL0 читается на EL1 без побочных эффектов.
        unsafe { asm!("mrs {}, ctr_el0", out(reg) ctr, options(nomem, nostack)) };

        // CTR_EL0.DminLine [19:16] - двоичный логарифм числа 4-байтовых слов
        // в строке.
        4usize << ((ctr >> 16) & 0xF)
    }
}
