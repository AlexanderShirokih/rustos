//! Клиент `PciFunction`, который отображает BAR 0 функции и завершается. Стартовый handle
//! фикстуры - сессия функции.

#![no_std]
#![no_main]

use kernel_objects::{MmioMapping, MmioWindow, Port};
use pci_abi::{BarIndex, pci_function};
use runtime::PortTransport;

mod failed;

use failed::Failed;

#[program_entry::process]
fn map_first_bar(function: &Port) -> Result<(), Failed> {
    let client = pci_function::Client::new(PortTransport::new(function));
    let window = client.bar(BarIndex::Bar0).wait().map_err(|_| Failed)?;

    MmioMapping::new(MmioWindow::from(window))
        .map(drop)
        .map_err(|_| Failed)
}
