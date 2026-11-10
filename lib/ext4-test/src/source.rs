use alloc::{rc::Rc, vec::Vec};
use core::{
    cell::Cell,
    future::Future,
    pin::Pin,
    task::{Context, Poll},
};

use ext4::{BlockSource, DeviceError};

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
    fn block_size(&self) -> u32 {
        self.block_size
    }

    async fn read(&self, lba: u64, out: &mut [u8]) -> Result<(), DeviceError> {
        self.reads.set(self.reads.get() + 1);
        if self.yielding {
            YieldOnce::default().await;
        }

        let blocks = (out.len() / self.block_size as usize) as u64;
        if self
            .failing
            .is_some_and(|failing| (lba..lba + blocks).contains(&failing))
        {
            return Err(DeviceError);
        }

        let start = usize::try_from(lba)
            .ok()
            .and_then(|lba| lba.checked_mul(self.block_size as usize))
            .ok_or(DeviceError)?;
        let bytes = start
            .checked_add(out.len())
            .and_then(|end| self.bytes.get(start..end))
            .ok_or(DeviceError)?;

        out.copy_from_slice(bytes);

        Ok(())
    }
}
