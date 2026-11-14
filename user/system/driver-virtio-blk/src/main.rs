//! Драйвер virtio-blk. Предоставляет протокол `BlockDevice` каждого диска virtio-blk, который
//! выдаёт шина, и обслуживает одну сессию диска одновременно.

#![no_std]
#![no_main]

extern crate alloc;

mod device;
mod entry;
