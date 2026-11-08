//! Платформенная проверка классификации источника исключения по SPSR и `SPSR` возврата из
//! обработчика исключений потока.

use crate::exception::{esr::Esr, spsr::Spsr};

#[test_harness::test]
fn exception_origin_classifies_el0_and_el1_modes() {
    const AARCH64_EL0T: u64 = 0b0000;
    const AARCH64_EL1T: u64 = 0b0100;
    const AARCH64_EL1H: u64 = 0b0101;
    const AARCH32_USER: u64 = 0b1_0000;
    const SPSR_FLAGS: u64 = 0xF000_03C0;

    test_harness::check!(Spsr::from_raw(AARCH64_EL0T).originates_from_el0());
    test_harness::check!(Spsr::from_raw(AARCH64_EL0T | SPSR_FLAGS).originates_from_el0());
    test_harness::check!(Spsr::from_raw(AARCH32_USER).originates_from_el0());
    test_harness::check!(!Spsr::from_raw(AARCH64_EL1T).originates_from_el0());
    test_harness::check!(!Spsr::from_raw(AARCH64_EL1H).originates_from_el0());
}

#[test_harness::test]
fn handler_return_keeps_only_condition_flags() {
    const AARCH64_EL1H: u64 = 0b0101;
    const AARCH32_USER: u64 = 0b1_0000;
    const DAIF: u64 = 0x3C0;
    const Z_FLAG: u64 = 1 << 30;
    const NZCV: u64 = 0xF000_0000;

    let spsr = Spsr::el0t_with_flags(AARCH64_EL1H | DAIF | Z_FLAG);
    test_harness::check_eq!(spsr.raw(), Z_FLAG);
    test_harness::check!(spsr.originates_from_el0());
    test_harness::check_eq!(Spsr::el0t_with_flags(AARCH32_USER | NZCV).raw(), NZCV);
}

#[test_harness::test]
fn fault_address_is_valid_only_for_faults_that_report_it() {
    const DATA_ABORT: u64 = 0x24 << 26;
    const FNV: u64 = 1 << 10;
    const PC_ALIGNMENT: u64 = 0x22 << 26;
    const SVC: u64 = 0x15 << 26;
    const BRK: u64 = 0x3C << 26;

    test_harness::check!(Esr::from_raw(DATA_ABORT).fault_address_valid());
    test_harness::check!(Esr::from_raw(PC_ALIGNMENT).fault_address_valid());
    test_harness::check!(!Esr::from_raw(DATA_ABORT | FNV).fault_address_valid());
    test_harness::check!(!Esr::from_raw(SVC).fault_address_valid());
    test_harness::check!(!Esr::from_raw(BRK).fault_address_valid());
}
