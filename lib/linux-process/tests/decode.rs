#![allow(clippy::expect_used)]

use elf::{
    ELF_MAGIC, ELFCLASS64, ELFDATA2LSB, EM_AARCH64, ERROR_TYPE, ET_DYN, ET_EXEC, EV_CURRENT,
    ElfError, PF_R, PF_W, PF_X, PT_GNU_STACK, PT_INTERP, PT_LOAD, PT_PHDR,
};
use io::MemoryRange;
use linux_process::{Access, LinuxProgramError, LoadSegment, Placement, ProgramTable, decode};
use syscall::PageAlignedU64;

const PAGE: u64 = 0x1000;
const ENTRY: u64 = 0x40_0100;
const ET_REL: u16 = 1;

#[derive(Clone, Copy)]
struct Header {
    kind: u32,
    flags: u32,
    offset: u64,
    va: u64,
    file_size: u64,
    mem_size: u64,
    align: u64,
}

fn pages(start: u64, end: u64) -> MemoryRange<PageAlignedU64> {
    let page = |address| PageAlignedU64::new(address).expect("page boundary");

    MemoryRange::from_bounds(page(start), page(end)).expect("pages")
}

fn load(flags: u32, offset: u64, va: u64, file_size: u64, mem_size: u64) -> Header {
    Header {
        kind: PT_LOAD,
        flags,
        offset,
        va,
        file_size,
        mem_size,
        align: PAGE,
    }
}

fn other(kind: u32, flags: u32, va: u64) -> Header {
    Header {
        kind,
        flags,
        offset: 0,
        va,
        file_size: 0,
        mem_size: 0,
        align: 8,
    }
}

fn elf(kind: u16, headers: &[Header], len: usize) -> Vec<u8> {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&ELF_MAGIC);
    bytes.extend_from_slice(&[ELFCLASS64, ELFDATA2LSB, 1]);
    bytes.extend_from_slice(&[0; 9]);
    bytes.extend_from_slice(&kind.to_le_bytes());
    bytes.extend_from_slice(&EM_AARCH64.to_le_bytes());
    bytes.extend_from_slice(&EV_CURRENT.to_le_bytes());
    bytes.extend_from_slice(&ENTRY.to_le_bytes());
    bytes.extend_from_slice(&0x40u64.to_le_bytes());
    bytes.extend_from_slice(&0u64.to_le_bytes());
    bytes.extend_from_slice(&0u32.to_le_bytes());
    bytes.extend_from_slice(&64u16.to_le_bytes());
    bytes.extend_from_slice(&56u16.to_le_bytes());
    let count = u16::try_from(headers.len()).expect("header count");
    bytes.extend_from_slice(&count.to_le_bytes());
    bytes.extend_from_slice(&[0; 6]);

    for header in headers {
        bytes.extend_from_slice(&header.kind.to_le_bytes());
        bytes.extend_from_slice(&header.flags.to_le_bytes());
        bytes.extend_from_slice(&header.offset.to_le_bytes());
        bytes.extend_from_slice(&header.va.to_le_bytes());
        bytes.extend_from_slice(&header.va.to_le_bytes());
        bytes.extend_from_slice(&header.file_size.to_le_bytes());
        bytes.extend_from_slice(&header.mem_size.to_le_bytes());
        bytes.extend_from_slice(&header.align.to_le_bytes());
    }

    while bytes.len() < len {
        bytes.push(bytes.len().to_le_bytes()[0]);
    }

    bytes
}

fn static_program() -> Vec<u8> {
    elf(
        ET_EXEC,
        &[
            load(PF_R | PF_X, 0, 0x40_0000, 0x1234, 0x1234),
            load(PF_R | PF_W, 0x2000, 0x40_2000, 0x80, 0x3000),
        ],
        0x2080,
    )
}

#[test]
fn static_program_lies_at_file_addresses() {
    let bytes = static_program();
    let program = decode(&bytes).expect("decode");

    assert_eq!(program.placement(), Placement::Fixed);
    assert_eq!(program.span(), pages(0x40_0000, 0x40_5000));
    assert_eq!(program.entry(), ENTRY);
    assert_eq!(
        program.segments().collect::<Vec<_>>(),
        [
            LoadSegment {
                pages: Some(pages(0x40_0000, 0x40_2000)),
                bytes_va: 0x40_0000,
                bytes: &bytes[..0x1234],
                access: Access::ReadExecute,
            },
            LoadSegment {
                pages: Some(pages(0x40_2000, 0x40_5000)),
                bytes_va: 0x40_2000,
                bytes: &bytes[0x2000..0x2080],
                access: Access::ReadWrite,
            },
        ]
    );
}

#[test]
fn static_pie_takes_base_alignment_from_its_segments() {
    let mut text = load(PF_R | PF_X, 0, 0, 0x100, 0x100);
    text.align = 0x1_0000;
    let mut data = load(PF_R | PF_W, 0x1_0000, 0x1_0000, 0, 0x100);
    data.align = 0;
    let bytes = elf(ET_DYN, &[text, data], 0x100);

    assert_eq!(
        decode(&bytes).expect("decode").placement(),
        Placement::Relocatable { align: 0x1_0000 }
    );

    text.align = 16;
    let bytes = elf(ET_DYN, &[text], 0x100);
    assert_eq!(
        decode(&bytes).expect("decode").placement(),
        Placement::Relocatable { align: PAGE }
    );
}

#[test]
fn rejects_alignment_that_is_not_a_power_of_two() {
    let mut text = load(PF_R | PF_X, 0, 0, 0x100, 0x100);
    text.align = 0x3000;

    assert!(matches!(
        decode(&elf(ET_DYN, &[text], 0x100)),
        Err(LinuxProgramError::Layout(_))
    ));
}

#[test]
fn rejects_object_file_and_interpreter() {
    let text = load(PF_R | PF_X, 0, 0, 0x100, 0x100);

    assert_eq!(
        decode(&elf(ET_REL, &[text], 0x100)).expect_err("object file"),
        LinuxProgramError::Elf(ElfError::Layout(ERROR_TYPE))
    );
    assert_eq!(
        decode(&elf(ET_DYN, &[other(PT_INTERP, PF_R, 0), text], 0x100))
            .expect_err("dynamic program"),
        LinuxProgramError::Interpreter
    );
}

#[test]
fn data_segment_starts_inside_its_first_page() {
    let bytes = elf(
        ET_EXEC,
        &[load(PF_R | PF_W, 0x1f40, 0x1_1f40, 0x100, 0x2000)],
        0x2040,
    );
    let program = decode(&bytes).expect("unaligned offset is accepted");

    assert_eq!(
        program.segments().collect::<Vec<_>>(),
        [LoadSegment {
            pages: Some(pages(0x1_1000, 0x1_4000)),
            bytes_va: 0x1_1f40,
            bytes: &bytes[0x1f40..0x2040],
            access: Access::ReadWrite,
        }]
    );
}

#[test]
fn rejects_segment_bytes_past_the_file_or_its_memory() {
    let past_file = elf(ET_EXEC, &[load(PF_R, 0x100, 0x1000, 0x80, 0x80)], 0x170);
    assert_eq!(
        decode(&past_file).expect_err("bytes past the file"),
        LinuxProgramError::OutOfBounds {
            offset: 0x100,
            size: 0x80
        }
    );

    let past_memory = elf(ET_EXEC, &[load(PF_R, 0x100, 0x1000, 0x80, 0x40)], 0x180);
    assert!(matches!(
        decode(&past_memory),
        Err(LinuxProgramError::Layout(_))
    ));
}

#[test]
fn access_follows_segment_flags() {
    for (flags, access) in [
        (PF_W, Access::ReadWrite),
        (PF_R | PF_W, Access::ReadWrite),
        (PF_X, Access::ReadExecute),
        (PF_R | PF_X, Access::ReadExecute),
        (PF_R, Access::Read),
        (0, Access::None),
    ] {
        let bytes = elf(ET_EXEC, &[load(flags, 0, 0x1000, 0x10, 0x10)], 0x100);
        let segment = decode(&bytes)
            .expect("decode")
            .segments()
            .next()
            .expect("segment");

        assert_eq!(segment.access, access, "flags {flags:#x}");
    }

    for flags in [PF_R | PF_W | PF_X, PF_W | PF_X] {
        let bytes = elf(ET_EXEC, &[load(flags, 0, 0x1000, 0x10, 0x10)], 0x100);
        assert_eq!(
            decode(&bytes).expect_err("write and execute"),
            LinuxProgramError::WriteExecute,
            "flags {flags:#x}"
        );
    }
}

#[test]
fn empty_segment_takes_no_pages() {
    let text = load(PF_R | PF_X, 0, 0x40_0000, 0x100, 0x1000);
    let empty = load(PF_R, 0x100, 0x40_1123, 0, 0);
    let data = load(PF_R | PF_W, 0x100, 0x40_1000, 0x10, 0x100);
    let bytes = elf(ET_EXEC, &[text, empty, data], 0x200);
    let program = decode(&bytes).expect("empty segment shares no page");

    assert_eq!(program.span(), pages(0x40_0000, 0x40_2000));
    assert!(
        program
            .segments()
            .nth(1)
            .expect("empty segment")
            .pages
            .is_none()
    );
}

#[test]
fn rejects_segments_sharing_a_page_or_out_of_order() {
    let text = load(PF_R | PF_X, 0, 0x40_0000, 0x100, 0x1234);
    let shared = load(PF_R | PF_W, 0x100, 0x40_1300, 0x10, 0x10);
    let earlier = load(PF_R | PF_W, 0x100, 0x30_0000, 0x10, 0x10);

    for headers in [[text, shared], [text, earlier]] {
        assert!(matches!(
            decode(&elf(ET_EXEC, &headers, 0x200)),
            Err(LinuxProgramError::Layout(_))
        ));
    }
}

#[test]
fn rejects_program_without_load_segments() {
    assert!(matches!(
        decode(&elf(ET_EXEC, &[other(PT_GNU_STACK, PF_R | PF_W, 0)], 0x100)),
        Err(LinuxProgramError::Layout(_))
    ));
}

#[test]
fn stack_header_only_forbids_execution() {
    let text = load(PF_R | PF_X, 0, 0x1000, 0x10, 0x10);
    let mut stack = other(PT_GNU_STACK, PF_R | PF_W, 0);
    stack.mem_size = u64::MAX;

    assert!(decode(&elf(ET_EXEC, &[text], 0x100)).is_ok());
    assert!(decode(&elf(ET_EXEC, &[text, stack], 0x100)).is_ok());

    stack.flags |= PF_X;
    assert_eq!(
        decode(&elf(ET_EXEC, &[text, stack], 0x100)).expect_err("executable stack"),
        LinuxProgramError::ExecutableStack
    );
}

#[test]
fn program_table_address_prefers_its_own_header() {
    let bytes = static_program();
    assert_eq!(
        decode(&bytes).expect("decode").program_table(),
        Some(ProgramTable {
            va: 0x40_0040,
            entry_size: 56,
            count: 2,
        })
    );

    let headers = [
        other(PT_PHDR, PF_R, 0x50_0040),
        load(PF_R | PF_X, 0, 0x40_0000, 0x1000, 0x1000),
    ];
    let bytes = elf(ET_EXEC, &headers, 0x1000);
    assert_eq!(
        decode(&bytes)
            .expect("decode")
            .program_table()
            .map(|table| (table.va, table.count)),
        Some((0x50_0040, 2))
    );

    let from_inside = elf(
        ET_EXEC,
        &[load(PF_R | PF_X, 0x20, 0x40_0020, 0x100, 0x100)],
        0x120,
    );
    assert_eq!(
        decode(&from_inside)
            .expect("decode")
            .program_table()
            .map(|table| table.va),
        Some(0x40_0040)
    );

    // Таблица из двух записей занимает `[0x40, 0xb0)`.
    for (offset, file_size, va) in [(0x40, 0x70, Some(0x40_0040)), (0, 0xaf, None)] {
        let bytes = elf(
            ET_EXEC,
            &[
                load(PF_R | PF_X, offset, 0x40_0000 + offset, file_size, 0x1000),
                other(PT_GNU_STACK, PF_R | PF_W, 0),
            ],
            0x100,
        );
        assert_eq!(
            decode(&bytes)
                .expect("decode")
                .program_table()
                .map(|table| table.va),
            va,
            "segment bytes {offset:#x}+{file_size:#x}"
        );
    }

    let outside = elf(
        ET_EXEC,
        &[load(PF_R | PF_X, 0x1000, 0x40_1000, 0x10, 0x10)],
        0x1010,
    );
    assert_eq!(decode(&outside).expect("decode").program_table(), None);
}

#[test]
fn rejects_segment_end_past_the_address_space() {
    for (va, mem_size) in [(u64::MAX - 0xff, 0x100), (u64::MAX - 0xff, 0x10)] {
        let bytes = elf(ET_EXEC, &[load(PF_R, 0, va, 0, mem_size)], 0x100);

        assert!(
            matches!(decode(&bytes), Err(LinuxProgramError::Layout(_))),
            "va {va:#x} size {mem_size:#x}"
        );
    }
}
