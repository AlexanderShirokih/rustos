//! Контракт `EntropySource` аппаратного источника энтропии.
//!
//! Клиента и сервис даёт модуль [`entropy_source`].
#![cfg_attr(not(test), no_std)]

mod protocol;
mod sample;

pub use protocol::entropy_source;
pub use sample::Sample;
