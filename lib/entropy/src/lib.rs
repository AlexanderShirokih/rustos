//! Генератор случайных байтов на ChaCha20, общий для пула ядра и генератора процесса.

#![cfg_attr(not(test), no_std)]

mod chacha;
mod generator;

pub use generator::Generator;
