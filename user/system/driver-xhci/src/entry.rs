use alloc::rc::Rc;
use core::fmt;

use component_startup::{Requirements as _, StartupError, component_manifest};
use executor::{Executor, PortChannel};
use pci_abi::pci_bus;
use runtime::log_fmt;
use syscall::{Handle, kind};
use usb_abi::usb_host;
use xhci::{Hardware, serve};

use crate::pci::{BUS_TIMEOUT, Bus, take};

component_manifest! {
    struct XhciStartup {
        requirements: { pci: session(pci_bus::Protocol) },
        exports: [usb_host::Protocol],
    }
}

#[derive(Debug)]
enum Stopped {
    Startup(StartupError),
    Kernel(kernel_objects::Error),
    ServicePortClosed,
}

impl fmt::Display for Stopped {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Startup(error) => error.fmt(formatter),
            Self::Kernel(error) => error.fmt(formatter),
            Self::ServicePortClosed => formatter.write_str("service port closed"),
        }
    }
}

#[program_entry::component]
fn run(parent: Handle<kind::Port>) -> Result<(), Stopped> {
    let requirements = XhciStartup::from_parent(parent);
    let bus = requirements.pci.open().map_err(Stopped::Startup);
    if let Err(refusal) = &bus {
        log_fmt(format_args!("pci bus unavailable: {refusal}"));
    }
    let bus: Option<Bus> = bus
        .ok()
        .map(|session| PortChannel::client(session).with_wait(BUS_TIMEOUT));

    let executor = Rc::new(Executor::new().map_err(Stopped::Kernel)?);
    let served = serve(&executor, parent, async move |executor| {
        start(executor, bus.as_ref()?).await
    })
    .map_err(Stopped::Kernel)?;

    let _ = executor.block_on(served);
    Err(Stopped::ServicePortClosed)
}

async fn start(executor: &Executor, bus: &Bus) -> Option<Hardware> {
    let taken = take(bus)
        .await
        .inspect_err(|failure| log_fmt(format_args!("controller not taken: {failure:?}")))
        .ok()?;

    Hardware::start(executor, taken.registers, taken.line, taken.function).await
}
