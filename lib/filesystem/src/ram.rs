//! Изменяемое дерево в памяти сервера: узлы в арене, файл - регион ByteStore,
//! каталог - список слотов с надгробиями на месте удалённых записей. Надгробие
//! переиспользуется под новое имя каталога.
//!
//! Ячейка арены переиспользуется под следующий узел, когда с прежнего снято имя
//! и ушёл последний держатель. `NodeId` содержит поколение ячейки вместе с её
//! номером. Значение, выданное до переиспользования, до нового узла не достаёт.

use alloc::{string::String, vec, vec::Vec};
use core::cell::RefCell;

use filesystem_abi::{DirCursor, DirEntry, FileSystemError, Listed, NodeKind, Path};
use userland::USERLAND_PAGE_SIZE;

use crate::{
    backend::{DirBatch, FileSystemBackend, NodeMetadata, kind_mismatch},
    node::{NodeId, Window},
    store::{ByteStore, StoreId},
};

const ROOT: NodeId = NodeId::from_raw(0);

const FILE_SIZE_MAX: u64 = 16 * 1024 * 1024;

const NODE_LIMIT: usize = 4096;

const SLOT_BITS: u32 = 12;

const SLOT_MASK: u32 = (1 << SLOT_BITS) - 1;

const GENERATION_MAX: u32 = u32::MAX >> SLOT_BITS;

const _: () = assert!(
    // Номер ячейки занимает младшие биты идентификатора, поколение - остальные.
    NODE_LIMIT == 1 << SLOT_BITS
);

struct Slot {
    name: String,
    node: NodeId,
}

enum Node {
    File(File),
    Directory(Vec<Option<Slot>>),
}

struct File {
    store: Option<StoreId>,
    len: usize,
    capacity: usize,
    pinned: bool,
}

struct Live {
    node: Node,
    named: bool,
    holders: u32,
}

enum Content {
    Live(Live),
    Free,
}

struct Cell {
    generation: u32,
    content: Content,
}

struct Placement {
    index: usize,
    name: String,
}

struct Tree {
    nodes: Vec<Cell>,
}

/// Дерево в куче сервера. Узел со снятым именем остаётся в системе, пока на нём есть хотя бы
/// один держатель, и освобождается вместе с последним из них.
pub struct RamFileSystem {
    tree: RefCell<Tree>,
}

impl Cell {
    const fn root() -> Self {
        Self {
            generation: 0,
            content: Content::Live(Live {
                node: Node::Directory(Vec::new()),
                named: true,
                holders: 0,
            }),
        }
    }

    fn is_reusable(&self) -> bool {
        // Исчерпанное поколение выводит ячейку из оборота. Иначе идентификатор
        // повторит значение жившего когда-то узла.
        matches!(self.content, Content::Free) && self.generation <= GENERATION_MAX
    }
}

impl Tree {
    fn live(&self, id: NodeId) -> Result<&Live, FileSystemError> {
        let cell = self
            .nodes
            .get((id.raw() & SLOT_MASK) as usize)
            .filter(|cell| cell.generation == id.raw() >> SLOT_BITS)
            .ok_or(FileSystemError::NotFound)?;
        match &cell.content {
            Content::Live(live) => Ok(live),
            Content::Free => Err(FileSystemError::NotFound),
        }
    }

    fn live_mut(&mut self, id: NodeId) -> Result<&mut Live, FileSystemError> {
        let cell = self
            .nodes
            .get_mut((id.raw() & SLOT_MASK) as usize)
            .filter(|cell| cell.generation == id.raw() >> SLOT_BITS)
            .ok_or(FileSystemError::NotFound)?;
        match &mut cell.content {
            Content::Live(live) => Ok(live),
            Content::Free => Err(FileSystemError::NotFound),
        }
    }

    fn node(&self, id: NodeId) -> Result<&Node, FileSystemError> {
        Ok(&self.live(id)?.node)
    }

    fn entries(&self, directory: NodeId) -> Result<&[Option<Slot>], FileSystemError> {
        match self.node(directory)? {
            Node::Directory(entries) => Ok(entries),
            Node::File(_) => Err(FileSystemError::NotADirectory),
        }
    }

    fn entries_mut(
        &mut self,
        directory: NodeId,
    ) -> Result<&mut Vec<Option<Slot>>, FileSystemError> {
        match &mut self.live_mut(directory)?.node {
            Node::Directory(entries) => Ok(entries),
            Node::File(_) => Err(FileSystemError::NotADirectory),
        }
    }

    fn file_node(&self, node: NodeId) -> Result<&File, FileSystemError> {
        match self.node(node)? {
            Node::File(file) => Ok(file),
            Node::Directory(_) => Err(FileSystemError::IsADirectory),
        }
    }

    fn file_node_mut(&mut self, node: NodeId) -> Result<&mut File, FileSystemError> {
        match &mut self.live_mut(node)?.node {
            Node::File(file) => Ok(file),
            Node::Directory(_) => Err(FileSystemError::IsADirectory),
        }
    }

    fn entry_mut(
        &mut self,
        directory: NodeId,
        index: usize,
    ) -> Result<&mut Option<Slot>, FileSystemError> {
        self.entries_mut(directory)?
            .get_mut(index)
            .ok_or(FileSystemError::NotFound)
    }

    fn locate(
        &self,
        directory: NodeId,
        name: &str,
    ) -> Result<Option<(usize, NodeId)>, FileSystemError> {
        Ok(self
            .entries(directory)?
            .iter()
            .enumerate()
            .find_map(|(index, slot)| {
                slot.as_ref()
                    .filter(|entry| entry.name == name)
                    .map(|entry| (index, entry.node))
            }))
    }

    fn parent_of<'a>(&self, path: Path<'a>) -> Result<(NodeId, &'a str), FileSystemError> {
        let (parent, name) = path.split_last().ok_or(FileSystemError::InvalidPath)?;
        Ok((self.lookup(parent)?, name.as_str()))
    }

    fn insert(&mut self, node: Node) -> Result<NodeId, FileSystemError> {
        let live = Content::Live(Live {
            node,
            named: false,
            holders: 0,
        });
        if let Some((slot, cell)) = self
            .nodes
            .iter_mut()
            .enumerate()
            .find(|(_, cell)| cell.is_reusable())
        {
            cell.content = live;
            return Ok(node_id(slot, cell.generation));
        }
        if self.nodes.len() >= NODE_LIMIT {
            return Err(FileSystemError::NoSpace);
        }
        self.nodes
            .try_reserve(1)
            .map_err(|_| FileSystemError::NoSpace)?;
        let slot = self.nodes.len();
        self.nodes.push(Cell {
            generation: 0,
            content: live,
        });
        Ok(node_id(slot, 0))
    }

    fn reserve(&mut self, directory: NodeId, name: &str) -> Result<Placement, FileSystemError> {
        let mut owned = String::new();
        owned
            .try_reserve_exact(name.len())
            .map_err(|_| FileSystemError::NoSpace)?;
        owned.push_str(name);

        if let Some((index, _)) = self.locate(directory, name)? {
            return Ok(Placement { index, name: owned });
        }
        let entries = self.entries_mut(directory)?;
        if let Some(vacant) = entries.iter().position(Option::is_none) {
            return Ok(Placement {
                index: vacant,
                name: owned,
            });
        }
        entries
            .try_reserve(1)
            .map_err(|_| FileSystemError::NoSpace)?;
        entries.push(None);
        Ok(Placement {
            index: entries.len() - 1,
            name: owned,
        })
    }

    fn place(
        &mut self,
        directory: NodeId,
        placement: Placement,
        node: NodeId,
    ) -> Result<Option<NodeId>, FileSystemError> {
        let slot = Slot {
            name: placement.name,
            node,
        };
        let displaced = self
            .entry_mut(directory, placement.index)?
            .replace(slot)
            .map(|previous| previous.node);
        self.live_mut(node)?.named = true;
        Ok(displaced)
    }

    fn drop_name(&mut self, stores: &dyn ByteStore, node: NodeId) {
        let Ok(live) = self.live_mut(node) else {
            return;
        };
        live.named = false;
        if live.holders == 0 {
            self.discard(stores, node);
        }
    }

    fn discard(&mut self, stores: &dyn ByteStore, node: NodeId) {
        let Ok(live) = self.live(node) else {
            return;
        };

        if let Node::File(File {
            store: Some(store), ..
        }) = &live.node
        {
            stores.release(*store);
        }

        let Some(cell) = self.nodes.get_mut((node.raw() & SLOT_MASK) as usize) else {
            return;
        };
        cell.content = Content::Free;
        cell.generation = cell.generation.saturating_add(1);
    }

    fn lookup(&self, path: Path<'_>) -> Result<NodeId, FileSystemError> {
        let mut current = ROOT;
        for component in path.components() {
            let (_, node) = self
                .locate(current, component.as_str())?
                .ok_or(FileSystemError::NotFound)?;
            current = node;
        }
        Ok(current)
    }

    fn create(&mut self, path: Path<'_>, kind: NodeKind) -> Result<NodeId, FileSystemError> {
        let (directory, name) = self.parent_of(path)?;
        if self.locate(directory, name)?.is_some() {
            return Err(FileSystemError::AlreadyExists);
        }
        // Место записи готовится до заведения узла. Узел попадает в арену сразу с именем.
        let placement = self.reserve(directory, name)?;
        let node = self.insert(match kind {
            NodeKind::File => Node::File(File {
                store: None,
                len: 0,
                capacity: 0,
                pinned: false,
            }),
            NodeKind::Directory => Node::Directory(Vec::new()),
        })?;
        self.place(directory, placement, node)?;
        Ok(node)
    }

    fn unlink(
        &mut self,
        stores: &dyn ByteStore,
        path: Path<'_>,
        expected: NodeKind,
    ) -> Result<(), FileSystemError> {
        let (directory, name) = self.parent_of(path)?;
        let (index, node) = self
            .locate(directory, name)?
            .ok_or(FileSystemError::NotFound)?;
        let info = self.metadata(node)?;
        if info.kind != expected {
            return Err(kind_mismatch(expected));
        }
        if info.kind.is_directory() && info.size != 0 {
            return Err(FileSystemError::NotEmpty);
        }
        // Слот записи занимает надгробие. Соседи по каталогу остаются на своих позициях.
        *self.entry_mut(directory, index)? = None;
        self.drop_name(stores, node);
        Ok(())
    }

    fn rename(
        &mut self,
        stores: &dyn ByteStore,
        from: Path<'_>,
        to: Path<'_>,
    ) -> Result<(), FileSystemError> {
        let (source, source_name) = self.parent_of(from)?;
        let (index, node) = self
            .locate(source, source_name)?
            .ok_or(FileSystemError::NotFound)?;
        if from == to {
            return Ok(());
        }

        let displaced = self.place_renamed(node, from, to)?;
        *self.entry_mut(source, index)? = None;
        if let Some(displaced) = displaced {
            self.drop_name(stores, displaced);
        }
        Ok(())
    }

    fn place_renamed(
        &mut self,
        node: NodeId,
        from: Path<'_>,
        to: Path<'_>,
    ) -> Result<Option<NodeId>, FileSystemError> {
        if self.metadata(node)?.kind.is_directory() && to.strip_prefix(from).is_some() {
            return Err(FileSystemError::InvalidPath);
        }

        let (target, target_name) = self.parent_of(to)?;
        if self.names_directory(target, target_name)? {
            return Err(FileSystemError::IsADirectory);
        }
        let placement = self.reserve(target, target_name)?;

        self.place(target, placement, node)
    }

    fn names_directory(&self, directory: NodeId, name: &str) -> Result<bool, FileSystemError> {
        let Some((_, occupant)) = self.locate(directory, name)? else {
            return Ok(false);
        };

        Ok(self.metadata(occupant)?.kind.is_directory())
    }

    fn metadata(&self, node: NodeId) -> Result<NodeMetadata, FileSystemError> {
        Ok(match self.node(node)? {
            Node::File(file) => NodeMetadata {
                kind: NodeKind::File,
                size: file.len as u64,
            },
            Node::Directory(entries) => NodeMetadata {
                kind: NodeKind::Directory,
                size: entries.iter().flatten().count() as u64,
            },
        })
    }

    fn read_window(&self, node: NodeId) -> Result<Window, FileSystemError> {
        let file = self.file_node(node)?;
        Ok(Window {
            store: file.store.ok_or(FileSystemError::NotSupported)?,
            offset: 0,
            size: file.capacity as u64,
        })
    }

    fn prepare_write(
        &mut self,
        stores: &dyn ByteStore,
        node: NodeId,
        offset: u64,
        len: usize,
    ) -> Result<Window, FileSystemError> {
        let start = usize::try_from(offset).map_err(|_| FileSystemError::NoSpace)?;
        let file = self.file_node_mut(node)?;
        let end = start.checked_add(len).ok_or(FileSystemError::NoSpace)?;
        let fresh = reserve_file(file, stores, end)?;
        let store = file.store.ok_or(FileSystemError::NotSupported)?;
        if start > file.len && !fresh {
            stores.zero(store, file.len, start - file.len)?;
        }

        Ok(Window {
            store,
            offset: 0,
            size: file.capacity as u64,
        })
    }

    fn commit_write(&mut self, node: NodeId, end: u64) -> Result<(), FileSystemError> {
        let file = self.file_node_mut(node)?;
        let end = usize::try_from(end).map_err(|_| FileSystemError::NoSpace)?;
        if end > file.capacity {
            return Err(FileSystemError::NoSpace);
        }

        file.len = file.len.max(end);
        Ok(())
    }

    fn set_size(
        &mut self,
        stores: &dyn ByteStore,
        node: NodeId,
        size: u64,
    ) -> Result<(), FileSystemError> {
        let file = self.file_node_mut(node)?;
        let len = usize::try_from(size).map_err(|_| FileSystemError::NoSpace)?;
        let fresh = reserve_file(file, stores, len)?;
        if len > file.len && !fresh {
            stores.zero(
                file.store.ok_or(FileSystemError::NotSupported)?,
                file.len,
                len - file.len,
            )?;
        }

        file.len = len;
        Ok(())
    }

    fn list(
        &self,
        node: NodeId,
        from: DirCursor,
        out: &mut [u8],
    ) -> Result<DirBatch, FileSystemError> {
        let entries = self.entries(node)?;
        let start = from.raw() as usize;
        let mut written = 0;
        let mut count = 0;
        for (index, slot) in entries.iter().enumerate().skip(start) {
            let Some(entry) = slot else {
                continue;
            };
            let record = DirEntry {
                kind: self.metadata(entry.node)?.kind,
                name: &entry.name,
            };
            // Имя проверено при создании, и отказ значит нехватку места: слот
            // записи остаётся непросмотренным.
            let cursor = u32::try_from(index).map_err(|_| FileSystemError::NoSpace)?;
            let Some(rest) = out.get_mut(written..) else {
                return Ok(DirBatch {
                    listed: Listed {
                        count,
                        next: DirCursor::from_raw(cursor),
                        end: false,
                    },
                    len: written,
                });
            };
            let Ok(len) = record.encode(rest) else {
                return Ok(DirBatch {
                    listed: Listed {
                        count,
                        next: DirCursor::from_raw(cursor),
                        end: false,
                    },
                    len: written,
                });
            };
            written += len;
            count += 1;
        }
        // `from` за последним слотом не отматывает перечисление назад.
        let end = u32::try_from(entries.len().max(start)).map_err(|_| FileSystemError::NoSpace)?;
        Ok(DirBatch {
            listed: Listed {
                count,
                next: DirCursor::from_raw(end),
                end: true,
            },
            len: written,
        })
    }

    fn pin(&mut self, node: NodeId) -> Result<(), FileSystemError> {
        let file = self.file_node_mut(node)?;
        if file.store.is_none() {
            return Err(FileSystemError::NotSupported);
        }

        file.pinned = true;
        Ok(())
    }

    fn is_pinned(&self, node: NodeId) -> Result<bool, FileSystemError> {
        Ok(self.file_node(node)?.pinned)
    }

    fn create_backed(
        &mut self,
        path: Path<'_>,
        store: StoreId,
        size: u64,
        capacity: u64,
    ) -> Result<NodeId, FileSystemError> {
        let (len, capacity) = backed_extent(size, capacity)?;
        let (directory, name) = self.parent_of(path)?;
        if self.locate(directory, name)?.is_some() {
            return Err(FileSystemError::AlreadyExists);
        }

        let placement = self.reserve(directory, name)?;
        let node = self.insert(Node::File(File {
            store: Some(store),
            len,
            capacity,
            pinned: true,
        }))?;
        self.place(directory, placement, node)?;
        Ok(node)
    }

    fn retain(&mut self, node: NodeId) -> Result<(), FileSystemError> {
        let live = self.live_mut(node)?;
        live.holders = live
            .holders
            .checked_add(1)
            .ok_or(FileSystemError::TooManyOpenFiles)?;
        Ok(())
    }

    fn release(&mut self, stores: &dyn ByteStore, node: NodeId) {
        let Ok(live) = self.live_mut(node) else {
            return;
        };
        live.holders = live.holders.saturating_sub(1);
        if live.holders == 0 && !live.named {
            self.discard(stores, node);
        }
    }
}

impl RamFileSystem {
    /// Дерево из одного пустого корневого каталога.
    pub fn new() -> Self {
        Self {
            tree: RefCell::new(Tree {
                nodes: vec![Cell::root()],
            }),
        }
    }
}

impl Default for RamFileSystem {
    fn default() -> Self {
        Self::new()
    }
}

#[allow(clippy::unused_async_trait_impl)]
impl FileSystemBackend for RamFileSystem {
    fn is_mutable(&self) -> bool {
        true
    }

    async fn lookup(&self, path: Path<'_>) -> Result<NodeId, FileSystemError> {
        self.tree.borrow().lookup(path)
    }

    async fn create(&self, path: Path<'_>, kind: NodeKind) -> Result<NodeId, FileSystemError> {
        self.tree.borrow_mut().create(path, kind)
    }

    async fn unlink(
        &self,
        stores: &dyn ByteStore,
        path: Path<'_>,
        expected: NodeKind,
    ) -> Result<(), FileSystemError> {
        self.tree.borrow_mut().unlink(stores, path, expected)
    }

    async fn rename(
        &self,
        stores: &dyn ByteStore,
        from: Path<'_>,
        to: Path<'_>,
    ) -> Result<(), FileSystemError> {
        self.tree.borrow_mut().rename(stores, from, to)
    }

    async fn retain(&self, node: NodeId) -> Result<(), FileSystemError> {
        self.tree.borrow_mut().retain(node)
    }

    async fn release(&self, stores: &dyn ByteStore, node: NodeId) {
        self.tree.borrow_mut().release(stores, node);
    }

    async fn metadata(&self, node: NodeId) -> Result<NodeMetadata, FileSystemError> {
        self.tree.borrow().metadata(node)
    }

    async fn read_window(&self, node: NodeId) -> Result<Window, FileSystemError> {
        self.tree.borrow().read_window(node)
    }

    async fn prepare_write(
        &self,
        stores: &dyn ByteStore,
        node: NodeId,
        offset: u64,
        len: usize,
    ) -> Result<Window, FileSystemError> {
        self.tree
            .borrow_mut()
            .prepare_write(stores, node, offset, len)
    }

    async fn commit_write(&self, node: NodeId, end: u64) -> Result<(), FileSystemError> {
        self.tree.borrow_mut().commit_write(node, end)
    }

    async fn set_size(
        &self,
        stores: &dyn ByteStore,
        node: NodeId,
        size: u64,
    ) -> Result<(), FileSystemError> {
        self.tree.borrow_mut().set_size(stores, node, size)
    }

    async fn list(
        &self,
        node: NodeId,
        from: DirCursor,
        out: &mut [u8],
    ) -> Result<DirBatch, FileSystemError> {
        self.tree.borrow().list(node, from, out)
    }

    async fn pin(&self, node: NodeId) -> Result<(), FileSystemError> {
        self.tree.borrow_mut().pin(node)
    }

    async fn is_pinned(&self, node: NodeId) -> Result<bool, FileSystemError> {
        self.tree.borrow().is_pinned(node)
    }

    async fn create_backed(
        &self,
        path: Path<'_>,
        store: StoreId,
        size: u64,
        capacity: u64,
    ) -> Result<NodeId, FileSystemError> {
        self.tree
            .borrow_mut()
            .create_backed(path, store, size, capacity)
    }
}

fn node_id(slot: usize, generation: u32) -> NodeId {
    #[allow(clippy::cast_possible_truncation)]
    let packed = (generation << SLOT_BITS) | slot as u32;
    NodeId::from_raw(packed)
}

fn backed_extent(size: u64, capacity: u64) -> Result<(usize, usize), FileSystemError> {
    let len = usize::try_from(size).map_err(|_| FileSystemError::NoSpace)?;
    let capacity = usize::try_from(capacity).map_err(|_| FileSystemError::NoSpace)?;
    if size > FILE_SIZE_MAX || len > capacity {
        return Err(FileSystemError::NoSpace);
    }

    Ok((len, capacity))
}

fn reserve_file(
    file: &mut File,
    stores: &dyn ByteStore,
    end: usize,
) -> Result<bool, FileSystemError> {
    if end as u64 > FILE_SIZE_MAX {
        return Err(FileSystemError::NoSpace);
    }

    if end <= file.capacity {
        return Ok(false);
    }

    if file.pinned {
        return Err(FileSystemError::NoSpace);
    }

    let page = usize::try_from(USERLAND_PAGE_SIZE).map_err(|_| FileSystemError::NoSpace)?;
    let capacity = end
        .checked_next_power_of_two()
        .ok_or(FileSystemError::NoSpace)?
        .max(page);
    let next = stores.allocate(capacity)?;
    if let Some(previous) = file.store {
        if let Err(error) = stores.copy(previous, 0, next, 0, file.len) {
            stores.release(next);
            return Err(error);
        }

        stores.release(previous);
    }

    file.store = Some(next);
    file.capacity = capacity;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use alloc::{string::String, vec, vec::Vec};

    use filesystem_abi::{
        DirCursor, DirEntry, ENTRY_HEADER_SIZE, FileSystemError, Listed, NodeKind, Path,
    };
    use ipc_test::complete;
    use userland::USERLAND_PAGE_SIZE;

    use super::{FILE_SIZE_MAX, NODE_LIMIT, RamFileSystem as Backend, SLOT_MASK};
    use crate::{
        ByteStore, HeapByteStore, backend::FileSystemBackend, node::NodeId, store::host::WithStore,
    };

    type RamFileSystem = WithStore<Backend>;

    impl RamFileSystem {
        fn new() -> Self {
            Self {
                backend: Backend::new(),
                stores: HeapByteStore::new(),
            }
        }
    }

    fn path(text: &str) -> Path<'_> {
        Path::new(text).expect("valid path")
    }

    fn cursor(slot: u32) -> DirCursor {
        DirCursor::from_raw(slot)
    }

    fn file(fs: &RamFileSystem, text: &str) -> NodeId {
        fs.create(path(text), NodeKind::File).expect("create file")
    }

    fn directory(fs: &RamFileSystem, text: &str) -> NodeId {
        fs.create(path(text), NodeKind::Directory)
            .expect("create directory")
    }

    fn read(fs: &RamFileSystem, node: NodeId, offset: u64, len: usize) -> Vec<u8> {
        let mut out = vec![0; len];
        let count = fs.read_at(node, offset, &mut out).expect("read");
        out.truncate(count);
        out
    }

    fn listed(count: u32, next: u32, end: bool) -> Listed {
        Listed {
            count,
            next: cursor(next),
            end,
        }
    }

    fn slot_of(node: NodeId) -> u32 {
        node.raw() & SLOT_MASK
    }

    fn listing(
        fs: &RamFileSystem,
        node: NodeId,
        from: DirCursor,
        capacity: usize,
    ) -> (Vec<String>, Listed) {
        let mut out = vec![0; capacity];
        let listed = fs.list(node, from, &mut out).expect("list").listed;
        let mut names = Vec::new();
        let mut offset = 0;
        for _ in 0..listed.count {
            let decoded = DirEntry::decode(&out[offset..]).expect("record");
            names.push(String::from(decoded.entry.name));
            offset += decoded.len;
        }
        (names, listed)
    }

    #[test]
    fn created_node_is_found_by_its_path() {
        let fs = RamFileSystem::new();
        let data = directory(&fs, "/data");
        let sample = file(&fs, "/data/sample");
        assert_eq!(fs.lookup(path("/data")), Ok(data));
        assert_eq!(fs.lookup(path("/data/sample")), Ok(sample));
        assert_eq!(fs.lookup(Path::ROOT), Ok(NodeId::from_raw(0)));
        assert_eq!(fs.metadata(sample).expect("metadata").kind, NodeKind::File);
    }

    #[test]
    fn create_of_existing_node_is_rejected() {
        let fs = RamFileSystem::new();
        file(&fs, "/lock");
        assert_eq!(
            fs.create(path("/lock"), NodeKind::File),
            Err(FileSystemError::AlreadyExists)
        );
        assert_eq!(
            fs.create(path("/lock"), NodeKind::Directory),
            Err(FileSystemError::AlreadyExists)
        );
    }

    #[test]
    fn lookup_of_missing_name_is_not_found() {
        let fs = RamFileSystem::new();
        directory(&fs, "/data");
        assert_eq!(
            fs.lookup(path("/data/sample")),
            Err(FileSystemError::NotFound)
        );
        assert_eq!(fs.lookup(path("/usr/bin")), Err(FileSystemError::NotFound));
    }

    #[test]
    fn descent_through_a_file_is_not_a_directory() {
        let fs = RamFileSystem::new();
        file(&fs, "/sample");
        assert_eq!(
            fs.lookup(path("/sample/inner")),
            Err(FileSystemError::NotADirectory)
        );
        assert_eq!(
            fs.create(path("/sample/inner"), NodeKind::File),
            Err(FileSystemError::NotADirectory)
        );
    }

    #[test]
    fn create_of_the_root_is_rejected() {
        let fs = RamFileSystem::new();
        assert_eq!(
            fs.create(Path::ROOT, NodeKind::Directory),
            Err(FileSystemError::InvalidPath)
        );
        assert_eq!(
            fs.unlink(Path::ROOT, NodeKind::Directory),
            Err(FileSystemError::InvalidPath)
        );
    }

    #[test]
    fn read_at_offset_and_past_the_end() {
        let fs = RamFileSystem::new();
        let sample = file(&fs, "/sample");
        fs.write_at(sample, 0, b"hello world").expect("write");
        assert_eq!(read(&fs, sample, 0, 5), b"hello");
        assert_eq!(read(&fs, sample, 6, 5), b"world");
        assert_eq!(read(&fs, sample, 6, 64), b"world");
        assert_eq!(read(&fs, sample, 11, 4), b"");
        assert_eq!(read(&fs, sample, 64, 4), b"");
    }

    #[test]
    fn write_past_the_end_grows_the_file_with_zeros() {
        let fs = RamFileSystem::new();
        let sample = file(&fs, "/sample");
        assert_eq!(fs.write_at(sample, 4, b"tail"), Ok(4));
        assert_eq!(fs.metadata(sample).expect("metadata").size, 8);
        assert_eq!(read(&fs, sample, 0, 8), b"\0\0\0\0tail");

        assert_eq!(fs.write_at(sample, 0, b"head"), Ok(4));
        assert_eq!(read(&fs, sample, 0, 8), b"headtail");
        assert_eq!(fs.metadata(sample).expect("metadata").size, 8);
    }

    #[test]
    fn empty_write_past_the_end_keeps_the_size() {
        let fs = RamFileSystem::new();
        let sample = file(&fs, "/sample");
        assert_eq!(fs.write_at(sample, 4, b""), Ok(0));
        assert_eq!(fs.metadata(sample).expect("metadata").size, 0);
    }

    #[test]
    fn append_returns_the_offset_of_the_written_bytes() {
        let fs = RamFileSystem::new();
        let log = file(&fs, "/log");
        assert_eq!(fs.append(log, b""), Ok(0));
        assert_eq!(fs.read_window(log), Err(FileSystemError::NotSupported));
        assert_eq!(fs.append(log, b"one"), Ok(0));
        assert_eq!(fs.append(log, b"two"), Ok(3));
        assert_eq!(fs.append(log, b""), Ok(6));
        assert_eq!(read(&fs, log, 0, 16), b"onetwo");
    }

    #[test]
    fn set_size_truncates_and_extends() {
        let fs = RamFileSystem::new();
        let sample = file(&fs, "/sample");
        fs.write_at(sample, 0, b"hello world").expect("write");

        assert_eq!(fs.set_size(sample, 5), Ok(()));
        assert_eq!(read(&fs, sample, 0, 16), b"hello");

        assert_eq!(fs.set_size(sample, 8), Ok(()));
        assert_eq!(fs.metadata(sample).expect("metadata").size, 8);
        assert_eq!(read(&fs, sample, 0, 16), b"hello\0\0\0");

        assert_eq!(fs.set_size(sample, 0), Ok(()));
        assert_eq!(read(&fs, sample, 0, 16), b"");
    }

    #[test]
    fn length_past_the_ceiling_is_refused() {
        let fs = RamFileSystem::new();
        let sample = file(&fs, "/sample");
        fs.write_at(sample, 0, b"body").expect("write");

        for size in [FILE_SIZE_MAX + 1, 1 << 40, u64::MAX] {
            assert_eq!(fs.set_size(sample, size), Err(FileSystemError::NoSpace));
            assert_eq!(
                fs.write_at(sample, size, b"x"),
                Err(FileSystemError::NoSpace)
            );
            assert_eq!(
                fs.write_at(sample, size - 1, b"xx"),
                Err(FileSystemError::NoSpace)
            );
        }
        // Отказ не тронул содержимое узла.
        assert_eq!(read(&fs, sample, 0, 16), b"body");
    }

    #[test]
    fn file_grows_up_to_the_ceiling_and_no_further() {
        let fs = RamFileSystem::new();
        let sample = file(&fs, "/sample");

        assert_eq!(fs.set_size(sample, FILE_SIZE_MAX), Ok(()));
        assert_eq!(fs.metadata(sample).expect("metadata").size, FILE_SIZE_MAX);
        assert_eq!(fs.append(sample, b"x"), Err(FileSystemError::NoSpace));
        assert_eq!(
            fs.write_at(sample, FILE_SIZE_MAX, b"x"),
            Err(FileSystemError::NoSpace)
        );
        // Запись в пределах занятой длины потолка не касается.
        assert_eq!(fs.write_at(sample, FILE_SIZE_MAX - 1, b"x"), Ok(1));

        // Усечение доступно с любой длины.
        assert_eq!(fs.set_size(sample, 0), Ok(()));
        assert_eq!(fs.metadata(sample).expect("metadata").size, 0);
    }

    #[test]
    fn unlink_removes_the_name_and_keeps_the_node() {
        let fs = RamFileSystem::new();
        let sample = file(&fs, "/sample");
        fs.retain(sample).expect("retain");
        fs.write_at(sample, 0, b"body").expect("write");

        assert_eq!(fs.unlink(path("/sample"), NodeKind::File), Ok(()));
        assert_eq!(fs.lookup(path("/sample")), Err(FileSystemError::NotFound));
        assert_eq!(
            fs.unlink(path("/sample"), NodeKind::File),
            Err(FileSystemError::NotFound)
        );
        // Держатель закрепляет идентичность. Узел остаётся после того, как имя снято.
        assert_eq!(read(&fs, sample, 0, 16), b"body");
    }

    #[test]
    fn unlink_of_a_node_without_holders_takes_it_out_of_the_arena() {
        let fs = RamFileSystem::new();
        let sample = file(&fs, "/sample");
        fs.write_at(sample, 0, b"body").expect("write");

        assert_eq!(fs.unlink(path("/sample"), NodeKind::File), Ok(()));
        assert_eq!(fs.metadata(sample), Err(FileSystemError::NotFound));
        assert_eq!(
            fs.read_at(sample, 0, &mut [0; 4]),
            Err(FileSystemError::NotFound)
        );
    }

    #[test]
    fn slot_is_reused_when_the_last_holder_is_gone() {
        let fs = RamFileSystem::new();
        let held = file(&fs, "/held");
        fs.retain(held).expect("retain");
        fs.unlink(path("/held"), NodeKind::File).expect("unlink");

        // Слот занят до ухода держателя. Соседнее имя создаётся рядом.
        let neighbour = file(&fs, "/neighbour");
        assert_ne!(slot_of(neighbour), slot_of(held));
        assert_eq!(fs.metadata(held).expect("metadata").kind, NodeKind::File);

        fs.release(held);
        let fresh = file(&fs, "/fresh");
        assert_eq!(slot_of(fresh), slot_of(held));
        assert_eq!(fs.metadata(held), Err(FileSystemError::NotFound));
    }

    #[test]
    fn identifier_of_a_freed_node_does_not_reach_the_reused_slot() {
        let fs = RamFileSystem::new();
        let stale = file(&fs, "/stale");
        fs.write_at(stale, 0, b"stale").expect("write");
        fs.unlink(path("/stale"), NodeKind::File).expect("unlink");

        let fresh = file(&fs, "/fresh");
        fs.write_at(fresh, 0, b"fresh").expect("write");
        // Слот тот же, поколение ушло вперёд. Прежнее значение до нового узла не достаёт.
        assert_eq!(slot_of(fresh), slot_of(stale));
        assert_ne!(fresh, stale);
        assert_eq!(fs.metadata(stale), Err(FileSystemError::NotFound));
        assert_eq!(fs.retain(stale), Err(FileSystemError::NotFound));
        assert_eq!(read(&fs, fresh, 0, 16), b"fresh");
    }

    #[test]
    fn create_and_unlink_cycle_does_not_exhaust_the_arena() {
        let fs = RamFileSystem::new();
        for _ in 0..10 * NODE_LIMIT {
            file(&fs, "/cycle");
            fs.unlink(path("/cycle"), NodeKind::File).expect("unlink");
        }
        // Корень и ячейка снятого имени - всё, что занимает арена цикла.
        assert_eq!(fs.backend.tree.borrow().nodes.len(), 2);
        assert!(fs.create(path("/cycle"), NodeKind::File).is_ok());
    }

    #[test]
    fn backing_of_an_unlinked_node_leaves_with_it() {
        let fs = RamFileSystem::new();
        let sample = file(&fs, "/sample");
        fs.write_at(sample, 0, b"body").expect("write");
        let window = fs.backing(sample).expect("backing");

        fs.unlink(path("/sample"), NodeKind::File).expect("unlink");
        // Байты узла уходят вместе с ним. Хранилище возвращается серверу.
        assert_eq!(
            fs.stores.read(window.store, 0, &mut [0; 4]),
            Err(FileSystemError::NotFound)
        );
    }

    #[test]
    fn unlink_of_a_non_empty_directory_is_refused() {
        let fs = RamFileSystem::new();
        let data = directory(&fs, "/data");
        file(&fs, "/data/sample");

        assert_eq!(
            fs.unlink(path("/data"), NodeKind::Directory),
            Err(FileSystemError::NotEmpty)
        );
        // Отказ не тронул ни имя каталога, ни его содержимое.
        assert_eq!(fs.lookup(path("/data")), Ok(data));
        assert_eq!(listing(&fs, data, DirCursor::START, 64).0, ["sample"]);
        assert!(fs.lookup(path("/data/sample")).is_ok());
    }

    #[test]
    fn unlink_of_an_emptied_directory_is_allowed() {
        let fs = RamFileSystem::new();
        let data = directory(&fs, "/data");
        file(&fs, "/data/sample");

        fs.unlink(path("/data/sample"), NodeKind::File)
            .expect("unlink the entry");
        // Надгробие не считается записью: каталог пуст.
        assert_eq!(fs.metadata(data).expect("metadata").size, 0);
        assert_eq!(fs.unlink(path("/data"), NodeKind::Directory), Ok(()));
        assert_eq!(fs.lookup(path("/data")), Err(FileSystemError::NotFound));
    }

    #[test]
    fn unlink_of_a_kind_that_does_not_match_keeps_the_name() {
        let fs = RamFileSystem::new();
        let data = directory(&fs, "/data");
        let sample = file(&fs, "/sample");

        assert_eq!(
            fs.unlink(path("/data"), NodeKind::File),
            Err(FileSystemError::IsADirectory)
        );
        assert_eq!(
            fs.unlink(path("/sample"), NodeKind::Directory),
            Err(FileSystemError::NotADirectory)
        );

        assert_eq!(fs.lookup(path("/data")), Ok(data));
        assert_eq!(fs.lookup(path("/sample")), Ok(sample));
    }

    #[test]
    fn rename_moves_the_node_between_directories() {
        let fs = RamFileSystem::new();
        directory(&fs, "/data");
        directory(&fs, "/store");
        let sample = file(&fs, "/data/sample");

        assert_eq!(
            fs.rename(path("/data/sample"), path("/store/sample")),
            Ok(())
        );
        assert_eq!(
            fs.lookup(path("/data/sample")),
            Err(FileSystemError::NotFound)
        );
        assert_eq!(fs.lookup(path("/store/sample")), Ok(sample));
    }

    #[test]
    fn rename_replaces_an_occupied_file_name() {
        let fs = RamFileSystem::new();
        let fresh = file(&fs, "/sample.new");
        let stale = file(&fs, "/sample");
        fs.write_at(fresh, 0, b"fresh").expect("write");

        assert_eq!(fs.rename(path("/sample.new"), path("/sample")), Ok(()));
        assert_eq!(fs.lookup(path("/sample")), Ok(fresh));
        assert_eq!(
            fs.lookup(path("/sample.new")),
            Err(FileSystemError::NotFound)
        );
        // Замещённое имя было у узла единственным. У узла не осталось держателей.
        assert_eq!(fs.metadata(stale), Err(FileSystemError::NotFound));
    }

    #[test]
    fn rename_keeps_a_held_node_of_the_replaced_name() {
        let fs = RamFileSystem::new();
        let fresh = file(&fs, "/sample.new");
        let stale = file(&fs, "/sample");
        fs.write_at(stale, 0, b"stale").expect("write");
        fs.retain(stale).expect("retain");

        assert_eq!(fs.rename(path("/sample.new"), path("/sample")), Ok(()));
        assert_eq!(fs.lookup(path("/sample")), Ok(fresh));
        assert_eq!(read(&fs, stale, 0, 16), b"stale");

        fs.release(stale);
        assert_eq!(fs.metadata(stale), Err(FileSystemError::NotFound));
    }

    #[test]
    fn rename_keeps_the_slot_of_the_replaced_name() {
        let fs = RamFileSystem::new();
        let data = directory(&fs, "/data");
        for name in ["a", "b", "c"] {
            file(&fs, &(String::from("/data/") + name));
        }

        fs.rename(path("/data/c"), path("/data/b")).expect("rename");
        // Замещённое имя осталось в своём слоте, надгробие легло на источник.
        assert_eq!(listing(&fs, data, DirCursor::START, 64).0, ["a", "b"]);
        assert_eq!(listing(&fs, data, cursor(1), 64).0, ["b"]);
        assert!(listing(&fs, data, cursor(2), 64).0.is_empty());
    }

    #[test]
    fn rename_onto_a_directory_is_rejected() {
        let fs = RamFileSystem::new();
        file(&fs, "/sample");
        directory(&fs, "/data");
        assert_eq!(
            fs.rename(path("/sample"), path("/data")),
            Err(FileSystemError::IsADirectory)
        );
    }

    #[test]
    fn rename_of_a_missing_source_is_not_found() {
        let fs = RamFileSystem::new();
        assert_eq!(
            fs.rename(path("/absent"), path("/target")),
            Err(FileSystemError::NotFound)
        );
    }

    #[test]
    fn rename_of_a_directory_into_itself_is_rejected() {
        let fs = RamFileSystem::new();
        directory(&fs, "/data");
        directory(&fs, "/data/inner");
        assert_eq!(
            fs.rename(path("/data"), path("/data/inner/data")),
            Err(FileSystemError::InvalidPath)
        );
        assert_eq!(fs.rename(path("/data"), path("/data")), Ok(()));
        assert!(fs.lookup(path("/data/inner")).is_ok());
    }

    #[test]
    fn rename_of_a_missing_source_onto_itself_is_not_found() {
        let fs = RamFileSystem::new();
        assert_eq!(
            fs.rename(path("/absent"), path("/absent")),
            Err(FileSystemError::NotFound)
        );
    }

    #[test]
    fn list_fills_the_buffer_in_batches() {
        let fs = RamFileSystem::new();
        let data = directory(&fs, "/data");
        for name in ["a", "b", "c"] {
            file(&fs, &(String::from("/data/") + name));
        }

        let room = 2 * (ENTRY_HEADER_SIZE + 1);
        let (names, first) = listing(&fs, data, DirCursor::START, room);
        assert_eq!(names, ["a", "b"]);
        assert_eq!(first, listed(2, 2, false));

        let (names, second) = listing(&fs, data, first.next, room);
        assert_eq!(names, ["c"]);
        assert_eq!(second, listed(1, 3, true));
    }

    #[test]
    fn slot_indices_are_stable_across_unlink() {
        let fs = RamFileSystem::new();
        let data = directory(&fs, "/data");
        for name in ["a", "b", "c"] {
            file(&fs, &(String::from("/data/") + name));
        }
        fs.unlink(path("/data/b"), NodeKind::File).expect("unlink");
        file(&fs, "/data/d");

        // Соседи надгробия не сдвинулись, а новая запись переиспользовала его слот.
        assert_eq!(listing(&fs, data, DirCursor::START, 64).0, ["a", "d", "c"]);
        assert_eq!(listing(&fs, data, cursor(2), 64).0, ["c"]);
        assert_eq!(fs.metadata(data).expect("metadata").size, 3);
    }

    #[test]
    fn node_count_is_capped() {
        let fs = RamFileSystem::new();
        // Корень уже занимает узел арены.
        for index in 1..NODE_LIMIT {
            file(&fs, &(String::from("/n") + &index.to_string()));
        }
        assert_eq!(
            fs.create(path("/one-too-many"), NodeKind::File),
            Err(FileSystemError::NoSpace)
        );
        // Потолок отказывает только росту: существующие узлы живы.
        assert!(fs.lookup(path("/n1")).is_ok());
    }

    #[test]
    fn rename_cycle_reuses_tombstones() {
        let fs = RamFileSystem::new();
        let data = directory(&fs, "/data");
        file(&fs, "/data/a");
        for _ in 0..8 {
            fs.rename(path("/data/a"), path("/data/b")).expect("rename");
            fs.rename(path("/data/b"), path("/data/a")).expect("rename");
        }

        // Имя переносится между двумя слотами, каталог за них не растёт.
        assert_eq!(fs.metadata(data).expect("metadata").size, 1);
        assert!(listing(&fs, data, cursor(2), 64).0.is_empty());
    }

    #[test]
    fn every_entry_is_listed_once_across_batches_over_tombstones() {
        let fs = RamFileSystem::new();
        let data = directory(&fs, "/data");
        for name in ["a", "b", "c", "d", "e"] {
            file(&fs, &(String::from("/data/") + name));
        }
        fs.unlink(path("/data/b"), NodeKind::File).expect("unlink");

        // Надгробие в слоте 1 занимает слот, не давая записи. Первый заход из
        // двух записей доходит до слота 3 вместо слота 2.
        let room = 2 * (ENTRY_HEADER_SIZE + 1);
        let mut seen = Vec::new();
        let mut from = DirCursor::START;
        loop {
            let (names, batch) = listing(&fs, data, from, room);
            assert_ne!(batch.count, 0, "batch made no progress");
            seen.extend(names);
            if batch.end {
                break;
            }
            from = batch.next;
        }
        assert_eq!(seen, ["a", "c", "d", "e"]);
        assert_eq!(
            listing(&fs, data, DirCursor::START, room).1,
            listed(2, 3, false)
        );
    }

    #[test]
    fn list_into_a_buffer_shorter_than_a_record_writes_nothing() {
        let fs = RamFileSystem::new();
        let data = directory(&fs, "/data");
        file(&fs, "/data/a");

        // Запись не помещается. Перечисление стоит на своём слоте, и повтор с
        // тем же буфером не сдвинет его.
        let (names, batch) = listing(&fs, data, DirCursor::START, ENTRY_HEADER_SIZE);
        assert!(names.is_empty());
        assert_eq!(batch, listed(0, 0, false));
        assert_eq!(listing(&fs, data, batch.next, 0).1, listed(0, 0, false));
    }

    #[test]
    fn list_past_the_last_slot_is_empty() {
        let fs = RamFileSystem::new();
        let data = directory(&fs, "/data");
        file(&fs, "/data/a");
        assert_eq!(listing(&fs, data, cursor(7), 64).1, listed(0, 7, true));
    }

    #[test]
    fn kinds_of_the_listed_entries_are_reported() {
        let fs = RamFileSystem::new();
        let data = directory(&fs, "/data");
        file(&fs, "/data/sample");
        directory(&fs, "/data/rc.d");

        let mut out = vec![0; 64];
        fs.list(data, DirCursor::START, &mut out).expect("list");
        let sample = DirEntry::decode(&out).expect("record");
        let rc = DirEntry::decode(&out[sample.len..]).expect("record");
        assert_eq!(sample.entry.kind, NodeKind::File);
        assert_eq!(rc.entry.kind, NodeKind::Directory);
    }

    #[test]
    fn file_and_directory_operations_do_not_mix() {
        let fs = RamFileSystem::new();
        let data = directory(&fs, "/data");
        let sample = file(&fs, "/data/sample");

        assert_eq!(
            fs.read_at(data, 0, &mut [0; 4]),
            Err(FileSystemError::IsADirectory)
        );
        assert_eq!(
            fs.write_at(data, 0, b"x"),
            Err(FileSystemError::IsADirectory)
        );
        assert_eq!(fs.append(data, b"x"), Err(FileSystemError::IsADirectory));
        assert_eq!(fs.set_size(data, 0), Err(FileSystemError::IsADirectory));
        assert_eq!(
            fs.list(sample, DirCursor::START, &mut [0; 16]),
            Err(FileSystemError::NotADirectory)
        );
    }

    #[test]
    fn empty_file_has_no_backing() {
        let fs = RamFileSystem::new();
        let sample = file(&fs, "/sample");
        assert_eq!(fs.backing(sample), Err(FileSystemError::NotSupported));
    }

    #[test]
    fn nonempty_file_shares_its_store_bytes() {
        let fs = RamFileSystem::new();
        let sample = file(&fs, "/sample");
        fs.write_at(sample, 0, b"before").expect("write");

        let window = fs.backing(sample).expect("backing");
        assert_eq!(window.offset, 0);
        assert_eq!(window.size, USERLAND_PAGE_SIZE);
        let mut bytes = [0; 6];
        fs.stores
            .read(window.store, 0, &mut bytes)
            .expect("read store");
        assert_eq!(&bytes, b"before");

        fs.stores
            .write(window.store, 0, b"mapped")
            .expect("write store");
        assert_eq!(read(&fs, sample, 0, 6), b"mapped");

        fs.write_at(sample, 0, b"server").expect("write backend");
        fs.stores
            .read(window.store, 0, &mut bytes)
            .expect("read store");
        assert_eq!(&bytes, b"server");
    }

    #[test]
    fn issued_backing_pins_capacity() {
        let fs = RamFileSystem::new();
        let sample = file(&fs, "/sample");
        fs.write_at(sample, 0, b"body").expect("write");
        fs.backing(sample).expect("backing");
        fs.pin(sample).expect("pin");

        assert_eq!(
            fs.write_at(sample, USERLAND_PAGE_SIZE, b"x"),
            Err(FileSystemError::NoSpace)
        );
        assert_eq!(
            fs.set_size(sample, USERLAND_PAGE_SIZE + 1),
            Err(FileSystemError::NoSpace)
        );
        assert_eq!(read(&fs, sample, 0, 8), b"body");
        fs.set_size(sample, USERLAND_PAGE_SIZE)
            .expect("fill capacity");
        assert_eq!(fs.append(sample, b"x"), Err(FileSystemError::NoSpace));
    }

    #[test]
    fn unissued_backing_grows_between_regions() {
        let fs = RamFileSystem::new();
        let sample = file(&fs, "/sample");
        fs.write_at(sample, 0, b"body").expect("write");
        let old = fs.backing(sample).expect("backing");

        assert_eq!(fs.write_at(sample, USERLAND_PAGE_SIZE, b"x"), Ok(1));
        let new = fs.backing(sample).expect("grown backing");
        assert_ne!(old.store, new.store);
        assert_eq!(
            fs.stores.read(old.store, 0, &mut [0]),
            Err(FileSystemError::NotFound)
        );
        assert!(
            read(&fs, sample, 4, USERLAND_PAGE_SIZE as usize - 4)
                .iter()
                .all(|&byte| byte == 0)
        );
        assert_eq!(fs.metadata(sample).expect("metadata").size, 4097);
        assert_eq!(read(&fs, sample, 0, 4), b"body");
        assert_eq!(read(&fs, sample, USERLAND_PAGE_SIZE, 1), b"x");
    }

    #[test]
    fn failed_region_growth_keeps_the_file_and_releases_the_candidate() {
        struct RefuseCopy {
            bytes: HeapByteStore,
            candidate: core::cell::Cell<Option<crate::StoreId>>,
        }
        impl ByteStore for RefuseCopy {
            fn allocate(&self, size: usize) -> Result<crate::StoreId, FileSystemError> {
                let store = self.bytes.allocate(size)?;
                self.candidate.set(Some(store));
                Ok(store)
            }
            fn read(
                &self,
                store: crate::StoreId,
                offset: usize,
                out: &mut [u8],
            ) -> Result<(), FileSystemError> {
                self.bytes.read(store, offset, out)
            }
            fn read_to(
                &self,
                store: crate::StoreId,
                offset: usize,
                len: usize,
                target: &dyn crate::ReadTarget,
                at: usize,
            ) -> Result<(), FileSystemError> {
                self.bytes.read_to(store, offset, len, target, at)
            }
            fn write(
                &self,
                store: crate::StoreId,
                offset: usize,
                data: &[u8],
            ) -> Result<(), FileSystemError> {
                self.bytes.write(store, offset, data)
            }
            fn zero(
                &self,
                store: crate::StoreId,
                offset: usize,
                len: usize,
            ) -> Result<(), FileSystemError> {
                self.bytes.zero(store, offset, len)
            }
            fn copy(
                &self,
                _: crate::StoreId,
                _: usize,
                _: crate::StoreId,
                _: usize,
                _: usize,
            ) -> Result<(), FileSystemError> {
                Err(FileSystemError::NoSpace)
            }
            fn release(&self, store: crate::StoreId) {
                self.bytes.release(store);
            }
        }

        let fs = Backend::new();
        let stores = RefuseCopy {
            bytes: HeapByteStore::new(),
            candidate: core::cell::Cell::new(None),
        };

        let node = complete(fs.create(path("/sample"), NodeKind::File)).expect("create");
        let prepared = complete(fs.prepare_write(&stores, node, 0, 4)).expect("prepare");
        stores.write(prepared.store, 0, b"body").expect("write");
        complete(fs.commit_write(node, 4)).expect("commit");
        let old = complete(fs.read_window(node)).expect("backing");

        assert_eq!(
            complete(fs.set_size(&stores, node, USERLAND_PAGE_SIZE + 1)),
            Err(FileSystemError::NoSpace)
        );
        assert_eq!(complete(fs.metadata(node)).expect("metadata").size, 4);
        assert_eq!(complete(fs.read_window(node)), Ok(old));
        let mut out = [0; 4];
        stores.read(old.store, 0, &mut out).expect("old data");
        assert_eq!(&out, b"body");
        assert_eq!(
            stores.read(stores.candidate.get().expect("candidate"), 0, &mut out),
            Err(FileSystemError::NotFound)
        );
    }

    #[test]
    fn file_can_be_created_over_an_existing_store() {
        let fs = RamFileSystem::new();
        let store = fs
            .stores
            .allocate(USERLAND_PAGE_SIZE as usize)
            .expect("allocate store");
        fs.stores
            .write(store, 0, b"shared")
            .expect("initialize store");
        let sample = fs
            .create_backed(path("/shared"), store, 6, USERLAND_PAGE_SIZE)
            .expect("create backed file");

        assert_eq!(read(&fs, sample, 0, 6), b"shared");
        fs.stores.write(store, 0, b"mapped").expect("change store");
        assert_eq!(read(&fs, sample, 0, 6), b"mapped");
        assert_eq!(
            fs.write_at(sample, USERLAND_PAGE_SIZE, b"x"),
            Err(FileSystemError::NoSpace)
        );
        assert_eq!(fs.is_pinned(sample), Ok(true));
    }

    #[test]
    fn only_an_issued_backing_pins_a_file() {
        let fs = RamFileSystem::new();
        let sample = file(&fs, "/sample");
        fs.write_at(sample, 0, b"body").expect("write");
        assert_eq!(fs.is_pinned(sample), Ok(false));

        fs.backing(sample).expect("backing");
        fs.pin(sample).expect("pin");

        assert_eq!(fs.is_pinned(sample), Ok(true));
    }
}
