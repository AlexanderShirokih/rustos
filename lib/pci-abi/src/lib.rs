//! Контракты шины функций PCI. [`pci_bus`] выдаёт функцию по коду класса, [`pci_function`]
//! даёт её конфигурацию, окна BAR и линию INTx.
//!
//! Функция занята, пока жив клиент её сессии. После ухода клиента шина пишет 0 в Command и
//! отзывает выданные ему окна и линию.

#![cfg_attr(not(test), no_std)]

mod error;
mod field;
mod protocol;

pub use error::{BarError, ConfigWriteError, LineError, PciBusError};
pub use field::{BarIndex, ConfigField};
pub use protocol::{pci_bus, pci_function};
