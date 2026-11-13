//! Драйвер virtio-rng. Предоставляет протокол `EntropySource` устройства первого транспорта
//! virtio-rng.

#![no_std]
#![no_main]

extern crate alloc;

mod device;
mod entry;
