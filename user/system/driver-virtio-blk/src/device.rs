//! Устройство virtio-blk за слотом шины: подключение и обмен запросами.
//!
//! Из признаков устройства драйвер согласует `BLK_SIZE`, `SIZE_MAX` и `RO`. QEMU запускает
//! устройство без согласованных `FLUSH` и `CONFIG_WCE` в режиме сквозной записи и завершает
//! запрос записи после сброса данных в образ диска на хосте (`hw/block/virtio-blk.c`,
//! `virtio_blk_set_status`).

use block_abi::BlockInfo;
use driver_virtio_blk::{Channel, GeometryError, geometry};
use executor::PortChannel;
use ipc::CallError;
use kernel_objects::{IrqLine, Session};
use runtime::{Timeout, log_fmt};
use syscall::PAGE_SIZE;
use virtio::{
    Buffer, DeviceMemory, DeviceType, QUEUE_REGION_BYTES, QueueError, SplitQueue, Transport,
    TransportError,
    block::{
        Config, HEADER_BYTES, ID_BYTES, REQUEST_QUEUE, RequestKind, Serial, Status, encode_header,
        feature,
    },
};
use virtio_driver::{CompletionFailure, DmaRegion, SlotFailure, SlotRegisters, await_completion};
use virtio_mmio_abi::{SlotError, virtio_slot};

const SLOT_CALL_TIMEOUT: Timeout = Timeout::from_secs(2);
const COMPLETION_TIMEOUT: Timeout = Timeout::from_secs(2);

const REQUEST_QUEUE_SIZE: u16 = 4;

const STATUS_OFFSET: usize = HEADER_BYTES;
const STATUS_BYTES: u32 = 1;
const STATUS_UNWRITTEN: u8 = 0xFF;
const ID_OFFSET: usize = STATUS_OFFSET + STATUS_BYTES as usize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConnectRefusal {
    Line(CallError<SlotError>),
    Transport(TransportError<SlotFailure>),
    Geometry(GeometryError),
    Queue(QueueError<SlotFailure>),
    Slot(SlotFailure),
    Memory(kernel_objects::Error),
    Identify(Failure),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Failure {
    Queue(QueueError<SlotFailure>),
    Completion(CompletionFailure),
    Memory,
    UnexpectedCompletion,
}

pub(crate) struct Connected {
    pub(crate) device: Device,
    pub(crate) info: BlockInfo,
    pub(crate) serial: Option<Serial>,
}

pub(crate) struct Device {
    transport: Transport<SlotRegisters>,
    line: IrqLine,
    queue: SplitQueue,
    queue_memory: DmaRegion,
    header: DmaRegion,
}

impl Device {
    pub(crate) async fn connect(
        slot: Session<virtio_slot::Protocol>,
    ) -> Result<Connected, ConnectRefusal> {
        let slot = PortChannel::client(slot).with_wait(SLOT_CALL_TIMEOUT);
        let line = IrqLine::from(slot.irq().await.map_err(ConnectRefusal::Line)?);
        let mut transport = Transport::probe(SlotRegisters::new(slot), DeviceType::Block)
            .await
            .map_err(ConnectRefusal::Transport)?;
        let accepted = transport
            .negotiate(feature::BLK_SIZE | feature::SIZE_MAX | feature::RO)
            .await
            .map_err(ConnectRefusal::Transport)?;
        let config = Config::read(&transport)
            .await
            .map_err(ConnectRefusal::Slot)?;
        let info = geometry(accepted, config).map_err(ConnectRefusal::Geometry)?;
        let mut device = Self::start(transport, line).await?;
        match device.identify().await {
            Ok(serial) => Ok(Connected {
                device,
                info,
                serial,
            }),
            Err(failure) => {
                device.release().await;
                Err(ConnectRefusal::Identify(failure))
            }
        }
    }

    async fn start(
        mut transport: Transport<SlotRegisters>,
        line: IrqLine,
    ) -> Result<Self, ConnectRefusal> {
        let header = DmaRegion::new(PAGE_SIZE as u64).map_err(ConnectRefusal::Memory)?;
        let mut queue_memory =
            DmaRegion::new(QUEUE_REGION_BYTES as u64).map_err(ConnectRefusal::Memory)?;
        let queue = SplitQueue::new(
            &mut transport,
            &mut queue_memory,
            REQUEST_QUEUE,
            REQUEST_QUEUE_SIZE,
        )
        .await
        .map_err(ConnectRefusal::Queue)?;
        if let Err(failure) = transport.start().await {
            // Несброшенное устройство вправе обращаться к очереди до конца процесса.
            if transport.reset().await.is_err() {
                core::mem::forget(queue_memory);
            }

            return Err(ConnectRefusal::Slot(failure));
        }

        Ok(Self {
            transport,
            line,
            queue,
            queue_memory,
            header,
        })
    }

    async fn release(mut self) {
        if self.transport.reset().await.is_err() {
            // Устройство может обращаться к DMA-регионам до подтверждённого сброса.
            core::mem::forget((self.queue_memory, self.header));
        }
    }

    async fn identify(&mut self) -> Result<Option<Serial>, Failure> {
        let id = Buffer {
            address: self.header.physical_address() + ID_OFFSET as u64,
            length: u32::try_from(ID_BYTES).map_err(|_| Failure::Memory)?,
        };
        let status = self.exchange(RequestKind::GetId, 0, id).await?;
        if Status::parse(status) != Ok(Status::Ok) {
            return Ok(None);
        }

        let mut id = [0; ID_BYTES];
        self.header
            .read(ID_OFFSET, &mut id)
            .map_err(|_| Failure::Memory)?;

        Ok(Some(Serial::new(id)))
    }

    async fn exchange(
        &mut self,
        kind: RequestKind,
        sector: u64,
        data: Buffer,
    ) -> Result<u8, Failure> {
        self.header
            .write(0, &encode_header(kind, sector))
            .map_err(|_| Failure::Memory)?;
        // Статус, который устройство не записало, не совпадает ни с одним значением статуса.
        self.header
            .write(STATUS_OFFSET, &[STATUS_UNWRITTEN])
            .map_err(|_| Failure::Memory)?;

        let base = self.header.physical_address();
        let header = Buffer {
            address: base,
            length: u32::try_from(HEADER_BYTES).map_err(|_| Failure::Memory)?,
        };
        let status = Buffer {
            address: base + STATUS_OFFSET as u64,
            length: STATUS_BYTES,
        };
        let (readable, writable): (&[Buffer], &[Buffer]) = match kind {
            RequestKind::Read | RequestKind::GetId => (&[header], &[data, status]),
            RequestKind::Write => (&[header, data], &[status]),
        };
        let token = self
            .queue
            .submit(
                &mut self.transport,
                &mut self.queue_memory,
                readable,
                writable,
            )
            .await
            .map_err(Failure::Queue)?;

        let completion = await_completion(
            &mut self.queue,
            &mut self.transport,
            &mut self.queue_memory,
            &self.line,
            COMPLETION_TIMEOUT,
        )
        .await
        .map_err(Failure::Completion)?;
        if completion.token != token {
            return Err(Failure::UnexpectedCompletion);
        }

        let mut status = [STATUS_UNWRITTEN];
        self.header
            .read(STATUS_OFFSET, &mut status)
            .map_err(|_| Failure::Memory)?;
        let [status] = status;
        Ok(status)
    }
}

impl Channel for Device {
    type Region = DmaRegion;

    async fn transfer(
        &mut self,
        kind: RequestKind,
        sector: u64,
        region: &DmaRegion,
        bytes: u32,
    ) -> Option<u8> {
        let data = Buffer {
            address: region.physical_address(),
            length: bytes,
        };

        self.exchange(kind, sector, data)
            .await
            .inspect_err(|failure| {
                log_fmt(format_args!(
                    "request to sector {sector} failed: {failure:?}"
                ));
            })
            .ok()
    }

    async fn reset(&mut self) -> bool {
        self.transport
            .reset()
            .await
            .inspect_err(|failure| log_fmt(format_args!("device reset failed: {failure:?}")))
            .is_ok()
    }
}
