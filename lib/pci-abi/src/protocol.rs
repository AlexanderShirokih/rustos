use platform_abi::MmioWindow;
use syscall::kind;

use crate::{
    error::{BarError, ConfigWriteError, LineError, PciBusError},
    field::{BarIndex, ConfigField},
};

ipc::protocol! {
    /// Функции PCI за хостом шины.
    pub mod pci_bus {
        name = "PciBus";

        /// Выдаёт сессию свободной функции с кодом класса `class` и включает ей Memory Space и
        /// Bus Master.
        call fn open(
            class: u32,
        ) -> own Result<ipc::wire::Session<crate::pci_function::Protocol>, PciBusError>;
    }
}

ipc::protocol! {
    /// Функция PCI, выданная сессии.
    pub mod pci_function {
        name = "PciFunction";

        /// Читает поле конфигурации. Значение лежит в младших байтах.
        call fn config_read(field: ConfigField) -> u32;

        /// Пишет младшие байты `value` в поле конфигурации.
        call fn config_write(field: ConfigField, value: u32) -> Result<(), ConfigWriteError>;

        /// Выдаёт окно BAR `index`.
        call fn bar(index: BarIndex) -> own Result<MmioWindow, BarError>;

        /// Выдаёт копию линии INTx функции.
        call fn irq() -> own Result<ipc::wire::Cap<kind::IrqLine>, LineError>;
    }
}
