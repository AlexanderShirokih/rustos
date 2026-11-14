//! Доступ обработчика к памяти гостя.
//!
//! Проверка пропускает непустой диапазон, только если он целиком лежит в отображениях гостя
//! с нужным правом по таблице раскладки.
#![allow(unsafe_code)]

use ::linux_process::EFAULT;

use crate::layout;

pub(crate) fn readable(address: u64, length: u64) -> Result<&'static [u8], u64> {
    let Some((start, length)) = checked(address, length, false)? else {
        return Ok(&[]);
    };

    // SAFETY: таблица раскладки подтвердила, что диапазон отображён на чтение. Таблицу меняют
    // только вызовы памяти гостя, а гость и обработчик - один поток, и гость стоит, пока
    // обработчик исполняет его вызов. Поэтому отображение и байты не меняются, пока срез
    // используется. Модули вызовов не хранят срез после возврата в гостя.
    Ok(unsafe { core::slice::from_raw_parts(start as *const u8, length) })
}

pub(crate) fn writable(address: u64, length: u64) -> Result<&'static mut [u8], u64> {
    let Some((start, length)) = checked(address, length, true)? else {
        return Ok(&mut []);
    };

    // SAFETY: как у `readable`, с отображением на запись. Обработчик не держит других ссылок
    // на память гостя, поэтому изменяемый срез единственный.
    Ok(unsafe { core::slice::from_raw_parts_mut(start as *mut u8, length) })
}

pub(crate) fn read_array<const N: usize>(address: u64) -> Result<[u8; N], u64> {
    let length = u64::try_from(N).map_err(|_| EFAULT)?;

    readable(address, length)?
        .first_chunk()
        .copied()
        .ok_or(EFAULT)
}

pub(crate) fn write_bytes(address: u64, bytes: &[u8]) -> Result<(), u64> {
    let length = u64::try_from(bytes.len()).map_err(|_| EFAULT)?;
    writable(address, length)?.copy_from_slice(bytes);

    Ok(())
}

fn checked(address: u64, length: u64, write: bool) -> Result<Option<(usize, usize)>, u64> {
    if length == 0 {
        return Ok(None);
    }
    if !layout::allows(address, length, write) {
        return Err(EFAULT);
    }
    let start = usize::try_from(address).map_err(|_| EFAULT)?;
    let length = usize::try_from(length).map_err(|_| EFAULT)?;

    Ok(Some((start, length)))
}
