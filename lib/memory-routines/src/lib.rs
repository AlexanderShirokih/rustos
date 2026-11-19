//! Процедуры `copy` и `fill` копируют и заполняют обычную память в ядре и в программах.
//! Тела есть только под AArch64. Символы `memcpy`, `memmove` и `memset` определяет потребитель.
//!
//! Процедуры обращаются к памяти невыровненными парными и векторными обращениями, а заполнение
//! от 160 байт обнуляет блоками кэша. Память устройств и память при выключенной трансляции
//! адресов таких обращений не допускают.

#![no_std]

#[cfg(all(
    target_arch = "aarch64",
    any(target_os = "none", target_os = "molecular")
))]
mod aarch64;

#[cfg(all(
    target_arch = "aarch64",
    any(target_os = "none", target_os = "molecular")
))]
pub use aarch64::{copy, fill};
