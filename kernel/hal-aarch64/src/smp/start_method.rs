//! Исполнение команды старта вторичного CPU.
//!
//! Разбор device tree лежит в `hal_common::smp`. Здесь - вызов `CPU_ON` и
//! освобождение CPU, ждущего на spin-table.

use core::num::NonZeroUsize;

use hal_common::{
    cpu::CpuAffinity,
    smp::{PsciFailure, StartMethod},
};
use io::MemoryRange;
use memory::virtual_address::VirtualAddress;

use crate::{
    consts::HIGHER_HALF_BASE,
    memory::regs::{common::EL1, dcache::DataCache, translate::AddressTranslation},
    psci::{PsciCall, psci_call},
};

const SLOT_BYTES: NonZeroUsize = NonZeroUsize::new(size_of::<u64>()).unwrap();

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum StartError {
    MethodUnknown,
    PsciRejected(PsciFailure),
    PsciMalformed(u64),
    ReleaseAddressUnmapped(usize),
    NotReady,
}

impl StartError {
    pub(crate) fn leaves_slot_claimed(&self) -> bool {
        match self {
            // Команда старта не отдавалась: слот свободен.
            StartError::MethodUnknown | StartError::ReleaseAddressUnmapped(_) => false,
            // Разбор ответа PSCI: часть кодов оставляет CPU нетронутым.
            StartError::PsciRejected(status) => status.may_have_started(),
            // Ответ не разобран, или CPU не отвечает. Судить об итоге не по чему.
            StartError::PsciMalformed(_) | StartError::NotReady => true,
        }
    }
}

impl core::fmt::Display for StartError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            StartError::MethodUnknown => {
                f.write_str("device tree declares no way to start the CPU")
            }
            StartError::PsciRejected(status) => {
                write!(f, "PSCI CPU_ON rejected the call: {status}")
            }
            StartError::PsciMalformed(value) => {
                write!(
                    f,
                    "PSCI CPU_ON returned a value outside the code range: {value:#x}"
                )
            }
            StartError::ReleaseAddressUnmapped(address) => {
                write!(
                    f,
                    "the release address {address:#x} is not mapped for writing"
                )
            }
            StartError::NotReady => f.write_str("the CPU did not report readiness in time"),
        }
    }
}

// SAFETY: `entry_point` - физический адрес исполняемого кода, а сам CPU не исполняет код ядра в
// момент вызова.
pub(crate) unsafe fn start(
    method: StartMethod,
    affinity: CpuAffinity,
    entry_point: usize,
) -> Result<(), StartError> {
    match method {
        StartMethod::Psci { conduit, cpu_on } => {
            // SAFETY: контракт функции: `entry_point` - физический адрес точки
            // входа, а целевой CPU не исполняет код ядра.
            let result = unsafe {
                psci_call(
                    conduit,
                    PsciCall::CpuOn {
                        function: cpu_on,
                        target: affinity,
                        entry_point: entry_point as u64,
                    },
                )
            };

            match i32::try_from(result.cast_signed()) {
                Ok(code) => PsciFailure::from_code(code).map_err(StartError::PsciRejected),
                Err(_) => Err(StartError::PsciMalformed(result)),
            }
        }
        StartMethod::SpinTable { release_address } => {
            // SAFETY: контракт функции; адрес освобождения объявлен узлом CPU,
            // а его отображение проверяется внутри.
            unsafe { release_spin_table(release_address, entry_point) }
        }
    }
}

// SAFETY: `release_address` - физический адрес, объявленный узлом CPU.
unsafe fn release_spin_table(release_address: usize, entry_point: usize) -> Result<(), StartError> {
    // Адрес приходит из device tree, а линейное отображение покрывает только
    // память, описанную им же. Проверка исключает запись по неотображённому
    // адресу; принадлежность адреса именно spin-table она не устанавливает.
    let Some(slot_bytes) = release_address
        .checked_add(HIGHER_HALF_BASE)
        .and_then(|slot| MemoryRange::new(VirtualAddress::new(slot), SLOT_BYTES))
    else {
        return Err(StartError::ReleaseAddressUnmapped(release_address));
    };
    let slot = slot_bytes.start().as_usize();
    if !AddressTranslation::<EL1>::is_writable(slot) {
        return Err(StartError::ReleaseAddressUnmapped(release_address));
    }

    let slot = slot as *mut u64;

    // SAFETY: проверка выше подтвердила, что адрес транслируется на запись.
    // Ждущий CPU читает слот мимо кэша, и строка вытесняется следом.
    unsafe { slot.write_volatile(entry_point as u64) };

    DataCache::<EL1>::clean_range_to_coherency(&slot_bytes);

    // SAFETY: `sev` будит CPU, ждущие на `wfe`, и не имеет других эффектов.
    unsafe { core::arch::asm!("sev", options(nomem, nostack, preserves_flags)) };

    Ok(())
}
