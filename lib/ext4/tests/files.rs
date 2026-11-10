#![allow(clippy::unwrap_used)]

mod common;

use std::{fs, path::Path};

use common::{
    BLOCKS_COUNT, BLOCKS_COUNT_HI, EXTENT_HEADER_DEPTH, EXTENT_HEADER_ENTRIES, EXTENT_HEADER_MAX,
    FEATURE_INCOMPAT, FIRST_EXTENT_LEN, FIRST_EXTENT_START, FIRST_INDEX_BLOCK, FIRST_INDEX_CHILD,
    FLAG_EXTENTS, INCOMPAT_64BIT, INODE_EXTENT_ROOT, INODE_FLAGS, MemorySource, ROOT, block_size,
    complete, image, inode_offset, lookup, open, read_all, set_u16, set_u32, source_tree, u16_at,
    u32_at,
};
use ext4::{Ext4Error, Volume};

const UNINITIALIZED_LEN: usize = 32768;
const INITIALIZED_LEN_MAX: u16 = 32768;
const EXTENT_MAGIC: u16 = 0xF30A;
const EXTENT_HEADER_SIZE: usize = 12;
const EXTENT_ENTRY_SIZE: usize = 12;
const EXTENT_DEPTH_MAX: u16 = 5;

fn source(path: &str) -> Vec<u8> {
    fs::read(source_tree().join(path)).unwrap()
}

fn extent_root(image: &[u8], path: &str) -> usize {
    let (number, _) = lookup(&open(image.to_vec()), path);

    inode_offset(image, number) + INODE_EXTENT_ROOT
}

fn read_hello(image: Vec<u8>) -> Result<Vec<u8>, Ext4Error> {
    let volume = open(image);
    let (_, hello) = lookup(&volume, "hello.txt");

    let mut bytes = vec![0; 64];
    let len = complete(volume.read(&hello, 0, &mut bytes))?;
    bytes.truncate(len);

    Ok(bytes)
}

fn write_extent_node(image: &mut [u8], at: usize, max: u16, depth: u16, entry: [u32; 3]) {
    set_u16(image, at, EXTENT_MAGIC);
    set_u16(image, at + EXTENT_HEADER_ENTRIES, 1);
    set_u16(image, at + EXTENT_HEADER_MAX, max);
    set_u16(image, at + EXTENT_HEADER_DEPTH, depth);

    for (index, word) in entry.into_iter().enumerate() {
        set_u32(image, at + EXTENT_HEADER_SIZE + 4 * index, word);
    }
}

fn tree_files(dir: &Path, prefix: &str, files: &mut Vec<String>) {
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let path = format!("{prefix}{}", entry.file_name().to_str().unwrap());
        let kind = entry.file_type().unwrap();
        if kind.is_symlink() {
            continue;
        }
        if kind.is_dir() {
            tree_files(&entry.path(), &format!("{path}/"), files);
        } else {
            files.push(path);
        }
    }
}

#[test]
fn a_sparse_file_reads_like_its_source() {
    let image = image("default.img");
    let volume = open(image.clone());
    let (number, sparse) = lookup(&volume, "sparse");
    let root = inode_offset(&image, number) + INODE_EXTENT_ROOT;
    assert_eq!(u16_at(&image, root + EXTENT_HEADER_DEPTH), 1);

    let expected = source("sparse");
    assert_eq!(read_all(&volume, &sparse), expected);

    let mut part = vec![0; 10_000];
    assert_eq!(
        complete(volume.read(&sparse, 100, &mut part)).unwrap(),
        part.len()
    );
    assert_eq!(part, expected[100..10_100]);
}

#[test]
fn an_uninitialized_extent_reads_as_zeros() {
    let mut image = image("default.img");
    let (number, _) = lookup(&open(image.clone()), "sparse");
    let root = inode_offset(&image, number) + INODE_EXTENT_ROOT;
    let leaf = u32_at(&image, root + FIRST_INDEX_CHILD) as usize * block_size(&image);
    let len = u16_at(&image, leaf + FIRST_EXTENT_LEN);
    set_u16(
        &mut image,
        leaf + FIRST_EXTENT_LEN,
        u16::try_from(len + UNINITIALIZED_LEN).unwrap(),
    );

    let mut expected = source("sparse");
    let block_size = block_size(&image);
    expected[..len * block_size].fill(0);

    let volume = open(image);
    let (_, sparse) = lookup(&volume, "sparse");
    assert_eq!(read_all(&volume, &sparse), expected);
}

#[test]
fn a_damaged_extent_header_is_corrupted() {
    let mut image = image("default.img");
    let (number, _) = lookup(&open(image.clone()), "hello.txt");
    let root = inode_offset(&image, number) + INODE_EXTENT_ROOT;
    set_u16(&mut image, root, 0);

    let volume = open(image);
    let (_, hello) = lookup(&volume, "hello.txt");
    assert_eq!(
        complete(volume.read(&hello, 0, &mut [0; 16])).err(),
        Some(Ext4Error::Corrupted)
    );
}

#[test]
fn an_inode_without_extents_is_unsupported_and_the_rest_stays_readable() {
    let mut image = image("default.img");
    let (number, _) = lookup(&open(image.clone()), "hello.txt");
    let flags = inode_offset(&image, number) + INODE_FLAGS;
    let without_extents = u32_at(&image, flags) & !FLAG_EXTENTS;
    set_u32(&mut image, flags, without_extents);

    let volume = open(image);
    let (_, hello) = lookup(&volume, "hello.txt");
    assert_eq!(
        complete(volume.read(&hello, 0, &mut [0; 16])).err(),
        Some(Ext4Error::Unsupported)
    );

    let (_, sparse) = lookup(&volume, "sparse");
    assert_eq!(read_all(&volume, &sparse), source("sparse"));
}

#[test]
fn a_read_from_the_file_size_and_past_it_returns_nothing() {
    let volume = open(image("default.img"));
    let (_, hello) = lookup(&volume, "hello.txt");
    let size = hello.size();
    let mut out = [0; 64];

    assert_eq!(complete(volume.read(&hello, size, &mut out)).unwrap(), 0);
    assert_eq!(
        complete(volume.read(&hello, size + 4096, &mut out)).unwrap(),
        0
    );
    assert_eq!(
        complete(volume.read(&hello, size - 3, &mut out)).unwrap(),
        3
    );
    assert_eq!(&out[..3], b"t4\n");
}

#[test]
fn reading_a_directory_is_refused() {
    let volume = open(image("default.img"));
    let root = complete(volume.inode(ROOT)).unwrap();

    assert_eq!(
        complete(volume.read(&root, 0, &mut [0; 16])).err(),
        Some(Ext4Error::IsADirectory)
    );
}

#[test]
fn every_file_of_the_volume_without_64bit_matches_the_tree() {
    let image = image("small.img");
    assert_eq!(u32_at(&image, FEATURE_INCOMPAT) & INCOMPAT_64BIT, 0);
    assert_eq!(block_size(&image), 1024);
    let volume = open(image);

    let mut files = Vec::new();
    tree_files(&source_tree(), "", &mut files);
    assert!(files.contains(&"sparse".to_string()));

    for path in files {
        let (_, file) = lookup(&volume, &path);
        assert_eq!(read_all(&volume, &file), source(&path), "{path}");
    }
}

#[test]
fn reads_across_whole_blocks_from_any_offset_match_the_source() {
    let expected = source("contiguous");
    for name in ["default.img", "small.img"] {
        let image = image(name);
        let root = extent_root(&image, "contiguous");
        assert_eq!(u16_at(&image, root + EXTENT_HEADER_DEPTH), 0, "{name}");
        assert_eq!(u16_at(&image, root + EXTENT_HEADER_ENTRIES), 1, "{name}");

        let volume = open(image);
        let (_, file) = lookup(&volume, "contiguous");

        for (offset, len) in [
            (0, expected.len()),
            (100, 10_000),
            (0, 5000),
            (4096, 4103),
            (5000, 3),
        ] {
            let mut part = vec![0; len];
            assert_eq!(
                complete(volume.read(&file, offset as u64, &mut part)).unwrap(),
                len,
                "{name} {offset}"
            );
            assert_eq!(part, expected[offset..offset + len], "{name} {offset}");
        }
    }
}

#[test]
fn an_aligned_read_of_whole_blocks_is_one_source_request() {
    let memory = MemorySource::new(image("default.img"), 512);
    let reads = memory.reads();
    let volume = complete(Volume::open(memory)).unwrap();
    let (_, file) = lookup(&volume, "contiguous");

    let mut blocks = vec![0; 3 * 4096];
    let before = reads.get();
    complete(volume.read(&file, 0, &mut blocks)).unwrap();

    assert_eq!(reads.get() - before, 1);
    assert_eq!(blocks, source("contiguous")[..blocks.len()]);
}

#[test]
fn an_extent_ending_at_the_last_block_of_the_volume_is_read() {
    let mut image = image("default.img");
    let root = extent_root(&image, "hello.txt");
    assert_eq!(u16_at(&image, root + FIRST_EXTENT_LEN), 1);
    let last = u32_at(&image, BLOCKS_COUNT) - 1;
    set_u32(&mut image, root + FIRST_EXTENT_START, last);
    let start = last as usize * block_size(&image);
    let expected = image[start..start + 12].to_vec();

    assert_eq!(read_hello(image).unwrap(), expected);
}

#[test]
fn an_initialized_extent_of_32768_blocks_past_the_volume_end_is_corrupted() {
    let mut image = image("default.img");
    let root = extent_root(&image, "hello.txt");
    set_u16(&mut image, root + FIRST_EXTENT_LEN, INITIALIZED_LEN_MAX);

    assert_eq!(read_hello(image).err(), Some(Ext4Error::Corrupted));
}

#[test]
fn blocks_before_the_first_subtree_of_an_index_are_a_hole() {
    let mut image = image("default.img");
    let root = extent_root(&image, "sparse");
    assert_eq!(u16_at(&image, root + EXTENT_HEADER_DEPTH), 1);
    set_u32(&mut image, root + FIRST_INDEX_BLOCK, 3);
    let block_size = block_size(&image);

    let volume = open(image);
    let (_, sparse) = lookup(&volume, "sparse");
    let mut part = vec![0xFF; 3 * block_size];
    assert_eq!(
        complete(volume.read(&sparse, block_size as u64, &mut part)).unwrap(),
        part.len()
    );

    let mut expected = vec![0; 2 * block_size];
    expected.extend_from_slice(&source("sparse")[3 * block_size..4 * block_size]);
    assert_eq!(part, expected);
}

#[test]
fn an_extent_header_outside_its_node_is_corrupted() {
    let image = image("default.img");
    let root = extent_root(&image, "hello.txt");

    for fields in [
        [(EXTENT_HEADER_ENTRIES, 2), (EXTENT_HEADER_MAX, 1)],
        [(EXTENT_HEADER_ENTRIES, 1), (EXTENT_HEADER_MAX, 5)],
        [(EXTENT_HEADER_ENTRIES, 1), (EXTENT_HEADER_DEPTH, 6)],
    ] {
        let mut image = image.clone();
        for (field, value) in fields {
            set_u16(&mut image, root + field, value);
        }

        assert_eq!(
            read_hello(image).err(),
            Some(Ext4Error::Corrupted),
            "{fields:?}"
        );
    }
}

#[test]
fn a_full_extent_node_is_read() {
    let mut image = image("default.img");
    let root = extent_root(&image, "hello.txt");
    set_u16(&mut image, root + EXTENT_HEADER_MAX, 1);

    assert_eq!(read_hello(image).unwrap(), source("hello.txt"));
}

#[test]
fn an_extent_tree_of_the_greatest_depth_is_read() {
    let mut image = image("default.img");
    let root = extent_root(&image, "hello.txt");
    assert_eq!(u16_at(&image, root + EXTENT_HEADER_DEPTH), 0);
    let first_entry = root + EXTENT_HEADER_SIZE;
    let leaf = [0, 4, 8].map(|word| u32_at(&image, first_entry + word));

    let block_size = block_size(&image);
    let root_max = u16::try_from(u16_at(&image, root + EXTENT_HEADER_MAX)).unwrap();
    let node_max = u16::try_from((block_size - EXTENT_HEADER_SIZE) / EXTENT_ENTRY_SIZE).unwrap();

    // Узлы глубины от 4 до 0 занимают последние блоки тома подряд.
    let first = u32_at(&image, BLOCKS_COUNT) - u32::from(EXTENT_DEPTH_MAX);
    write_extent_node(&mut image, root, root_max, EXTENT_DEPTH_MAX, [0, first, 0]);
    for depth in (0..EXTENT_DEPTH_MAX).rev() {
        let node = first + u32::from(EXTENT_DEPTH_MAX - 1 - depth);
        let entry = if depth == 0 { leaf } else { [0, node + 1, 0] };
        write_extent_node(
            &mut image,
            node as usize * block_size,
            node_max,
            depth,
            entry,
        );
    }

    assert_eq!(read_hello(image).unwrap(), source("hello.txt"));
}

#[test]
fn a_child_node_of_another_depth_is_corrupted() {
    let mut image = image("default.img");
    let root = extent_root(&image, "sparse");
    assert_eq!(u16_at(&image, root + EXTENT_HEADER_DEPTH), 1);
    let leaf = u32_at(&image, root + FIRST_INDEX_CHILD) as usize * block_size(&image);
    set_u16(&mut image, leaf + EXTENT_HEADER_DEPTH, 1);

    let volume = open(image);
    let (_, sparse) = lookup(&volume, "sparse");
    assert_eq!(
        complete(volume.read(&sparse, 0, &mut [0; 16])).err(),
        Some(Ext4Error::Corrupted)
    );
}

#[test]
fn a_volume_without_64bit_ignores_the_high_half_of_the_block_count() {
    let mut image = image("small.img");
    assert_eq!(u32_at(&image, FEATURE_INCOMPAT) & INCOMPAT_64BIT, 0);
    let root = extent_root(&image, "hello.txt");
    let blocks = u32_at(&image, BLOCKS_COUNT);
    set_u32(&mut image, BLOCKS_COUNT_HI, 1);
    set_u32(&mut image, root + FIRST_EXTENT_START, blocks);

    assert_eq!(read_hello(image).err(), Some(Ext4Error::Corrupted));
}
