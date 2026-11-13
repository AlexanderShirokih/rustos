//! Контракты хоста USB. [`usb_host`] выдаёт интерфейс устройства по классу, [`usb_interface`]
//! даёт сведения об интерфейсе и control-передачи нулевой конечной точки его устройства.
//!
//! Интерфейс занят, пока жив клиент его сессии и пока хост останавливает ожидающую передачу
//! ушедшего клиента. Данные передачи лежат в буфере сессии, кадр содержит запрос SETUP либо
//! смещение в буфере и длину данных.

#![cfg_attr(not(test), no_std)]

mod error;
mod protocol;
mod request;

pub use error::{BufferError, ControlError, ReportError, UsbHostError};
pub use protocol::{usb_host, usb_interface};
pub use request::{InterfaceInfo, Setup};
