//! Описание загрузочной информации, передаваемой от загрузчика к ядру.

use fdt::devicetree::DeviceTree;
use io::MemoryRange;
use memory::physical_address::PhysicalAddress;

use crate::scanner::find_initrd_payload;

/// Информация, переданная загрузчиком при старте.
#[non_exhaustive]
pub struct BootInfo {
    /// Описание аппаратного обеспечения.
    pub hw_description: HwDescription,
    /// Optional userland blob, переданный загрузчиком в физической памяти.
    pub userland_blob: Option<MemoryRange<PhysicalAddress>>,
}

impl BootInfo {
    /// Собирает `BootInfo` из FDT, переданного загрузчиком.
    pub fn from_fdt(phys: PhysicalAddress) -> Self {
        let userland_blob = DeviceTree::from_ptr(phys.as_usize())
            .ok()
            .and_then(|tree| find_initrd_payload(&tree));

        Self::new_fdt_with_payload(phys, userland_blob)
    }

    /// Создать `BootInfo` с FDT-описанием по физическому адресу `phys`.
    pub const fn new_fdt(phys: PhysicalAddress) -> Self {
        Self::new_fdt_with_payload(phys, None)
    }

    /// Создать `BootInfo` с FDT и optional userland blob.
    pub const fn new_fdt_with_payload(
        phys: PhysicalAddress,
        userland_blob: Option<MemoryRange<PhysicalAddress>>,
    ) -> Self {
        Self {
            hw_description: HwDescription::Fdt(FdtBlob { phys }),
            userland_blob,
        }
    }
}

/// Источник описания аппаратного обеспечения.
#[non_exhaustive]
pub enum HwDescription {
    /// Device Tree Blob по физическому адресу.
    Fdt(FdtBlob),
    /// ACPI-таблицы (не реализовано).
    Acpi(AcpiTables),
}

/// Физический адрес FDT-блоба.
pub struct FdtBlob {
    pub phys: PhysicalAddress,
}

/// ACPI-таблицы (зарезервировано для будущего использования).
pub struct AcpiTables {
    _private: (),
}

#[cfg(test)]
mod tests {
    use core::num::NonZeroUsize;

    use io::MemoryRange;
    use memory::physical_address::PhysicalAddress;

    use super::{BootInfo, HwDescription};

    #[test]
    fn new_fdt_builds_expected_variant() {
        let phys = PhysicalAddress::new(0x4000_0000);
        let info = BootInfo::new_fdt(phys);
        let HwDescription::Fdt(blob) = info.hw_description else {
            panic!("expected Fdt variant");
        };
        assert_eq!(blob.phys.as_usize(), 0x4000_0000);
        assert!(info.userland_blob.is_none());
    }

    #[test]
    fn new_fdt_with_payload_preserves_userland_blob() {
        let phys = PhysicalAddress::new(0x4000_0000);
        let payload = MemoryRange::new(
            PhysicalAddress::new(0x4800_0000),
            NonZeroUsize::new(0x20_0000).unwrap(),
        )
        .unwrap();
        let info = BootInfo::new_fdt_with_payload(phys, Some(payload));

        assert_eq!(info.userland_blob, Some(payload));
    }

    #[test]
    fn from_fdt_extracts_runtime_initrd_range() {
        let dtb = fdt_test::build(&fdt_test::tree! {
            chosen {
                "linux,initrd-start" = <0 0x4800_0000>;
                "linux,initrd-end" = <0 0x4820_0000>;
            };
        });
        let info = BootInfo::from_fdt(PhysicalAddress::new(dtb.as_ptr() as usize));

        let HwDescription::Fdt(blob) = info.hw_description else {
            panic!("expected Fdt variant");
        };
        assert_eq!(blob.phys.as_usize(), dtb.as_ptr() as usize);

        let payload = info.userland_blob.expect("expected initrd payload");
        assert_eq!(payload.start().as_usize(), 0x4800_0000);
        assert_eq!(payload.size().get(), 0x20_0000);
    }
}
