#![no_std]
#![no_main]

extern crate alloc;

use alloc::vec;

use filesystem_abi::{AccessMode, FileSystemError, OpenFlags};
use filesystem_client::{Failure, FileSystem, FileSystemEnvironment, OpenNode};
use kernel_objects::{Port, Session};
use runtime::ExitCode;

mod filesystem_reader_protocol;

use filesystem_reader_protocol::{BLOCK_BYTES, FAILED_EXIT_CODE, FILE, HOT_BLOCKS, MARKER};

const HOT_PASSES: usize = 32;

#[program_entry::process]
fn run(view: Port) -> ExitCode {
    let mut filesystem = FileSystem::new(Session::from_handle(view));
    let mixed = read_while_marked(&mut filesystem).unwrap_or(FAILED_EXIT_CODE);

    ExitCode::from(mixed)
}

fn read_while_marked(filesystem: &mut FileSystem<FileSystemEnvironment>) -> Result<u32, Failure> {
    let mut node = filesystem.open(FILE, AccessMode::Read, OpenFlags::NONE)?;
    drop(filesystem.open(MARKER, AccessMode::ReadWrite, OpenFlags::CREATE)?);
    // Одна прямая попытка копирует весь буфер, и каждый блок в нём читается одним снимком узла.
    let mut buffer = vec![0; HOT_BLOCKS * BLOCK_BYTES];
    let mut mixed = 0u32;
    loop {
        for _ in 0..HOT_PASSES {
            node.seek(0);
            mixed = mixed.saturating_add(read_mixed(&mut node, &mut buffer)?.1);
        }
        node.seek(0);
        loop {
            let (count, found) = read_mixed(&mut node, &mut buffer)?;
            mixed = mixed.saturating_add(found);
            if count < buffer.len() {
                break;
            }
        }
        match filesystem.metadata(MARKER) {
            Ok(_) => {}
            Err(Failure::FileSystem(FileSystemError::NotFound)) => return Ok(mixed),
            Err(failure) => return Err(failure),
        }
    }
}

fn read_mixed(
    node: &mut OpenNode<FileSystemEnvironment>,
    buffer: &mut [u8],
) -> Result<(usize, u32), Failure> {
    let count = node.read(buffer)?;
    let mixed = buffer
        .get(..count)
        .unwrap_or_default()
        .chunks(BLOCK_BYTES)
        .filter(|block| block.iter().any(|byte| Some(byte) != block.first()))
        .count();

    Ok((count, u32::try_from(mixed).unwrap_or(u32::MAX)))
}
