#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use common::{
    BLOCKS_COUNT, BLOCKS_COUNT_HI, BLOCKS_PER_GROUP, DESCRIPTOR_INODE_TABLE_HI,
    DESCRIPTOR_INODE_TABLE_LO, DESCRIPTOR_SIZE, FEATURE_INCOMPAT, FIRST_DATA_BLOCK,
    INCOMPAT_FILETYPE, INCOMPAT_INLINE_DATA, INCOMPAT_RECOVER, INODE_SIZE, INODE_SIZE_LO,
    INODES_COUNT, INODES_PER_GROUP, LOG_BLOCK_SIZE, MemorySource, REVISION, ROOT, block_size,
    complete, descriptor_offset, image, inode_offset, open, set_u16, set_u32, u16_at, u32_at,
};
use ext4::{Ext4Error, Kind, Volume};

#[derive(Debug, Clone, Copy)]
enum Field {
    U16(usize, u16),
    U32(usize, u32),
}

fn edited(name: &str, fields: &[Field]) -> Vec<u8> {
    let mut image = image(name);

    for field in fields {
        match *field {
            Field::U16(offset, value) => set_u16(&mut image, offset, value),
            Field::U32(offset, value) => set_u32(&mut image, offset, value),
        }
    }

    image
}

fn open_error(image: Vec<u8>, block_size: u32) -> Ext4Error {
    complete(Volume::open(MemorySource::new(image, block_size)))
        .err()
        .expect("the volume is refused")
}

fn with_incompat(feature: u32) -> Vec<u8> {
    let mut image = image("default.img");
    let incompat = u32_at(&image, FEATURE_INCOMPAT);
    set_u32(&mut image, FEATURE_INCOMPAT, incompat | feature);

    image
}

#[test]
fn an_unreplayed_journal_is_refused() {
    assert_eq!(
        open_error(with_incompat(INCOMPAT_RECOVER), 512),
        Ext4Error::NeedsRecovery
    );
}

#[test]
fn an_incompat_feature_outside_the_set_is_unsupported() {
    assert_eq!(
        open_error(with_incompat(INCOMPAT_INLINE_DATA), 512),
        Ext4Error::Unsupported
    );
}

#[test]
fn a_source_of_zeros_is_not_ext4() {
    assert_eq!(open_error(vec![0; 64 * 1024], 512), Ext4Error::NotExt4);
}

#[test]
fn a_source_block_larger_than_the_volume_block_is_unsupported() {
    assert_eq!(open_error(image("small.img"), 4096), Ext4Error::Unsupported);
}

#[test]
fn a_volume_block_of_64_kib_is_unsupported() {
    let mut image = image("default.img");
    set_u32(&mut image, LOG_BLOCK_SIZE, 6);

    assert_eq!(open_error(image, 512), Ext4Error::Unsupported);
}

#[test]
fn the_root_inode_is_a_directory() {
    let volume = open(image("default.img"));

    assert_eq!(
        complete(volume.inode(ROOT)).unwrap().kind(),
        Kind::Directory
    );
}

#[test]
fn an_inode_number_past_the_count_is_corrupted() {
    let image = image("default.img");
    let count = u32_at(&image, INODES_COUNT);
    let volume = open(image);

    assert!(complete(volume.inode(count)).is_ok());
    assert_eq!(
        complete(volume.inode(count + 1)).err(),
        Some(Ext4Error::Corrupted)
    );
    assert_eq!(complete(volume.inode(0)).err(), Some(Ext4Error::Corrupted));
}

#[test]
fn a_source_block_outside_512_to_4096_or_not_a_power_of_two_is_unsupported() {
    for block_size in [256, 768, 8192] {
        assert_eq!(
            open_error(image("default.img"), block_size),
            Ext4Error::Unsupported,
            "{block_size}"
        );
    }
}

#[test]
fn a_source_block_as_large_as_the_volume_block_opens() {
    let source = MemorySource::new(image("default.img"), 4096);
    let volume = complete(Volume::open(source)).expect("the volume opens");

    assert_eq!(
        complete(volume.inode(ROOT)).unwrap().kind(),
        Kind::Directory
    );
}

#[test]
fn a_volume_without_filetype_is_unsupported() {
    let incompat = u32_at(&image("default.img"), FEATURE_INCOMPAT) & !INCOMPAT_FILETYPE;
    let image = edited("default.img", &[Field::U32(FEATURE_INCOMPAT, incompat)]);

    assert_eq!(open_error(image, 512), Ext4Error::Unsupported);
}

#[test]
fn a_geometry_outside_the_format_is_corrupted() {
    let blocks = u32_at(&image("default.img"), BLOCKS_COUNT);

    for fields in [
        &[Field::U16(DESCRIPTOR_SIZE, 32)][..],
        &[Field::U16(DESCRIPTOR_SIZE, 96)],
        &[Field::U16(DESCRIPTOR_SIZE, 2048)],
        &[Field::U32(BLOCKS_PER_GROUP, 0)],
        &[Field::U32(INODES_PER_GROUP, 0)],
        &[
            Field::U32(FIRST_DATA_BLOCK, blocks),
            Field::U32(INODES_COUNT, 0),
        ],
        &[Field::U16(INODE_SIZE, 64)],
        &[Field::U16(INODE_SIZE, 384)],
        &[Field::U16(INODE_SIZE, 8192)],
    ] {
        assert_eq!(
            open_error(edited("default.img", fields), 512),
            Ext4Error::Corrupted,
            "{fields:?}"
        );
    }
}

#[test]
fn the_limits_of_a_valid_geometry_open() {
    for fields in [
        &[Field::U16(INODE_SIZE, 128)][..],
        &[Field::U16(INODE_SIZE, 4096)],
        &[Field::U16(DESCRIPTOR_SIZE, 1024)],
        &[Field::U32(BLOCKS_PER_GROUP, 1)],
        &[Field::U32(INODES_PER_GROUP, 1), Field::U32(INODES_COUNT, 1)],
        &[Field::U32(REVISION, 0), Field::U16(INODE_SIZE, 100)],
    ] {
        let source = MemorySource::new(edited("default.img", fields), 512);
        assert!(complete(Volume::open(source)).is_ok(), "{fields:?}");
    }
}

#[test]
fn more_inodes_than_the_groups_hold_is_corrupted() {
    let image = image("small.img");
    let first_data_block = u32_at(&image, FIRST_DATA_BLOCK);
    assert_eq!(
        first_data_block, 1,
        "a volume of 1 KiB blocks starts at block 1"
    );

    let groups = (u32_at(&image, BLOCKS_COUNT) - first_data_block)
        .div_ceil(u32_at(&image, BLOCKS_PER_GROUP));
    let inodes = groups * u32_at(&image, INODES_PER_GROUP) + 1;
    let image = edited("small.img", &[Field::U32(INODES_COUNT, inodes)]);

    assert_eq!(open_error(image, 512), Ext4Error::Corrupted);
}

#[test]
fn an_inode_table_outside_the_volume_is_corrupted() {
    let image = image("default.img");
    let blocks = u32_at(&image, BLOCKS_COUNT);
    let descriptor = descriptor_offset(&image, 0);

    for field in [
        Field::U32(descriptor + DESCRIPTOR_INODE_TABLE_LO, 0),
        Field::U32(descriptor + DESCRIPTOR_INODE_TABLE_HI, 1),
        Field::U32(descriptor + DESCRIPTOR_INODE_TABLE_LO, blocks - 1),
    ] {
        let volume = open(edited("default.img", &[field]));
        assert_eq!(
            complete(volume.inode(ROOT)).err(),
            Some(Ext4Error::Corrupted),
            "{field:?}"
        );
    }
}

#[test]
fn an_inode_table_ending_at_the_last_block_is_read() {
    let image = image("default.img");
    let table_blocks = u32_at(&image, INODES_PER_GROUP)
        * u32::try_from(u16_at(&image, INODE_SIZE)).unwrap()
        / u32::try_from(block_size(&image)).unwrap();
    let table = u32_at(&image, BLOCKS_COUNT) - table_blocks;
    let descriptor = descriptor_offset(&image, 0);

    let volume = open(edited(
        "default.img",
        &[Field::U32(descriptor + DESCRIPTOR_INODE_TABLE_LO, table)],
    ));

    assert!(complete(volume.inode(ROOT)).is_ok());
}

#[test]
fn an_inode_of_the_last_group_is_read_through_its_descriptor() {
    let mut image = image("small.img");
    let count = u32_at(&image, INODES_COUNT);
    let groups = count.div_ceil(u32_at(&image, INODES_PER_GROUP));
    assert!(
        groups > 32,
        "the second descriptor block holds groups from 32"
    );

    let size = inode_offset(&image, count) + INODE_SIZE_LO;
    set_u32(&mut image, size, 0x1234_5678);

    let volume = open(image);
    assert_eq!(complete(volume.inode(count)).unwrap().size(), 0x1234_5678);
}

#[test]
fn a_source_that_ends_before_the_inode_table_fails_the_read() {
    let image = image("default.img");
    let end = inode_offset(&image, ROOT);

    let volume = open(image[..end].to_vec());
    assert_eq!(complete(volume.inode(ROOT)).err(), Some(Ext4Error::Device));
}

#[test]
fn opening_reads_the_superblock_alone() {
    let source = MemorySource::new(image("default.img")[..2048].to_vec(), 512);
    let reads = source.reads();

    assert!(complete(Volume::open(source)).is_ok());
    assert_eq!(reads.get(), 1);
}

#[test]
fn a_block_past_the_source_address_range_is_corrupted() {
    let descriptor = descriptor_offset(&image("default.img"), 0);
    let volume = open(edited(
        "default.img",
        &[
            Field::U32(BLOCKS_COUNT_HI, u32::MAX),
            Field::U32(descriptor + DESCRIPTOR_INODE_TABLE_HI, 1 << 30),
        ],
    ));

    assert_eq!(
        complete(volume.inode(ROOT)).err(),
        Some(Ext4Error::Corrupted)
    );
}

#[test]
fn descriptors_past_the_volume_end_are_corrupted() {
    let image = image("small.img");
    let inodes_per_group = u32_at(&image, INODES_PER_GROUP);
    let volume = open(edited(
        "small.img",
        &[
            Field::U32(BLOCKS_COUNT, 2),
            Field::U32(INODES_COUNT, inodes_per_group),
        ],
    ));

    assert_eq!(
        complete(volume.inode(ROOT)).err(),
        Some(Ext4Error::Corrupted)
    );
}
