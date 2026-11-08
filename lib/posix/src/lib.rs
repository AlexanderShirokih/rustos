//! Семантика POSIX поверх `filesystem-client`, общая для фронтендов системных вызовов с
//! разными числовыми ABI.
//!
//! Крейт даёт виды ошибок, способ открытия файла, таблицу дескрипторов и описание открытого
//! файла. Номера `errno`, биты `O_*`, значения `SEEK_*` и раскладку структур переводит
//! фронтенд.

#![cfg_attr(not(test), no_std)]

extern crate alloc;

mod description;
mod errno;
mod open;
mod table;

pub use description::{Description, Whence};
pub use errno::Errno;
pub use open::{Creation, OpenOptions};
pub use table::DescriptorTable;
