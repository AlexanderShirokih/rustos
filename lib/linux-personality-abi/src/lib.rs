//! Контракты сервера персональности Linux и формат блока запуска.
//!
//! Клиент запускает программу вызовами [`linux`], обработчик Linux-процесса получает у сервера
//! блок запуска и сообщает о вызовах и сбоях гостя вызовами [`linux_process`]. Блок запуска -
//! [`LaunchBlock`] в регионе памяти.
#![cfg_attr(not(test), no_std)]

extern crate alloc;

mod launch;
mod protocol;

pub use launch::{LaunchBlock, Strings, encode_request};
pub use protocol::{SpawnError, StartError, WaitError, linux, linux_process};
