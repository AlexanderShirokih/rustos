use alloc::{rc::Rc, vec::Vec};
use core::{
    cell::Cell,
    future::Future,
    pin::Pin,
    task::{Context, Poll},
};

use ext4::{BlockSource, DeviceError, Target};

/// Источник блоков над байтами образа. Считает чтения, может уступать поток перед каждым из них
/// и отказывать в чтении, которое задевает заданный блок.
pub struct MemorySource {
    bytes: Vec<u8>,
    block_size: u32,
    reads: Rc<Cell<usize>>,
    yielding: bool,
    failing: Option<u64>,
}

#[derive(Default)]
struct YieldOnce {
    yielded: bool,
}

impl MemorySource {
    /// Источник над `bytes` с блоком `block_size` байт.
    pub fn new(bytes: Vec<u8>, block_size: u32) -> Self {
        Self {
            bytes,
            block_size,
            reads: Rc::default(),
            yielding: false,
            failing: None,
        }
    }

    /// Счётчик чтений источника.
    pub fn reads(&self) -> Rc<Cell<usize>> {
        Rc::clone(&self.reads)
    }

    /// Источник, который уступает поток один раз перед каждым чтением.
    pub fn yielding(self) -> Self {
        Self {
            yielding: true,
            ..self
        }
    }

    /// Источник, который отказывает в каждом чтении, задевающем блок `lba`.
    pub fn failing(self, lba: u64) -> Self {
        Self {
            failing: Some(lba),
            ..self
        }
    }

    async fn span(&self, lba: u64, skip: usize, len: usize) -> Result<&[u8], DeviceError> {
        self.reads.set(self.reads.get() + 1);
        if self.yielding {
            YieldOnce::default().await;
        }

        let block_size = self.block_size as usize;
        let blocks = (skip + len).div_ceil(block_size) as u64;
        if self
            .failing
            .is_some_and(|failing| (lba..lba + blocks).contains(&failing))
        {
            return Err(DeviceError);
        }

        let start = usize::try_from(lba)
            .ok()
            .and_then(|lba| lba.checked_mul(block_size))
            .and_then(|start| start.checked_add(skip))
            .ok_or(DeviceError)?;

        start
            .checked_add(len)
            .and_then(|end| self.bytes.get(start..end))
            .ok_or(DeviceError)
    }
}

impl Future for YieldOnce {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.yielded {
            return Poll::Ready(());
        }

        self.yielded = true;
        cx.waker().wake_by_ref();

        Poll::Pending
    }
}

#[allow(clippy::unused_async_trait_impl)]
impl BlockSource for MemorySource {
    type Buffer = [u8];

    fn block_size(&self) -> u32 {
        self.block_size
    }

    async fn read(&self, lba: u64, out: &mut [u8]) -> Result<(), DeviceError> {
        out.copy_from_slice(self.span(lba, 0, out.len()).await?);

        Ok(())
    }

    async fn read_to<T: Target<[u8]> + ?Sized>(
        &self,
        lba: u64,
        skip: usize,
        len: usize,
        target: &T,
        at: usize,
    ) -> Result<(), DeviceError> {
        let bytes = self.span(lba, skip, len).await?;

        target.put(at, bytes, 0, len)
    }
}
