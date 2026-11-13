//! Хост-контроллер USB с интерфейсом xHCI. Запускает контроллер по окну регистров и линии
//! прерывания, перечисляет устройства его корневых портов и выдаёт интерфейсы устройств по
//! классу через `UsbHost`.
#![no_std]

extern crate alloc;

mod controller;
mod device;
mod events;
mod registers;
mod ring;
mod server;

pub use server::{Hardware, serve};
