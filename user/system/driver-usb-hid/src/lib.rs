//! Устройство HID в модели ввода.
//!
//! [`Device::describe`] строит дескриптор устройства по дескриптору отчётов интерфейса.
//! [`Device::translate`] переводит входной отчёт в команду обновления устройства.
#![no_std]

extern crate alloc;

mod device;

pub use device::{DescribeError, Device};
