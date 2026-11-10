use core::iter;

use fdt::{
    devicetree::{self, DeviceTree, TreeWalk},
    devicetreeext::{
        BUS_PATH_MAX_NODES, InterruptMapEntry, NodeExt, NodePath, PropExt, RangesEntry, StringList,
        available_path, interrupt_map, node_path, ranges,
    },
};
use syscall::kind;

use crate::{device::DeviceId, error::DescriptionError};

const CELL_BYTES: usize = size_of::<u32>();

ipc::wire_value! {
    /// Описание платформы: регион только для чтения и смещение начала описания в нём.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct DescriptionRegion<M = ipc::wire::Cap<kind::MemoryRegion>> {
        /// Регион, который целиком содержит описание.
        pub region: M,
        /// Смещение начала описания от начала региона.
        pub offset: u64,
    }
}

/// Вид описания платформы поверх байт региона [`DescriptionRegion`].
pub struct Description<'a> {
    tree: DeviceTree<'a>,
}

/// Узел описания.
#[derive(Clone, Copy)]
pub struct Node<'a> {
    node: devicetree::Node<'a>,
}

/// Устройство из перечисления [`Description::devices`].
pub struct Device<'a> {
    id: DeviceId,
    compatible: StringList<'a>,
}

/// Итератор устройств, который строит [`Description::devices`]. Узел, путь которого длиннее
/// [`DEVICE_ID_MAX`](crate::DEVICE_ID_MAX) байт либо [`BUS_PATH_MAX_NODES`] узлов, даёт
/// [`DescriptionError::PathTooLong`], а узел с повреждённым списком совместимостей -
/// [`DescriptionError::InvalidValue`].
pub struct Devices<'a> {
    walk: TreeWalk<'a>,
    path: DeviceId,
    path_depth: usize,
    hidden_below: Option<usize>,
}

/// Запись свойства из [`Node::specifiers`].
pub struct Specifier<'a> {
    /// Путь узла по ссылке записи.
    pub node: DeviceId,
    arguments: &'a [u8],
}

/// Запись `ranges` из [`Description::ranges`].
pub struct Range<'a> {
    entry: RangesEntry<'a>,
}

/// Запись `interrupt-map` из [`Description::interrupt_map`].
pub struct InterruptMap<'a> {
    /// Путь родителя записи.
    pub parent: DeviceId,
    entry: InterruptMapEntry<'a>,
}

/// Потомок узла из [`Description::children`].
pub struct Child<'a> {
    /// Путь потомка.
    pub id: DeviceId,
    /// Узел потомка.
    pub node: Node<'a>,
}

/// Предок узла из [`Description::ancestors`].
pub struct Ancestor<'a> {
    /// Путь предка.
    pub id: DeviceId,
    /// Узел предка.
    pub node: Node<'a>,
}

struct Ancestors<'a> {
    found: NodePath<'a>,
    path: DeviceId,
    index: usize,
}

impl<'a> Description<'a> {
    /// Разбирает описание, которое начинается со смещения `offset` байт региона `region`.
    /// Описание, которое выходит за регион либо не разбирается, даёт
    /// [`DescriptionError::Malformed`].
    pub fn new(region: &'a [u8], offset: u64) -> Result<Self, DescriptionError> {
        let blob = usize::try_from(offset)
            .ok()
            .and_then(|offset| region.get(offset..))
            .ok_or(DescriptionError::Malformed)?;
        let tree = DeviceTree::from_bytes(blob).map_err(|_| DescriptionError::Malformed)?;
        Ok(Self { tree })
    }

    /// Доступные устройства в порядке описания. Устройство - доступный узел с непустым списком
    /// совместимостей. Узел со статусом, отличным от `okay` и `ok`, и его потомки устройствами
    /// не считаются.
    pub fn devices(&'a self) -> Devices<'a> {
        Devices {
            walk: self.tree.walk(),
            path: DeviceId::EMPTY,
            path_depth: 0,
            hidden_below: None,
        }
    }

    /// Доступные устройства, в списке совместимостей которых есть `compatible`, в порядке
    /// описания. Устройство, которое [`devices`](Self::devices) выдаёт ошибкой, пропускается.
    pub fn compatible_devices(
        &'a self,
        compatible: &'a str,
    ) -> impl Iterator<Item = Device<'a>> + 'a {
        self.parsed_devices()
            .filter(move |device| device.is_compatible(compatible))
    }

    /// Узел устройства `id`. Недоступный узел либо узел с недоступным предком даёт `None`.
    pub fn node(&'a self, id: &DeviceId) -> Option<Node<'a>> {
        available_path(&self.tree, id.as_str()).map(|found| Node { node: found.node() })
    }

    /// Узел по абсолютному пути `path` независимо от статуса узла и его предков. Компоненты пути
    /// сравниваются с именами узлов целиком. Путь длиннее [`BUS_PATH_MAX_NODES`] узлов даёт
    /// `None`.
    pub fn find(&'a self, path: &str) -> Option<Node<'a>> {
        node_path(&self.tree, path).map(|found| Node { node: found.node() })
    }

    /// Доступные потомки узла устройства `id` с их путями в порядке описания. Недоступный узел
    /// либо узел с недоступным предком потомков не имеет. Потомок, путь которого длиннее
    /// [`DEVICE_ID_MAX`](crate::DEVICE_ID_MAX) байт либо [`BUS_PATH_MAX_NODES`] узлов, даёт
    /// [`DescriptionError::PathTooLong`].
    pub fn children(
        &'a self,
        id: &DeviceId,
    ) -> impl Iterator<Item = Result<Child<'a>, DescriptionError>> + use<'a> {
        let parent = id.clone();
        let depth = parent.as_str().matches('/').count().saturating_add(1);

        self.node(id)
            .into_iter()
            .flat_map(|node| node.node.children().filter(NodeExt::is_available))
            .map(move |node| {
                let mut id = parent.clone();
                if depth >= BUS_PATH_MAX_NODES || id.push(node.name()).is_none() {
                    return Err(DescriptionError::PathTooLong);
                }
                Ok(Child {
                    id,
                    node: Node { node },
                })
            })
    }

    /// Предки узла `id` от родителя до потомка корня независимо от статуса. Отсутствующий узел
    /// предков не имеет.
    pub fn ancestors(&'a self, id: &DeviceId) -> impl Iterator<Item = Ancestor<'a>> + use<'a> {
        node_path(&self.tree, id.as_str())
            .and_then(|found| Ancestors::new(&found))
            .into_iter()
            .flatten()
    }

    /// Записи `ranges` доступного устройства `id` либо `None` без `ranges`. Номер записи - номер
    /// ресурса `range` протокола `Platform`. Запись, которую не разобрать, даёт последним
    /// элементом [`DescriptionError::InvalidValue`].
    pub fn ranges(
        &'a self,
        id: &DeviceId,
    ) -> Option<impl Iterator<Item = Result<Range<'a>, DescriptionError>> + use<'a>> {
        let found = available_path(&self.tree, id.as_str())?;
        let entries = ranges(&found.node(), found.ancestors().last()?)?;
        Some(entries.map(|entry| {
            entry
                .map(|entry| Range { entry })
                .ok_or(DescriptionError::InvalidValue)
        }))
    }

    /// Записи `interrupt-map` доступного устройства `id` либо `None` без `interrupt-map`. Номер
    /// записи - номер ресурса `mapped_irq` протокола `Platform`. Последним элементом запись,
    /// которую не разобрать, даёт [`DescriptionError::InvalidValue`], а путь родителя длиннее
    /// [`DEVICE_ID_MAX`](crate::DEVICE_ID_MAX) байт - [`DescriptionError::PathTooLong`].
    pub fn interrupt_map(
        &'a self,
        id: &DeviceId,
    ) -> Option<impl Iterator<Item = Result<InterruptMap<'a>, DescriptionError>> + use<'a>> {
        let found = available_path(&self.tree, id.as_str())?;
        let entries = interrupt_map(&found.node())?;
        Some(entries.map(|entry| {
            let entry = entry.ok_or(DescriptionError::InvalidValue)?;
            Ok(InterruptMap {
                parent: device_id(&entry.parent)?,
                entry,
            })
        }))
    }

    fn parsed_devices(&'a self) -> impl Iterator<Item = Device<'a>> + 'a {
        self.devices().filter_map(Result::ok)
    }
}

impl<'a> Node<'a> {
    /// Доступные потомки узла в порядке описания. Узел со статусом, отличным от `okay` и `ok`,
    /// не выдаётся.
    pub fn children(&self) -> impl Iterator<Item = Node<'a>> + 'a {
        self.node
            .children()
            .filter(NodeExt::is_available)
            .map(|node| Node { node })
    }

    /// Имена свойств узла в порядке описания.
    pub fn property_names(&self) -> impl Iterator<Item = &'a str> + 'a {
        self.node.properties().map(|property| property.name())
    }

    /// Значение свойства `name` как одно big-endian число из четырёх байт.
    pub fn u32(&self, name: &str) -> Result<Option<u32>, DescriptionError> {
        self.value(name, |value| value.try_into().ok().map(u32::from_be_bytes))
    }

    /// Значение свойства `name` как одно big-endian число из восьми байт.
    pub fn u64(&self, name: &str) -> Result<Option<u64>, DescriptionError> {
        self.value(name, |value| value.try_into().ok().map(u64::from_be_bytes))
    }

    /// Значение свойства `name` как список big-endian чисел из четырёх байт в порядке описания.
    ///
    /// Отказы:
    /// - [`DescriptionError::InvalidValue`] - длина значения не кратна четырём байтам.
    pub fn cells(
        &self,
        name: &str,
    ) -> Result<Option<impl Iterator<Item = u32> + use<'a>>, DescriptionError> {
        self.value(name, |value| {
            let (cells, rest) = value.as_chunks::<CELL_BYTES>();
            rest.is_empty()
                .then(|| cells.iter().map(|cell| u32::from_be_bytes(*cell)))
        })
    }

    /// Пути узлов, на которые ссылается свойство `name`, в порядке значения независимо от
    /// статуса узлов и их предков либо `None` для узла без свойства `name`. Свойство должно
    /// быть списком ссылок без аргументов, как `pinctrl-0` и `interrupt-parent`.
    ///
    /// Отказы элемента:
    /// - [`DescriptionError::InvalidValue`] - ссылка не ведёт к узлу, ведёт к корню либо
    ///   значение повреждено;
    /// - [`DescriptionError::PathTooLong`] - путь узла длиннее
    ///   [`DEVICE_ID_MAX`](crate::DEVICE_ID_MAX) байт.
    pub fn references(
        &self,
        name: &str,
    ) -> Option<impl Iterator<Item = Result<DeviceId, DescriptionError>> + use<'a>> {
        let found = self.node.references(name)?;
        Some(found.map(|found| device_id(&found.ok_or(DescriptionError::InvalidValue)?)))
    }

    /// Записи свойства `name` либо `None` для узла без него. Запись - путь узла по ссылке и
    /// ячейки аргументов, число которых задаёт свойство `cells` этого узла.
    ///
    /// Отказы элемента, последнего в итераторе:
    /// - [`DescriptionError::InvalidValue`] - ссылка не ведёт к узлу либо ведёт к корню, у
    ///   узла нет свойства `cells` либо запись короче своих аргументов;
    /// - [`DescriptionError::PathTooLong`] - путь узла длиннее
    ///   [`DEVICE_ID_MAX`](crate::DEVICE_ID_MAX) байт.
    pub fn specifiers(
        &self,
        name: &str,
        cells: &'a str,
    ) -> Option<impl Iterator<Item = Result<Specifier<'a>, DescriptionError>> + use<'a>> {
        let found = self.node.specifiers(name, cells)?;
        Some(found.map(|found| {
            let found = found.ok_or(DescriptionError::InvalidValue)?;
            Ok(Specifier {
                node: device_id(&found.path)?,
                arguments: found.arguments,
            })
        }))
    }

    /// Значение свойства `name` как строка до первого нуля.
    pub fn string(&self, name: &str) -> Result<Option<&'a str>, DescriptionError> {
        self.property(name, |property| property.as_cstr())
    }

    /// Значение свойства `name` как список непустых строк. Значение заканчивается нулём.
    pub fn strings(
        &self,
        name: &str,
    ) -> Result<Option<impl Iterator<Item = &'a str> + use<'a>>, DescriptionError> {
        self.property(name, PropExt::into_string_list_iter)
    }

    /// Байты значения свойства `name`.
    pub fn bytes(&self, name: &str) -> Option<&'a [u8]> {
        self.node.prop(name).map(|property| property.value())
    }

    fn value<T>(
        &self,
        name: &str,
        read: impl FnOnce(&'a [u8]) -> Option<T>,
    ) -> Result<Option<T>, DescriptionError> {
        self.property(name, |property| read(property.value()))
    }

    fn property<T>(
        &self,
        name: &str,
        read: impl FnOnce(devicetree::Property<'a>) -> Option<T>,
    ) -> Result<Option<T>, DescriptionError> {
        self.node
            .prop(name)
            .map(|property| read(property).ok_or(DescriptionError::InvalidValue))
            .transpose()
    }
}

impl<'a> Device<'a> {
    /// Путь узла устройства.
    pub fn id(&self) -> &DeviceId {
        &self.id
    }

    /// Совместимости устройства в порядке описания.
    pub fn compatible(&self) -> impl Iterator<Item = &'a str> + 'a {
        self.compatible.clone()
    }

    /// Есть ли `compatible` в списке совместимостей устройства.
    pub fn is_compatible(&self, compatible: &str) -> bool {
        self.compatible().any(|each| each == compatible)
    }
}

impl<'a> Iterator for Devices<'a> {
    type Item = Result<Device<'a>, DescriptionError>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let (depth, node) = self.walk.next()?;
            if self.hidden_below.is_some_and(|hidden| depth > hidden) {
                continue;
            }
            self.hidden_below = None;
            if !node.is_available() {
                self.hidden_below = Some(depth);
                continue;
            }
            if depth == 0 {
                continue;
            }

            while self.path_depth >= depth {
                self.path.pop();
                self.path_depth -= 1;
            }
            if depth >= BUS_PATH_MAX_NODES || self.path.push(node.name()).is_none() {
                self.hidden_below = Some(depth);
                return Some(Err(DescriptionError::PathTooLong));
            }
            self.path_depth = depth;

            let Some(compatible) = node.prop("compatible") else {
                continue;
            };
            let Some(compatible) = compatible.into_string_list_iter() else {
                return Some(Err(DescriptionError::InvalidValue));
            };
            if compatible.clone().next().is_none() {
                continue;
            }
            return Some(Ok(Device {
                id: self.path.clone(),
                compatible,
            }));
        }
    }
}

impl<'a> Range<'a> {
    /// Ячейки адреса в пространстве устройства.
    pub fn child(&self) -> impl Iterator<Item = u32> + 'a {
        self.entry.child.iter()
    }

    /// Ячейки адреса в пространстве родителя устройства.
    pub fn parent(&self) -> impl Iterator<Item = u32> + 'a {
        self.entry.parent.iter()
    }

    /// Ячейки размера.
    pub fn size(&self) -> impl Iterator<Item = u32> + 'a {
        self.entry.size.iter()
    }
}

impl<'a> InterruptMap<'a> {
    /// Ячейки адреса потомка.
    pub fn child_address(&self) -> impl Iterator<Item = u32> + 'a {
        self.entry.child_address.iter()
    }

    /// Ячейки спецификатора прерывания потомка.
    pub fn child_specifier(&self) -> impl Iterator<Item = u32> + 'a {
        self.entry.child_specifier.iter()
    }

    /// Ячейки адреса в пространстве родителя.
    pub fn parent_address(&self) -> impl Iterator<Item = u32> + 'a {
        self.entry.parent_address.iter()
    }

    /// Ячейки спецификатора прерывания родителя.
    pub fn parent_specifier(&self) -> impl Iterator<Item = u32> + 'a {
        self.entry.parent_specifier.iter()
    }
}

impl Specifier<'_> {
    /// Ячейки аргументов записи в порядке значения.
    pub fn cells(&self) -> impl Iterator<Item = u32> + '_ {
        self.arguments
            .as_chunks::<CELL_BYTES>()
            .0
            .iter()
            .map(|cell| u32::from_be_bytes(*cell))
    }
}

impl<'a> Ancestors<'a> {
    fn new(found: &NodePath<'a>) -> Option<Self> {
        let mut path = DeviceId::EMPTY;
        for node in found.ancestors().iter().skip(1) {
            path.push(node.name())?;
        }

        Some(Self {
            found: *found,
            path,
            index: found.ancestors().len().saturating_sub(1),
        })
    }
}

impl<'a> Iterator for Ancestors<'a> {
    type Item = Ancestor<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.index == 0 {
            return None;
        }

        let node = *self.found.ancestors().get(self.index)?;
        let id = self.path.clone();
        self.path.pop();
        self.index -= 1;
        Some(Ancestor {
            id,
            node: Node { node },
        })
    }
}

fn device_id(found: &NodePath<'_>) -> Result<DeviceId, DescriptionError> {
    if found.ancestors().is_empty() {
        return Err(DescriptionError::InvalidValue);
    }

    let mut path = DeviceId::EMPTY;
    let nodes = found.ancestors().iter().skip(1).copied();
    for node in nodes.chain(iter::once(found.node())) {
        path.push(node.name())
            .ok_or(DescriptionError::PathTooLong)?;
    }
    Ok(path)
}
