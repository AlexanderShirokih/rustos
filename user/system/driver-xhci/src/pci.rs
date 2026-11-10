//! Поиск контроллера на шине PCI: функция класса xHCI, окно её BAR 0 и линия INTx.

use executor::PortChannel;
use ipc::CallError;
use kernel_objects::{IrqLine, MmioMapping, MmioWindow, Session, SessionTransport};
use pci_abi::{BarError, BarIndex, LineError, PciBusError, pci_bus, pci_function};
use runtime::Timeout;

const XHCI_CLASS: u32 = 0x0c_0330;

pub(crate) const BUS_TIMEOUT: Timeout = Timeout::from_secs(2);

pub(crate) type Bus = pci_bus::Client<PortChannel<SessionTransport>>;
pub(crate) type Function = pci_function::Client<PortChannel<SessionTransport>>;

pub(crate) struct Taken {
    pub(crate) function: Function,
    pub(crate) registers: MmioMapping,
    pub(crate) line: IrqLine,
}

#[derive(Debug)]
#[allow(dead_code)]
pub(crate) enum Failure {
    Open(CallError<PciBusError>),
    Bar(CallError<BarError>),
    Map(kernel_objects::Error),
    Line(CallError<LineError>),
}

pub(crate) async fn take(bus: &Bus) -> Result<Taken, Failure> {
    let function = bus.open(XHCI_CLASS).await.map_err(Failure::Open)?;
    let function: Function =
        PortChannel::client(Session::from_session(function)).with_wait(BUS_TIMEOUT);

    let window = function.bar(BarIndex::Bar0).await.map_err(Failure::Bar)?;
    let registers = MmioMapping::new(MmioWindow::from(window))
        .map_err(|refusal| Failure::Map(refusal.error))?;
    let line = IrqLine::from(function.irq().await.map_err(Failure::Line)?);

    Ok(Taken {
        function,
        registers,
        line,
    })
}
