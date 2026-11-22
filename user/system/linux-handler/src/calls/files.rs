//! Открытие по пути, позиция и метаданные. Путь гостя относительно `AT_FDCWD` разбирается от
//! корня пространства имён, пути `/dev/null`, `/dev/zero` и `/dev/urandom` открывают узлы
//! обработчика без обращения к файловой системе.

use alloc::{string::String, sync::Arc, vec::Vec};

use ::linux_process::{
    AT_EMPTY_PATH, AT_REMOVEDIR, AT_SYMLINK_NOFOLLOW, Device, ENAMETOOLONG, ERANGE, NodeClass,
    Opening, Stat, errno, is_current_directory, open_options, whence,
};
use filesystem_abi::{AccessMode, NodeInfo, NodeKind, OpenFlags, Path};
use posix::{Creation, Description, Errno, Whence};

use crate::{
    descriptors::{self, File, Open, Status},
    directory::Directory,
    filesystem,
    guest::Guest,
    memory,
};

const PATH_MAX_BYTES: usize = 4096;

const ROOT_DIRECTORY: &[u8] = b"/\0";

#[inline(never)]
pub(super) fn openat(guest: &Guest, dirfd: u64, address: u64, flags: u64) -> Result<u64, u64> {
    let opening = open_options(flags).map_err(errno)?;
    let path = absolute_path(dirfd, address)?;
    let open = match Device::of_path(path.as_bytes()) {
        Some(device) => open_device(device, opening)?,
        None => open_file(guest, &path, opening)?,
    };

    descriptors::insert(open, opening.close_on_exec)
}

#[inline(never)]
pub(super) fn getdents64(descriptor: u64, address: u64, length: u64) -> Result<u64, u64> {
    let Open::Directory(directory) = descriptors::get(descriptor)? else {
        return Err(errno(Errno::NotADirectory));
    };
    let buffer = memory::writable(address, length)?;

    u64::try_from(directory.read_entries(buffer).map_err(errno)?)
        .map_err(|_| errno(Errno::InvalidArgument))
}

pub(super) fn getcwd(address: u64, length: u64) -> Result<u64, u64> {
    if length < ROOT_DIRECTORY.len() as u64 {
        return Err(ERANGE);
    }
    memory::write_bytes(address, ROOT_DIRECTORY)?;

    Ok(ROOT_DIRECTORY.len() as u64)
}

pub(super) fn mkdirat(guest: &Guest, dirfd: u64, address: u64) -> Result<u64, u64> {
    let path = absolute_path(dirfd, address)?;
    let flags = OpenFlags::CREATE | OpenFlags::EXCLUSIVE | OpenFlags::DIRECTORY;
    filesystem::with_root(guest, |root| {
        root.open(parsed(&path)?, AccessMode::Read, flags).map(drop)
    })
    .map_err(errno)?;

    Ok(0)
}

pub(super) fn unlinkat(guest: &Guest, dirfd: u64, address: u64, flags: u64) -> Result<u64, u64> {
    let flags = flags & u64::from(u32::MAX);
    if flags & !AT_REMOVEDIR != 0 {
        return Err(errno(Errno::InvalidArgument));
    }
    let path = absolute_path(dirfd, address)?;
    filesystem::with_root(guest, |root| {
        let path = parsed(&path)?;
        if flags & AT_REMOVEDIR != 0 {
            root.remove_directory(path)
        } else {
            root.remove_file(path)
        }
    })
    .map_err(errno)?;

    Ok(0)
}

pub(super) fn lseek(descriptor: u64, offset: u64, from: u64) -> Result<u64, u64> {
    let open = descriptors::get(descriptor)?;
    match open {
        Open::Input | Open::Output(_) => Err(errno(Errno::IllegalSeek)),
        Open::Device(..) => Ok(0),
        Open::Directory(directory) => seek_directory(&directory, offset, from),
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

fn seek_directory(directory: &Directory, offset: u64, from: u64) -> Result<u64, u64> {
    let invalid = errno(Errno::InvalidArgument);
    match (whence(from).map_err(errno)?, offset.cast_signed()) {
        (Whence::Start, skip) if skip >= 0 => {
            directory.seek(skip.cast_unsigned()).map_err(errno)?;

            Ok(skip.cast_unsigned())
        }
        (Whence::Current, 0) => Ok(directory.position()),
        _ => Err(invalid),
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

    Ok(Open::Device(device, Status::of(opening.options)))
}

fn open_file(guest: &Guest, path: &str, opening: Opening) -> Result<Open, u64> {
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

    if node.kind().is_directory() {
        let listing = node.entries().map_err(Errno::from).map_err(errno)?;

        return Ok(Open::Directory(Arc::new(Directory::new(
            listing,
            Status::of(options),
        ))));
    }

    Ok(Open::File(Arc::new(File {
        description: runtime::Mutex::new(Description::new(node, options.append)),
        access: options.access,
    })))
}

fn stat_of(open: &Open) -> Result<Stat, u64> {
    match open {
        Open::Input | Open::Output(_) => Ok(Stat::new(NodeClass::Character { device: 0 }, 0, 0, 0)),
        Open::Device(device, _) => Ok(device_stat(*device)),
        Open::Directory(directory) => directory.metadata().map(node_stat).map_err(errno),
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
    let (path, terminated) = memory::read_c_string(address, PATH_MAX_BYTES)?;

    terminated.then_some(path).ok_or(ENAMETOOLONG)
}
