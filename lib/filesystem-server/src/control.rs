//! Управляющий порт: дескрипторы, метаданные и выдача capability файлового обмена.

use alloc::rc::Rc;

use filesystem::{FileSystemBackend, NodeId};
use filesystem_abi::{
    AccessMode, Content, FileSystemError, NodeDescriptor, NodeInfo, NodeKind, OpenFlags, Opened,
    PATH_MAX, file_system,
};
use ipc::{IntoWireValue, ServiceOwner};
use kernel_objects::{Delivery, IssuedHandle, MemoryRegion, kind};

use crate::{
    io::{Exchange, Lease},
    server::Shared,
    service::{Serving, client_of, scoped},
    slots::Bracket,
};

type Debt = IssuedHandle<kind::Reply>;

pub(crate) struct Control<B> {
    pub(crate) shared: Rc<Shared<B>>,
    pub(crate) volume: usize,
}

impl<B> Clone for Control<B> {
    fn clone(&self) -> Self {
        Self {
            shared: self.shared.clone(),
            volume: self.volume,
        }
    }
}

impl<B: 'static> ServiceOwner for Control<B> {
    type Service = Self;

    fn service(&self) -> &Self {
        self
    }
}

impl<B: FileSystemBackend + 'static> Control<B> {
    const fn serving(&self) -> Serving<'_, B> {
        Serving {
            shared: &self.shared,
            volume: self.volume,
        }
    }

    async fn path_node(
        &self,
        delivery: &Delivery,
        path: &str,
    ) -> Result<Option<NodeId>, FileSystemError> {
        let client = client_of(delivery)?;
        let (scope, backend) = self.shared.with_state(self.volume, |state| {
            let scope = state.sessions.get_mut(client)?.attachment().scope.clone();
            Ok((scope, state.backend.clone()))
        })?;
        let mut full = [0; PATH_MAX];
        let path = scoped(&scope, path, &mut full)?;
        match backend.lookup(path).await {
            Ok(node) => Ok(Some(node)),
            Err(FileSystemError::NotFound) => Ok(None),
            Err(error) => Err(error),
        }
    }

    async fn opened(
        &self,
        delivery: &Delivery,
        path: &str,
        mode: AccessMode,
        flags: OpenFlags,
    ) -> Result<Opened<MemoryRegion>, FileSystemError> {
        let serving = self.serving();
        let unlocked = async || {
            serving
                .open(delivery, path, mode, flags, None)
                .await?
                .ok_or(FileSystemError::NotFound)
        };
        if !flags.contains(OpenFlags::TRUNCATE) {
            return unlocked().await;
        }

        loop {
            let Some(node) = self.path_node(delivery, path).await? else {
                return unlocked().await;
            };

            let lease = Lease::node(self.shared.clone(), self.volume, node).await?;
            let _locked = lease.lock.lock().await;
            let _bracket = Bracket::open(&self.shared, self.volume, node)?;
            // Усекается только узел под замком. Если путь уже называет другой узел, следующий
            // проход захватывает его замок.
            if let Some(opened) = serving
                .open(delivery, path, mode, flags, Some(node))
                .await?
            {
                return Ok(opened);
            }
        }
    }

    fn exchange<T>(
        &self,
        delivery: &Delivery,
        operation: impl FnOnce(&Exchange) -> Result<T, FileSystemError>,
    ) -> Result<T, FileSystemError> {
        let client = client_of(delivery)?;
        self.shared.with_state(self.volume, |state| {
            operation(
                state
                    .sessions
                    .get_mut(client)?
                    .attachment()
                    .io
                    .as_ref()
                    .ok_or(FileSystemError::NoBuffer)?,
            )
        })
    }
}

#[allow(clippy::unused_async_trait_impl)]
impl<B: FileSystemBackend + 'static> file_system::Service<Delivery> for Control<B> {
    fn start_io(&self, delivery: &Delivery, reply: file_system::start_io::Reply<Debt>) {
        let client = client_of(delivery);
        let started = client.and_then(|client| Exchange::start(&self.shared, self.volume, client));
        let installed = started.is_ok();

        if reply.send(started).is_err()
            && installed
            && let Ok(client) = client
        {
            let exchange = self
                .shared
                .with_state(self.volume, |state| {
                    Ok(state.sessions.get_mut(client)?.attachment_mut().io.take())
                })
                .ok()
                .flatten();
            drop(exchange);
        }
    }

    fn take_io_region(
        &self,
        delivery: &Delivery,
        region: u64,
    ) -> impl IntoWireValue<Delivery, Read = Result<ipc::wire::Cap<kind::MemoryRegion>, FileSystemError>>
    {
        self.exchange(delivery, |exchange| exchange.claim(region))
    }

    fn take_io_scratch(
        &self,
        delivery: &Delivery,
    ) -> impl IntoWireValue<Delivery, Read = Result<ipc::wire::Cap<kind::MemoryRegion>, FileSystemError>>
    {
        self.exchange(delivery, Exchange::scratch)
    }

    async fn open(
        &self,
        delivery: &Delivery,
        path: &str,
        mode: AccessMode,
        flags: OpenFlags,
    ) -> impl IntoWireValue<Delivery, Read = Result<Opened, FileSystemError>> {
        self.opened(delivery, path, mode, flags).await
    }

    fn close(&self, delivery: &Delivery, fd: NodeDescriptor) -> Result<u32, FileSystemError> {
        self.serving().close(delivery, fd)
    }

    async fn set_size(
        &self,
        delivery: &Delivery,
        fd: NodeDescriptor,
        size: u64,
    ) -> Result<u32, FileSystemError> {
        let lease =
            Lease::descriptor(self.shared.clone(), self.volume, client_of(delivery)?, fd).await?;
        let _locked = lease.lock.lock().await;
        let _bracket = Bracket::open(&self.shared, self.volume, lease.node)?;
        self.serving().set_size(delivery, fd, size).await
    }

    async fn stat(
        &self,
        delivery: &Delivery,
        fd: NodeDescriptor,
    ) -> Result<NodeInfo, FileSystemError> {
        self.serving().stat(delivery, fd).await
    }

    async fn rename(
        &self,
        delivery: &Delivery,
        from: &str,
        to: &str,
    ) -> Result<u32, FileSystemError> {
        self.serving().rename(delivery, from, to).await
    }

    async fn unlink(
        &self,
        delivery: &Delivery,
        path: &str,
        expected: NodeKind,
    ) -> Result<u32, FileSystemError> {
        self.serving().unlink(delivery, path, expected).await
    }

    async fn create_backed(
        &self,
        delivery: &Delivery,
        path: &str,
        region: IssuedHandle<kind::MemoryRegion>,
        size: u64,
    ) -> Result<u32, FileSystemError> {
        self.serving()
            .create_backed(delivery, path, region, size)
            .await
    }

    async fn backing_memory(
        &self,
        delivery: &Delivery,
        fd: NodeDescriptor,
        reply: file_system::backing_memory::Reply<Debt>,
    ) {
        let lease = match client_of(delivery) {
            Ok(client) => Lease::descriptor(self.shared.clone(), self.volume, client, fd).await,
            Err(error) => Err(error),
        };
        let lease = match lease {
            Ok(lease) => lease,
            Err(error) => {
                let _ = reply.send(Err::<MemoryRegion, _>(error));
                return;
            }
        };
        // Ответ и `pin` идут под замком узла и внутри скобки, и закрытие скобки публикует
        // закреплённый узел.
        let _locked = lease.lock.lock().await;
        let bracket = Bracket::open(&self.shared, self.volume, lease.node);
        let backing = match &bracket {
            Ok(_) => self.serving().backing_memory(delivery, fd).await,
            Err(error) => Err(*error),
        };
        let node = backing.as_ref().ok().map(|backing| backing.node);

        if reply.send(backing.map(|backing| backing.region)).is_ok()
            && let Some(node) = node
            && let Ok((backend, _)) = self.shared.parts(self.volume)
        {
            let pinned = backend.pin(node).await;
            debug_assert!(pinned.is_ok());
        }
    }

    async fn open_root(
        &self,
        delivery: &Delivery,
        path: &str,
    ) -> impl IntoWireValue<
        Delivery,
        Read = Result<ipc::wire::Session<file_system::Protocol>, FileSystemError>,
    > {
        self.serving().open_root(delivery, path).await
    }

    async fn take_content(
        &self,
        delivery: &Delivery,
        fd: NodeDescriptor,
    ) -> impl IntoWireValue<Delivery, Read = Result<Content, FileSystemError>> {
        self.serving().take_content(delivery, fd).await
    }
}
