//! Устройство корневого порта: сброс порта, адрес, дескрипторы, выбор первой конфигурации,
//! control-передачи нулевой конечной точки и передачи конечной точки прерываний IN интерфейса
//! (спецификация xHCI 1.2, разделы 4.3, 4.6 и 6.2, спецификация USB 2.0, глава 9).

use alloc::vec::Vec;
use core::{
    cell::{Cell, RefCell},
    future::poll_fn,
    task::{Poll, Waker},
};

use executor::Mutex;
use io::mmio::complete_memory_writes;
use kernel_objects::DmaBuffer;
use runtime::{Timeout, log_fmt};
use syscall::PAGE_SIZE;
use usb_abi::{ControlError, InterfaceInfo, ReportError, Setup};

use crate::{
    controller::{
        self, CODE_SHORT_PACKET, CODE_STALL, CODE_STOPPED, CODE_STOPPED_LENGTH_INVALID,
        CODE_STOPPED_SHORT_PACKET, CODE_SUCCESS, Completion, Controller, page, settle,
    },
    registers::Registers,
    ring::{
        Ring, TYPE_ADDRESS_DEVICE, TYPE_CONFIGURE_ENDPOINT, TYPE_DATA, TYPE_DISABLE_SLOT,
        TYPE_ENABLE_SLOT, TYPE_EVALUATE_CONTEXT, TYPE_NORMAL, TYPE_RESET_ENDPOINT,
        TYPE_SET_DEQUEUE, TYPE_SETUP, TYPE_STATUS, TYPE_STOP_ENDPOINT, Trb, split, trb_type,
        write_words,
    },
};

const TRANSFER_TIMEOUT: Timeout = Timeout::from_secs(1);

const PORT_CONNECTED: u32 = 1 << 0;
const PORT_ENABLED: u32 = 1 << 1;
const PORT_RESET: u32 = 1 << 4;
const PORT_RESET_CHANGE: u32 = 1 << 21;
const PORT_CHANGES: u32 = 0x7f << 17;
const PORT_PRESERVED: u32 = 1 << 9 | 0b11 << 14 | 0b111 << 25;

const SPEED_SHIFT: u32 = 10;
const SPEED_MASK: u32 = 0xf;
const SPEED_HIGH: u32 = 3;
const SPEED_SUPER: u32 = 4;

const FULL_SPEED_PACKET: u32 = 8;
const HIGH_SPEED_PACKET: u32 = 64;
const SUPER_SPEED_PACKET: u32 = 512;

const ADD_SLOT: u32 = 1 << 0;
const ADD_CONTROL: u32 = 1 << 1;
const CONTEXT_ENTRIES_SHIFT: u32 = 27;
const SLOT_SPEED_SHIFT: u32 = 20;
const SLOT_PORT_SHIFT: u32 = 16;
const ERROR_RETRIES: u32 = 3 << 1;
const CONTROL_ENDPOINT_TYPE: u32 = 4 << 3;
const INTERRUPT_IN_TYPE: u32 = 7 << 3;
const PACKET_SHIFT: u32 = 16;
const BURST_SHIFT: u32 = 8;
const INTERVAL_SHIFT: u32 = 16;
const PAYLOAD_HIGH_SHIFT: u32 = 24;
const PAYLOAD_LOW_SHIFT: u32 = 16;
const AVERAGE_TRB_BYTES: u32 = 8;
const ENDPOINT_CONTEXT_WORDS: usize = 5;

const PACKET_SIZE_MASK: u16 = 0x7ff;
const TRANSACTIONS_SHIFT: u16 = 11;
const TRANSACTIONS_MASK: u16 = 0b11;
const LONGEST_INTERVAL: u8 = 16;
const MICROFRAMES_PER_FRAME: u32 = 8;

const SLOT_SHIFT: u32 = 24;
const ENDPOINT_SHIFT: u32 = 16;
const CONTROL_ENDPOINT: u32 = 1;
const CONTROL_ENDPOINT_CONTEXT: u8 = 1;

const SETUP_BYTES: u32 = 8;
const IMMEDIATE: u32 = 1 << 6;
const INTERRUPT_ON_COMPLETION: u32 = 1 << 5;
const INTERRUPT_ON_SHORT: u32 = 1 << 2;
const DIRECTION_IN: u32 = 1 << 16;
const TRANSFER_OUT: u32 = 2 << 16;
const TRANSFER_IN: u32 = 3 << 16;

pub(crate) const STANDARD_IN: u8 = 0x80;
const STANDARD_OUT: u8 = 0x00;
pub(crate) const REQUEST_TYPE_MASK: u8 = 0x60;

pub(crate) const SET_ADDRESS: u8 = 5;
pub(crate) const GET_DESCRIPTOR: u8 = 6;
pub(crate) const SET_CONFIGURATION: u8 = 9;

const DEVICE: u8 = 1;
const CONFIGURATION: u8 = 2;
const INTERFACE: u8 = 4;
const ENDPOINT: u8 = 5;
const SUPER_SPEED_COMPANION: u8 = 0x30;

const ENDPOINT_IN: u8 = 0x80;
const ENDPOINT_NUMBER_MASK: u8 = 0x0f;
const TRANSFER_TYPE_MASK: u8 = 0b11;
const TRANSFER_INTERRUPT: u8 = 3;

const PACKET_PREFIX_BYTES: u16 = 8;
const DEVICE_BYTES: u16 = 18;
const CONFIGURATION_HEADER_BYTES: u16 = 9;

pub(crate) struct Device {
    slot: u8,
    control: Mutex<Ring>,
    input: DmaBuffer,
    output: DmaBuffer,
    pub(crate) interfaces: Vec<Interface>,
}

pub(crate) struct Interface {
    pub(crate) info: InterfaceInfo,
    pub(crate) endpoint: Option<Endpoint>,
}

pub(crate) struct Endpoint {
    descriptor: InterruptIn,
    ring: Mutex<Ring>,
    pending: Pending,
}

#[derive(Default)]
struct Pending {
    active: Cell<bool>,
    idle: RefCell<Option<Waker>>,
}

#[derive(Clone, Copy)]
struct DeclaredInterface {
    info: InterfaceInfo,
    endpoint: Option<InterruptIn>,
}

#[derive(Clone, Copy)]
struct InterruptIn {
    context_index: u8,
    packet: u16,
    interval: u8,
    companion: Option<Companion>,
}

#[derive(Clone, Copy)]
struct Companion {
    burst: u8,
    bytes_per_interval: u16,
}

#[derive(Debug)]
#[allow(dead_code)]
pub(crate) enum Failure {
    Port,
    Controller(controller::Failure),
    Transfer(ControlError),
    Descriptor,
}

impl Device {
    async fn attach(
        controller: &Controller,
        port: u8,
        scratch: &DmaBuffer,
    ) -> Result<Self, Failure> {
        let speed = reset_port(controller.registers(), port).await?;
        let enabled = controller
            .command([0, 0, 0, trb_type(TYPE_ENABLE_SLOT)])
            .await
            .map_err(Failure::Controller)?;

        let slot = enabled.slot;
        let allocated = (|| {
            Ok(Self {
                slot,
                control: Mutex::new(memory(Ring::new())?),
                input: memory(page())?,
                output: memory(page())?,
                interfaces: Vec::new(),
            })
        })();
        let configured = match allocated {
            Ok(mut device) => device
                .configure(controller, port, speed, scratch)
                .await
                .map(|()| device),
            Err(failure) => Err(failure),
        };
        if configured.is_err() {
            disable(controller, slot).await;
        }

        configured
    }

    async fn configure(
        &mut self,
        controller: &Controller,
        port: u8,
        speed: u32,
        scratch: &DmaBuffer,
    ) -> Result<(), Failure> {
        controller
            .set_device_context(self.slot, self.output.physical_address())
            .map_err(Failure::Controller)?;

        let dequeue = self.control.lock().await.enqueue_pointer();
        let packet = address(controller, self.slot, port, speed, dequeue, &self.input).await?;
        self.match_packet(controller, scratch, speed, packet)
            .await?;

        let descriptor = self
            .descriptor(controller, scratch, DEVICE, DEVICE_BYTES)
            .await?;
        let (vendor_id, product_id) = (word(&descriptor, 8)?, word(&descriptor, 10)?);
        let (value, declared) = self
            .read_configuration(controller, scratch, vendor_id, product_id)
            .await?;
        self.interfaces = declared
            .into_iter()
            .map(Interface::new)
            .collect::<kernel_objects::Result<_>>()
            .map_err(|error| Failure::Controller(controller::Failure::Memory(error)))?;
        self.configure_endpoints(controller, port, speed).await?;

        let select = Setup {
            request_type: STANDARD_OUT,
            request: SET_CONFIGURATION,
            value: u16::from(value),
            index: 0,
        };
        self.control(controller, select, 0, 0, || true)
            .await
            .map(drop)
            .map_err(Failure::Transfer)
    }

    async fn match_packet(
        &self,
        controller: &Controller,
        scratch: &DmaBuffer,
        speed: u32,
        packet: u32,
    ) -> Result<(), Failure> {
        let prefix = self
            .descriptor(controller, scratch, DEVICE, PACKET_PREFIX_BYTES)
            .await?;
        let declared = u32::from(*prefix.get(7).ok_or(Failure::Descriptor)?);
        let declared = if speed >= SPEED_SUPER {
            1u32.checked_shl(declared).unwrap_or(SUPER_SPEED_PACKET)
        } else {
            declared
        };
        if declared == packet {
            return Ok(());
        }

        let context_bytes = controller.registers().context_bytes();
        self.set_packet(controller, context_bytes, declared).await
    }

    async fn read_configuration(
        &self,
        controller: &Controller,
        scratch: &DmaBuffer,
        vendor_id: u16,
        product_id: u16,
    ) -> Result<(u8, Vec<DeclaredInterface>), Failure> {
        let header = self
            .descriptor(
                controller,
                scratch,
                CONFIGURATION,
                CONFIGURATION_HEADER_BYTES,
            )
            .await?;
        let total = word(&header, 2)?.min(u16::try_from(PAGE_SIZE).unwrap_or(u16::MAX));
        let configuration = self
            .descriptor(controller, scratch, CONFIGURATION, total)
            .await?;
        let value = *configuration.get(5).ok_or(Failure::Descriptor)?;

        Ok((value, interfaces(&configuration, vendor_id, product_id)))
    }

    async fn configure_endpoints(
        &self,
        controller: &Controller,
        port: u8,
        speed: u32,
    ) -> Result<(), Failure> {
        let endpoints = self
            .interfaces
            .iter()
            .filter_map(|interface| interface.endpoint.as_ref());
        let Some(entries) = endpoints
            .clone()
            .map(|endpoint| endpoint.descriptor.context_index)
            .max()
        else {
            return Ok(());
        };

        let context_bytes = controller.registers().context_bytes();
        let add_flags = endpoints.clone().fold(ADD_SLOT, |add_flags, endpoint| {
            add_flags | 1 << endpoint.descriptor.context_index
        });
        memory(write_words(&self.input, 0, &[0, add_flags]))?;
        memory(write_words(
            &self.input,
            context_bytes,
            &slot_context(port, speed, entries),
        ))?;
        for endpoint in endpoints {
            let dequeue = endpoint.ring.lock().await.enqueue_pointer();
            let offset = (usize::from(endpoint.descriptor.context_index) + 1) * context_bytes;
            let words = interrupt_context(endpoint.descriptor, speed, dequeue);
            memory(write_words(&self.input, offset, &words))?;
        }

        let (low, high) = split(self.input.physical_address());
        controller
            .command([
                low,
                high,
                0,
                trb_type(TYPE_CONFIGURE_ENDPOINT) | slot_bits(self.slot),
            ])
            .await
            .map(drop)
            .map_err(Failure::Controller)
    }

    pub(crate) async fn control(
        &self,
        controller: &Controller,
        setup: Setup,
        length: u16,
        data: u64,
        admitted: impl FnOnce() -> bool,
    ) -> Result<u16, ControlError> {
        let mut ring = self.control.lock().await;
        if !admitted() {
            return Err(ControlError::Failed);
        }

        let input = setup.is_device_to_host();
        let stages = stages(&mut ring, setup, length, data).map_err(|_| ControlError::Failed)?;
        let expected = controller.expect(stages);
        complete_memory_writes();
        controller
            .registers()
            .ring_doorbell(self.slot, CONTROL_ENDPOINT);

        let completion = match expected.wait(Some(TRANSFER_TIMEOUT)).await {
            Ok(completion) => completion,
            Err(controller::Failure::Timeout) => {
                self.rewind(controller, CONTROL_ENDPOINT, &ring).await;
                return Err(ControlError::Timeout);
            }
            Err(_) => return Err(ControlError::Failed),
        };

        match completion.code {
            CODE_SUCCESS | CODE_SHORT_PACKET if input => Ok(received(length, completion)),
            CODE_SUCCESS => Ok(length),
            code => {
                self.rewind(controller, CONTROL_ENDPOINT, &ring).await;
                if code == CODE_STALL {
                    Err(ControlError::Stalled)
                } else {
                    Err(ControlError::Failed)
                }
            }
        }
    }

    pub(crate) async fn interrupt_in(
        &self,
        controller: &Controller,
        endpoint: &Endpoint,
        length: u16,
        data: u64,
        admitted: impl FnOnce() -> bool,
    ) -> Result<u16, ReportError> {
        let expected = {
            let mut ring = endpoint.ring.lock().await;
            if !admitted() {
                return Err(ReportError::Failed);
            }
            if endpoint.pending.active.get() {
                return Err(ReportError::Busy);
            }

            let (low, high) = split(data);
            let control = trb_type(TYPE_NORMAL) | INTERRUPT_ON_COMPLETION | INTERRUPT_ON_SHORT;
            let trb = ring
                .push([low, high, u32::from(length), control])
                .map_err(|_| ReportError::Failed)?;
            let expected = controller.expect(alloc::vec![trb]);
            endpoint.pending.active.set(true);
            complete_memory_writes();
            controller
                .registers()
                .ring_doorbell(self.slot, u32::from(endpoint.descriptor.context_index));
            expected
        };

        let result = match expected.wait(None).await {
            Ok(completion) => self.finish(controller, endpoint, length, completion).await,
            Err(_) => Err(ReportError::Failed),
        };
        endpoint.pending.finish();

        result
    }

    async fn finish(
        &self,
        controller: &Controller,
        endpoint: &Endpoint,
        length: u16,
        completion: Completion,
    ) -> Result<u16, ReportError> {
        match completion.code {
            CODE_SUCCESS | CODE_SHORT_PACKET => Ok(received(length, completion)),
            CODE_STOPPED | CODE_STOPPED_LENGTH_INVALID | CODE_STOPPED_SHORT_PACKET => {
                Err(ReportError::Failed)
            }
            code => {
                let ring = endpoint.ring.lock().await;
                let context_index = u32::from(endpoint.descriptor.context_index);
                self.rewind(controller, context_index, &ring).await;
                if code == CODE_STALL {
                    Err(ReportError::Stalled)
                } else {
                    Err(ReportError::Failed)
                }
            }
        }
    }

    pub(crate) async fn stop(&self, controller: &Controller, endpoint: &Endpoint) {
        let target =
            slot_bits(self.slot) | u32::from(endpoint.descriptor.context_index) << ENDPOINT_SHIFT;
        let rewound = {
            let ring = endpoint.ring.lock().await;
            if !endpoint.pending.active.get() {
                return;
            }

            match controller
                .command([0, 0, 0, trb_type(TYPE_STOP_ENDPOINT) | target])
                .await
            {
                Ok(_) => set_dequeue(controller, target, &ring).await,
                Err(failure) => Err(failure),
            }
        };
        if let Err(failure) = rewound {
            log_fmt(format_args!(
                "slot {} endpoint not stopped: {failure:?}",
                self.slot
            ));
        }

        let idle = poll_fn(|cx| endpoint.pending.poll_idle(cx.waker()));
        if executor::timeout(TRANSFER_TIMEOUT, idle).await.is_none() {
            log_fmt(format_args!(
                "slot {} transfer outlived its stop",
                self.slot
            ));
        }
    }

    async fn descriptor(
        &self,
        controller: &Controller,
        scratch: &DmaBuffer,
        kind: u8,
        length: u16,
    ) -> Result<Vec<u8>, Failure> {
        let setup = Setup {
            request_type: STANDARD_IN,
            request: GET_DESCRIPTOR,
            value: u16::from(kind) << 8,
            index: 0,
        };
        let read = self
            .control(
                controller,
                setup,
                length,
                scratch.physical_address(),
                || true,
            )
            .await
            .map_err(Failure::Transfer)?;

        let mut bytes = alloc::vec![0; usize::from(read)];
        scratch
            .copy_out_at(0, &mut bytes)
            .map_err(|_| Failure::Descriptor)?;
        Ok(bytes)
    }

    async fn set_packet(
        &self,
        controller: &Controller,
        context_bytes: usize,
        packet: u32,
    ) -> Result<(), Failure> {
        memory(write_words(&self.input, 0, &[0, ADD_CONTROL]))?;
        memory(write_words(
            &self.input,
            2 * context_bytes + 4,
            &[control_endpoint(packet)],
        ))?;

        let (low, high) = split(self.input.physical_address());
        controller
            .command([
                low,
                high,
                0,
                trb_type(TYPE_EVALUATE_CONTEXT) | slot_bits(self.slot),
            ])
            .await
            .map(drop)
            .map_err(Failure::Controller)
    }

    async fn rewind(&self, controller: &Controller, context_index: u32, ring: &Ring) {
        let target = slot_bits(self.slot) | context_index << ENDPOINT_SHIFT;
        let command = |kind| [0, 0, 0, trb_type(kind) | target];
        // Reset Endpoint останавливает точку после ошибки, Stop Endpoint - работающую.
        let stopped = match controller.command(command(TYPE_RESET_ENDPOINT)).await {
            Ok(_) => Ok(()),
            Err(_) => controller
                .command(command(TYPE_STOP_ENDPOINT))
                .await
                .map(drop),
        };

        let rewound = match stopped {
            Ok(()) => set_dequeue(controller, target, ring).await,
            Err(failure) => Err(failure),
        };
        if let Err(failure) = rewound {
            log_fmt(format_args!("slot {} not rewound: {failure:?}", self.slot));
        }
    }
}

impl Interface {
    fn new(declared: DeclaredInterface) -> kernel_objects::Result<Self> {
        let endpoint = declared
            .endpoint
            .map(|descriptor| {
                Ok::<_, kernel_objects::Error>(Endpoint {
                    descriptor,
                    ring: Mutex::new(Ring::new()?),
                    pending: Pending::default(),
                })
            })
            .transpose()?;

        Ok(Self {
            info: declared.info,
            endpoint,
        })
    }
}

impl Endpoint {
    pub(crate) fn is_pending(&self) -> bool {
        self.pending.active.get()
    }
}

impl Pending {
    fn finish(&self) {
        self.active.set(false);
        if let Some(waker) = self.idle.borrow_mut().take() {
            waker.wake();
        }
    }

    fn poll_idle(&self, waker: &Waker) -> Poll<()> {
        if !self.active.get() {
            return Poll::Ready(());
        }

        *self.idle.borrow_mut() = Some(waker.clone());
        Poll::Pending
    }
}

pub(crate) async fn enumerate(controller: &Controller, scratch: &DmaBuffer) -> Vec<Device> {
    let mut devices = Vec::new();
    for port in 1..=controller.registers().max_ports() {
        if controller.registers().port(port) & PORT_CONNECTED == 0 {
            continue;
        }

        match Device::attach(controller, port, scratch).await {
            Ok(device) => devices.push(device),
            Err(failure) => log_fmt(format_args!("port {port} skipped: {failure:?}")),
        }
    }

    devices
}

async fn address(
    controller: &Controller,
    slot: u8,
    port: u8,
    speed: u32,
    dequeue: u64,
    input: &DmaBuffer,
) -> Result<u32, Failure> {
    let context_bytes = controller.registers().context_bytes();
    let packet = match speed {
        SPEED_HIGH => HIGH_SPEED_PACKET,
        speed if speed >= SPEED_SUPER => SUPER_SPEED_PACKET,
        _ => FULL_SPEED_PACKET,
    };
    let (low, high) = split(dequeue);
    memory(write_words(input, 0, &[0, ADD_SLOT | ADD_CONTROL]))?;
    memory(write_words(
        input,
        context_bytes,
        &slot_context(port, speed, CONTROL_ENDPOINT_CONTEXT),
    ))?;
    memory(write_words(
        input,
        2 * context_bytes,
        &[0, control_endpoint(packet), low, high, AVERAGE_TRB_BYTES],
    ))?;
    let (low, high) = split(input.physical_address());
    controller
        .command([
            low,
            high,
            0,
            trb_type(TYPE_ADDRESS_DEVICE) | slot_bits(slot),
        ])
        .await
        .map_err(Failure::Controller)?;

    Ok(packet)
}

async fn set_dequeue(
    controller: &Controller,
    target: u32,
    ring: &Ring,
) -> Result<(), controller::Failure> {
    let (low, high) = split(ring.enqueue_pointer());
    controller
        .command([low, high, 0, trb_type(TYPE_SET_DEQUEUE) | target])
        .await
        .map(drop)
}

async fn disable(controller: &Controller, slot: u8) {
    let disabled = controller
        .command([0, 0, 0, trb_type(TYPE_DISABLE_SLOT) | slot_bits(slot)])
        .await
        .and_then(|_| controller.set_device_context(slot, 0));
    if let Err(failure) = disabled {
        log_fmt(format_args!("slot {slot} not disabled: {failure:?}"));
    }
}

fn stages(
    ring: &mut Ring,
    setup: Setup,
    length: u16,
    data: u64,
) -> kernel_objects::Result<Vec<u64>> {
    let input = setup.is_device_to_host();
    let request = u32::from(setup.request_type)
        | u32::from(setup.request) << 8
        | u32::from(setup.value) << 16;
    let index = u32::from(setup.index) | u32::from(length) << 16;
    let transfer = match (length, input) {
        (0, _) => 0,
        (_, true) => TRANSFER_IN,
        (_, false) => TRANSFER_OUT,
    };

    let mut stages: Vec<Trb> = Vec::with_capacity(3);
    stages.push([
        request,
        index,
        SETUP_BYTES,
        trb_type(TYPE_SETUP) | IMMEDIATE | transfer,
    ]);
    if length != 0 {
        let (low, high) = split(data);
        let direction = if input {
            DIRECTION_IN | INTERRUPT_ON_SHORT
        } else {
            0
        };
        stages.push([
            low,
            high,
            u32::from(length),
            trb_type(TYPE_DATA) | direction,
        ]);
    }
    let status_direction = if length != 0 && input {
        0
    } else {
        DIRECTION_IN
    };
    stages.push([
        0,
        0,
        0,
        trb_type(TYPE_STATUS) | INTERRUPT_ON_COMPLETION | status_direction,
    ]);

    ring.reserve(stages.len())?;
    stages.into_iter().map(|trb| ring.push(trb)).collect()
}

fn received(length: u16, completion: Completion) -> u16 {
    let residual = u16::try_from(completion.residual).unwrap_or(u16::MAX);
    length.saturating_sub(residual)
}

fn memory<T>(result: kernel_objects::Result<T>) -> Result<T, Failure> {
    result.map_err(|error| Failure::Controller(controller::Failure::Memory(error)))
}

async fn reset_port(registers: &Registers, port: u8) -> Result<u32, Failure> {
    if registers.port(port) & PORT_ENABLED == 0 {
        registers.set_port(port, registers.port(port) & PORT_PRESERVED | PORT_RESET);
        settle(|| registers.port(port) & PORT_RESET_CHANGE != 0)
            .await
            .map_err(|_| Failure::Port)?;
    }

    let status = registers.port(port);
    registers.set_port(port, status & (PORT_PRESERVED | PORT_CHANGES));
    if status & PORT_ENABLED == 0 {
        return Err(Failure::Port);
    }

    Ok(status >> SPEED_SHIFT & SPEED_MASK)
}

const fn control_endpoint(packet: u32) -> u32 {
    ERROR_RETRIES | CONTROL_ENDPOINT_TYPE | packet << PACKET_SHIFT
}

fn slot_context(port: u8, speed: u32, entries: u8) -> [u32; 2] {
    [
        speed << SLOT_SPEED_SHIFT | u32::from(entries) << CONTEXT_ENTRIES_SHIFT,
        u32::from(port) << SLOT_PORT_SHIFT,
    ]
}

fn interrupt_context(
    endpoint: InterruptIn,
    speed: u32,
    dequeue: u64,
) -> [u32; ENDPOINT_CONTEXT_WORDS] {
    let packet = u32::from(endpoint.packet & PACKET_SIZE_MASK);
    let (burst, payload) = match (speed, endpoint.companion) {
        (SPEED_SUPER.., Some(companion)) => (
            u32::from(companion.burst),
            u32::from(companion.bytes_per_interval),
        ),
        (SPEED_HIGH, _) => {
            let transactions = u32::from(endpoint.packet >> TRANSACTIONS_SHIFT & TRANSACTIONS_MASK);
            (transactions, packet * (transactions + 1))
        }
        _ => (0, packet),
    };
    let (low, high) = split(dequeue);

    [
        interval(speed, endpoint.interval) << INTERVAL_SHIFT
            | (payload >> 16) << PAYLOAD_HIGH_SHIFT,
        ERROR_RETRIES | INTERRUPT_IN_TYPE | burst << BURST_SHIFT | packet << PACKET_SHIFT,
        low,
        high,
        packet | (payload & 0xffff) << PAYLOAD_LOW_SHIFT,
    ]
}

fn interval(speed: u32, declared: u8) -> u32 {
    if speed >= SPEED_HIGH {
        u32::from(declared.clamp(1, LONGEST_INTERVAL) - 1)
    } else {
        (u32::from(declared.max(1)) * MICROFRAMES_PER_FRAME)
            .checked_ilog2()
            .unwrap_or(0)
    }
}

fn slot_bits(slot: u8) -> u32 {
    u32::from(slot) << SLOT_SHIFT
}

fn interfaces(configuration: &[u8], vendor_id: u16, product_id: u16) -> Vec<DeclaredInterface> {
    let mut declared: Vec<DeclaredInterface> = Vec::new();
    let mut default_setting = false;
    let mut follows_interrupt_in = false;
    for descriptor in descriptors(configuration) {
        follows_interrupt_in = match descriptor {
            [
                _,
                INTERFACE,
                number,
                alternate,
                _,
                class,
                subclass,
                protocol,
                ..,
            ] => {
                default_setting = *alternate == 0;
                if default_setting {
                    declared.push(DeclaredInterface {
                        info: InterfaceInfo {
                            number: *number,
                            class: *class,
                            subclass: *subclass,
                            protocol: *protocol,
                            vendor_id,
                            product_id,
                        },
                        endpoint: None,
                    });
                }
                false
            }
            [_, ENDPOINT, rest @ ..] if default_setting => declared
                .last_mut()
                .filter(|last| last.endpoint.is_none())
                .and_then(|last| Some(last.endpoint.insert(interrupt_in(rest)?)))
                .is_some(),
            [_, SUPER_SPEED_COMPANION, burst, _, low, high, ..] if follows_interrupt_in => {
                if let Some(endpoint) = declared.last_mut().and_then(|last| last.endpoint.as_mut())
                {
                    endpoint.companion = Some(Companion {
                        burst: *burst,
                        bytes_per_interval: u16::from_le_bytes([*low, *high]),
                    });
                }
                false
            }
            _ => false,
        };
    }

    declared
}

fn descriptors(configuration: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut rest = configuration;
    core::iter::from_fn(move || {
        let length = usize::from(*rest.first()?);
        let descriptor = rest.get(..length).filter(|_| length >= 2)?;
        rest = rest.get(length..).unwrap_or_default();
        Some(descriptor)
    })
}

fn interrupt_in(endpoint: &[u8]) -> Option<InterruptIn> {
    let [address, attributes, low, high, interval, ..] = *endpoint else {
        return None;
    };
    let interrupt = attributes & TRANSFER_TYPE_MASK == TRANSFER_INTERRUPT;
    (address & ENDPOINT_IN != 0 && interrupt).then(|| InterruptIn {
        context_index: 2 * (address & ENDPOINT_NUMBER_MASK) + 1,
        packet: u16::from_le_bytes([low, high]),
        interval,
        companion: None,
    })
}

fn word(descriptor: &[u8], offset: usize) -> Result<u16, Failure> {
    descriptor
        .get(offset..offset + 2)
        .and_then(|bytes| <[u8; 2]>::try_from(bytes).ok())
        .map(u16::from_le_bytes)
        .ok_or(Failure::Descriptor)
}
