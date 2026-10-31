//! Файл, который `filesystem-reader-fixture` читает блоками во время stress-прогона прямого
//! чтения. Фикстура создаёт метку после открытия файла и читает его, пока прогон не снимет метку.
//! Каждая запись прогона заполняет блок одним значением байта и ложится в первые `HOT_BLOCKS`
//! блоков, которые фикстура перечитывает чаще остальных. Фикстура выходит с числом смешанных
//! блоков либо с `FAILED_EXIT_CODE` при отказе файловой операции.

use filesystem_abi::{Path, const_path};

pub(crate) const FILE: Path<'static> = const_path!("/tmp/stress-read");

pub(crate) const MARKER: Path<'static> = const_path!("/tmp/stress-read-marker");

pub(crate) const BLOCK_BYTES: usize = 4096;

pub(crate) const HOT_BLOCKS: usize = 8;

pub(crate) const FAILED_EXIT_CODE: u32 = u32::MAX - 1;
