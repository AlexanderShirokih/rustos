//! Чтение и установка имени вызывающего потока через `prctl`.

use ::linux_process::{COMM_BYTES, PR_GET_NAME, PR_SET_NAME, errno};
use posix::Errno;

use crate::{memory, threads};

pub(crate) fn install(path: &[u8]) {
    let name = path.rsplit(|byte| *byte == b'/').next().unwrap_or_default();

    threads::set_comm(fit(name));
}

pub(crate) fn prctl(option: u64, argument: u64) -> Result<u64, u64> {
    match option & u64::from(u32::MAX) {
        PR_SET_NAME => {
            // Как `strncpy_from_user` в Linux: читаются не больше 15 байт и не дальше нуля.
            let (name, _) = memory::read_c_string(argument, COMM_BYTES - 1)?;
            threads::set_comm(fit(&name));

            Ok(0)
        }
        PR_GET_NAME => {
            memory::write_bytes(argument, &threads::comm())?;

            Ok(0)
        }
        _ => Err(errno(Errno::InvalidArgument)),
    }
}

fn fit(name: &[u8]) -> [u8; COMM_BYTES] {
    let name = name.split(|byte| *byte == 0).next().unwrap_or_default();
    let name = name.get(..COMM_BYTES - 1).unwrap_or(name);
    let mut comm = [0_u8; COMM_BYTES];
    if let Some(target) = comm.get_mut(..name.len()) {
        target.copy_from_slice(name);
    }

    comm
}
