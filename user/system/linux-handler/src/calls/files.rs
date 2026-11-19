//! Открытие по пути, позиция и метаданные. Путь гостя относительно `AT_FDCWD` разбирается от
//! корня пространства имён, пути `/dev/null`, `/dev/zero` и `/dev/urandom` открывают узлы
//! обработчика без обращения к файловой системе.

use alloc::{string::String, sync::Arc, vec::Vec};

use ::linux_process::{
    AT_EMPTY_PATH, AT_SYMLINK_NOFOLLOW, Device, ENAMETOOLONG, NodeClass, Opening, Stat, errno,
    is_current_directory, open_options, whence,
};
use filesystem_abi::{NodeInfo, NodeKind, OpenFlags, Path};
use posix::{Creation, Description, Errno};
use syscall::PAGE_SIZE;

use crate::{
    descriptors::{self, File, Open},
    filesystem,
    guest::Guest,
    memory,
};

const PATH_MAX_BYTES: usize = 4096;

const PAGE_BYTES: u64 = PAGE_SIZE as u64;

#[inline(never)]
pub(super) fn openat(guest: &Guest, dirfd: u64, address: u64, flags: u64) -> Result<u64, u64> {
    let opening = open_options(flags).map_err(errno)?;
    let path = absolute_path(dirfd, address)?;
    let open = match Device::of_path(path.as_bytes()) {
        Some(device) => open_device(device, opening)?,
        None => Open::File(Arc::new(open_file(guest, &path, opening)?)),
    };

    descriptors::insert(open)
}

pub(super) fn lseek(descriptor: u64, offset: u64, from: u64) -> Result<u64, u64> {
    let open = descriptors::get(descriptor)?;
    match open {
        Open::Input | Open::Output(_) => Err(errno(Errno::IllegalSeek)),
        Open::Device(..) => Ok(0),
        Open::File(file) => {
            let position = file
                .description
                .lock()
                .seek(offset.cast_signed(), whence(from).map_err(errno)?)
                .map_err(errno)?;

            Ok(position.cast_unsigned())
        }
    }
}

pub(super) fn fstat(descriptor: u64, address: u64) -> Result<u64, u64> {
    let open = descriptors::get(descriptor)?;
    let stat = stat_of(&open)?;

    store(address, &stat)
}

pub(super) fn newfstatat(
    guest: &Guest,
    dirfd: u64,
    address: u64,
    out: u64,
    flags: u64,
) -> Result<u64, u64> {
    let flags = flags & u64::from(u32::MAX);
    if flags & !(AT_EMPTY_PATH | AT_SYMLINK_NOFOLLOW) != 0 {
        return Err(errno(Errno::InvalidArgument));
    }
    let path = guest_path(address)?;
    if path.is_empty() && flags & AT_EMPTY_PATH != 0 {
        if is_current_directory(dirfd) {
            return store(out, &path_stat(guest, Path::ROOT.as_str())?);
        }

        return fstat(dirfd, out);
    }
    let path = absolute(dirfd, path)?;
    let stat = match Device::of_path(path.as_bytes()) {
        Some(device) => device_stat(device),
        None => path_stat(guest, &path)?,
    };

    store(out, &stat)
}

fn open_device(device: Device, opening: Opening) -> Result<Open, u64> {
    if opening.directory {
        return Err(errno(Errno::NotADirectory));
    }
    if opening.options.creation == Creation::CreateNew {
        return Err(errno(Errno::Exists));
    }

    Ok(Open::Device(device, opening.options.access))
}

fn open_file(guest: &Guest, path: &str, opening: Opening) -> Result<File, u64> {
    let options = opening.options;
    let flags = if opening.directory {
        options.flags() | OpenFlags::DIRECTORY
    } else {
        options.flags()
    };
    let node = filesystem::with_root(guest, |root| {
        root.open(parsed(path)?, options.access, flags)
    })
    .map_err(errno)?;

    Ok(File {
        description: runtime::Mutex::new(Description::new(node, options.append)),
        access: options.access,
    })
}

fn stat_of(open: &Open) -> Result<Stat, u64> {
    match open {
        Open::Input | Open::Output(_) => Ok(Stat::new(NodeClass::Character { device: 0 }, 0, 0, 0)),
        Open::Device(device, _) => Ok(device_stat(*device)),
        Open::File(file) => file
            .description
            .lock()
            .metadata()
            .map(node_stat)
            .map_err(errno),
    }
}

fn path_stat(guest: &Guest, path: &str) -> Result<Stat, u64> {
    filesystem::with_root(guest, |root| root.metadata(parsed(path)?))
        .map(node_stat)
        .map_err(errno)
}

const fn device_stat(device: Device) -> Stat {
    Stat::new(
        NodeClass::Character {
            device: device.number(),
        },
        0,
        0,
        0,
    )
}

fn node_stat(info: NodeInfo) -> Stat {
    let class = match info.kind {
        NodeKind::File => NodeClass::File,
        NodeKind::Directory => NodeClass::Directory,
    };

    Stat::new(class, info.size, info.volume, info.node)
}

fn store(address: u64, stat: &Stat) -> Result<u64, u64> {
    memory::write_bytes(address, &stat.to_bytes())?;

    Ok(0)
}

fn parsed(path: &str) -> filesystem_client::Result<Path<'_>> {
    Ok(Path::new(path)?)
}

fn absolute_path(dirfd: u64, address: u64) -> Result<String, u64> {
    absolute(dirfd, guest_path(address)?)
}

fn absolute(dirfd: u64, path: Vec<u8>) -> Result<String, u64> {
    let relative = path.first() != Some(&b'/');
    if path.is_empty() {
        return Err(errno(Errno::NotFound));
    }
    if relative && !is_current_directory(dirfd) {
        return Err(errno(Errno::NotSupported));
    }
    let mut text = String::from_utf8(path).map_err(|_| errno(Errno::NotFound))?;
    if relative {
        text.insert(0, '/');
    }

    Ok(text)
}

fn guest_path(address: u64) -> Result<Vec<u8>, u64> {
    let mut path = Vec::new();
    let mut page = [0_u8; PAGE_SIZE];
    let mut cursor = address;
    while path.len() < PATH_MAX_BYTES {
        // Чтение не выходит за страницу с завершающим нулём, и следующая страница может быть
        // не отображена.
        let page_rest = PAGE_BYTES - cursor % PAGE_BYTES;
        let wanted = u64::try_from(PATH_MAX_BYTES - path.len()).unwrap_or(page_rest);
        let chunk_len =
            usize::try_from(page_rest.min(wanted)).map_err(|_| ::linux_process::EFAULT)?;
        let chunk = page.get_mut(..chunk_len).ok_or(::linux_process::EFAULT)?;
        memory::copy_from_guest(cursor, chunk)?;
        if let Some(end) = chunk.iter().position(|byte| *byte == 0) {
            path.extend_from_slice(chunk.get(..end).unwrap_or_default());

            return Ok(path);
        }
        path.extend_from_slice(chunk);
        cursor = cursor.saturating_add(page_rest.min(wanted));
    }

    Err(ENAMETOOLONG)
}
