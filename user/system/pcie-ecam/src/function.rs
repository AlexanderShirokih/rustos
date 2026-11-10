use io::MemoryRange;
use ipc::{IntoWireValue, wire::Cap};
use kernel_objects::{Delivery, IrqLine, MemoryRegion};
use pci_abi::{BarError, BarIndex, ConfigField, ConfigWriteError, LineError, pci_function};
use platform_abi::MmioWindow;
use runtime::log_fmt;
use syscall::{MemoryAccess, PageAlignedU64, Rights, kind};

use crate::{
    bus::{Function, Host, State},
    config,
};

const RESOURCE_RIGHTS: Rights = Rights::READ
    .union(Rights::WRITE)
    .union(Rights::DUPLICATE)
    .union(Rights::TRANSFER);

pub(crate) struct Issued<'a> {
    host: &'a Host,
    function: &'a Function,
}

impl<'a> Issued<'a> {
    pub(crate) const fn new(host: &'a Host, function: &'a Function) -> Self {
        Self { host, function }
    }

    pub(crate) fn release(&self) {
        // Функция прекращает DMA до того, как сброс аренды отзовёт окна и линии клиента.
        self.host.config(self.function).stop();
        *self.function.state.borrow_mut() = State::Free;
    }

    fn window(&self, bar: MemoryRange<u64>) -> Result<MmioWindow<MemoryRegion>, BarError> {
        let aperture = &self.host.aperture;
        let unavailable = BarError::Unavailable;
        let offset = aperture.bytes.start() + (bar.start() - aperture.bus.start());
        let bytes = MemoryRange::new(offset, bar.size()).ok_or(unavailable)?;
        let pages = MemoryRange::<PageAlignedU64>::enclosing(&bytes).ok_or(unavailable)?;

        let mut state = self.function.state.borrow_mut();
        let State::Held {
            aperture: lease, ..
        } = &mut *state
        else {
            return Err(unavailable);
        };
        if lease.is_none() {
            *lease = aperture.region.duplicate(RESOURCE_RIGHTS, None).ok();
        }
        let region = lease
            .as_ref()
            .ok_or(unavailable)?
            .slice(pages.start().get(), pages.size().get(), MemoryAccess::RW)
            .map_err(|_| unavailable)?;

        MemoryRange::new(offset - pages.start().get(), bar.size())
            .map(|bytes| MmioWindow { region, bytes })
            .ok_or(unavailable)
    }

    fn line(&self) -> Result<IrqLine, LineError> {
        let entry = self.function.route.ok_or(LineError::Unavailable)?;
        let shared = self.host.functions.iter().any(|other| {
            !core::ptr::eq(other, self.function)
                && other.route == Some(entry)
                && matches!(*other.state.borrow(), State::Held { line: Some(_), .. })
        });
        if shared {
            return Err(LineError::Busy);
        }

        let lines = self.host.lines.borrow();
        let held = lines
            .iter()
            .find(|held| held.entry == entry)
            .ok_or(LineError::Unavailable)?;
        let mut state = self.function.state.borrow_mut();
        let State::Held { line: lease, .. } = &mut *state else {
            return Err(LineError::Unavailable);
        };
        if lease.is_none() {
            *lease = held.line.duplicate(RESOURCE_RIGHTS, None).ok();
        }

        lease
            .as_ref()
            .ok_or(LineError::Unavailable)?
            .duplicate(RESOURCE_RIGHTS, None)
            .map_err(|_| LineError::Unavailable)
    }
}

#[allow(clippy::unused_async_trait_impl)]
impl pci_function::Service<Delivery> for Issued<'_> {
    fn config_read(&self, _frame: &Delivery, field: ConfigField) -> u32 {
        self.host.config(self.function).read_field(field)
    }

    fn config_write(
        &self,
        _frame: &Delivery,
        field: ConfigField,
        value: u32,
    ) -> Result<(), ConfigWriteError> {
        if config::is_bus_owned(field) {
            return Err(ConfigWriteError::Denied);
        }

        self.host.config(self.function).write_field(field, value);

        Ok(())
    }

    fn bar(
        &self,
        _frame: &Delivery,
        index: BarIndex,
    ) -> impl IntoWireValue<Delivery, Read = Result<platform_abi::MmioWindow, BarError>> {
        let bar = self
            .function
            .bars
            .get(config::bar_slot(index))
            .copied()
            .flatten()
            .ok_or(BarError::Unavailable)?;

        self.window(bar).inspect_err(|_| {
            log_fmt(format_args!(
                "{} function {} bar {index:?} not issued",
                self.host.id.as_str(),
                self.function.address
            ));
        })
    }

    fn irq(
        &self,
        _frame: &Delivery,
    ) -> impl IntoWireValue<Delivery, Read = Result<Cap<kind::IrqLine>, LineError>> {
        self.line()
    }
}
