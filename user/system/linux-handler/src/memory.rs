//! Доступ обработчика к памяти гостя.
//!
//! Проверка отвергает нулевой адрес при ненулевой длине и диапазон за пределом адресов
//! пользователя. Неотображённый адрес внутри предела она пропускает, и обращение по нему
//! завершает процесс исключением в обработчике.
#![allow(unsafe_code)]

use ::linux_process::EFAULT;
use syscall::USER_VA_END;

pub(crate) fn readable(address: u64, length: u64) -> Result<&'static [u8], u64> {
    let Some((start, length)) = checked(address, length)? else {
        return Ok(&[]);
    };

    // SAFETY: диапазон лежит ниже `USER_VA_END` и не начинается с нуля. Отображённость
    // диапазона проверка не доказывает, и обращение по неотображённому адресу завершает
    // процесс исключением в обработчике. Гость и обработчик - один поток, и гость стоит, пока
    // обработчик исполняет его вызов, поэтому байты не меняются, пока срез используется.
    // Модули вызовов не хранят срез после возврата в гостя.
    Ok(unsafe { core::slice::from_raw_parts(start as *const u8, length) })
}

pub(crate) fn writable(address: u64, length: u64) -> Result<&'static mut [u8], u64> {
    let Some((start, length)) = checked(address, length)? else {
        return Ok(&mut []);
    };

    // SAFETY: как у `readable`. Обработчик не держит других ссылок на память гостя, поэтому
    // изменяемый срез единственный.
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

fn checked(address: u64, length: u64) -> Result<Option<(usize, usize)>, u64> {
    if length == 0 {
        return Ok(None);
    }
    if address == 0
        || address
            .checked_add(length)
            .is_none_or(|end| end > USER_VA_END)
    {
        return Err(EFAULT);
    }
    let start = usize::try_from(address).map_err(|_| EFAULT)?;
    let length = usize::try_from(length).map_err(|_| EFAULT)?;

    Ok(Some((start, length)))
}
