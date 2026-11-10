//! Хост ECAM и выдача его функций. Сессии `PciBus` и функций делят один порт, кадр со значком
//! занятой функции обслуживает `PciFunction`.

use alloc::{rc::Rc, vec::Vec};
use core::cell::RefCell;

use component_startup::SessionPort;
use executor::PortChannel;
use io::MemoryRange;
use ipc::{Incoming, IntoWireValue, wire::IpcError};
use kernel_objects::{
    Delivery, IrqLine, MemoryRegion, MmioMapping, MmioWindow, Port, SessionTransport,
};
use pci_abi::{PciBusError, pci_bus, pci_function};
use platform_abi::{Description, DeviceId, MappedDescription, platform};
use runtime::log_fmt;

use crate::{
    config::{self, BAR_COUNT, BUS_BYTES, Config, FunctionAddress, InterruptPin, Probed},
    function::Issued,
};

const COMPATIBLE: &str = "pci-host-ecam-generic";

const SPACE_SHIFT: u32 = 24;
const SPACE_MASK: u32 = 0b11;
const SPACE_MEMORY_32: u32 = 0b10;

const ROUTE_CELLS: usize = 4;

pub(crate) type PlatformClient = platform::Client<PortChannel<SessionTransport>>;

pub(crate) struct Bus {
    host: Option<Host>,
    sessions: Rc<SessionPort>,
}

pub(crate) struct Host {
    pub(crate) id: DeviceId,
    platform: Rc<PlatformClient>,
    pub(crate) config: MmioMapping,
    pub(crate) aperture: Aperture,
    pub(crate) lines: RefCell<Vec<HostLine>>,
    pub(crate) functions: Vec<Function>,
}

pub(crate) struct Aperture {
    pub(crate) region: MemoryRegion,
    pub(crate) bytes: MemoryRange<u64>,
    pub(crate) bus: MemoryRange<u64>,
}

pub(crate) struct HostLine {
    pub(crate) entry: u16,
    pub(crate) line: IrqLine,
}

pub(crate) struct Function {
    pub(crate) address: FunctionAddress,
    pub(crate) class: u32,
    pub(crate) route: Option<u16>,
    pub(crate) bars: [Option<MemoryRange<u64>>; BAR_COUNT],
    pub(crate) state: RefCell<State>,
}

pub(crate) enum State {
    Free,
    Held {
        badge: u64,
        aperture: Option<MemoryRegion>,
        line: Option<IrqLine>,
    },
}

struct Routes {
    mask: [u32; ROUTE_CELLS],
    entries: Vec<[u32; ROUTE_CELLS]>,
}

impl Bus {
    pub(crate) async fn take(
        platform: Rc<PlatformClient>,
        sessions: Rc<SessionPort>,
    ) -> Option<Self> {
        let region = platform.description().await.ok()?;
        let mapped = MappedDescription::new(region).ok()?;
        let description = mapped.description().ok()?;

        let Some(id) = description
            .compatible_devices(COMPATIBLE)
            .next()
            .map(|device| device.id().clone())
        else {
            log_fmt(format_args!("no {COMPATIBLE} host described"));
            return None;
        };
        let node = description.node(&id)?;

        if node.bytes("dma-coherent").is_none() {
            log_fmt(format_args!(
                "{} not dma-coherent: functions withheld",
                id.as_str()
            ));
            return Some(Self {
                host: None,
                sessions,
            });
        }

        let host = Host::take(platform, &description, id).await?;
        log_fmt(format_args!(
            "{} functions enumerated",
            host.functions.len()
        ));

        Some(Self {
            host: Some(host),
            sessions,
        })
    }

    pub(crate) fn dispatch(&self, frame: Incoming<'_, Delivery>) -> Result<(), IpcError> {
        match self.issued(frame.resources.badge) {
            Some(issued) => pci_function::dispatch(&issued, frame),
            None => pci_bus::dispatch(self, frame),
        }
    }

    pub(crate) fn gone(&self, badge: u64) {
        if let Some(issued) = self.issued(badge) {
            issued.release();
        }
    }

    fn issued(&self, badge: u64) -> Option<Issued<'_>> {
        let host = self.host.as_ref()?;
        let function = host
            .functions
            .iter()
            .find(|function| function.held_by(badge))?;

        Some(Issued::new(host, function))
    }

    fn open(&self, class: u32) -> Result<Port, PciBusError> {
        let host = self.host.as_ref().ok_or(PciBusError::NoDevice)?;
        let mut matching = host
            .functions
            .iter()
            .filter(|function| function.class == class)
            .peekable();
        if matching.peek().is_none() {
            return Err(PciBusError::NoDevice);
        }

        let function = matching
            .find(|function| matches!(*function.state.borrow(), State::Free))
            .ok_or(PciBusError::Busy)?;
        let minted = self
            .sessions
            .create_session()
            .map_err(|_| PciBusError::NoSpace)?;

        host.take_line(function);
        host.config(function).start();
        *function.state.borrow_mut() = State::Held {
            badge: minted.badge.get(),
            aperture: None,
            line: None,
        };

        Ok(minted.port)
    }
}

impl Host {
    async fn take(
        platform: Rc<PlatformClient>,
        description: &Description<'_>,
        id: DeviceId,
    ) -> Option<Self> {
        let node = description.node(&id)?;
        let first_bus = node
            .cells("bus-range")
            .ok()
            .flatten()
            .and_then(|mut cells| cells.next())
            .unwrap_or(0);
        let Some((index, bus_base)) = aperture_entry(description, &id) else {
            log_fmt(format_args!(
                "{} has no 32-bit memory aperture",
                id.as_str()
            ));
            return None;
        };
        let routes = Routes::read(description, &id);

        let ecam = platform.mmio(id.clone(), 0).await;
        let config = ecam
            .ok()
            .and_then(|window| bus_window(window, first_bus))
            .and_then(|window| MmioMapping::new(window).ok());
        let Some(config) = config else {
            log_fmt(format_args!("{} ecam not mapped", id.as_str()));
            return None;
        };

        let aperture = match platform.range(id.clone(), index).await {
            Ok(window) => Aperture {
                bus: MemoryRange::new(bus_base, window.bytes.size())?,
                region: MemoryRegion::from(window.region),
                bytes: window.bytes,
            },
            Err(refusal) => {
                log_fmt(format_args!(
                    "{} aperture refused: {refusal:?}",
                    id.as_str()
                ));
                return None;
            }
        };

        let probed = config::enumerate(config.mmio());
        let functions = place(&config, &probed, &aperture, &routes);

        Some(Self {
            id,
            platform,
            config,
            aperture,
            lines: RefCell::new(Vec::new()),
            functions,
        })
    }

    pub(crate) fn config(&self, function: &Function) -> Config {
        Config::new(self.config.mmio(), function.address)
    }

    fn take_line(&self, function: &Function) {
        let Some(entry) = function.route else {
            return;
        };
        if self.lines.borrow().iter().any(|held| held.entry == entry) {
            return;
        }

        match self.platform.mapped_irq(self.id.clone(), entry).wait() {
            Ok(line) => self.lines.borrow_mut().push(HostLine {
                entry,
                line: IrqLine::from(line),
            }),
            Err(refusal) => log_fmt(format_args!(
                "{} mapped_irq {entry} refused: {refusal:?}",
                self.id.as_str()
            )),
        }
    }
}

impl Function {
    fn held_by(&self, badge: u64) -> bool {
        matches!(*self.state.borrow(), State::Held { badge: held, .. } if held == badge)
    }
}

impl Routes {
    fn read(description: &Description<'_>, id: &DeviceId) -> Self {
        let mut mask = [u32::MAX; ROUTE_CELLS];
        let cells = description
            .node(id)
            .and_then(|node| node.cells("interrupt-map-mask").ok().flatten());
        for (slot, cell) in mask.iter_mut().zip(cells.into_iter().flatten()) {
            *slot = cell;
        }

        let entries = description
            .interrupt_map(id)
            .into_iter()
            .flatten()
            .map_while(Result::ok)
            .map(|entry| {
                let mut key = [0; ROUTE_CELLS];
                for (slot, cell) in key
                    .iter_mut()
                    .zip(entry.child_address().chain(entry.child_specifier()))
                {
                    *slot = cell;
                }

                key
            })
            .collect();

        Self { mask, entries }
    }

    fn find(&self, address: FunctionAddress, pin: InterruptPin) -> Option<u16> {
        let key = [address.unit_address(), 0, 0, pin.cell()];
        let mut masked = [0; ROUTE_CELLS];
        for ((slot, cell), mask) in masked.iter_mut().zip(key).zip(self.mask) {
            *slot = cell & mask;
        }

        let entry = self.entries.iter().position(|entry| *entry == masked)?;

        u16::try_from(entry).ok()
    }
}

#[allow(clippy::unused_async_trait_impl)]
impl pci_bus::Service<Delivery> for Bus {
    fn open(
        &self,
        _frame: &Delivery,
        class: u32,
    ) -> impl IntoWireValue<
        Delivery,
        Read = Result<ipc::wire::Session<pci_function::Protocol>, PciBusError>,
    > {
        Bus::open(self, class).map(kernel_objects::Session::from_handle)
    }
}

fn aperture_entry(description: &Description<'_>, id: &DeviceId) -> Option<(u16, u64)> {
    let entries = description.ranges(id)?.map_while(Result::ok);
    for (index, entry) in entries.enumerate() {
        let mut child = entry.child();
        let space = child.next()? >> SPACE_SHIFT & SPACE_MASK;
        if space == SPACE_MEMORY_32 {
            let high = u64::from(child.next()?);
            let low = u64::from(child.next()?);
            return Some((u16::try_from(index).ok()?, high << 32 | low));
        }
    }

    None
}

fn bus_window<M: Into<MemoryRegion>>(
    window: platform_abi::MmioWindow<M>,
    first_bus: u32,
) -> Option<MmioWindow> {
    let start = window
        .bytes
        .start()
        .checked_add(u64::from(first_bus).checked_mul(BUS_BYTES)?)?;
    let bytes = MemoryRange::new(start, core::num::NonZeroU64::new(BUS_BYTES)?)?;
    if !window.bytes.contains_range(&bytes) {
        return None;
    }

    Some(MmioWindow {
        region: window.region.into(),
        bytes,
    })
}

fn place(
    config: &MmioMapping,
    probed: &[Probed],
    aperture: &Aperture,
    routes: &Routes,
) -> Vec<Function> {
    let layout = config::layout(probed, aperture.bus);

    probed
        .iter()
        .zip(layout)
        .map(|(function, bars)| {
            let registers = Config::new(config.mmio(), function.address);
            for (index, (size, bar)) in function.sizes.iter().zip(bars).enumerate() {
                if let (Some(size), Some(bar)) = (size, bar) {
                    registers.assign(index, size.wide(), bar.start());
                }
            }

            Function {
                address: function.address,
                class: function.class,
                route: function
                    .pin
                    .and_then(|pin| routes.find(function.address, pin)),
                bars,
                state: RefCell::new(State::Free),
            }
        })
        .collect()
}
