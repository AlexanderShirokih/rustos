//! Регистры контроллера xHCI: Capability, Operational, Runtime и Doorbell (спецификация xHCI
//! 1.2, раздел 5).

use io::mmio::Mmio;

const CAPLENGTH: usize = 0x00;
const HCSPARAMS1: usize = 0x04;
const HCSPARAMS2: usize = 0x08;
const HCCPARAMS1: usize = 0x10;
const DBOFF: usize = 0x14;
const RTSOFF: usize = 0x18;

const USBCMD: usize = 0x00;
const USBSTS: usize = 0x04;
const CRCR: usize = 0x18;
const DCBAAP: usize = 0x30;
const CONFIG: usize = 0x38;
const PORTSC: usize = 0x400;
const PORT_STRIDE: usize = 0x10;

const INTERRUPTER_0: usize = 0x20;
const IMAN: usize = 0x00;
const ERSTSZ: usize = 0x08;
const ERSTBA: usize = 0x10;
const ERDP: usize = 0x18;

const DOORBELL_STRIDE: usize = 4;

const CONTEXT_64: u32 = 1 << 2;

const EXTENDED_CAPABILITIES_SHIFT: u32 = 16;
const CAPABILITY_LIMIT: usize = 64;
const CAPABILITY_LEGACY: u32 = 1;
const LEGACY_OS_OWNED: usize = 3;

pub(crate) const LEGACY_BIOS_OWNED: u32 = 1 << 16;

pub(crate) const USBCMD_RUN: u32 = 1 << 0;
pub(crate) const USBCMD_RESET: u32 = 1 << 1;
pub(crate) const USBCMD_INTERRUPTS: u32 = 1 << 2;

pub(crate) const USBSTS_HALTED: u32 = 1 << 0;
pub(crate) const USBSTS_EVENT_INTERRUPT: u32 = 1 << 3;
pub(crate) const USBSTS_NOT_READY: u32 = 1 << 11;

pub(crate) const IMAN_PENDING: u32 = 1 << 0;
pub(crate) const IMAN_ENABLE: u32 = 1 << 1;

pub(crate) const ERDP_BUSY: u64 = 1 << 3;

#[derive(Clone, Copy)]
pub(crate) struct Registers {
    mmio: Mmio,
    operational: usize,
    runtime: usize,
    doorbells: usize,
}

impl Registers {
    pub(crate) fn new(mmio: Mmio) -> Self {
        let operational = usize::from(mmio.read::<u8>(CAPLENGTH));
        let runtime = mmio.read::<u32>(RTSOFF) & !0x1f;
        let doorbells = mmio.read::<u32>(DBOFF) & !0x3;
        Self {
            mmio,
            operational,
            runtime: usize::try_from(runtime).unwrap_or(usize::MAX),
            doorbells: usize::try_from(doorbells).unwrap_or(usize::MAX),
        }
    }

    pub(crate) fn max_slots(&self) -> u8 {
        self.mmio.read::<u32>(HCSPARAMS1).to_le_bytes()[0]
    }

    pub(crate) fn max_ports(&self) -> u8 {
        self.mmio.read::<u32>(HCSPARAMS1).to_le_bytes()[3]
    }

    pub(crate) fn scratchpad_buffers(&self) -> usize {
        let params = self.mmio.read::<u32>(HCSPARAMS2);
        let high = params >> 21 & 0x1f;
        let low = params >> 27 & 0x1f;
        usize::try_from(high << 5 | low).unwrap_or(0)
    }

    pub(crate) fn context_bytes(&self) -> usize {
        if self.mmio.read::<u32>(HCCPARAMS1) & CONTEXT_64 == 0 {
            32
        } else {
            64
        }
    }

    pub(crate) fn legacy_support(&self) -> Option<usize> {
        let first = self.mmio.read::<u32>(HCCPARAMS1) >> EXTENDED_CAPABILITIES_SHIFT;
        let mut offset = dwords(first)?;
        for _ in 0..CAPABILITY_LIMIT {
            let header = self.mmio.read::<u32>(offset);
            if header & 0xff == CAPABILITY_LEGACY {
                return Some(offset);
            }

            offset = offset.checked_add(dwords(header >> 8 & 0xff)?)?;
        }

        None
    }

    pub(crate) fn legacy(&self, capability: usize) -> u32 {
        self.mmio.read(capability)
    }

    pub(crate) fn claim_legacy(&self, capability: usize) {
        self.mmio.write::<u8>(capability + LEGACY_OS_OWNED, 1);
    }

    pub(crate) fn command(&self) -> u32 {
        self.mmio.read(self.operational + USBCMD)
    }

    pub(crate) fn set_command(&self, value: u32) {
        self.mmio.write(self.operational + USBCMD, value);
    }

    pub(crate) fn status(&self) -> u32 {
        self.mmio.read(self.operational + USBSTS)
    }

    pub(crate) fn clear_status(&self, bits: u32) {
        self.mmio.write(self.operational + USBSTS, bits);
    }

    pub(crate) fn set_slots_enabled(&self, slots: u8) {
        self.mmio.write(self.operational + CONFIG, u32::from(slots));
    }

    pub(crate) fn set_device_contexts(&self, address: u64) {
        self.write_wide(self.operational + DCBAAP, address);
    }

    pub(crate) fn set_command_ring(&self, pointer: u64) {
        self.write_wide(self.operational + CRCR, pointer);
    }

    pub(crate) fn port(&self, port: u8) -> u32 {
        self.mmio.read(self.port_offset(port))
    }

    pub(crate) fn set_port(&self, port: u8, value: u32) {
        self.mmio.write(self.port_offset(port), value);
    }

    pub(crate) fn set_interrupter(&self, value: u32) {
        self.mmio.write(self.interrupter(IMAN), value);
    }

    pub(crate) fn set_event_ring(&self, table: u64, segments: u32, dequeue: u64) {
        self.mmio.write(self.interrupter(ERSTSZ), segments);
        self.set_event_dequeue(dequeue);
        self.write_wide(self.interrupter(ERSTBA), table);
    }

    pub(crate) fn set_event_dequeue(&self, pointer: u64) {
        self.write_wide(self.interrupter(ERDP), pointer);
    }

    pub(crate) fn ring_doorbell(&self, slot: u8, target: u32) {
        let offset = self.doorbells + usize::from(slot) * DOORBELL_STRIDE;
        self.mmio.write(offset, target);
    }

    fn port_offset(&self, port: u8) -> usize {
        self.operational + PORTSC + usize::from(port.saturating_sub(1)) * PORT_STRIDE
    }

    fn interrupter(&self, register: usize) -> usize {
        self.runtime + INTERRUPTER_0 + register
    }

    fn write_wide(&self, offset: usize, value: u64) {
        let (low, high) = crate::ring::split(value);
        self.mmio.write(offset, low);
        self.mmio.write(offset + 4, high);
    }
}

fn dwords(count: u32) -> Option<usize> {
    let bytes = usize::try_from(count).ok()?.checked_mul(4)?;
    (bytes != 0).then_some(bytes)
}
