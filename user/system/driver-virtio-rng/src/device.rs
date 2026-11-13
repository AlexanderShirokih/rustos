//! Устройство virtio-rng за слотом шины с одной очередью запросов. Драйвер ставит в очередь
//! записываемый буфер, а устройство заполняет его случайными байтами.

use entropy_source_abi::Sample;
use executor::PortChannel;
use ipc::CallError;
use kernel_objects::{IrqLine, SessionTransport};
use runtime::Timeout;
use syscall::PAGE_SIZE;
use virtio::{
    Buffer, DeviceMemory, DeviceType, QUEUE_REGION_BYTES, QueueError, SplitQueue, Transport,
    TransportError,
};
use virtio_driver::{
    CompletionFailure, DmaRegion, SlotFailure, SlotRegisters, await_completion, open_slot,
};
use virtio_mmio_abi::{SlotError, VirtioMmioError, virtio_mmio};

const SLOT_CALL_TIMEOUT: Timeout = Timeout::from_secs(2);
const COMPLETION_TIMEOUT: Timeout = Timeout::from_secs(2);

const REQUEST_QUEUE: u16 = 0;
const REQUEST_QUEUE_SIZE: u16 = 2;

const SAMPLE_BYTES: usize = 32;

const WORD_BYTES: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConnectRefusal {
    Bus(CallError<VirtioMmioError>),
    Line(CallError<SlotError>),
    Transport(TransportError<SlotFailure>),
    Queue(QueueError<SlotFailure>),
    Slot(SlotFailure),
    Memory(kernel_objects::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Failure {
    Queue(QueueError<SlotFailure>),
    Completion(CompletionFailure),
    Memory,
    UnexpectedCompletion,
}

pub(crate) struct Device {
    transport: Transport<SlotRegisters>,
    line: IrqLine,
    queue: SplitQueue,
    queue_memory: DmaRegion,
    buffer: DmaRegion,
}

impl Device {
    pub(crate) async fn connect(
        bus: &virtio_mmio::Client<PortChannel<SessionTransport>>,
    ) -> Result<Self, ConnectRefusal> {
        let session = open_slot(bus, DeviceType::Entropy)
            .await
            .map_err(ConnectRefusal::Bus)?;
        let slot = PortChannel::client(session).with_wait(SLOT_CALL_TIMEOUT);
        let line = IrqLine::from(slot.irq().await.map_err(ConnectRefusal::Line)?);
        let mut transport = Transport::probe(SlotRegisters::new(slot), DeviceType::Entropy)
            .await
            .map_err(ConnectRefusal::Transport)?;
        transport
            .negotiate(0)
            .await
            .map_err(ConnectRefusal::Transport)?;

        let buffer = DmaRegion::new(PAGE_SIZE as u64).map_err(ConnectRefusal::Memory)?;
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
            buffer,
        })
    }

    pub(crate) async fn read(&mut self) -> Result<Sample, Failure> {
        let mut sample = [0; SAMPLE_BYTES];
        let mut filled = 0;
        // Устройство вправе заполнить буфер частично, и запрос повторяется до полного образца.
        while let Some(rest) = sample.get_mut(filled..).filter(|rest| !rest.is_empty()) {
            let written = self.request(rest.len()).await?;
            let chunk = rest.get_mut(..written).ok_or(Failure::Memory)?;
            self.buffer.read(0, chunk).map_err(|_| Failure::Memory)?;
            filled += written;
        }

        let [w0, w1, w2, w3] = sample.as_chunks::<WORD_BYTES>().0 else {
            return Err(Failure::Memory);
        };

        Ok(Sample {
            w0: u64::from_le_bytes(*w0),
            w1: u64::from_le_bytes(*w1),
            w2: u64::from_le_bytes(*w2),
            w3: u64::from_le_bytes(*w3),
        })
    }

    async fn request(&mut self, bytes: usize) -> Result<usize, Failure> {
        let target = Buffer {
            address: self.buffer.physical_address(),
            length: u32::try_from(bytes).map_err(|_| Failure::Memory)?,
        };
        let token = self
            .queue
            .submit(&mut self.transport, &mut self.queue_memory, &[], &[target])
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
        if completion.token != token || completion.written == 0 {
            return Err(Failure::UnexpectedCompletion);
        }

        usize::try_from(completion.written)
            .ok()
            .filter(|written| *written <= bytes)
            .ok_or(Failure::UnexpectedCompletion)
    }
}
