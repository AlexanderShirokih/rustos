//! Разбор дескриптора отчётов HID и чтение полей отчёта.
//!
//! [`ReportDescriptor::parse`] разбирает дескриптор отчётов в [`Field`] входных, выходных и
//! feature-отчётов. Поле хранит своё место в отчёте и usage своих элементов, читает значение
//! элемента из отчёта и даёт изменения поля-массива между двумя отчётами. Разбор не зависит от
//! транспорта отчётов.

#![cfg_attr(not(test), no_std)]

extern crate alloc;

mod descriptor;
mod field;
mod item;

pub use descriptor::{PUSH_DEPTH_MAX, ParseError, ReportDescriptor};
pub use field::{Change, Field, FieldFlags, ReportKind};
