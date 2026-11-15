use filesystem::{
    ByteStore, DirBatch, FileSystemBackend, NodeId, NodeMetadata, RamFileSystem, ReadTarget, Window,
};
use filesystem_abi::{DirCursor, FileSystemError, NodeKind, Path};

#[allow(async_fn_in_trait)]
pub(crate) trait Probe {
    fn looked_up(&self, _path: Path<'_>) {}

    fn named(&self, _path: Path<'_>, _node: NodeId) {}

    fn renamed(&self) {}

    fn windows(&self) -> bool {
        true
    }

    async fn reading(&self, _node: NodeId) {}
}

pub(crate) struct ProbedRam<P> {
    inner: RamFileSystem,
    probe: P,
}

impl<P> ProbedRam<P> {
    pub(crate) fn new(probe: P) -> Self {
        Self {
            inner: RamFileSystem::new(),
            probe,
        }
    }
}

impl<P: Probe> FileSystemBackend for ProbedRam<P> {
    fn is_mutable(&self) -> bool {
        self.inner.is_mutable()
    }

    async fn lookup(&self, path: Path<'_>) -> Result<NodeId, FileSystemError> {
        self.probe.looked_up(path);
        let node = self.inner.lookup(path).await?;
        self.probe.named(path, node);

        Ok(node)
    }

    async fn create(&self, path: Path<'_>, kind: NodeKind) -> Result<NodeId, FileSystemError> {
        let node = self.inner.create(path, kind).await?;
        self.probe.named(path, node);

        Ok(node)
    }

    async fn unlink(
        &self,
        stores: &dyn ByteStore,
        path: Path<'_>,
        expected: NodeKind,
    ) -> Result<(), FileSystemError> {
        self.inner.unlink(stores, path, expected).await
    }

    async fn rename(
        &self,
        stores: &dyn ByteStore,
        from: Path<'_>,
        to: Path<'_>,
    ) -> Result<(), FileSystemError> {
        self.probe.renamed();
        self.inner.rename(stores, from, to).await
    }

    async fn retain(&self, node: NodeId) -> Result<(), FileSystemError> {
        self.inner.retain(node).await
    }

    async fn release(&self, stores: &dyn ByteStore, node: NodeId) {
        self.inner.release(stores, node).await;
    }

    async fn metadata(&self, node: NodeId) -> Result<NodeMetadata, FileSystemError> {
        self.inner.metadata(node).await
    }

    async fn read_window(&self, node: NodeId) -> Result<Window, FileSystemError> {
        if self.probe.windows() {
            return self.inner.read_window(node).await;
        }

        self.inner.metadata(node).await?;
        Err(FileSystemError::NotSupported)
    }

    async fn prepare_write(
        &self,
        stores: &dyn ByteStore,
        node: NodeId,
        offset: u64,
        len: usize,
    ) -> Result<Window, FileSystemError> {
        self.inner.prepare_write(stores, node, offset, len).await
    }

    async fn commit_write(&self, node: NodeId, end: u64) -> Result<(), FileSystemError> {
        self.inner.commit_write(node, end).await
    }

    async fn set_size(
        &self,
        stores: &dyn ByteStore,
        node: NodeId,
        size: u64,
    ) -> Result<(), FileSystemError> {
        self.inner.set_size(stores, node, size).await
    }

    async fn list(
        &self,
        node: NodeId,
        from: DirCursor,
        out: &mut [u8],
    ) -> Result<DirBatch, FileSystemError> {
        self.inner.list(node, from, out).await
    }

    async fn pin(&self, node: NodeId) -> Result<(), FileSystemError> {
        self.inner.pin(node).await
    }

    async fn is_pinned(&self, node: NodeId) -> Result<bool, FileSystemError> {
        self.inner.is_pinned(node).await
    }

    async fn read_at(
        &self,
        stores: &dyn ByteStore,
        node: NodeId,
        offset: u64,
        len: usize,
        target: &dyn ReadTarget,
    ) -> Result<usize, FileSystemError> {
        self.probe.reading(node).await;
        self.inner.read_at(stores, node, offset, len, target).await
    }
}
