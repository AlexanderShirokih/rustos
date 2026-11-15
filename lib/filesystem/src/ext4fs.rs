//! Неизменяемое дерево поверх тома ext4: узел - номер inode, корень - inode 2.

use core::{ops::ControlFlow, str};

use ext4::{BlockSource, Entry, Ext4Error, Inode, Kind, Target, Volume};
use filesystem_abi::{Component, DirCursor, DirEntry, FileSystemError, Listed, NodeKind, Path};

use crate::{
    backend::{DirBatch, FileSystemBackend, NodeMetadata},
    node::{NodeId, Window},
    store::ByteStore,
    target::ReadTarget,
};

const ROOT: NodeId = NodeId::from_raw(2);

/// Дерево тома ext4 только для чтения.
///
/// Видны файлы и каталоги, имя которых - один компонент пути контракта. Символические ссылки,
/// узлы устройств, каналы, сокеты и записи с именем не в UTF-8 либо длиннее `NAME_MAX`
/// перечисление пропускает, поиск по ним даёт `NotFound`. Отказ источника блоков и повреждённая
/// структура тома дают `Io`. Каждое чтение файла идёт на носитель, том кэширует только
/// метаданные.
pub struct Ext4FileSystem<S> {
    volume: Volume<S>,
}

impl<S: BlockSource> Ext4FileSystem<S> {
    /// Дерево над открытым томом.
    pub fn new(volume: Volume<S>) -> Self {
        Self { volume }
    }

    fn contains(&self, node: NodeId) -> Result<(), FileSystemError> {
        if node.raw() == 0 || node.raw() > self.volume.inodes() {
            return Err(FileSystemError::NotFound);
        }

        Ok(())
    }

    async fn inode(&self, node: NodeId) -> Result<Inode, FileSystemError> {
        self.contains(node)?;
        let inode = self.volume.inode(node.raw()).await.map_err(refusal)?;
        if node_kind(inode.kind()).is_none() {
            return Err(FileSystemError::NotFound);
        }

        Ok(inode)
    }

    async fn directory(&self, node: NodeId) -> Result<Inode, FileSystemError> {
        let inode = self.inode(node).await?;
        if inode.kind() != Kind::Directory {
            return Err(FileSystemError::NotADirectory);
        }

        Ok(inode)
    }

    async fn visible_entries(&self, directory: &Inode) -> Result<u64, FileSystemError> {
        let mut count = 0;
        self.volume
            .entries(directory, 0, |entry| {
                if visible(&entry).is_some() {
                    count += 1;
                }
                ControlFlow::Continue(())
            })
            .await
            .map_err(refusal)?;

        Ok(count)
    }
}

#[allow(clippy::unused_async_trait_impl)]
impl<S> FileSystemBackend for Ext4FileSystem<S>
where
    S: BlockSource,
    for<'a> dyn ReadTarget + 'a: Target<S::Buffer>,
{
    fn is_mutable(&self) -> bool {
        false
    }

    async fn lookup(&self, path: Path<'_>) -> Result<NodeId, FileSystemError> {
        let mut current = ROOT;
        for component in path.components() {
            let directory = self.directory(current).await?;
            let number = self
                .volume
                .find(&directory, component.as_str().as_bytes())
                .await
                .map_err(refusal)?
                .ok_or(FileSystemError::NotFound)?;
            current = NodeId::from_raw(number);
            self.inode(current).await?;
        }

        Ok(current)
    }

    async fn create(&self, _path: Path<'_>, _kind: NodeKind) -> Result<NodeId, FileSystemError> {
        Err(FileSystemError::ReadOnly)
    }

    async fn unlink(
        &self,
        _stores: &dyn ByteStore,
        _path: Path<'_>,
        _expected: NodeKind,
    ) -> Result<(), FileSystemError> {
        Err(FileSystemError::ReadOnly)
    }

    async fn rename(
        &self,
        _stores: &dyn ByteStore,
        _from: Path<'_>,
        _to: Path<'_>,
    ) -> Result<(), FileSystemError> {
        Err(FileSystemError::ReadOnly)
    }

    async fn retain(&self, node: NodeId) -> Result<(), FileSystemError> {
        // Узлы неизменяемого дерева не исчезают, и держателей бекенд не считает.
        self.contains(node)
    }

    async fn release(&self, _stores: &dyn ByteStore, _node: NodeId) {}

    async fn metadata(&self, node: NodeId) -> Result<NodeMetadata, FileSystemError> {
        let inode = self.inode(node).await?;
        if inode.kind() == Kind::Directory {
            return Ok(NodeMetadata {
                kind: NodeKind::Directory,
                size: self.visible_entries(&inode).await?,
            });
        }

        Ok(NodeMetadata {
            kind: NodeKind::File,
            size: inode.size(),
        })
    }

    async fn read_window(&self, node: NodeId) -> Result<Window, FileSystemError> {
        if self.inode(node).await?.kind() == Kind::Directory {
            return Err(FileSystemError::IsADirectory);
        }

        Err(FileSystemError::NotSupported)
    }

    async fn prepare_write(
        &self,
        _stores: &dyn ByteStore,
        _node: NodeId,
        _offset: u64,
        _len: usize,
    ) -> Result<Window, FileSystemError> {
        Err(FileSystemError::ReadOnly)
    }

    async fn commit_write(&self, _node: NodeId, _end: u64) -> Result<(), FileSystemError> {
        Err(FileSystemError::ReadOnly)
    }

    async fn set_size(
        &self,
        _stores: &dyn ByteStore,
        _node: NodeId,
        _size: u64,
    ) -> Result<(), FileSystemError> {
        Err(FileSystemError::ReadOnly)
    }

    async fn list(
        &self,
        node: NodeId,
        from: DirCursor,
        out: &mut [u8],
    ) -> Result<DirBatch, FileSystemError> {
        let directory = self.directory(node).await?;
        let mut next = u64::from(from.raw());
        let mut written = 0;
        let mut count = 0;
        let mut end = true;
        self.volume
            .entries(&directory, next, |entry| {
                if let Some(record) = visible(&entry) {
                    let Some(len) = out
                        .get_mut(written..)
                        .and_then(|rest| record.encode(rest).ok())
                    else {
                        // Запись не уместилась, и позиция продолжения указывает на неё.
                        end = false;
                        return ControlFlow::Break(());
                    };
                    written += len;
                    count += 1;
                }
                next = entry.next();
                ControlFlow::Continue(())
            })
            .await
            .map_err(refusal)?;

        Ok(DirBatch {
            listed: Listed {
                count,
                next: DirCursor::from_raw(
                    u32::try_from(next).map_err(|_| FileSystemError::NotSupported)?,
                ),
                end,
            },
            len: written,
        })
    }

    async fn pin(&self, node: NodeId) -> Result<(), FileSystemError> {
        self.contains(node)?;
        Err(FileSystemError::NotSupported)
    }

    async fn is_pinned(&self, node: NodeId) -> Result<bool, FileSystemError> {
        self.contains(node)?;
        Ok(false)
    }

    async fn read_at(
        &self,
        _stores: &dyn ByteStore,
        node: NodeId,
        offset: u64,
        len: usize,
        target: &dyn ReadTarget,
    ) -> Result<usize, FileSystemError> {
        let inode = self.inode(node).await?;
        self.volume
            .read_to(&inode, offset, len, target)
            .await
            .map_err(refusal)
    }
}

const fn node_kind(kind: Kind) -> Option<NodeKind> {
    match kind {
        Kind::File => Some(NodeKind::File),
        Kind::Directory => Some(NodeKind::Directory),
        Kind::Other => None,
    }
}

fn visible<'a>(entry: &Entry<'a>) -> Option<DirEntry<'a>> {
    let kind = node_kind(entry.kind())?;
    let name = str::from_utf8(entry.name()).ok()?;
    Component::new(name).ok()?;

    Some(DirEntry { kind, name })
}

fn refusal(error: Ext4Error) -> FileSystemError {
    match error {
        Ext4Error::Unsupported => FileSystemError::NotSupported,
        Ext4Error::NotADirectory => FileSystemError::NotADirectory,
        Ext4Error::IsADirectory => FileSystemError::IsADirectory,
        // `NotExt4` и `NeedsRecovery` получает создатель тома до построения бекенда.
        Ext4Error::Device
        | Ext4Error::Corrupted
        | Ext4Error::NotExt4
        | Ext4Error::NeedsRecovery => FileSystemError::Io,
    }
}

#[cfg(test)]
mod tests {
    use alloc::{string::String, vec, vec::Vec};

    use ext4::Volume;
    use ext4_test::{MemorySource, image};
    use filesystem_abi::{DirCursor, DirEntry, ENTRY_HEADER_SIZE, FileSystemError, NodeKind, Path};
    use ipc_test::complete;

    use super::Ext4FileSystem;
    use crate::{HeapByteStore, backend::FileSystemBackend, node::NodeId, store::host::WithStore};

    type Tree = WithStore<Ext4FileSystem<MemorySource>>;

    const SOURCE_BLOCK_SIZE: u32 = 512;
    const ROOT_NAMES: [&str; 6] = [
        "contiguous",
        "dir",
        "hello.txt",
        "large",
        "lost+found",
        "sparse",
    ];
    const HELLO_BODY: &[u8] = b"hello, ext4\n";
    const HELLO_ENTRY: &[u8] = b"\x09\x01hello.txt";
    const NESTED_ENTRY: &[u8] = b"\x0a\x01nested.txt";
    const LARGE_FILES: usize = 500;

    fn tree(source: MemorySource) -> Tree {
        WithStore {
            backend: Ext4FileSystem::new(complete(Volume::open(source)).expect("the volume opens")),
            stores: HeapByteStore::new(),
        }
    }

    fn default_tree() -> Tree {
        tree(MemorySource::new(image("default.img"), SOURCE_BLOCK_SIZE))
    }

    fn path(text: &str) -> Path<'_> {
        Path::new(text).expect("valid path")
    }

    fn node(fs: &Tree, text: &str) -> NodeId {
        fs.lookup(path(text)).expect("lookup")
    }

    fn read(fs: &Tree, text: &str) -> Result<Vec<u8>, FileSystemError> {
        let node = node(fs, text);
        let mut out = vec![0; 64];
        let count = fs.read_at(node, 0, &mut out)?;
        out.truncate(count);
        Ok(out)
    }

    fn names(fs: &Tree, text: &str, capacity: usize) -> Result<Vec<String>, FileSystemError> {
        let node = node(fs, text);
        let mut names = Vec::new();
        let mut from = DirCursor::START;
        loop {
            let mut out = vec![0; capacity];
            let batch = fs.list(node, from, &mut out)?;
            let mut offset = 0;
            for _ in 0..batch.listed.count {
                let decoded = DirEntry::decode(&out[offset..]).expect("record");
                names.push(String::from(decoded.entry.name));
                offset += decoded.len;
            }
            if batch.listed.end {
                return Ok(names);
            }
            from = batch.listed.next;
        }
    }

    fn sorted(mut names: Vec<String>) -> Vec<String> {
        names.sort();
        names
    }

    fn position(image: &[u8], bytes: &[u8]) -> usize {
        image
            .windows(bytes.len())
            .position(|window| window == bytes)
            .expect("the bytes are in the image")
    }

    #[test]
    fn creating_a_file_is_read_only() {
        let fs = default_tree();

        assert!(!fs.is_mutable());
        assert_eq!(
            fs.create(path("/new"), NodeKind::File),
            Err(FileSystemError::ReadOnly)
        );
    }

    #[test]
    fn a_symbolic_link_is_neither_listed_nor_found() {
        let fs = default_tree();
        let root = node(&fs, "/");

        assert_eq!(sorted(names(&fs, "/", 4096).expect("list")), ROOT_NAMES);
        assert_eq!(fs.lookup(path("/link")), Err(FileSystemError::NotFound));
        assert_eq!(
            fs.metadata(root).expect("metadata").size,
            ROOT_NAMES.len() as u64
        );
    }

    #[test]
    fn a_name_longer_than_the_limit_is_not_listed() {
        let fs = default_tree();

        let listed = names(&fs, "/", 4096).expect("list");

        assert!(listed.iter().all(|name| !name.starts_with("lll")));
    }

    #[test]
    fn a_name_outside_utf8_is_not_listed_and_its_neighbours_are() {
        let mut bytes = image("default.img");
        let name = position(&bytes, HELLO_ENTRY) + 2;
        bytes[name] = 0xFF;
        let fs = tree(MemorySource::new(bytes, SOURCE_BLOCK_SIZE));

        let listed = sorted(names(&fs, "/", 4096).expect("list"));

        let expected: Vec<&str> = ROOT_NAMES
            .into_iter()
            .filter(|name| *name != "hello.txt")
            .collect();
        assert_eq!(listed, expected);
    }

    #[test]
    fn a_nested_file_reads_its_bytes() {
        let fs = default_tree();
        let nested = node(&fs, "/dir/nested.txt");

        assert_eq!(read(&fs, "/dir/nested.txt"), Ok(b"nested\n".to_vec()));
        assert_eq!(fs.metadata(nested).expect("metadata").size, 7);
        assert_eq!(fs.read_at(nested, 7, &mut [0; 4]), Ok(0));
    }

    #[test]
    fn a_file_has_no_storage_window_and_is_not_pinned() {
        let fs = default_tree();
        let hello = node(&fs, "/hello.txt");
        let root = node(&fs, "/");

        assert_eq!(fs.read_window(hello), Err(FileSystemError::NotSupported));
        assert_eq!(fs.read_window(root), Err(FileSystemError::IsADirectory));
        assert_eq!(fs.pin(hello), Err(FileSystemError::NotSupported));
        assert_eq!(fs.is_pinned(hello), Ok(false));
    }

    #[test]
    fn a_file_in_the_middle_of_a_path_is_not_a_directory() {
        let fs = default_tree();

        assert_eq!(
            fs.lookup(path("/hello.txt/x")),
            Err(FileSystemError::NotADirectory)
        );
    }

    #[test]
    fn a_small_buffer_lists_every_entry_once() {
        let fs = default_tree();
        let capacity = 2 * (ENTRY_HEADER_SIZE + "file000".len());

        let listed = names(&fs, "/large", capacity).expect("list");

        let mut unique = sorted(listed.clone());
        unique.dedup();
        assert_eq!(listed.len(), LARGE_FILES);
        assert_eq!(unique.len(), LARGE_FILES);
    }

    #[test]
    fn a_source_failure_fails_the_read_and_spares_other_files() {
        let bytes = image("default.img");
        let block = position(&bytes, HELLO_BODY) as u64 / u64::from(SOURCE_BLOCK_SIZE);
        let fs = tree(MemorySource::new(bytes, SOURCE_BLOCK_SIZE).failing(block));

        assert_eq!(read(&fs, "/hello.txt"), Err(FileSystemError::Io));
        assert_eq!(read(&fs, "/dir/nested.txt"), Ok(b"nested\n".to_vec()));
    }

    #[test]
    fn a_damaged_directory_record_fails_the_listing() {
        let mut bytes = image("default.img");
        let record_len = position(&bytes, NESTED_ENTRY) - 2;
        bytes[record_len..record_len + 2].copy_from_slice(&0xFFFC_u16.to_le_bytes());
        let fs = tree(MemorySource::new(bytes, SOURCE_BLOCK_SIZE));

        assert_eq!(names(&fs, "/dir", 4096), Err(FileSystemError::Io));
    }
}
