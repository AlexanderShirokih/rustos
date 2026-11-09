//! Сверка узла FDT со списком строк совместимости и доступ к его MMIO-окнам из probe-функции.

use alloc::vec::Vec;

use drivers_common::probe::{ProbeContext, ProbeError};
use fdt::{
    devicetree::Node,
    devicetreeext::{NodeExt, PropExt, translate_window},
};
use io::MemoryRange;
use memory::physical_address::PhysicalAddress;

use crate::fdt_adapter::FdtNode;

pub type FdtProbeContext<'a> = ProbeContext<FdtNode<'a>>;

/// Добавляет `ProbeContext`-у чтение `reg`-записи узла в адресном пространстве корня.
pub trait ProbeContextExt {
    /// Запись `reg_index` свойства `reg` узла, переведённая через `ranges` шин на пути к корню.
    /// `None`, если у узла нет такой записи, её размер нулевой либо адрес не транслируется.
    fn get_address(&self, reg_index: usize) -> Option<MemoryRange<usize>>;

    /// MMIO-окно записи `reg_index`. `None` и для окна с нулевой базой.
    fn get_mmio_address(&self, reg_index: usize) -> Option<MemoryRange<PhysicalAddress>> {
        self.get_address(reg_index)
            .filter(|window| window.start() != 0)
            .map(MemoryRange::cast)
    }
}

impl ProbeContextExt for FdtProbeContext<'_> {
    fn get_address(&self, reg_index: usize) -> Option<MemoryRange<usize>> {
        let (node, buses) = self.hierarchy().split_last()?;
        let path: Vec<Node<'_>> = buses.iter().map(FdtNode::inner).collect();
        let cells = path.last()?.cells_size().unwrap_or_default();
        let window = node.inner().prop("reg")?.try_as_reg(cells, reg_index)?;

        translate_window(&path, window)
    }
}

/// Проверяет, содержит ли узел хотя бы одну из указанных строк совместимости.
pub fn is_compatible(node: &FdtNode, candidates: &[&str]) -> bool {
    node.inner()
        .prop("compatible")
        .and_then(PropExt::into_string_list_iter)
        .is_some_and(|mut compatible| compatible.any(|string| candidates.contains(&string)))
}

/// Возвращает ошибку, если узел не содержит ни одной из указанных строк совместимости.
pub fn require_compatible(node: &FdtNode, candidates: &[&str]) -> Result<(), ProbeError> {
    if is_compatible(node, candidates) {
        Ok(())
    } else {
        Err(ProbeError::Unsupported("not compatible"))
    }
}
