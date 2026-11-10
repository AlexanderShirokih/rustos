//! Источник блоков над образом тома в памяти и образы ext4, которые создаёт `cargo xtask test`,
//! для host-тестов тома и его потребителей.

#![allow(clippy::panic)]

extern crate alloc;

mod fixtures;
mod source;

pub use fixtures::{fixtures, image};
pub use source::MemorySource;
