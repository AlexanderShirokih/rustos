//! Чтение, запись, `ioctl` и закрытие дескрипторов.

use alloc::vec::Vec;

use ::linux_process::{
    Device, ENOTTY, F_DUPFD, F_DUPFD_CLOEXEC, F_GETFD, F_GETFL, F_SETFD, FD_CLOEXEC,
    IO_VECTORS_MAX, IoVector, dup3_close_on_exec, errno,
};
use linux_personality_abi::{OUTPUT_FRAME_MAX, OutputStream};
use posix::Errno;
use runtime::random;

use crate::{
    descriptors::{self, Open},
    guest::Guest,
    memory,
};

pub(super) fn read(descriptor: u64, address: u64, length: u64) -> Result<u64, u64> {
    let open = descriptors::get(descriptor)?;
    allows(&open, Direction::Read)?;
    let buffer = memory::writable(address, length)?;

    transferred(read_into(&open, buffer)?)
}

pub(super) fn readv(descriptor: u64, vectors: u64, count: u64) -> Result<u64, u64> {
    let open = descriptors::get(descriptor)?;
    allows(&open, Direction::Read)?;
    let vectors = io_vectors(vectors, count)?;
    // Отказ любого буфера отменяет весь вызов до первого чтения.
    checked_total(&vectors, memory::writable)?;

    each_vector(&vectors, |vector| {
        read_into(&open, memory::writable(vector.base, vector.length)?)
    })
}

pub(super) fn write(guest: &Guest, descriptor: u64, address: u64, length: u64) -> Result<u64, u64> {
    let open = descriptors::get(descriptor)?;
    allows(&open, Direction::Write)?;
    let bytes = memory::readable(address, length)?;

    transferred(write_from(guest, &open, bytes)?)
}

pub(super) fn writev(guest: &Guest, descriptor: u64, vectors: u64, count: u64) -> Result<u64, u64> {
    let open = descriptors::get(descriptor)?;
    allows(&open, Direction::Write)?;
    let vectors = io_vectors(vectors, count)?;
    // Отказ любого буфера отменяет весь вызов до первой записи.
    checked_total(&vectors, memory::readable)?;

    each_vector(&vectors, |vector| {
        write_from(guest, &open, memory::readable(vector.base, vector.length)?)
    })
}

pub(super) fn ioctl(descriptor: u64) -> Result<u64, u64> {
    let _ = descriptors::get(descriptor)?;

    Err(ENOTTY)
}

pub(super) fn close(descriptor: u64) -> Result<u64, u64> {
    descriptors::close(descriptor)?;

    Ok(0)
}

pub(super) fn dup3(old: u64, new: u64, flags: u64) -> Result<u64, u64> {
    let close_on_exec = dup3_close_on_exec(flags).map_err(errno)?;
    if old & u64::from(u32::MAX) == new & u64::from(u32::MAX) {
        return Err(errno(Errno::InvalidArgument));
    }

    descriptors::duplicate_onto(old, new, close_on_exec)
}

pub(super) fn fcntl(descriptor: u64, command: u64, argument: u64) -> Result<u64, u64> {
    match command & u64::from(u32::MAX) {
        F_DUPFD => descriptors::duplicate_from(descriptor, argument, false),
        F_DUPFD_CLOEXEC => descriptors::duplicate_from(descriptor, argument, true),
        F_GETFD => Ok(if descriptors::close_on_exec(descriptor)? {
            FD_CLOEXEC
        } else {
            0
        }),
        F_GETFL => Ok(descriptors::get(descriptor)?.status_flags()),
        F_SETFD => {
            descriptors::set_close_on_exec(descriptor, argument & FD_CLOEXEC != 0)?;

            Ok(0)
        }
        _ => {
            let _ = descriptors::get(descriptor)?;

            Err(errno(Errno::InvalidArgument))
        }
    }
}

fn allows(open: &Open, direction: Direction) -> Result<(), u64> {
    let access = open.access();
    let allowed = match direction {
        Direction::Read => access.readable(),
        Direction::Write => access.writable(),
    };

    allowed.then_some(()).ok_or(errno(Errno::BadDescriptor))
}

fn read_into(open: &Open, buffer: &mut [u8]) -> Result<usize, u64> {
    match open {
        Open::Output(_) => Err(errno(Errno::BadDescriptor)),
        Open::File(file) => file.description.lock().read(buffer).map_err(errno),
        Open::Directory(_) => Err(errno(Errno::IsADirectory)),
        Open::Input | Open::Device(Device::Null, _) => Ok(0),
        Open::Device(Device::Zero, _) => {
            buffer.fill(0);

            Ok(buffer.len())
        }
        Open::Device(Device::Random, _) => {
            random::fill_bytes(buffer);

            Ok(buffer.len())
        }
    }
}

fn write_from(guest: &Guest, open: &Open, bytes: &[u8]) -> Result<usize, u64> {
    match open {
        Open::Input => Err(errno(Errno::BadDescriptor)),
        Open::Output(stream) => {
            send(guest, *stream, bytes);

            Ok(bytes.len())
        }
        Open::File(file) => file.description.lock().write(bytes).map_err(errno),
        Open::Directory(_) => Err(errno(Errno::IsADirectory)),
        Open::Device(..) => Ok(bytes.len()),
    }
}

fn each_vector(
    vectors: &[IoVector],
    mut transfer: impl FnMut(IoVector) -> Result<usize, u64>,
) -> Result<u64, u64> {
    let mut total = 0_u64;
    for &vector in vectors {
        let count = match transfer(vector) {
            Ok(count) => transferred(count)?,
            Err(error) if total == 0 => return Err(error),
            // Отказ после переноса части байт возвращает их число, как в Linux.
            Err(_) => break,
        };
        total = total.saturating_add(count);
        if count < vector.length {
            break;
        }
    }

    Ok(total)
}

fn transferred(count: usize) -> Result<u64, u64> {
    u64::try_from(count).map_err(|_| errno(Errno::InvalidArgument))
}

fn io_vectors(address: u64, count: u64) -> Result<Vec<IoVector>, u64> {
    let count = usize::try_from(count)
        .ok()
        .filter(|count| *count <= IO_VECTORS_MAX)
        .ok_or(errno(Errno::InvalidArgument))?;
    let total = count * IoVector::BYTES;
    let mut raw = alloc::vec![0_u8; total];
    // Перенос может писать поверх массива гостя, поэтому элементы копируются до него.
    memory::copy_from_guest(address, &mut raw)?;

    Ok(IoVector::decode_all(&raw).collect())
}

fn checked_total<T>(
    vectors: &[IoVector],
    check: impl Fn(u64, u64) -> Result<T, u64>,
) -> Result<u64, u64> {
    vectors.iter().try_fold(0_u64, |total, vector| {
        check(vector.base, vector.length)?;

        total
            .checked_add(vector.length)
            .filter(|total| i64::try_from(*total).is_ok())
            .ok_or(errno(Errno::InvalidArgument))
    })
}

#[derive(Clone, Copy)]
enum Direction {
    Read,
    Write,
}

fn send(guest: &Guest, stream: OutputStream, bytes: &[u8]) {
    let server = guest.server();
    for frame in bytes.chunks(OUTPUT_FRAME_MAX) {
        // Байты уже приняты вызовом, и отказ доставки гостю не сообщается.
        let _ = server.output(stream, frame).wait();
    }
}
