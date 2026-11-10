use component_startup::MintedSession;
use filesystem_abi::FileSystemError;
use kernel_objects::Port;

use crate::{error::no_space, server::Shared};

pub(crate) fn open_session<B>(shared: &Shared<B>, volume: usize) -> Result<Port, FileSystemError> {
    let MintedSession { badge, port } = shared.service.create_session().map_err(no_space)?;

    // Запись сессии создаётся до передачи её capability клиенту.
    let mut volumes = shared.volumes.lock();
    volumes
        .state(volume)
        .ok_or(FileSystemError::NoSpace)?
        .open_session(badge.get())?;

    Ok(port)
}
