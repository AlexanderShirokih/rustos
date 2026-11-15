//! Источник блоков тома ext4 поверх сессии `BlockDevice`.

use core::fmt;

use block_abi::{BlockError, BlockInfo, block_device};
use component_startup::{Session, StartupFailure};
use executor::{Mutex, PortChannel};
use ext4::{BlockSource, DeviceError, Ext4Error, Target};
use ipc::{CallError, wire::IpcError};
use kernel_objects::{MappedPages, Mapping, MemoryRegion, SessionTransport};
use runtime::{Timeout, UserMemFlags};

const DISK_REPLY_TIMEOUT: Timeout = Timeout::from_secs(5);

pub(crate) enum Refusal {
    Disk(StartupFailure),
    Info(IpcError),
    Buffer(CallError<BlockError>),
    Map(kernel_objects::Error),
    Volume(Ext4Error),
}

pub(crate) struct DeviceSource {
    disk: block_device::Client<PortChannel<SessionTransport>>,
    buffer: Mutex<Mapping>,
    info: BlockInfo,
}

impl fmt::Display for Refusal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Disk(failure) => write!(formatter, "disk session {failure:?}"),
            Self::Info(error) => write!(formatter, "disk info {error:?}"),
            Self::Buffer(error) => write!(formatter, "disk buffer {error:?}"),
            Self::Map(error) => write!(formatter, "buffer mapping {error:?}"),
            Self::Volume(error) => write!(formatter, "volume {error:?}"),
        }
    }
}

impl DeviceSource {
    pub(crate) async fn open(session: Session<block_device::Protocol>) -> Result<Self, Refusal> {
        let disk = PortChannel::client(session).with_wait(DISK_REPLY_TIMEOUT);
        let info = disk.info().await.map_err(Refusal::Info)?;
        let region = disk
            .acquire_buffer(info.transfer_max())
            .await
            .map_err(Refusal::Buffer)?;
        let buffer = Mapping::full(MemoryRegion::from(region), UserMemFlags::ReadWrite)
            .map_err(|refused| Refusal::Map(refused.error))?;

        Ok(Self {
            disk,
            buffer: Mutex::new(buffer),
            info,
        })
    }
}

impl BlockSource for DeviceSource {
    type Buffer = MappedPages;

    fn block_size(&self) -> u32 {
        self.info.block_size()
    }

    async fn read(&self, lba: u64, out: &mut [u8]) -> Result<(), DeviceError> {
        let buffer = self.buffer.lock().await;
        let block_bytes = self.info.block_size() as usize;
        let mut next = lba;

        for part in out.chunks_mut(self.info.transfer_max() as usize) {
            let count = u32::try_from(part.len() / block_bytes).map_err(|_| DeviceError)?;
            self.disk.read(next, count).await.map_err(|_| DeviceError)?;
            buffer.copy_out_at(0, part).map_err(|_| DeviceError)?;
            next = next.checked_add(u64::from(count)).ok_or(DeviceError)?;
        }

        Ok(())
    }

    async fn read_to<T: Target<MappedPages> + ?Sized>(
        &self,
        lba: u64,
        skip: usize,
        len: usize,
        target: &T,
        at: usize,
    ) -> Result<(), DeviceError> {
        let buffer = self.buffer.lock().await;
        let block_bytes = self.info.block_size() as usize;
        let transfer = self.info.transfer_max() as usize;
        let mut next = lba
            .checked_add((skip / block_bytes) as u64)
            .ok_or(DeviceError)?;
        let mut skip = skip % block_bytes;
        let mut done = 0;

        while done < len {
            let span = (skip + len - done).min(transfer);
            let count = u32::try_from(span.div_ceil(block_bytes)).map_err(|_| DeviceError)?;
            self.disk.read(next, count).await.map_err(|_| DeviceError)?;

            let part = span - skip;
            target.put(at + done, &buffer, skip, part)?;
            done += part;
            skip = 0;
            next = next.checked_add(u64::from(count)).ok_or(DeviceError)?;
        }

        Ok(())
    }
}
