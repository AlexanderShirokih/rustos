//! Контракты сервера персональности Linux и формат блока запуска.
//!
//! Клиент запускает программу вызовами [`linux`]. Обработчик Linux-процесса получает у сервера
//! блок запуска, передаёт вывод гостя и сообщает о его вызовах и сбоях вызовами
//! [`linux_process`]. Блок запуска - [`LaunchBlock`] в регионе памяти.
#![cfg_attr(not(test), no_std)]

extern crate alloc;

mod launch;
mod protocol;

pub use launch::{LaunchBlock, Strings, encode_request};
pub use protocol::{
    OUTPUT_FRAME_MAX, OutputStream, SpawnError, StartError, WaitError, linux, linux_process,
};
