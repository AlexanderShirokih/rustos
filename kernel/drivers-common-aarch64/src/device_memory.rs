//! Правило допуска диапазона устройства по описанию машины и разрядности физического адреса.

use alloc::{collections::BTreeSet, vec::Vec};

use fdt::{
    devicetree::DeviceTree,
    devicetreeext::{device_windows, is_window_admissible},
};
use io::MemoryRange;
use kernelspace::device_memory::{DeviceMemoryRule, RangeRefusal};
use memory::physical_address::{PageAlignedAddress, PhysicalAddress};

use crate::fdt_adapter::FdtNode;

/// [`DeviceMemoryRule`] по описанию машины.
///
/// Правило отказывает в диапазоне, конец которого выходит за разрядность физического адреса,
/// в диапазоне поверх RAM вне регионов `no-map` по [`is_window_admissible`] и в диапазоне,
/// который пересекает страницы окон узлов с драйвером ядра.
pub struct DescribedDeviceMemory<'a> {
    tree: &'a DeviceTree<'a>,
    kernel_pages: Vec<MemoryRange<PageAlignedAddress>>,
    address_end: Option<usize>,
}

impl<'a> DescribedDeviceMemory<'a> {
    /// Строит правило по описанию `tree` с корнем `root`. Узел, чей ключ входит в `claimed`
    /// (ядро подобрало под него драйвер при probe), и его поддерево закрывают целые страницы
    /// своих окон по [`device_windows`]. `address_bits` - разрядность физического адреса
    /// машины.
    #[must_use]
    pub fn new(
        tree: &'a DeviceTree<'a>,
        root: &FdtNode<'a>,
        claimed: &BTreeSet<usize>,
        address_bits: u32,
    ) -> Self {
        let kernel_pages = device_windows(root.inner(), |node| claimed.contains(&node.key()))
            .filter(|window| window.excluded)
            .filter_map(|window| MemoryRange::enclosing(&window.window.cast::<PhysicalAddress>()))
            .collect();

        Self {
            tree,
            kernel_pages,
            address_end: 1usize.checked_shl(address_bits),
        }
    }
}

impl DeviceMemoryRule for DescribedDeviceMemory<'_> {
    fn admit(&self, pages: &MemoryRange<PageAlignedAddress>) -> Result<(), RangeRefusal> {
        if self
            .address_end
            .is_some_and(|end| pages.end().as_usize() > end)
        {
            return Err(RangeRefusal::Invalid);
        }

        let kernel_owned = self
            .kernel_pages
            .iter()
            .any(|kernel| kernel.overlaps(pages));
        let window = pages.cast::<PhysicalAddress>().cast::<usize>();
        if kernel_owned || !is_window_admissible(self.tree, window) {
            return Err(RangeRefusal::Closed);
        }

        Ok(())
    }
}
