//! Пространство конфигурации функций первой шины, размер BAR и раскладка BAR по апертуре.

use alloc::vec::Vec;
use core::{cmp::Reverse, fmt, num::NonZeroU64};

use io::{MemoryRange, PageAddress, mmio::Mmio};
use pci_abi::{BarIndex, ConfigField};
use platform_abi::AccessWidth;
use syscall::PageAlignedU64;

pub(crate) const BUS_BYTES: u64 = 1 << 20;
pub(crate) const BAR_COUNT: usize = 6;

const CONFIG_BYTES: usize = 0x1000;

const DEVICES: u8 = 32;
const FUNCTIONS: u8 = 8;

const VENDOR_ID: usize = 0x00;
const COMMAND: usize = 0x04;
const CLASS_REVISION: usize = 0x08;
const HEADER_TYPE: usize = 0x0e;
const BAR0: usize = 0x10;
const EXPANSION_ROM: usize = 0x30;
const INTERRUPT_PIN: usize = 0x3d;

const ABSENT_VENDOR: u16 = 0xffff;
const MULTI_FUNCTION: u8 = 0x80;
const HEADER_LAYOUT: u8 = 0x7f;

const BAR_IO: u32 = 0x1;
const BAR_TYPE_SHIFT: u32 = 1;
const BAR_TYPE_MASK: u32 = 0b11;
const BAR_TYPE_64: u32 = 0b10;
const BAR_FLAGS: u32 = 0xf;

const MEMORY_SPACE: u16 = 1 << 1;
const BUS_MASTER: u16 = 1 << 2;

const DEVICE_SHIFT: u32 = 11;
const FUNCTION_SHIFT: u32 = 8;

const BUS_OWNED_REGISTERS: [(usize, usize); 3] =
    [(COMMAND, 2), (BAR0, BAR_COUNT * 4), (EXPANSION_ROM, 4)];

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct FunctionAddress {
    device: u8,
    function: u8,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum InterruptPin {
    IntA = 1,
    IntB = 2,
    IntC = 3,
    IntD = 4,
}

#[derive(Clone, Copy)]
pub(crate) struct Config {
    mmio: Mmio,
    base: usize,
}

pub(crate) struct Probed {
    pub(crate) address: FunctionAddress,
    pub(crate) class: u32,
    pub(crate) pin: Option<InterruptPin>,
    pub(crate) sizes: [Option<BarSize>; BAR_COUNT],
}

#[derive(Clone, Copy)]
pub(crate) struct BarSize {
    size: NonZeroU64,
    wide: bool,
}

impl FunctionAddress {
    pub(crate) fn unit_address(self) -> u32 {
        (u32::from(self.device) << DEVICE_SHIFT) | (u32::from(self.function) << FUNCTION_SHIFT)
    }

    fn config_base(self) -> usize {
        (usize::from(self.device) * usize::from(FUNCTIONS) + usize::from(self.function))
            * CONFIG_BYTES
    }
}

impl fmt::Display for FunctionAddress {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{:02x}.{}", self.device, self.function)
    }
}

impl InterruptPin {
    pub(crate) const fn cell(self) -> u32 {
        self as u32
    }

    fn decode(pin: u8) -> Option<Self> {
        match pin {
            1 => Some(Self::IntA),
            2 => Some(Self::IntB),
            3 => Some(Self::IntC),
            4 => Some(Self::IntD),
            _ => None,
        }
    }
}

impl Config {
    pub(crate) fn new(bus: Mmio, address: FunctionAddress) -> Self {
        Self {
            mmio: bus,
            base: address.config_base(),
        }
    }

    pub(crate) fn read_field(&self, field: ConfigField) -> u32 {
        self.read(usize::from(field.offset()), field.width())
    }

    pub(crate) fn write_field(&self, field: ConfigField, value: u32) {
        self.write(usize::from(field.offset()), field.width(), value);
    }

    pub(crate) fn stop(&self) {
        self.write(COMMAND, AccessWidth::Half, 0);
    }

    pub(crate) fn start(&self) {
        let command = u32::from(MEMORY_SPACE | BUS_MASTER);

        self.write(COMMAND, AccessWidth::Half, command);
    }

    pub(crate) fn assign(&self, index: usize, wide: bool, address: u64) {
        let [l0, l1, l2, l3, h0, h1, h2, h3] = address.to_le_bytes();
        let low = u32::from_le_bytes([l0, l1, l2, l3]);
        self.write(bar(index), AccessWidth::Word, low);

        if wide {
            let high = u32::from_le_bytes([h0, h1, h2, h3]);
            self.write(bar(index + 1), AccessWidth::Word, high);
        }
    }

    fn read(&self, offset: usize, width: AccessWidth) -> u32 {
        let at = self.base + offset;

        match width {
            AccessWidth::Byte => u32::from(self.mmio.read::<u8>(at)),
            AccessWidth::Half => u32::from(self.mmio.read::<u16>(at)),
            AccessWidth::Word => self.mmio.read::<u32>(at),
        }
    }

    fn write(&self, offset: usize, width: AccessWidth, value: u32) {
        let at = self.base + offset;
        let [b0, b1, ..] = value.to_le_bytes();

        match width {
            AccessWidth::Byte => self.mmio.write::<u8>(at, b0),
            AccessWidth::Half => self.mmio.write::<u16>(at, u16::from_le_bytes([b0, b1])),
            AccessWidth::Word => self.mmio.write::<u32>(at, value),
        }
    }

    fn vendor(&self) -> u16 {
        self.mmio.read::<u16>(self.base + VENDOR_ID)
    }

    fn header(&self) -> u8 {
        self.mmio.read::<u8>(self.base + HEADER_TYPE)
    }

    fn pin(&self) -> Option<InterruptPin> {
        InterruptPin::decode(self.mmio.read::<u8>(self.base + INTERRUPT_PIN))
    }

    fn sizes(&self) -> [Option<BarSize>; BAR_COUNT] {
        let mut sizes = [None; BAR_COUNT];
        let mut index = 0;
        while index < BAR_COUNT {
            let original = self.read(bar(index), AccessWidth::Word);
            let wide = (original >> BAR_TYPE_SHIFT) & BAR_TYPE_MASK == BAR_TYPE_64
                && index + 1 < BAR_COUNT;
            if let Some(slot) = sizes.get_mut(index).filter(|_| original & BAR_IO == 0) {
                *slot = self.size(index, wide);
            }
            index += if wide { 2 } else { 1 };
        }

        sizes
    }

    fn size(&self, index: usize, wide: bool) -> Option<BarSize> {
        let low = self.probe(bar(index)) & !BAR_FLAGS;
        let high = if wide {
            self.probe(bar(index + 1))
        } else {
            u32::MAX
        };

        let mask = (u64::from(high) << 32) | u64::from(low);
        let size = NonZeroU64::new((!mask).wrapping_add(1)).filter(|_| low != 0 || wide)?;

        Some(BarSize { size, wide })
    }

    fn probe(&self, offset: usize) -> u32 {
        self.write(offset, AccessWidth::Word, u32::MAX);
        let mask = self.read(offset, AccessWidth::Word);
        self.write(offset, AccessWidth::Word, 0);

        mask
    }
}

impl BarSize {
    pub(crate) const fn wide(self) -> bool {
        self.wide
    }
}

pub(crate) fn is_bus_owned(field: ConfigField) -> bool {
    let offset = usize::from(field.offset());
    let end = offset + usize::from(u8::from(field.width()));

    BUS_OWNED_REGISTERS
        .iter()
        .any(|&(start, length)| offset < start + length && start < end)
}

pub(crate) fn bar_slot(index: BarIndex) -> usize {
    usize::from(u8::from(index))
}

pub(crate) fn enumerate(bus: Mmio) -> Vec<Probed> {
    let mut probed = Vec::new();
    for device in 0..DEVICES {
        let first = Config::new(
            bus,
            FunctionAddress {
                device,
                function: 0,
            },
        );
        if first.vendor() == ABSENT_VENDOR {
            continue;
        }

        let functions = if first.header() & MULTI_FUNCTION != 0 {
            FUNCTIONS
        } else {
            1
        };
        for function in 0..functions {
            let address = FunctionAddress { device, function };
            let config = Config::new(bus, address);
            if config.vendor() == ABSENT_VENDOR {
                continue;
            }

            config.stop();
            if config.header() & HEADER_LAYOUT != 0 {
                runtime::log_fmt(format_args!("function {address} skipped: not type 0"));
                continue;
            }
            probed.push(Probed {
                address,
                class: config.read(CLASS_REVISION, AccessWidth::Word) >> 8,
                pin: config.pin(),
                sizes: config.sizes(),
            });
        }
    }

    probed
}

pub(crate) fn layout(
    probed: &[Probed],
    aperture: MemoryRange<u64>,
) -> Vec<[Option<MemoryRange<u64>>; BAR_COUNT]> {
    let page = PageAlignedU64::PAGE;
    let mut next = PageAlignedU64::page_up(aperture.start());

    probed
        .iter()
        .map(|function| {
            let mut order: Vec<(usize, NonZeroU64)> = function
                .sizes
                .iter()
                .enumerate()
                .filter_map(|(index, size)| size.map(|size| (index, size.size)))
                .collect();
            order.sort_by_key(|&(_, size)| Reverse(size));

            let mut bars = [None; BAR_COUNT];
            for (index, size) in order {
                let placed = next
                    .and_then(|next| next.get().checked_next_multiple_of(size.max(page).get()))
                    .and_then(|start| MemoryRange::new(start, size))
                    .filter(|bar| aperture.contains_range(bar));
                if let (Some(bar), Some(slot)) = (placed, bars.get_mut(index)) {
                    *slot = Some(bar);
                    next = PageAlignedU64::page_up(bar.end());
                }
            }

            bars
        })
        .collect()
}

fn bar(index: usize) -> usize {
    BAR0 + index * 4
}
