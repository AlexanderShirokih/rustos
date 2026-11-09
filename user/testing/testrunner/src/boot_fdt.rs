//! Boot FDT, который ядро выдаёт по сессии `Hardware`, в отображении только для чтения.

use fdt::devicetree::DeviceTree;
use kernel_objects::{MemoryRegion, ReadOnlyMapping};

pub(crate) struct BootFdt {
    mapping: ReadOnlyMapping,
    offset: usize,
}

impl BootFdt {
    pub(crate) fn map() -> Self {
        let fdt = crate::hardware_session()
            .client()
            .acquire_boot_fdt()
            .wait()
            .expect("boot fdt granted");

        Self {
            mapping: ReadOnlyMapping::new(MemoryRegion::from(fdt.region))
                .expect("boot fdt maps read-only"),
            offset: usize::try_from(fdt.offset).expect("fdt offset fits usize"),
        }
    }

    pub(crate) fn tree(&self) -> DeviceTree<'_> {
        self.mapping
            .as_bytes()
            .get(self.offset..)
            .and_then(|bytes| DeviceTree::from_bytes(bytes).ok())
            .expect("boot fdt parses")
    }
}
