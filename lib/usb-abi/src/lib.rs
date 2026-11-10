//! Контракты хоста USB. [`usb_host`] выдаёт интерфейс устройства по классу, [`usb_interface`]
//! даёт сведения об интерфейсе и control-передачи нулевой конечной точки его устройства.
//!
//! Интерфейс занят, пока жив клиент его сессии. Данные передачи лежат в буфере сессии, кадр
//! содержит запрос SETUP и длину данных.

#![cfg_attr(not(test), no_std)]

mod error;
mod protocol;
mod request;

pub use error::{BufferError, TransferError, UsbHostError};
pub use protocol::{usb_host, usb_interface};
pub use request::{InterfaceInfo, Setup};
