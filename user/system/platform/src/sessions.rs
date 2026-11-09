//! Сессии `Platform` и описание, линии и регионы, которые они взяли.

use alloc::{rc::Rc, vec::Vec};
use core::{cell::RefCell, fmt, num::NonZeroUsize};

use bootstrap_abi::hardware;
use device_resolver::{DeviceTreePlatform, InterruptLine, PlatformDescription, ResolveError};
use executor::PortChannel;
use fdt::devicetreeext::{AddressSpace, page_span};
use ipc::{IntoWireValue, wire::Cap};
use kernel_objects::{
    Delivery, Error, IrqControl, IrqLine, MemoryRegion, ObjectKind, OwnedHandle, SessionTransport,
    kind,
};
use platform_abi::{DescriptionRegion, DeviceId, MmioWindow, PlatformError, platform};
use runtime::log_fmt;
use syscall::{MemoryAccess, Rights, SyscallError};

const RESOURCE_RIGHTS: Rights = Rights::READ
    .union(Rights::WRITE)
    .union(Rights::DUPLICATE)
    .union(Rights::TRANSFER);

const PAGE_SIZE: NonZeroUsize = NonZeroUsize::new(syscall::PAGE_SIZE).unwrap();

const DESCRIPTION_RIGHTS: Rights = Rights::READ
    .union(Rights::DUPLICATE)
    .union(Rights::TRANSFER);

pub(crate) struct SessionRecord {
    badge: u64,
    description: Option<MemoryRegion>,
    lines: Vec<HeldLine>,
    regions: Vec<HeldRegion>,
}

pub(crate) struct HardwareDescription {
    pub(crate) region: &'static MemoryRegion,
    pub(crate) offset: u64,
}

struct HeldLine {
    line: InterruptLine,
    root: IrqLine,
}

struct HeldRegion {
    pages: AddressSpace,
    root: MemoryRegion,
}

pub(crate) struct Platform {
    sessions: Rc<RefCell<Vec<SessionRecord>>>,
    resolver: DeviceTreePlatform<'static>,
    description: HardwareDescription,
    lines: IrqControl,
    hardware: hardware::Client<PortChannel<SessionTransport>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refusal {
    NoSession,
    Resolve(ResolveError),
    LineTaken,
    WindowTaken,
    WindowNotGranted,
    Mint,
    Slice,
    Copy,
}

impl SessionRecord {
    pub(crate) const fn new(badge: u64) -> Self {
        Self {
            badge,
            description: None,
            lines: Vec::new(),
            regions: Vec::new(),
        }
    }
}

impl Platform {
    pub(crate) fn new(
        sessions: Rc<RefCell<Vec<SessionRecord>>>,
        resolver: DeviceTreePlatform<'static>,
        description: HardwareDescription,
        lines: IrqControl,
        hardware: hardware::Client<PortChannel<SessionTransport>>,
    ) -> Self {
        Self {
            sessions,
            resolver,
            description,
            lines,
            hardware,
        }
    }

    pub(crate) fn close(&self, badge: u64) {
        // Удаление записи закрывает корни сессии, и ядро отзывает их копии у держателей.
        self.sessions
            .borrow_mut()
            .retain(|record| record.badge != badge);
    }

    fn granted_description(&self, badge: u64) -> Result<DescriptionRegion<MemoryRegion>, Refusal> {
        let mut sessions = self.sessions.borrow_mut();
        let record = sessions
            .iter_mut()
            .find(|record| record.badge == badge)
            .ok_or(Refusal::NoSession)?;
        let root = match &mut record.description {
            Some(root) => root,
            empty @ None => {
                let size = self
                    .description
                    .region
                    .inspect()
                    .map_err(|_| Refusal::Slice)?
                    .size_bytes;
                let root = self
                    .description
                    .region
                    .slice(0, size, MemoryAccess::READ)
                    .map_err(|_| Refusal::Slice)?;
                empty.insert(root)
            }
        };
        Ok(DescriptionRegion {
            region: copy(root, DESCRIPTION_RIGHTS)?,
            offset: self.description.offset,
        })
    }

    fn line(&self, badge: u64, device: &DeviceId, resource: u16) -> Result<IrqLine, Refusal> {
        let mut sessions = self.sessions.borrow_mut();
        let record = sessions
            .iter_mut()
            .find(|record| record.badge == badge)
            .ok_or(Refusal::NoSession)?;

        let interrupt = self
            .resolver
            .interrupt(device, resource)
            .map_err(Refusal::Resolve)?;
        if let Some(held) = record.lines.iter().find(|held| held.line == interrupt.line) {
            return copy(&held.root, RESOURCE_RIGHTS);
        }
        // На линию, которую держит другая сессия, `IrqMint` отвечает `AlreadyBound`.
        let root = self
            .lines
            .mint(interrupt.line.number(), interrupt.trigger)
            .map_err(|error| match error {
                Error::Syscall(SyscallError::AlreadyBound) => Refusal::LineTaken,
                _ => Refusal::Mint,
            })?;
        let granted = copy(&root, RESOURCE_RIGHTS)?;
        record.lines.push(HeldLine {
            line: interrupt.line,
            root,
        });

        Ok(granted)
    }

    fn window(
        &self,
        badge: u64,
        device: &DeviceId,
        resource: u16,
    ) -> Result<MmioWindow<MemoryRegion>, Refusal> {
        let mut sessions = self.sessions.borrow_mut();
        if !sessions.iter().any(|record| record.badge == badge) {
            return Err(Refusal::NoSession);
        }

        let mmio = self
            .resolver
            .mmio(device, resource)
            .map_err(Refusal::Resolve)?;
        let (window, pages) = window_pages(mmio.base, mmio.size)?;

        if sessions.iter().any(|record| {
            record.badge != badge && record.regions.iter().any(|held| overlap(held.pages, pages))
        }) {
            return Err(Refusal::WindowTaken);
        }
        let record = sessions
            .iter_mut()
            .find(|record| record.badge == badge)
            .ok_or(Refusal::NoSession)?;
        let (region, base) = self.region_of(record, pages)?;

        Ok(MmioWindow {
            region,
            offset: (window.offset - base) as u64,
            size: mmio.size,
        })
    }

    fn region_of(
        &self,
        record: &mut SessionRecord,
        pages: AddressSpace,
    ) -> Result<(MemoryRegion, usize), Refusal> {
        let held = record
            .regions
            .iter()
            .find(|held| held.pages.start() <= pages.start() && pages.end() <= held.pages.end());
        if let Some(held) = held {
            return Ok((copy(&held.root, RESOURCE_RIGHTS)?, held.pages.start()));
        }

        let root = self
            .hardware
            .acquire_device_memory(pages.offset as u64, pages.size as u64)
            .wait()
            .map(MemoryRegion::from)
            .map_err(|_| Refusal::WindowNotGranted)?;
        let region = copy(&root, RESOURCE_RIGHTS)?;
        record.regions.push(HeldRegion { pages, root });

        Ok((region, pages.start()))
    }

    fn refuse(request: fmt::Arguments<'_>, refusal: Refusal) -> PlatformError {
        log_fmt(format_args!("{request} refused: {}", refusal.reason()));
        refusal.error()
    }
}

#[allow(clippy::unused_async_trait_impl)]
impl platform::Service<Delivery> for Platform {
    fn irq(
        &self,
        frame: &Delivery,
        device: DeviceId,
        resource: u16,
    ) -> impl IntoWireValue<Delivery, Read = Result<Cap<kind::IrqLine>, PlatformError>> {
        self.line(frame.badge, &device, resource)
            .map_err(|refusal| {
                Self::refuse(format_args!("{} irq {resource}", device.as_str()), refusal)
            })
    }

    fn mmio(
        &self,
        frame: &Delivery,
        device: DeviceId,
        resource: u16,
    ) -> impl IntoWireValue<Delivery, Read = Result<MmioWindow, PlatformError>> {
        self.window(frame.badge, &device, resource)
            .map_err(|refusal| {
                Self::refuse(format_args!("{} mmio {resource}", device.as_str()), refusal)
            })
    }

    fn description(
        &self,
        frame: &Delivery,
    ) -> impl IntoWireValue<Delivery, Read = Result<DescriptionRegion, PlatformError>> {
        self.granted_description(frame.badge)
            .map_err(|refusal| Self::refuse(format_args!("description"), refusal))
    }
}

impl Refusal {
    const fn error(self) -> PlatformError {
        match self {
            Self::Resolve(
                ResolveError::DeviceNotFound
                | ResolveError::NoInterrupts
                | ResolveError::NoMmio
                | ResolveError::ResourceOutOfRange,
            ) => PlatformError::NotDescribed,
            Self::LineTaken | Self::WindowTaken => PlatformError::Taken,
            Self::NoSession
            | Self::Resolve(
                ResolveError::UnknownController
                | ResolveError::Untranslatable
                | ResolveError::Malformed,
            )
            | Self::WindowNotGranted
            | Self::Mint
            | Self::Slice
            | Self::Copy => PlatformError::Unavailable,
        }
    }

    const fn reason(self) -> &'static str {
        match self {
            Self::NoSession => "session not opened",
            Self::Resolve(ResolveError::DeviceNotFound) => "device not described by the platform",
            Self::Resolve(ResolveError::NoInterrupts) => "device described without interrupts",
            Self::Resolve(ResolveError::NoMmio) => "device described without mmio windows",
            Self::Resolve(ResolveError::ResourceOutOfRange) => "device resource out of range",
            Self::Resolve(ResolveError::UnknownController) => "interrupt controller unknown",
            Self::Resolve(ResolveError::Untranslatable) => "device address not translatable",
            Self::Resolve(ResolveError::Malformed) => "device description malformed",
            Self::LineTaken => "irq line held by another session",
            Self::WindowTaken => "mmio pages held by another session",
            Self::WindowNotGranted => "kernel refused the region",
            Self::Mint => "irq line not minted",
            Self::Slice => "description region not derived",
            Self::Copy => "copy not created",
        }
    }
}

fn copy<K: ObjectKind + 'static>(
    root: &OwnedHandle<K>,
    rights: Rights,
) -> Result<OwnedHandle<K>, Refusal> {
    root.duplicate(rights, None).map_err(|_| Refusal::Copy)
}

fn window_pages(base: u64, size: u64) -> Result<(AddressSpace, AddressSpace), Refusal> {
    let untranslatable = Refusal::Resolve(ResolveError::Untranslatable);
    let window = AddressSpace {
        offset: usize::try_from(base).map_err(|_| untranslatable)?,
        size: usize::try_from(size).map_err(|_| untranslatable)?,
    };
    let pages = page_span(window, PAGE_SIZE).ok_or(untranslatable)?;

    Ok((window, pages))
}

fn overlap(left: AddressSpace, right: AddressSpace) -> bool {
    left.start() < right.end() && right.start() < left.end()
}
