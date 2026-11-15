//! Читает том ext4 через источник блоков [`BlockSource`]: inode, каталоги и файлы.
//!
//! [`Volume::open`] открывает том с incompat-признаками из набора `filetype`, `extent`, `64bit`,
//! `flex_bg`, `csum_seed` и блоком тома от 1024 до 4096 байт. Том с признаком `recover` даёт
//! [`Ext4Error::NeedsRecovery`]. Другой incompat-признак, том без `filetype` и блок тома вне
//! диапазона дают [`Ext4Error::Unsupported`]. Признаки ro_compat и compat открытию не мешают.
//!
//! Содержимое inode читается только по дереву extents. Inode на карте блоков и зашифрованный
//! inode дают [`Ext4Error::Unsupported`] на чтении своего содержимого, остальной том доступен.
//! Каталог читается линейно, узлы индекса htree и хвосты контрольных сумм пропускаются.
//! Контрольные суммы не проверяются. Нарушение структуры, которое видно без них, даёт
//! [`Ext4Error::Corrupted`].
//!
//! Том держит в памяти до 64 последних прочитанных блоков метаданных: дескрипторов групп,
//! таблиц inode, каталогов и индексов extents. Содержимое файлов каждое чтение берёт из
//! источника.

#![cfg_attr(not(test), no_std)]

extern crate alloc;

mod cache;
mod directory;
mod error;
mod extent;
mod field;
mod geometry;
mod inode;
mod source;
mod volume;

pub use directory::Entry;
pub use error::{DeviceError, Ext4Error};
pub use inode::{Inode, Kind};
pub use source::{BlockSource, Target};
pub use volume::Volume;
