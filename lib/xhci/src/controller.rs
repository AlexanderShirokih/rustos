//! Запуск контроллера, кольцо команд и ожидание завершений по кольцу событий (спецификация
//! xHCI 1.2, разделы 4.2 и 4.6).

use alloc::vec::Vec;

use io::mmio::complete_memory_writes;
use kernel_objects::{DmaBuffer, IrqLine, MmioMapping};
use runtime::{Instant, Timeout};
use syscall::{PAGE_SIZE, SIGNALED, WaitItem};

use crate::{
    registers::{
        ERDP_BUSY, IMAN_ENABLE, IMAN_PENDING, LEGACY_BIOS_OWNED, Registers, USBCMD_INTERRUPTS,
        USBCMD_RESET, USBCMD_RUN, USBSTS_EVENT_INTERRUPT, USBSTS_HALTED, USBSTS_NOT_READY,
    },
    ring::{
        EventRing, Ring, TYPE_COMMAND_COMPLETION, TYPE_TRANSFER_EVENT, Trb, split, write_words,
    },
};

const COMMAND_TIMEOUT: Timeout = Timeout::from_millis(100);
const RESET_TIMEOUT: Timeout = Timeout::from_millis(500);
const POLL_PAUSE: Timeout = Timeout::from_millis(1);

const ADDRESS_BYTES: usize = 8;

pub(crate) const CODE_SUCCESS: u8 = 1;
pub(crate) const CODE_STALL: u8 = 6;
pub(crate) const CODE_SHORT_PACKET: u8 = 13;

pub(crate) struct Controller {
    registers: Registers,
    _mapping: MmioMapping,
    line: IrqLine,
    contexts: DmaBuffer,
    _scratchpad: Vec<DmaBuffer>,
    commands: Ring,
    events: EventRing,
}

#[derive(Debug)]
#[allow(dead_code)]
pub(crate) enum Failure {
    Memory(kernel_objects::Error),
    Unresponsive,
    Line(kernel_objects::Error),
    Timeout,
    Command(u8),
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Completion {
    pub(crate) code: u8,
    pub(crate) residual: u32,
    pub(crate) slot: u8,
}

impl Controller {
    pub(crate) async fn start(mapping: MmioMapping, line: IrqLine) -> Result<Self, Failure> {
        let registers = Registers::new(mapping.mmio());
        reset(&registers).await?;

        registers.set_slots_enabled(registers.max_slots());
        let contexts = page().map_err(Failure::Memory)?;
        let scratchpad = scratchpad(&registers, &contexts).map_err(Failure::Memory)?;
        registers.set_device_contexts(contexts.physical_address());

        let commands = Ring::new().map_err(Failure::Memory)?;
        registers.set_command_ring(commands.enqueue_pointer());
        let events = EventRing::new().map_err(Failure::Memory)?;
        registers.set_event_ring(events.table(), 1, events.dequeue_pointer());
        registers.set_interrupter(IMAN_PENDING | IMAN_ENABLE);

        let controller = Self {
            registers,
            _mapping: mapping,
            line,
            contexts,
            _scratchpad: scratchpad,
            commands,
            events,
        };
        complete_memory_writes();
        controller
            .registers
            .set_command(USBCMD_RUN | USBCMD_INTERRUPTS);
        settle(|| controller.registers.status() & USBSTS_HALTED == 0).await?;

        Ok(controller)
    }

    pub(crate) const fn registers(&self) -> &Registers {
        &self.registers
    }

    pub(crate) fn set_device_context(&self, slot: u8, address: u64) -> Result<(), Failure> {
        let (low, high) = split(address);
        write_words(
            &self.contexts,
            usize::from(slot) * ADDRESS_BYTES,
            &[low, high],
        )
        .map_err(Failure::Memory)
    }

    pub(crate) async fn command(&mut self, trb: Trb) -> Result<Completion, Failure> {
        let address = self.commands.push(trb).map_err(Failure::Memory)?;
        complete_memory_writes();
        self.registers.ring_doorbell(0, 0);

        let completion = self.wait(&[address], COMMAND_TIMEOUT).await?;
        if completion.code == CODE_SUCCESS {
            Ok(completion)
        } else {
            Err(Failure::Command(completion.code))
        }
    }

    pub(crate) async fn wait(
        &mut self,
        trbs: &[u64],
        timeout: Timeout,
    ) -> Result<Completion, Failure> {
        let start = Instant::now();
        let mut residual = 0;

        loop {
            if let Some(completion) = self.drain(trbs, &mut residual) {
                return Ok(completion);
            }

            let remaining = timeout.saturating_sub(Instant::now().since(start));
            let line = executor::wait(WaitItem::new(self.line.as_raw(), SIGNALED));
            match executor::timeout(remaining, line).await {
                Some(fired) => fired.map_err(Failure::Line)?,
                None => return self.drain(trbs, &mut residual).ok_or(Failure::Timeout),
            }

            self.registers.set_interrupter(IMAN_PENDING | IMAN_ENABLE);
            self.registers.clear_status(USBSTS_EVENT_INTERRUPT);
            let completion = self.drain(trbs, &mut residual);
            self.line.ack().map_err(Failure::Line)?;

            if let Some(completion) = completion {
                return Ok(completion);
            }
        }
    }

    fn drain(&mut self, trbs: &[u64], residual: &mut u32) -> Option<Completion> {
        let mut found = None;
        while let Some(event) = self.events.next() {
            let completes = matches!(event.kind(), TYPE_TRANSFER_EVENT | TYPE_COMMAND_COMPLETION);
            if found.is_some() || !completes || !trbs.contains(&event.pointer) {
                continue;
            }

            let code = event.code();
            if code == CODE_SHORT_PACKET {
                *residual = event.residual();
            }

            let last = trbs.last() == Some(&event.pointer);
            if last || !matches!(code, CODE_SUCCESS | CODE_SHORT_PACKET) {
                found = Some(Completion {
                    code,
                    residual: *residual,
                    slot: event.slot(),
                });
            }
        }

        self.registers
            .set_event_dequeue(self.events.dequeue_pointer() | ERDP_BUSY);
        found
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        self.registers
            .set_command(self.registers.command() & !USBCMD_RUN);
        let start = Instant::now();
        while self.registers.status() & USBSTS_HALTED == 0
            && Instant::now().since(start) < RESET_TIMEOUT
        {
            core::hint::spin_loop();
        }
    }
}

pub(crate) fn page() -> kernel_objects::Result<DmaBuffer> {
    let memory = DmaBuffer::new(PAGE_SIZE as u64)?;
    memory.zero_at(0, PAGE_SIZE)?;
    Ok(memory)
}

async fn reset(registers: &Registers) -> Result<(), Failure> {
    if let Some(capability) = registers.legacy_support() {
        registers.claim_legacy(capability);
        settle(|| registers.legacy(capability) & LEGACY_BIOS_OWNED == 0).await?;
    }

    if registers.status() & USBSTS_HALTED == 0 {
        registers.set_command(registers.command() & !USBCMD_RUN);
        settle(|| registers.status() & USBSTS_HALTED != 0).await?;
    }

    registers.set_command(USBCMD_RESET);
    settle(|| registers.command() & USBCMD_RESET == 0 && registers.status() & USBSTS_NOT_READY == 0)
        .await
}

pub(crate) async fn settle(ready: impl Fn() -> bool) -> Result<(), Failure> {
    let start = Instant::now();
    while !ready() {
        if Instant::now().since(start) >= RESET_TIMEOUT {
            return Err(Failure::Unresponsive);
        }

        executor::sleep(POLL_PAUSE).await;
    }

    Ok(())
}

fn scratchpad(
    registers: &Registers,
    contexts: &DmaBuffer,
) -> kernel_objects::Result<Vec<DmaBuffer>> {
    let count = registers.scratchpad_buffers();
    if count == 0 {
        return Ok(Vec::new());
    }

    let array = page()?;
    let mut pages = Vec::with_capacity(count);
    for index in 0..count {
        let buffer = page()?;
        let (low, high) = split(buffer.physical_address());
        write_words(&array, index * ADDRESS_BYTES, &[low, high])?;
        pages.push(buffer);
    }

    let (low, high) = split(array.physical_address());
    write_words(contexts, 0, &[low, high])?;
    pages.push(array);
    Ok(pages)
}
