//! Чтение, запись, `ioctl` и закрытие дескрипторов.

use ::linux_process::{ENOTTY, IO_VECTORS_MAX, IoVector, errno};
use linux_personality_abi::{OUTPUT_FRAME_MAX, OutputStream};
use posix::Errno;

use crate::{
    descriptors::{self, Open},
    guest::Guest,
    memory,
};

pub(super) fn read(descriptor: u64, address: u64, length: u64) -> Result<u64, u64> {
    input(descriptor)?;
    memory::writable(address, length)?;

    Ok(0)
}

pub(super) fn readv(descriptor: u64, vectors: u64, count: u64) -> Result<u64, u64> {
    input(descriptor)?;
    for vector in IoVector::decode_all(io_vectors(vectors, count)?) {
        memory::writable(vector.base, vector.length)?;
    }

    Ok(0)
}

pub(super) fn write(guest: &Guest, descriptor: u64, address: u64, length: u64) -> Result<u64, u64> {
    let stream = output(descriptor)?;
    let bytes = memory::readable(address, length)?;
    send(guest, stream, bytes);

    Ok(length)
}

pub(super) fn writev(guest: &Guest, descriptor: u64, vectors: u64, count: u64) -> Result<u64, u64> {
    let stream = output(descriptor)?;
    let vectors = io_vectors(vectors, count)?;
    // Отказ любого буфера отменяет весь вызов до отправки первого.
    let total = readable_total(vectors)?;
    for vector in IoVector::decode_all(vectors) {
        send(guest, stream, memory::readable(vector.base, vector.length)?);
    }

    Ok(total)
}

pub(super) fn ioctl(descriptor: u64) -> Result<u64, u64> {
    descriptors::get(descriptor)?;

    Err(ENOTTY)
}

pub(super) fn close(descriptor: u64) -> Result<u64, u64> {
    descriptors::close(descriptor)?;

    Ok(0)
}

fn input(descriptor: u64) -> Result<(), u64> {
    match descriptors::get(descriptor)? {
        Open::Input => Ok(()),
        Open::Output(_) => Err(errno(Errno::BadDescriptor)),
    }
}

fn output(descriptor: u64) -> Result<OutputStream, u64> {
    match descriptors::get(descriptor)? {
        Open::Output(stream) => Ok(stream),
        Open::Input => Err(errno(Errno::BadDescriptor)),
    }
}

fn io_vectors(address: u64, count: u64) -> Result<&'static [u8], u64> {
    let count = usize::try_from(count)
        .ok()
        .filter(|count| *count <= IO_VECTORS_MAX)
        .ok_or(errno(Errno::InvalidArgument))?;
    let length =
        u64::try_from(count * IoVector::BYTES).map_err(|_| errno(Errno::InvalidArgument))?;

    memory::readable(address, length)
}

fn readable_total(vectors: &[u8]) -> Result<u64, u64> {
    IoVector::decode_all(vectors).try_fold(0_u64, |total, vector| {
        memory::readable(vector.base, vector.length)?;

        total
            .checked_add(vector.length)
            .filter(|total| i64::try_from(*total).is_ok())
            .ok_or(errno(Errno::InvalidArgument))
    })
}

fn send(guest: &Guest, stream: OutputStream, bytes: &[u8]) {
    let server = guest.server();
    for frame in bytes.chunks(OUTPUT_FRAME_MAX) {
        // Байты уже приняты вызовом, и отказ доставки гостю не сообщается.
        let _ = server.output(stream, frame).wait();
    }
}
