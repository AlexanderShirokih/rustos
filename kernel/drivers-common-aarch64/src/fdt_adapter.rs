extern crate alloc;

use drivers_common::{DeviceNode, DeviceTreeSource, NodeProperty};
use fdt::{
    devicetree::{DeviceTree, Node, NodeIter, NodeKey, Property},
    devicetreeext::NodeExt,
};

#[derive(Clone, Copy)]
pub struct FdtTree<'a> {
    inner: &'a DeviceTree<'a>,
}

#[derive(Clone, Copy)]
pub struct FdtNode<'a> {
    inner: Node<'a>,
}

#[derive(Clone, Copy)]
pub struct FdtProperty<'a> {
    inner: Property<'a>,
}

pub struct FdtNodeIter<'a> {
    inner: NodeIter<'a>,
}

/// Обёртка над `DeviceTree` для передачи в драйверный слой.
pub fn adapt_to_fdt_tree<'a>(device_tree: &'a DeviceTree<'a>) -> FdtTree<'a> {
    FdtTree { inner: device_tree }
}

impl<'dt> FdtTree<'dt> {
    pub fn root(&self) -> Option<FdtNode<'dt>> {
        self.inner.root().map(FdtNode::new)
    }
}

impl<'dt> FdtNode<'dt> {
    pub(crate) const fn new(node: Node<'dt>) -> FdtNode<'dt> {
        FdtNode { inner: node }
    }

    pub(crate) const fn inner(&self) -> Node<'dt> {
        self.inner
    }
}

impl<'dt> Iterator for FdtNodeIter<'dt> {
    type Item = FdtNode<'dt>;

    fn next(&mut self) -> Option<Self::Item> {
        self.inner.next().map(FdtNode::new)
    }
}

impl NodeProperty for FdtProperty<'_> {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn raw(&self) -> &[u8] {
        self.inner.value()
    }
}

impl<'dt> DeviceNode for FdtNode<'dt> {
    type Id = NodeKey;
    type Property<'a>
        = FdtProperty<'dt>
    where
        Self: 'a;
    type ChildIter<'a>
        = FdtNodeIter<'dt>
    where
        Self: 'a;

    fn id(&self) -> Self::Id {
        self.inner.key()
    }

    fn name(&self) -> &str {
        self.inner.name()
    }

    fn prop(&self, name: &str) -> Option<Self::Property<'_>> {
        self.inner.prop(name).map(|inner| FdtProperty { inner })
    }

    fn is_available(&self) -> bool {
        self.inner.is_available()
    }

    fn children(&self) -> Self::ChildIter<'_> {
        FdtNodeIter {
            inner: self.inner.children(),
        }
    }
}

impl<'dt> DeviceTreeSource for FdtTree<'dt> {
    type Node<'a>
        = FdtNode<'dt>
    where
        Self: 'a;
    type NodeIter<'a>
        = FdtNodeIter<'dt>
    where
        Self: 'a;

    fn root(&self) -> Option<Self::Node<'_>> {
        self.root()
    }

    fn nodes(&self) -> Self::NodeIter<'_> {
        FdtNodeIter {
            inner: self.inner.nodes(),
        }
    }
}
