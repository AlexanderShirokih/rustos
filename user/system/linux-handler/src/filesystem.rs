//! Файловая система гостя. Сессию корня пространства имён обработчик запрашивает у сервера при
//! первом обращении по пути и держит до конца процесса. Отказ сервера запоминается, и каждое
//! следующее обращение получает `NotFound`.

use filesystem_client::{FileSystem, FileSystemEnvironment};
use kernel_objects::Session;
use posix::Errno;
use runtime::Mutex;

use crate::guest::Guest;

type Files = FileSystem<FileSystemEnvironment>;

static ROOT: Mutex<Root> = Mutex::new(Root::Unrequested);

enum Root {
    Unrequested,
    Granted(Files),
    Refused,
}

pub(crate) fn with_root<T>(
    guest: &Guest,
    operation: impl FnOnce(&mut Files) -> filesystem_client::Result<T>,
) -> Result<T, Errno> {
    let mut root = ROOT.lock();
    if matches!(*root, Root::Unrequested) {
        *root = request(guest);
    }

    match &mut *root {
        Root::Granted(files) => operation(files).map_err(Errno::from),
        Root::Unrequested | Root::Refused => Err(Errno::NotFound),
    }
}

fn request(guest: &Guest) -> Root {
    match guest.server().filesystem().wait() {
        Ok(session) => Root::Granted(FileSystem::new(Session::from_session(session))),
        Err(_) => Root::Refused,
    }
}
