#![allow(clippy::unwrap_used)]

mod common;

use core::ops::ControlFlow;
use std::{collections::BTreeSet, fs};

use common::{
    EXTENT_HEADER_DEPTH, FIRST_EXTENT_START, FLAG_EXTENTS, FLAG_INDEX, INODE_EXTENT_ROOT,
    INODE_FLAGS, INODE_SIZE_LO, MemorySource, ROOT, block_size, complete, image, inode_offset,
    lookup, open, set_u16, set_u32, source_tree, u16_at, u32_at,
};
use ext4::{Ext4Error, Inode, Kind, Volume};

fn listing(volume: &Volume<MemorySource>, directory: &Inode, from: u64) -> Vec<(Vec<u8>, u64)> {
    let mut entries = Vec::new();

    complete(volume.entries(directory, from, |entry| {
        entries.push((entry.name().to_vec(), entry.next()));

        ControlFlow::Continue(())
    }))
    .unwrap();

    entries
}

fn root_block(image: &[u8]) -> usize {
    let root = inode_offset(image, ROOT) + INODE_EXTENT_ROOT;
    assert_eq!(u16_at(image, root + EXTENT_HEADER_DEPTH), 0);

    u32_at(image, root + FIRST_EXTENT_START) as usize * block_size(image)
}

fn first_root_entry(image: Vec<u8>) -> Result<Vec<u8>, Ext4Error> {
    let volume = open(image);
    let root = complete(volume.inode(ROOT))?;

    let mut name = Vec::new();
    complete(volume.entries(&root, 0, |entry| {
        name = entry.name().to_vec();

        ControlFlow::Break(())
    }))?;

    Ok(name)
}

#[test]
fn every_name_of_an_indexed_directory_is_found_and_listed_once() {
    let image = image("default.img");
    let volume = open(image.clone());
    let (number, large) = lookup(&volume, "large");
    let flags = u32_at(&image, inode_offset(&image, number) + INODE_FLAGS);
    assert_ne!(flags & FLAG_INDEX, 0, "e2fsck -D indexes the directory");

    let expected: BTreeSet<Vec<u8>> = fs::read_dir(source_tree().join("large"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_encoded_bytes())
        .collect();
    let mut listed: Vec<Vec<u8>> = listing(&volume, &large, 0)
        .into_iter()
        .map(|(name, _)| name)
        .filter(|name| name != b"." && name != b"..")
        .collect();

    assert_eq!(listed.len(), expected.len());
    listed.sort();
    assert!(listed.into_iter().eq(expected.iter().cloned()));

    for name in &expected {
        let found = complete(volume.find(&large, name)).unwrap().unwrap();
        assert_eq!(complete(volume.inode(found)).unwrap().kind(), Kind::File);
    }

    assert_eq!(complete(volume.find(&large, b"absent")).unwrap(), None);
}

#[test]
fn listing_resumes_with_the_entry_after_the_returned_position() {
    let volume = open(image("default.img"));
    let (_, large) = lookup(&volume, "large");
    let all = listing(&volume, &large, 0);

    let mut seen = 0;
    let mut position = 0;
    complete(volume.entries(&large, 0, |entry| {
        seen += 1;
        position = entry.next();
        if seen == 3 {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    }))
    .unwrap();

    let resumed = listing(&volume, &large, position);
    assert_eq!(resumed[0], all[3]);
    assert_eq!(resumed.len(), all.len() - 3);
}

#[test]
fn a_record_length_past_its_block_is_corrupted() {
    let mut image = image("default.img");
    let block_size = block_size(&image);
    let block = root_block(&image);
    set_u16(
        &mut image,
        block + 4,
        u16::try_from(block_size + 4).unwrap(),
    );

    let volume = open(image);
    let root = complete(volume.inode(ROOT)).unwrap();
    assert_eq!(
        complete(volume.find(&root, b"hello.txt")).err(),
        Some(Ext4Error::Corrupted)
    );
}

#[test]
fn a_file_is_not_a_directory() {
    let volume = open(image("default.img"));
    let (_, hello) = lookup(&volume, "hello.txt");

    assert_eq!(
        complete(volume.find(&hello, b"name")).err(),
        Some(Ext4Error::NotADirectory)
    );
}

#[test]
fn a_record_length_not_aligned_to_four_bytes_is_corrupted() {
    let mut image = image("default.img");
    let block = root_block(&image);
    assert_eq!(u16_at(&image, block + 4), 12);
    set_u16(&mut image, block + 4, 14);

    assert_eq!(first_root_entry(image).err(), Some(Ext4Error::Corrupted));
}

#[test]
fn a_name_that_fills_its_record_is_read_whole() {
    let mut image = image("default.img");
    let block = root_block(&image);
    assert_eq!(u16_at(&image, block + 4), 12);
    image[block + 6] = 4;

    assert_eq!(first_root_entry(image).unwrap(), b".\0\0\0");
}

#[test]
fn a_directory_size_inside_its_last_block_is_corrupted() {
    let mut image = image("default.img");
    let (number, large) = lookup(&open(image.clone()), "large");
    let block_size = block_size(&image) as u64;
    assert!(large.size() >= 2 * block_size);
    let size = u32::try_from(large.size() - block_size + 100).unwrap();
    let field = inode_offset(&image, number) + INODE_SIZE_LO;
    set_u32(&mut image, field, size);

    let volume = open(image);
    let (_, large) = lookup(&volume, "large");
    assert_eq!(
        complete(volume.entries(&large, 0, |_| ControlFlow::Continue(()))).err(),
        Some(Ext4Error::Corrupted)
    );
}

#[test]
fn an_entry_carries_the_kind_of_its_node() {
    let volume = open(image("default.img"));
    let root = complete(volume.inode(ROOT)).unwrap();
    let mut kinds = Vec::new();

    complete(volume.entries(&root, 0, |entry| {
        kinds.push((entry.name().to_vec(), entry.kind()));

        ControlFlow::Continue(())
    }))
    .unwrap();

    for (name, kind) in [
        (&b"."[..], Kind::Directory),
        (b"large", Kind::Directory),
        (b"hello.txt", Kind::File),
    ] {
        assert!(kinds.contains(&(name.to_vec(), kind)), "{kinds:?}");
    }
}

#[test]
fn the_dot_entry_names_the_directory_itself() {
    let volume = open(image("default.img"));
    let root = complete(volume.inode(ROOT)).unwrap();

    assert_eq!(complete(volume.find(&root, b".")).unwrap(), Some(ROOT));
}

#[test]
fn a_directory_without_extents_is_unsupported_before_its_size_is_checked() {
    let mut image = image("default.img");
    let inode = inode_offset(&image, ROOT);
    let flags = u32_at(&image, inode + INODE_FLAGS) & !FLAG_EXTENTS;
    set_u32(&mut image, inode + INODE_FLAGS, flags);
    set_u32(&mut image, inode + INODE_SIZE_LO, 100);

    let volume = open(image);
    let root = complete(volume.inode(ROOT)).unwrap();
    assert_eq!(
        complete(volume.entries(&root, 0, |_| ControlFlow::Continue(()))).err(),
        Some(Ext4Error::Unsupported)
    );
}
