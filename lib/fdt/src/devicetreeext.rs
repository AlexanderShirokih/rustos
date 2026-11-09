use core::{
    cmp::min,
    num::{NonZeroU64, NonZeroUsize},
    str::Split,
};

use io::{MemoryRange, Vec};

use crate::devicetree::{DeviceTree, Node, NodeIter, Property};

const RANGES_FIELD_MAX_CELLS: usize = 2;
const RESERVED_MEMORY: &str = "reserved-memory";
const MEMORY_REGION: &str = "memory-region";

/// Предельная длина пути от корня до узла в узлах, считая корень и сам узел.
pub const BUS_PATH_MAX_NODES: usize = 16;

/// Кратность регистров устройства в 32-битных словах
#[derive(Debug, Copy, Clone)]
pub struct CellsSize {
    address_cells: usize,

    size_cells: usize,
}

impl CellsSize {
    pub fn stride(&self) -> usize {
        self.address_cells + self.size_cells
    }
}

impl Default for CellsSize {
    fn default() -> Self {
        CellsSize {
            address_cells: 2,
            size_cells: 1,
        }
    }
}

pub trait NodeExt<'a> {
    /// Узел доступен, если у него нет свойства `status` либо его значение `okay` или `ok`.
    fn is_available(&self) -> bool;

    /// Возвращает размерность ячеек адреса и размера для этого узла.
    fn cells_size(&self) -> Option<CellsSize>;

    /// База первого `reg`-окна узла в координатах шины `bus` (узел - её прямой
    /// потомок). Трансляция адресов промежуточных шин (`ranges`) не выполняется.
    fn first_reg_base(&self, bus: &Node<'_>) -> Option<u64>;

    /// Число ячеек одного interrupt-specifier из свойства `#interrupt-cells`.
    fn interrupt_cells(&self) -> Option<usize>;

    /// Возвращает узлы, на которые ссылается свойство `name`, в порядке значения, каждый с
    /// предками, либо `None` для узла без свойства `name`. Свойство должно быть списком ссылок
    /// без аргументов, как `pinctrl-0` и `interrupt-parent`. Элемент равен `None` для
    /// ссылки без узла в пределах [`BUS_PATH_MAX_NODES`] узлов от корня и для неполной ячейки
    /// в конце значения.
    fn references(&self, name: &str) -> Option<References<'a>>;

    /// Возвращает записи свойства `name` в порядке значения либо `None` для узла без свойства
    /// `name`. Запись - ссылка на узел и ячейки аргументов, число которых задаёт свойство
    /// `cells` этого узла, как `#gpio-cells` у записей `gpios`. Элемент равен `None` для ссылки
    /// без узла, узла без свойства `cells` и записи короче своих аргументов. После такого
    /// элемента итератор не выдаёт записей.
    fn specifiers(&self, name: &str, cells: &'a str) -> Option<Specifiers<'a>>;
}

impl<'a> NodeExt<'a> for Node<'a> {
    fn is_available(&self) -> bool {
        self.prop("status")
            .is_none_or(|prop| matches!(prop.as_cstr(), Some("okay" | "ok")))
    }

    fn cells_size(&self) -> Option<CellsSize> {
        let address_cells = self
            .prop("#address-cells")
            .map_or(2, |prop| prop.as_usize());

        let size_cells = self.prop("#size-cells").map_or(1, |prop| prop.as_usize());

        Some(CellsSize {
            address_cells,
            size_cells,
        })
    }

    fn first_reg_base(&self, bus: &Node<'_>) -> Option<u64> {
        let cells = bus.cells_size().unwrap_or_default();
        let window = self.prop("reg")?.try_as_reg(cells, 0)?;
        Some(MemoryRange::<u64>::from(window).start())
    }

    fn interrupt_cells(&self) -> Option<usize> {
        let cells = self.prop("#interrupt-cells")?.try_as_u32(0)?;
        Some(cells as usize)
    }

    fn references(&self, name: &str) -> Option<References<'a>> {
        Some(References {
            node: *self,
            cells: self.prop(name)?.value().chunks(size_of::<u32>()),
        })
    }

    fn specifiers(&self, name: &str, cells: &'a str) -> Option<Specifiers<'a>> {
        Some(Specifiers {
            node: *self,
            value: self.prop(name)?.value(),
            cells,
        })
    }
}

/// Итератор окон устройств дерева, который строит [`device_windows`].
pub struct DeviceWindows<'a, F> {
    path: [Node<'a>; BUS_PATH_MAX_NODES],
    path_excluded: [bool; BUS_PATH_MAX_NODES],
    children: [Option<NodeIter<'a>>; BUS_PATH_MAX_NODES],
    depth: usize,
    device: Option<Node<'a>>,
    device_excluded: bool,
    reg_index: usize,
    excluded: F,
}

/// Окно устройства, которое выдаёт [`device_windows`].
#[derive(Debug, Copy, Clone)]
pub struct DeviceWindow {
    pub window: MemoryRange<usize>,
    /// Окно исключено по предикату `excluded` из [`device_windows`].
    pub excluded: bool,
}

/// Узлы по ссылкам свойства из [`NodeExt::references`].
pub struct References<'a> {
    node: Node<'a>,
    cells: core::slice::Chunks<'a, u8>,
}

/// Записи свойства из [`NodeExt::specifiers`].
pub struct Specifiers<'a> {
    node: Node<'a>,
    value: &'a [u8],
    cells: &'a str,
}

/// Запись свойства из [`NodeExt::specifiers`].
#[derive(Clone, Copy)]
pub struct Specifier<'a> {
    /// Узел по ссылке записи с предками.
    pub path: NodePath<'a>,
    /// Байты ячеек аргументов записи.
    pub arguments: &'a [u8],
}

/// Узел дерева и его предки от корня дерева.
#[derive(Clone, Copy)]
pub struct NodePath<'a> {
    node: Node<'a>,
    ancestors: [Node<'a>; BUS_PATH_MAX_NODES - 1],
    len: usize,
}

impl<'a> NodePath<'a> {
    /// Найденный узел.
    pub fn node(&self) -> Node<'a> {
        self.node
    }

    /// Предки найденного узла от корня, последним - его родитель.
    pub fn ancestors(&self) -> &[Node<'a>] {
        self.ancestors.get(..self.len).unwrap_or_default()
    }
}

impl<'a> Iterator for References<'a> {
    type Item = Option<NodePath<'a>>;

    fn next(&mut self) -> Option<Self::Item> {
        let cell = self.cells.next()?;
        Some(
            cell.try_into()
                .ok()
                .and_then(|cell| path_by_phandle(&self.node, u32::from_be_bytes(cell))),
        )
    }
}

impl<'a> Iterator for Specifiers<'a> {
    type Item = Option<Specifier<'a>>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.value.is_empty() {
            return None;
        }

        let found = self.split();
        if found.is_none() {
            self.value = &[];
        }
        Some(found)
    }
}

impl<'a> Specifiers<'a> {
    fn split(&mut self) -> Option<Specifier<'a>> {
        let (reference, rest) = self.value.split_first_chunk::<4>()?;
        let path = path_by_phandle(&self.node, u32::from_be_bytes(*reference))?;
        let count = path.node().prop(self.cells)?.try_as_u32(0)?;
        let length = usize::try_from(count).ok()?.checked_mul(size_of::<u32>())?;
        let (arguments, rest) = rest.split_at_checked(length)?;

        self.value = rest;
        Some(Specifier { path, arguments })
    }
}

/// Находит узел по пути `path` и возвращает его вместе с предками.
///
/// Путь начинается с `/`, его компоненты сравниваются с именами узлов целиком, алиасы не
/// разрешаются. Возвращает `None`, если в дереве нет узла и если путь длиннее
/// [`BUS_PATH_MAX_NODES`] узлов.
pub fn node_path<'a>(dt: &'a DeviceTree<'a>, path: &str) -> Option<NodePath<'a>> {
    let root = dt.root()?;
    let mut found = NodePath {
        node: root,
        ancestors: [root; BUS_PATH_MAX_NODES - 1],
        len: 0,
    };

    let names = path.strip_prefix('/')?;
    if names.is_empty() {
        return Some(found);
    }

    for name in names.split('/') {
        let child = found.node.children().find(|child| child.name() == name)?;
        *found.ancestors.get_mut(found.len)? = found.node;
        found.len += 1;
        found.node = child;
    }

    Some(found)
}

fn path_by_phandle<'a>(member: &Node<'a>, phandle: u32) -> Option<NodePath<'a>> {
    let (_, root) = member.tree().next()?;
    let mut ancestors = [root; BUS_PATH_MAX_NODES - 1];

    for (depth, node) in member.tree() {
        if depth >= BUS_PATH_MAX_NODES {
            continue;
        }

        if node.phandle() == Some(phandle) {
            return Some(NodePath {
                node,
                ancestors,
                len: depth,
            });
        }

        if let Some(slot) = ancestors.get_mut(depth) {
            *slot = node;
        }
    }

    None
}

/// Как [`node_path`], но возвращает `None` и тогда, когда узел либо его предок недоступен по
/// [`NodeExt::is_available`].
pub fn available_path<'a>(dt: &'a DeviceTree<'a>, path: &str) -> Option<NodePath<'a>> {
    node_path(dt, path).filter(|found| {
        found.node().is_available() && found.ancestors().iter().all(NodeExt::is_available)
    })
}

/// Статический reg-диапазон дочернего узла `/reserved-memory`.
#[derive(Debug, Copy, Clone)]
pub struct ReservedRange {
    pub range: MemoryRange<usize>,
    /// Узел содержит свойство `no-map`: ОС не отображает диапазон.
    pub no_map: bool,
}

/// Reg-диапазоны узлов `memory` корня дерева, то есть RAM, которую описывает дерево.
///
/// Узел относится к RAM по `device_type = "memory"`, а без `device_type` - по имени,
/// начинающемуся с `memory`.
pub fn find_ram_regions<'a>(
    dt: &'a DeviceTree<'a>,
) -> Option<impl Iterator<Item = MemoryRange<usize>> + 'a> {
    let root = dt.root()?;
    let cells_size = root.cells_size().unwrap_or_default();

    Some(
        root.children()
            .filter(|node| {
                node.prop("device_type")
                    .and_then(|device_type| {
                        device_type.as_cstr().map(|str| str.starts_with("memory"))
                    })
                    .unwrap_or_else(|| node.name().starts_with("memory"))
            })
            .filter_map(|node| node.prop("reg"))
            .flat_map(move |prop| {
                prop.try_as_reg_list::<8>(cells_size)
                    .unwrap_or_default()
                    .into_iter()
            }),
    )
}

/// Статические reg-диапазоны дочерних узлов `/reserved-memory`.
pub fn reserved_memory_ranges<'a>(
    dt: &'a DeviceTree<'a>,
) -> Option<impl Iterator<Item = ReservedRange> + 'a> {
    let reserved = dt.find("/reserved-memory")?;
    let cells_size = reserved.cells_size().unwrap_or_default();

    Some(
        reserved
            .children()
            .filter_map(move |node| {
                let no_map = node.prop("no-map").is_some();
                let ranges = node.prop("reg")?.try_as_reg_list::<8>(cells_size)?;
                Some(
                    ranges
                        .into_iter()
                        .map(move |range| ReservedRange { range, no_map }),
                )
            })
            .flatten(),
    )
}

/// Проверяет, допустимо ли окно device-памяти `window` относительно RAM дерева.
///
/// Окно, которое не пересекает RAM из [`find_ram_regions`], допустимо. Окно, пересекающее
/// RAM, допустимо, только если целиком лежит в одном диапазоне `/reserved-memory` с
/// `no-map`.
pub fn is_window_admissible(dt: &DeviceTree<'_>, window: MemoryRange<usize>) -> bool {
    let overlaps_ram = find_ram_regions(dt)
        .into_iter()
        .flatten()
        .any(|ram| ram.overlaps(&window));

    !overlaps_ram
        || reserved_memory_ranges(dt)
            .into_iter()
            .flatten()
            .filter(|reserved| reserved.no_map)
            .any(|reserved| reserved.range.contains_range(&window))
}

impl<'a, F> DeviceWindows<'a, F>
where
    F: FnMut(&Node<'a>) -> bool,
{
    fn excludes(&mut self, level: usize, node: &Node<'a>) -> bool {
        let bus_excluded = self.path_excluded.get(level).copied().unwrap_or_default();
        let reservation = level == 1
            && self
                .path
                .get(level)
                .is_some_and(|bus| bus.name() == RESERVED_MEMORY);
        let excluded = &mut self.excluded;

        bus_excluded
            || excluded(node)
            || (reservation
                && has_region_source(node, |source| {
                    excluded(&source.node()) || source.ancestors().iter().any(&mut *excluded)
                }))
    }

    fn next_window(&mut self, device: &Node<'a>) -> Option<MemoryRange<usize>> {
        let path = self.path.get(..self.depth)?;
        if !gives_windows(path, device) {
            return None;
        }

        let reg = device.prop("reg")?;
        let cells = path.last()?.cells_size().unwrap_or_default();

        while self.reg_index < reg_entry_count(&reg, cells) {
            let window = reg_entry(&reg, cells, self.reg_index);
            self.reg_index += 1;

            let translated = window.and_then(|window| translate_window(path, window));
            if translated.is_some() {
                return translated;
            }
        }

        None
    }

    fn descend(&mut self, node: Node<'a>) {
        if node.prop("ranges").is_none() {
            return;
        }

        if let (Some(bus), Some(bus_excluded), Some(children)) = (
            self.path.get_mut(self.depth),
            self.path_excluded.get_mut(self.depth),
            self.children.get_mut(self.depth),
        ) {
            *bus = node;
            *bus_excluded = self.device_excluded;
            *children = Some(node.children());
            self.depth += 1;
        }
    }

    fn ascend(&mut self) {
        self.depth -= 1;
        if let Some(children) = self.children.get_mut(self.depth) {
            *children = None;
        }
    }
}

impl<'a, F> Iterator for DeviceWindows<'a, F>
where
    F: FnMut(&Node<'a>) -> bool,
{
    type Item = DeviceWindow;

    fn next(&mut self) -> Option<DeviceWindow> {
        loop {
            if let Some(device) = self.device {
                if let Some(window) = self.next_window(&device) {
                    return Some(DeviceWindow {
                        window,
                        excluded: self.device_excluded,
                    });
                }
                self.device = None;
                self.descend(device);
            }

            let level = self.depth.checked_sub(1)?;
            let children = self.children.get_mut(level)?.as_mut()?;
            match children.next() {
                Some(node) => {
                    self.device_excluded = self.excludes(level, &node);
                    self.device = Some(node);
                    self.reg_index = 0;
                }
                None => self.ascend(),
            }
        }
    }
}

pub trait PropExt<'a> {
    /// Извлекает окна первых `N` записей свойства `reg`. Запись нулевого размера окна не даёт.
    fn try_as_reg_list<const N: usize>(
        &self,
        cells_size: CellsSize,
    ) -> Option<Vec<MemoryRange<usize>, N>>;

    /// Извлекает окно записи `index` из свойства `reg`. Индекс за концом списка и запись
    /// нулевого размера дают `None`.
    fn try_as_reg(&self, cells_size: CellsSize, index: usize) -> Option<MemoryRange<usize>>;

    /// Возвращает строки значения (например, `compatible`). Значение без завершающего нуля и не
    /// в UTF-8 даёт `None`.
    fn into_string_list_iter(self) -> Option<StringList<'a>>;
}

impl Property<'_> {
    fn try_read_cell(&self, cells: usize, offset: usize) -> Option<u64> {
        let mut value = 0u64;

        for cell in 0..cells {
            let reg = u64::from(self.try_as_u32((offset + cell) * size_of::<u32>())?);
            value = (value << 32) | reg;
        }

        Some(value)
    }
}

impl<'a> PropExt<'a> for Property<'a> {
    fn try_as_reg_list<const N: usize>(
        &self,
        cells_size: CellsSize,
    ) -> Option<Vec<MemoryRange<usize>, N>> {
        let count = reg_entry_count(self, cells_size);
        if count == 0 {
            return None;
        }

        let mut result = Vec::new();
        for window in (0..min(N, count)).filter_map(|index| reg_entry(self, cells_size, index)) {
            result.push(window);
        }

        Some(result)
    }

    fn try_as_reg(&self, cells_size: CellsSize, index: usize) -> Option<MemoryRange<usize>> {
        if index >= reg_entry_count(self, cells_size) {
            return None;
        }

        reg_entry(self, cells_size, index)
    }

    fn into_string_list_iter(self) -> Option<StringList<'a>> {
        let text = str::from_utf8(self.value().strip_suffix(&[0])?).ok()?;
        Some(StringList {
            strings: text.split('\0'),
        })
    }
}

/// Непустые строки значения свойства в порядке значения. Список пропускает пустые строки между
/// нулями, как сравнение `compatible` в Linux.
#[derive(Clone)]
pub struct StringList<'a> {
    strings: Split<'a, char>,
}

impl<'a> Iterator for StringList<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<Self::Item> {
        self.strings.find(|string| !string.is_empty())
    }
}

/// Проверяет, даёт ли узел `node` окна устройства. `path` перечисляет узлы от корня дерева до
/// родителя `node`.
pub fn gives_windows(path: &[Node<'_>], node: &Node<'_>) -> bool {
    match path {
        [] => false,
        [_root, top] if top.name() == RESERVED_MEMORY => {
            is_static_region(path, node) && has_region_source(node, |_| true)
        }
        [_root] => node.name() != RESERVED_MEMORY && node.prop("compatible").is_some(),
        [_root, top, ..] => top.name() != RESERVED_MEMORY && node.prop("compatible").is_some(),
    }
}

fn is_static_region(path: &[Node<'_>], node: &Node<'_>) -> bool {
    node.is_available()
        && path.iter().all(NodeExt::is_available)
        && node.prop("reg").is_some_and(|reg| !reg.value().is_empty())
        && node.prop("no-map").is_some()
        && node.prop("reusable").is_none()
}

fn has_region_source<'a>(target: &Node<'a>, mut accept: impl FnMut(&NodePath<'a>) -> bool) -> bool {
    let mut walk = target.tree();
    let Some((_, root)) = walk.next() else {
        return false;
    };

    let mut source = NodePath {
        node: root,
        ancestors: [root; BUS_PATH_MAX_NODES - 1],
        len: 0,
    };
    let mut usable = [root.is_available(); BUS_PATH_MAX_NODES];

    for (depth, node) in walk {
        let Some(parent_usable) = depth.checked_sub(1).and_then(|parent| usable.get(parent)) else {
            continue;
        };
        let node_usable = *parent_usable
            && node.is_available()
            && !(depth == 1 && node.name() == RESERVED_MEMORY);
        let Some(slot) = usable.get_mut(depth) else {
            continue;
        };
        *slot = node_usable;

        source.node = node;
        source.len = depth;
        if node_usable && refers_to(&node, target) && accept(&source) {
            return true;
        }

        if let Some(ancestor) = source.ancestors.get_mut(depth) {
            *ancestor = node;
        }
    }

    false
}

fn refers_to(source: &Node<'_>, target: &Node<'_>) -> bool {
    source
        .references(MEMORY_REGION)
        .into_iter()
        .flatten()
        .flatten()
        .any(|found| found.node().key() == target.key())
}

/// Перечисляет окна `reg` узлов, которые дают окна по [`gives_windows`], в адресном
/// пространстве корня `root`.
///
/// Обход спускается только в узлы со свойством `ranges`. Узел, для которого `excluded`
/// возвращает `true`, и его поддерево дают окна с пометкой [`DeviceWindow::excluded`]. Окно
/// нулевого размера и окно, которое [`translate_window`] не переводит, пропускаются.
/// Устройство за путём длиннее [`BUS_PATH_MAX_NODES`] узлов не даёт окон.
pub fn device_windows<'a, F>(root: Node<'a>, excluded: F) -> DeviceWindows<'a, F>
where
    F: FnMut(&Node<'a>) -> bool,
{
    let mut children = [const { None }; BUS_PATH_MAX_NODES];
    if let Some(first) = children.first_mut() {
        *first = Some(root.children());
    }

    DeviceWindows {
        path: [root; BUS_PATH_MAX_NODES],
        path_excluded: [false; BUS_PATH_MAX_NODES],
        children,
        depth: 1,
        device: None,
        device_excluded: false,
        reg_index: 0,
        excluded,
    }
}

/// Переводит окно `window` в адресное пространство корня дерева.
///
/// `path` перечисляет узлы от корня до шины, в координатах которой задано окно. Шина с
/// пустым `ranges` сохраняет адрес окна. Запись `ranges` переносит окно, которое целиком
/// лежит в этой записи.
///
/// Возвращает `None`, если на пути есть шина без `ranges`, если окно не укладывается ни в
/// одну запись, если адрес либо размер записи занимает больше двух ячеек и если конец окна
/// выходит за разрядность `usize`.
pub fn translate_window(
    path: &[Node<'_>],
    window: MemoryRange<usize>,
) -> Option<MemoryRange<usize>> {
    path.windows(2)
        .rev()
        .try_fold(window, |window, pair| match pair {
            [parent, bus] => translate_through(bus, parent, window),
            _ => None,
        })
}

fn translate_through(
    bus: &Node<'_>,
    parent: &Node<'_>,
    window: MemoryRange<usize>,
) -> Option<MemoryRange<usize>> {
    let ranges = bus.prop("ranges")?;

    if ranges.value().is_empty() {
        return Some(window);
    }

    let child = bus.cells_size().unwrap_or_default();
    let parent_address_cells = parent.cells_size().unwrap_or_default().address_cells;

    if child.address_cells > RANGES_FIELD_MAX_CELLS
        || child.size_cells > RANGES_FIELD_MAX_CELLS
        || parent_address_cells > RANGES_FIELD_MAX_CELLS
    {
        return None;
    }

    let stride = child.stride() + parent_address_cells;
    let entries = (ranges.value().len() / size_of::<u32>()).checked_div(stride)?;
    let window = MemoryRange::<u64>::from(window);

    (0..entries).find_map(|entry| {
        translate_by_entry(
            &ranges,
            entry * stride,
            child,
            parent_address_cells,
            &window,
        )
    })
}

fn translate_by_entry(
    ranges: &Property<'_>,
    at: usize,
    child: CellsSize,
    parent_address_cells: usize,
    window: &MemoryRange<u64>,
) -> Option<MemoryRange<usize>> {
    let child_base = ranges.try_read_cell(child.address_cells, at)?;
    let parent_base = ranges.try_read_cell(parent_address_cells, at + child.address_cells)?;
    let size = ranges.try_read_cell(
        child.size_cells,
        at + child.address_cells + parent_address_cells,
    )?;

    MemoryRange::new(child_base, NonZeroU64::new(size)?)
        .filter(|entry| entry.contains_range(window))?;
    let base = parent_base.checked_add(window.start() - child_base)?;

    MemoryRange::new(usize::try_from(base).ok()?, window.size().try_into().ok()?)
}

fn reg_entry_count(reg: &Property<'_>, cells: CellsSize) -> usize {
    (reg.value().len() / size_of::<u32>())
        .checked_div(cells.stride())
        .unwrap_or(0)
}

fn reg_entry(reg: &Property<'_>, cells: CellsSize, index: usize) -> Option<MemoryRange<usize>> {
    let at = index.checked_mul(cells.stride())?;
    let address = reg.try_read_cell(cells.address_cells, at)?;
    let size = reg.try_read_cell(cells.size_cells, at + cells.address_cells)?;

    let size = usize::try_from(size).ok().and_then(NonZeroUsize::new)?;

    MemoryRange::new(usize::try_from(address).ok()?, size)
}
