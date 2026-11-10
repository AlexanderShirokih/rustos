use core::{iter, num::NonZeroUsize};

use fdt::{
    devicetree::{DeviceTree, Node},
    devicetreeext::{
        NodeExt, NodePath, PropExt, RangesEntry, available_path, gives_windows, interrupt_map,
        ranges, translate_window,
    },
};
use io::MemoryRange;
use platform_abi::DeviceId;

use crate::{
    binding::{ControllerBinding, ControllerBindings, InterruptSpecifier},
    platform::{DeviceInterrupt, PlatformDescription, ResolveError},
};

const CELL_SIZE: usize = size_of::<u32>();
const INTERRUPT_PARENT: &str = "interrupt-parent";

/// Описание платформы поверх device tree.
pub struct DeviceTreePlatform<'a> {
    tree: &'a DeviceTree<'a>,
    bindings: ControllerBindings,
}

struct Controller<'a> {
    binding: &'a ControllerBinding,
    cells: usize,
}

impl<'a> DeviceTreePlatform<'a> {
    /// Собирает описание платформы из дерева `tree` и толкует ячейки прерываний дерева по
    /// реестру `bindings`.
    #[must_use]
    pub const fn new(tree: &'a DeviceTree<'a>, bindings: ControllerBindings) -> Self {
        Self { tree, bindings }
    }

    fn device(&self, id: &DeviceId) -> Result<NodePath<'a>, ResolveError> {
        available_path(self.tree, id.as_str()).ok_or(ResolveError::DeviceNotFound)
    }

    fn controller(&self, path: &NodePath<'a>) -> Result<Controller<'_>, ResolveError> {
        let node = iter::once(path.node())
            .chain(path.ancestors().iter().rev().copied())
            .find_map(|node| node.references(INTERRUPT_PARENT))
            .and_then(|mut parents| parents.next().flatten())
            .ok_or(ResolveError::Malformed)?
            .node();
        let binding = self.binding(&node)?;
        let cells = node.interrupt_cells().ok_or(ResolveError::Malformed)?;
        if cells == 0 {
            return Err(ResolveError::Malformed);
        }
        Ok(Controller { binding, cells })
    }

    fn binding(&self, node: &Node<'_>) -> Result<&ControllerBinding, ResolveError> {
        node.prop("compatible")
            .and_then(PropExt::into_string_list_iter)
            .ok_or(ResolveError::UnknownController)?
            .find_map(|compatible| self.bindings.lookup(compatible))
            .ok_or(ResolveError::UnknownController)
    }
}

impl PlatformDescription for DeviceTreePlatform<'_> {
    fn interrupt(&self, device: &DeviceId, resource: u16) -> Result<DeviceInterrupt, ResolveError> {
        let path = self.device(device)?;
        let interrupts = path
            .node()
            .prop("interrupts")
            .ok_or(ResolveError::NoInterrupts)?;
        let controller = self.controller(&path)?;

        let stride = controller.cells * CELL_SIZE;
        let at = usize::from(resource) * stride;
        let cells = interrupts
            .value()
            .get(at..at + stride)
            .ok_or(ResolveError::ResourceOutOfRange)?;
        controller
            .binding
            .decode(InterruptSpecifier::new(cells))
            .ok_or(ResolveError::Malformed)
    }

    fn mmio(&self, device: &DeviceId, resource: u16) -> Result<MemoryRange<u64>, ResolveError> {
        let path = self.device(device)?;
        let buses = path.ancestors();
        if !gives_windows(buses, &path.node()) {
            return Err(ResolveError::NoMmio);
        }

        let cells = buses
            .last()
            .and_then(NodeExt::cells_size)
            .ok_or(ResolveError::Malformed)?;

        let reg = path
            .node()
            .prop("reg")
            .filter(|reg| !reg.value().is_empty())
            .ok_or(ResolveError::NoMmio)?;
        let window = reg
            .try_as_reg(cells, usize::from(resource))
            .ok_or(ResolveError::ResourceOutOfRange)?;
        translate_window(buses, window)
            .map(MemoryRange::<u64>::from)
            .ok_or(ResolveError::Untranslatable)
    }

    fn range(&self, device: &DeviceId, resource: u16) -> Result<MemoryRange<u64>, ResolveError> {
        let path = self.device(device)?;
        let window = parent_window(&nth_range(&path, resource)?)?;

        translate_window(path.ancestors(), window)
            .map(MemoryRange::<u64>::from)
            .ok_or(ResolveError::Untranslatable)
    }

    fn mapped_interrupt(
        &self,
        device: &DeviceId,
        resource: u16,
    ) -> Result<DeviceInterrupt, ResolveError> {
        let path = self.device(device)?;
        let entry = interrupt_map(&path.node())
            .ok_or(ResolveError::NoInterruptMap)?
            .nth(usize::from(resource))
            .ok_or(ResolveError::ResourceOutOfRange)?
            .ok_or(ResolveError::Malformed)?;

        let parent = entry.parent.node();
        if parent.prop("interrupt-map").is_some() {
            return Err(ResolveError::NestedInterruptMap);
        }
        self.binding(&parent)?
            .decode(InterruptSpecifier::new(entry.parent_specifier.bytes()))
            .ok_or(ResolveError::Malformed)
    }
}

fn nth_range<'a>(path: &NodePath<'a>, resource: u16) -> Result<RangesEntry<'a>, ResolveError> {
    let parent = path.ancestors().last().ok_or(ResolveError::Malformed)?;
    let mut entries = ranges(&path.node(), parent)
        .ok_or(ResolveError::NoRanges)?
        .peekable();
    if entries.peek().is_none() {
        return Err(ResolveError::NoRanges);
    }

    entries
        .nth(usize::from(resource))
        .ok_or(ResolveError::ResourceOutOfRange)?
        .ok_or(ResolveError::Malformed)
}

fn parent_window(entry: &RangesEntry<'_>) -> Result<MemoryRange<usize>, ResolveError> {
    let start = entry
        .parent
        .value()
        .and_then(|start| usize::try_from(start).ok())
        .ok_or(ResolveError::Untranslatable)?;
    let size = entry
        .size
        .value()
        .and_then(|size| usize::try_from(size).ok())
        .and_then(NonZeroUsize::new)
        .ok_or(ResolveError::Malformed)?;

    MemoryRange::new(start, size).ok_or(ResolveError::Untranslatable)
}
