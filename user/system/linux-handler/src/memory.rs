//! Доступ обработчика к памяти гостя.
//!
//! Структуры аргументов и результатов копируются указателями под замком раскладки, чтобы
//! `munmap` и `mprotect` другого потока ждали конца копирования, а ссылки на память гостя не
//! создавались. Буферы ввода-вывода и случайных байтов выдаются срезами на время вызова.
//! Слово futex проверяется на выравнивание и отображение перед атомарным обращением.
#![allow(unsafe_code)]

use alloc::vec::Vec;
use core::{ptr, sync::atomic::AtomicU32};

use ::linux_process::{EFAULT, errno};
use posix::Errno;

use crate::layout;

const EINVAL: u64 = errno(Errno::InvalidArgument);
const FUTEX_ALIGN: u64 = align_of::<AtomicU32>() as u64;
const FUTEX_BYTES: u64 = size_of::<AtomicU32>() as u64;

pub(crate) fn readable(address: u64, length: u64) -> Result<&'static [u8], u64> {
    let Some((start, length)) = checked(address, length, false)? else {
        return Ok(&[]);
    };
    // SAFETY: таблица раскладки подтвердила чтение диапазона, и модули вызовов не хранят срез
    // после возврата в гостя. Для буферов ввода-вывода срез заменяет промежуточное копирование
    // как записанное исключение, при котором параллельная запись другого потока гостя в тот же
    // буфер даёт гонку модели памяти Rust (в Linux даёт смешанные байты), а параллельный
    // `munmap` буфера вызывает исключение в обработке и завершает процесс.
    Ok(unsafe { core::slice::from_raw_parts(start as *const u8, length) })
}

pub(crate) fn writable(address: u64, length: u64) -> Result<&'static mut [u8], u64> {
    let Some((start, length)) = checked(address, length, true)? else {
        return Ok(&mut []);
    };
    // SAFETY: как у `readable`, с отображением на запись для буферов `read` и `getrandom`;
    // параллельное обращение другого потока гостя к тому же буферу покрывает то же записанное
    // исключение.
    Ok(unsafe { core::slice::from_raw_parts_mut(start as *mut u8, length) })
}

pub(crate) fn check_writable(address: u64, length: u64) -> Result<(), u64> {
    checked(address, length, true).map(drop)
}

pub(crate) fn read_array<const N: usize>(address: u64) -> Result<[u8; N], u64> {
    let mut out = [0_u8; N];
    copy_from_guest(address, &mut out)?;
    Ok(out)
}

pub(crate) fn copy_from_guest(address: u64, out: &mut [u8]) -> Result<(), u64> {
    let Some((start, length)) = non_empty_span(address, out.len())? else {
        return Ok(());
    };
    layout::with(|layout| {
        if !layout.table.allows(address, length, false) {
            return Err(EFAULT);
        }
        // SAFETY: под замком `layout` страницы `[start, start + out.len())` отображены на чтение
        // и не снимаются `munmap` и `mprotect` до выхода из замыкания; `out` лежит в памяти
        // обработчика и не перекрывается с отображениями гостя.
        unsafe { ptr::copy_nonoverlapping(start as *const u8, out.as_mut_ptr(), out.len()) };
        Ok(())
    })
    .unwrap_or(Err(EFAULT))
}

pub(crate) fn read_c_string(address: u64, limit: usize) -> Result<(Vec<u8>, bool), u64> {
    // Чтение идёт по страницам и не выходит за нуль и за `limit`: следующая страница читается,
    // только если на текущей нет ни нуля, ни предела. Недоступная страница до нуля даёт `EFAULT`.
    let mut text = Vec::new();
    let mut cursor = address;
    while text.len() < limit {
        let page_rest = layout::PAGE_BYTES - cursor % layout::PAGE_BYTES;
        let wanted = limit - text.len();
        let chunk_len = usize::try_from(page_rest).map_or(wanted, |rest| rest.min(wanted));
        let start = text.len();
        text.resize(start + chunk_len, 0);
        let chunk = text.get_mut(start..).ok_or(EFAULT)?;
        copy_from_guest(cursor, chunk)?;
        if let Some(end) = chunk.iter().position(|byte| *byte == 0) {
            text.truncate(start + end);

            return Ok((text, true));
        }
        cursor = cursor.saturating_add(u64::try_from(chunk_len).map_err(|_| EFAULT)?);
    }

    Ok((text, false))
}

pub(crate) fn write_bytes(address: u64, bytes: &[u8]) -> Result<(), u64> {
    let Some((start, length)) = non_empty_span(address, bytes.len())? else {
        return Ok(());
    };
    layout::with(|layout| {
        if !layout.table.allows(address, length, true) {
            return Err(EFAULT);
        }
        // SAFETY: под замком `layout` страницы `[start, start + bytes.len())` отображены на
        // запись и не меняют прав до выхода из замыкания; `bytes` лежит в памяти обработчика и
        // не перекрывается с отображениями гостя.
        unsafe { ptr::copy_nonoverlapping(bytes.as_ptr(), start as *mut u8, bytes.len()) };
        Ok(())
    })
    .unwrap_or(Err(EFAULT))
}

pub(crate) fn zero_range(layout: &layout::Layout, address: u64, length: u64) {
    if length == 0 || !layout.table.allows(address, length, true) {
        return;
    }
    if let (Ok(start), Ok(count)) = (usize::try_from(address), usize::try_from(length)) {
        // SAFETY: `layout` доказывает удержание замка раскладки, а `table.allows(..., true)`
        // подтверждает отображение `[start, start + count)` на запись до снятия замка.
        unsafe { ptr::write_bytes(start as *mut u8, 0, count) };
    }
}

pub(crate) fn futex_word(address: u64) -> Result<&'static AtomicU32, u64> {
    if !address.is_multiple_of(FUTEX_ALIGN) {
        return Err(EINVAL);
    }
    let _ = checked(address, FUTEX_BYTES, false)?;
    let ptr = usize::try_from(address).map_err(|_| EFAULT)? as *const AtomicU32;
    // SAFETY: адрес кратен 4 и попадает в отображение гостя с правом чтения. Обработчик читает
    // слово атомарно; параллельный `munmap` слова во время ожидания вызовет исключение в
    // обработке и завершит процесс, а неатомарное наложение буфера ввода-вывода другого потока
    // покрывает записанное исключение `readable`.
    Ok(unsafe { &*ptr })
}

fn non_empty_span(address: u64, len: usize) -> Result<Option<(usize, u64)>, u64> {
    if len == 0 {
        return Ok(None);
    }
    Ok(Some((
        usize::try_from(address).map_err(|_| EFAULT)?,
        u64::try_from(len).map_err(|_| EFAULT)?,
    )))
}

fn checked(address: u64, length: u64, write: bool) -> Result<Option<(usize, usize)>, u64> {
    if length == 0 {
        return Ok(None);
    }
    if !layout::allows(address, length, write) {
        return Err(EFAULT);
    }
    Ok(Some((
        usize::try_from(address).map_err(|_| EFAULT)?,
        usize::try_from(length).map_err(|_| EFAULT)?,
    )))
}
