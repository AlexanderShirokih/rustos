//! Кольца TRB в памяти, доступной контроллеру: кольцо команд или передач с Link TRB и кольцо
//! событий из одного сегмента (спецификация xHCI 1.2, разделы 4.9 и 6.4).

use core::sync::atomic::{Ordering, fence};

use kernel_objects::{DmaBuffer, MappedPages};
use syscall::PAGE_SIZE;

use crate::controller::page;

pub(crate) const TRB_BYTES: usize = 16;

const RING_TRBS: usize = PAGE_SIZE / TRB_BYTES;

const TABLE_BYTES: usize = 64;
const EVENT_TRBS: usize = (PAGE_SIZE - TABLE_BYTES) / TRB_BYTES;

const CYCLE: u32 = 1 << 0;
const TOGGLE_CYCLE: u32 = 1 << 1;

const TYPE_SHIFT: u32 = 10;
const TYPE_MASK: u32 = 0x3f;

pub(crate) const TYPE_NORMAL: u32 = 1;
pub(crate) const TYPE_SETUP: u32 = 2;
pub(crate) const TYPE_DATA: u32 = 3;
pub(crate) const TYPE_STATUS: u32 = 4;
const TYPE_LINK: u32 = 6;
const TYPE_NO_OP: u32 = 8;
pub(crate) const TYPE_ENABLE_SLOT: u32 = 9;
pub(crate) const TYPE_DISABLE_SLOT: u32 = 10;
pub(crate) const TYPE_ADDRESS_DEVICE: u32 = 11;
pub(crate) const TYPE_CONFIGURE_ENDPOINT: u32 = 12;
pub(crate) const TYPE_EVALUATE_CONTEXT: u32 = 13;
pub(crate) const TYPE_RESET_ENDPOINT: u32 = 14;
pub(crate) const TYPE_STOP_ENDPOINT: u32 = 15;
pub(crate) const TYPE_SET_DEQUEUE: u32 = 16;
pub(crate) const TYPE_TRANSFER_EVENT: u32 = 32;
pub(crate) const TYPE_COMMAND_COMPLETION: u32 = 33;

pub(crate) type Trb = [u32; 4];

pub(crate) struct Ring {
    memory: DmaBuffer,
    enqueue: usize,
    cycle: bool,
}

pub(crate) struct EventRing {
    memory: DmaBuffer,
    dequeue: usize,
    cycle: bool,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Event {
    pub(crate) pointer: u64,
    status: u32,
    control: u32,
}

impl Ring {
    pub(crate) fn new() -> kernel_objects::Result<Self> {
        Ok(Self {
            memory: page()?,
            enqueue: 0,
            cycle: true,
        })
    }

    pub(crate) fn enqueue_pointer(&self) -> u64 {
        self.address(self.enqueue) | u64::from(self.cycle)
    }

    pub(crate) fn reserve(&mut self, count: usize) -> kernel_objects::Result<()> {
        let link = RING_TRBS - 1;
        if self.enqueue + count <= link {
            return Ok(());
        }

        for index in self.enqueue..link {
            self.write(index, [0, 0, 0, TYPE_NO_OP << TYPE_SHIFT])?;
        }
        let (low, high) = split(self.address(0));
        self.write(link, [low, high, 0, TYPE_LINK << TYPE_SHIFT | TOGGLE_CYCLE])?;
        self.enqueue = 0;
        self.cycle = !self.cycle;
        Ok(())
    }

    pub(crate) fn push(&mut self, trb: Trb) -> kernel_objects::Result<u64> {
        self.reserve(1)?;
        let address = self.address(self.enqueue);
        self.write(self.enqueue, trb)?;
        self.enqueue += 1;
        Ok(address)
    }

    fn write(
        &self,
        index: usize,
        [first, second, third, control]: Trb,
    ) -> kernel_objects::Result<()> {
        let offset = index * TRB_BYTES;
        let control = control & !CYCLE | u32::from(self.cycle);
        let pointer = u64::from(second) << 32 | u64::from(first);
        let tail = u64::from(control) << 32 | u64::from(third);
        self.memory.copy_in_at(offset, &pointer.to_le_bytes())?;
        // Слово с битом цикла записывается одним выровненным доступом после адреса TRB.
        fence(Ordering::Release);
        self.memory.copy_in_at(offset + 8, &tail.to_le_bytes())
    }

    fn address(&self, index: usize) -> u64 {
        self.memory.physical_address() + (index * TRB_BYTES) as u64
    }
}

impl EventRing {
    pub(crate) fn new() -> kernel_objects::Result<Self> {
        let memory = page()?;
        let (low, high) = split(memory.physical_address());
        let size = u32::try_from(EVENT_TRBS).unwrap_or(0);
        write_words(&memory, EVENT_TRBS * TRB_BYTES, &[low, high, size, 0])?;

        Ok(Self {
            memory,
            dequeue: 0,
            cycle: true,
        })
    }

    pub(crate) fn table(&self) -> u64 {
        self.memory.physical_address() + (EVENT_TRBS * TRB_BYTES) as u64
    }

    pub(crate) fn dequeue_pointer(&self) -> u64 {
        self.memory.physical_address() + (self.dequeue * TRB_BYTES) as u64
    }

    pub(crate) fn next(&mut self) -> Option<Event> {
        let offset = self.dequeue * TRB_BYTES;
        let tail = read_dword(&self.memory, offset + 8)?;
        let control = u32::try_from(tail >> 32).unwrap_or(0);
        if (control & CYCLE != 0) != self.cycle {
            return None;
        }

        // Статус и бит цикла прочитаны одним выровненным доступом, адрес события - после них.
        fence(Ordering::Acquire);
        let status = u32::try_from(tail & u64::from(u32::MAX)).unwrap_or(0);
        let pointer = read_dword(&self.memory, offset)?;

        self.dequeue += 1;
        if self.dequeue == EVENT_TRBS {
            self.dequeue = 0;
            self.cycle = !self.cycle;
        }

        Some(Event {
            pointer,
            status,
            control,
        })
    }
}

impl Event {
    pub(crate) const fn kind(&self) -> u32 {
        self.control >> TYPE_SHIFT & TYPE_MASK
    }

    pub(crate) const fn code(&self) -> u8 {
        self.status.to_be_bytes()[0]
    }

    pub(crate) const fn residual(&self) -> u32 {
        self.status & 0x00ff_ffff
    }

    pub(crate) const fn slot(&self) -> u8 {
        self.control.to_be_bytes()[0]
    }
}

pub(crate) const fn trb_type(kind: u32) -> u32 {
    kind << TYPE_SHIFT
}

pub(crate) fn split(address: u64) -> (u32, u32) {
    let low = u32::try_from(address & u64::from(u32::MAX)).unwrap_or(0);
    let high = u32::try_from(address >> 32).unwrap_or(0);
    (low, high)
}

pub(crate) fn write_words(
    pages: &MappedPages,
    offset: usize,
    words: &[u32],
) -> kernel_objects::Result<()> {
    for (index, word) in words.iter().enumerate() {
        pages.copy_in_at(offset + index * 4, &word.to_le_bytes())?;
    }

    Ok(())
}

fn read_dword(pages: &MappedPages, offset: usize) -> Option<u64> {
    let mut bytes = [0; 8];
    pages.copy_out_at(offset, &mut bytes).ok()?;
    Some(u64::from_le_bytes(bytes))
}
