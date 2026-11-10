//! Устройство корневого порта: сброс порта, адрес, дескрипторы, выбор первой конфигурации и
//! control-передачи нулевой конечной точки (спецификация xHCI 1.2, разделы 4.3 и 6.2,
//! спецификация USB 2.0, глава 9).

use alloc::vec::Vec;

use io::mmio::complete_memory_writes;
use kernel_objects::DmaBuffer;
use runtime::{Timeout, log_fmt};
use syscall::PAGE_SIZE;
use usb_abi::{InterfaceInfo, Setup, TransferError};

use crate::{
    controller::{self, CODE_SHORT_PACKET, CODE_STALL, CODE_SUCCESS, Controller, page, settle},
    registers::Registers,
    ring::{
        Ring, TYPE_ADDRESS_DEVICE, TYPE_DATA, TYPE_DISABLE_SLOT, TYPE_ENABLE_SLOT,
        TYPE_EVALUATE_CONTEXT, TYPE_RESET_ENDPOINT, TYPE_SET_DEQUEUE, TYPE_SETUP, TYPE_STATUS,
        TYPE_STOP_ENDPOINT, Trb, split, trb_type, write_words,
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
const ONE_CONTEXT_ENTRY: u32 = 1 << 27;
const SLOT_SPEED_SHIFT: u32 = 20;
const SLOT_PORT_SHIFT: u32 = 16;
const ERROR_RETRIES: u32 = 3 << 1;
const CONTROL_ENDPOINT_TYPE: u32 = 4 << 3;
const PACKET_SHIFT: u32 = 16;
const AVERAGE_TRB_BYTES: u32 = 8;

const SLOT_SHIFT: u32 = 24;
const ENDPOINT_SHIFT: u32 = 16;
const CONTROL_ENDPOINT: u32 = 1;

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

const PACKET_PREFIX_BYTES: u16 = 8;
const DEVICE_BYTES: u16 = 18;
const CONFIGURATION_HEADER_BYTES: u16 = 9;

pub(crate) struct Device {
    slot: u8,
    ring: Ring,
    input: DmaBuffer,
    output: DmaBuffer,
    pub(crate) interfaces: Vec<InterfaceInfo>,
}

#[derive(Debug)]
#[allow(dead_code)]
pub(crate) enum Failure {
    Port,
    Controller(controller::Failure),
    Transfer(TransferError),
    Descriptor,
}

impl Device {
    async fn attach(
        controller: &mut Controller,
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
                ring: memory(Ring::new())?,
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
        controller: &mut Controller,
        port: u8,
        speed: u32,
        scratch: &DmaBuffer,
    ) -> Result<(), Failure> {
        controller
            .set_device_context(self.slot, self.output.physical_address())
            .map_err(Failure::Controller)?;

        let packet = address(controller, self.slot, port, speed, &self.ring, &self.input).await?;
        self.match_packet(controller, scratch, speed, packet)
            .await?;

        let descriptor = self
            .descriptor(controller, scratch, DEVICE, DEVICE_BYTES)
            .await?;
        let (vendor_id, product_id) = (word(&descriptor, 8)?, word(&descriptor, 10)?);
        let value = self
            .read_configuration(controller, scratch, vendor_id, product_id)
            .await?;

        let select = Setup {
            request_type: STANDARD_OUT,
            request: SET_CONFIGURATION,
            value: u16::from(value),
            index: 0,
        };
        self.control(controller, select, 0, 0)
            .await
            .map(drop)
            .map_err(Failure::Transfer)
    }

    async fn match_packet(
        &mut self,
        controller: &mut Controller,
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

        let context = controller.registers().context_bytes();
        self.set_packet(controller, context, declared).await
    }

    async fn read_configuration(
        &mut self,
        controller: &mut Controller,
        scratch: &DmaBuffer,
        vendor_id: u16,
        product_id: u16,
    ) -> Result<u8, Failure> {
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
        self.interfaces = interfaces(&configuration, vendor_id, product_id);

        Ok(value)
    }

    pub(crate) async fn control(
        &mut self,
        controller: &mut Controller,
        setup: Setup,
        length: u16,
        data: u64,
    ) -> Result<u16, TransferError> {
        let input = setup.is_device_to_host();
        let stages = self
            .stages(setup, length, data)
            .map_err(|_| TransferError::Failed)?;
        complete_memory_writes();
        controller
            .registers()
            .ring_doorbell(self.slot, CONTROL_ENDPOINT);

        let completion = match controller.wait(&stages, TRANSFER_TIMEOUT).await {
            Ok(completion) => completion,
            Err(controller::Failure::Timeout) => {
                self.rewind(controller).await;
                return Err(TransferError::Timeout);
            }
            Err(_) => return Err(TransferError::Failed),
        };

        match completion.code {
            CODE_SUCCESS | CODE_SHORT_PACKET if input => {
                let residual = u16::try_from(completion.residual).unwrap_or(u16::MAX);
                Ok(length.saturating_sub(residual))
            }
            CODE_SUCCESS => Ok(length),
            code => {
                self.rewind(controller).await;
                if code == CODE_STALL {
                    Err(TransferError::Stalled)
                } else {
                    Err(TransferError::Failed)
                }
            }
        }
    }

    fn stages(&mut self, setup: Setup, length: u16, data: u64) -> kernel_objects::Result<Vec<u64>> {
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

        self.ring.reserve(stages.len())?;
        stages.into_iter().map(|trb| self.ring.push(trb)).collect()
    }

    async fn descriptor(
        &mut self,
        controller: &mut Controller,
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
            .control(controller, setup, length, scratch.physical_address())
            .await
            .map_err(Failure::Transfer)?;

        let mut bytes = alloc::vec![0; usize::from(read)];
        scratch
            .copy_out_at(0, &mut bytes)
            .map_err(|_| Failure::Descriptor)?;
        Ok(bytes)
    }

    async fn set_packet(
        &mut self,
        controller: &mut Controller,
        context: usize,
        packet: u32,
    ) -> Result<(), Failure> {
        let memory = |result: kernel_objects::Result<()>| {
            result.map_err(|error| Failure::Controller(controller::Failure::Memory(error)))
        };
        memory(write_words(&self.input, 0, &[0, ADD_CONTROL]))?;
        memory(write_words(
            &self.input,
            2 * context + 4,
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

    async fn rewind(&mut self, controller: &mut Controller) {
        let target = slot_bits(self.slot) | CONTROL_ENDPOINT << ENDPOINT_SHIFT;
        let command = |kind| [0, 0, 0, trb_type(kind) | target];
        // Reset Endpoint останавливает точку после ошибки, Stop Endpoint - работающую.
        let stopped = match controller.command(command(TYPE_RESET_ENDPOINT)).await {
            Ok(_) => Ok(()),
            Err(_) => controller
                .command(command(TYPE_STOP_ENDPOINT))
                .await
                .map(drop),
        };

        let (low, high) = split(self.ring.enqueue_pointer());
        let rewound = match stopped {
            Ok(()) => controller
                .command([low, high, 0, trb_type(TYPE_SET_DEQUEUE) | target])
                .await
                .map(drop),
            Err(failure) => Err(failure),
        };
        if let Err(failure) = rewound {
            log_fmt(format_args!("slot {} not rewound: {failure:?}", self.slot));
        }
    }
}

pub(crate) async fn enumerate(controller: &mut Controller, scratch: &DmaBuffer) -> Vec<Device> {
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
    controller: &mut Controller,
    slot: u8,
    port: u8,
    speed: u32,
    ring: &Ring,
    input: &DmaBuffer,
) -> Result<u32, Failure> {
    let context = controller.registers().context_bytes();
    let packet = match speed {
        SPEED_HIGH => HIGH_SPEED_PACKET,
        speed if speed >= SPEED_SUPER => SUPER_SPEED_PACKET,
        _ => FULL_SPEED_PACKET,
    };
    let (low, high) = split(ring.enqueue_pointer());
    memory(write_words(input, 0, &[0, ADD_SLOT | ADD_CONTROL]))?;
    memory(write_words(
        input,
        context,
        &[
            speed << SLOT_SPEED_SHIFT | ONE_CONTEXT_ENTRY,
            u32::from(port) << SLOT_PORT_SHIFT,
        ],
    ))?;
    memory(write_words(
        input,
        2 * context,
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

async fn disable(controller: &mut Controller, slot: u8) {
    let disabled = controller
        .command([0, 0, 0, trb_type(TYPE_DISABLE_SLOT) | slot_bits(slot)])
        .await
        .and_then(|_| controller.set_device_context(slot, 0));
    if let Err(failure) = disabled {
        log_fmt(format_args!("slot {slot} not disabled: {failure:?}"));
    }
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

fn slot_bits(slot: u8) -> u32 {
    u32::from(slot) << SLOT_SHIFT
}

fn interfaces(configuration: &[u8], vendor_id: u16, product_id: u16) -> Vec<InterfaceInfo> {
    let mut found = Vec::new();
    let mut rest = configuration;
    while let [length, kind, ..] = rest {
        let length = usize::from(*length);
        if length < 2 {
            break;
        }

        if *kind == INTERFACE
            && let [_, _, number, 0, _, class, subclass, protocol, ..] = rest
        {
            found.push(InterfaceInfo {
                number: *number,
                class: *class,
                subclass: *subclass,
                protocol: *protocol,
                vendor_id,
                product_id,
            });
        }

        rest = rest.get(length..).unwrap_or_default();
    }

    found
}

fn word(descriptor: &[u8], offset: usize) -> Result<u16, Failure> {
    descriptor
        .get(offset..offset + 2)
        .and_then(|bytes| <[u8; 2]>::try_from(bytes).ok())
        .map(u16::from_le_bytes)
        .ok_or(Failure::Descriptor)
}
