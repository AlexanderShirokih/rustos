use syscall::{Handle, SyscallError, Timeout, WaitItem, WaitableKind};

use crate::{
    error::{Error, Result, value},
    svc,
};

mod dma;
mod irq;
mod memory;
mod port;
mod process;
mod signal;
mod thread;

pub use dma::DmaBuffer;
pub use irq::{IrqControl, IrqLine};
pub use memory::{
    AnonymousMapping, LoadWords, MapError, MappedPages, Mapping, MemoryRegion, MmioMapping,
    MmioWindow, ReadOnlyMapping, RegionInfo, RegionKind, Resource, WriteCombiningMapping,
};
pub use port::{Pending, Port, Reply, ServicePort};
pub use process::Process;
pub use signal::Signal;
pub use thread::{Thread, ThreadEntry};

pub(crate) fn wait_signals<K: WaitableKind>(
    handle: Handle<K>,
    mask: u32,
    timeout: Timeout,
) -> Result<u32> {
    value(svc::signal_wait_one(handle, mask, timeout))
        .map(|observed| (observed & 0xFFFF_FFFF) as u32)
}

/// Ждёт сигнал из маски на любой из записей `items` до `timeout`. Возвращает
/// индекс сработавшей записи. Длина `items` - от 1 до
/// [`syscall::WAIT_MANY_MAX_COUNT`].
pub fn wait_any(items: &[WaitItem], timeout: Timeout) -> Result<usize> {
    let (observed, index) = svc::signal_wait_many(items, timeout);
    value(observed)?;
    usize::try_from(index).map_err(|_| Error::Syscall(SyscallError::InvalidArgument))
}
