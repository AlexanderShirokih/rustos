//! Шина функций PCI за хостом ECAM. Выдаёт функции первой шины хоста по коду класса через
//! `PciBus`.

#![no_std]
#![no_main]

extern crate alloc;

mod bus;
mod config;
mod entry;
mod function;
