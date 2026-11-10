//! Хост-контроллер USB с интерфейсом xHCI на шине PCI: функция класса `0x0c0330`, окно её
//! BAR 0 и линия INTx. Предоставляет `UsbHost`.

#![no_std]
#![no_main]

extern crate alloc;

mod entry;
mod pci;
