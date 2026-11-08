//! Запись минимального ELF64 для AArch64: сегменты `PT_LOAD`, `PT_GNU_STACK` с размером стека
//! и одна именованная секция.

use alloc::vec::Vec;

use elf::{
    ELF_HEADER_SIZE, ELF_MAGIC, ELFCLASS64, ELFDATA2LSB, EM_AARCH64, ET_EXEC, EV_CURRENT, PF_R,
    PF_W, PROGRAM_HEADER_SIZE, PT_GNU_STACK, PT_LOAD, ProgramHeader, SECTION_HEADER_SIZE,
};

use crate::ProgramEncodeError;

const EI_VERSION_CURRENT: u8 = 1;
const IDENT_PADDING: usize = 9;
const STACK_ALIGN: u64 = 16;
const SECTION_TABLE_ALIGN: u64 = 8;
const SECTION_COUNT: u16 = 3;
const SECTION_NAMES_INDEX: u16 = 2;
const SHT_PROGBITS: u32 = 1;
const SHT_STRTAB: u32 = 3;
const SECTION_NAME_OFFSET: u32 = 1;

#[derive(Debug, Clone, Copy)]
pub(crate) struct LoadSegment<'a> {
    pub(crate) flags: u32,
    pub(crate) va_base: u64,
    pub(crate) mem_size: u64,
    pub(crate) bytes: &'a [u8],
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Executable<'a> {
    pub(crate) entry: u64,
    pub(crate) stack_size: u64,
    pub(crate) segments: &'a [LoadSegment<'a>],
    pub(crate) segment_align: u64,
    pub(crate) section_name: &'a str,
    pub(crate) section: &'a [u8],
}

struct FileLayout {
    header_count: u16,
    segment_offsets: Vec<u64>,
    section_offset: u64,
    names: Vec<u8>,
    names_name: u32,
    names_offset: u64,
    sections_offset: u64,
}

impl FileLayout {
    fn new(executable: &Executable<'_>) -> Result<Self, ProgramEncodeError> {
        let header_count = executable
            .segments
            .len()
            .checked_add(1)
            .and_then(|count| u16::try_from(count).ok())
            .ok_or(ProgramEncodeError::TooManySegments)?;
        let headers_end =
            u64::from(header_count) * PROGRAM_HEADER_SIZE as u64 + ELF_HEADER_SIZE as u64;
        let (segment_offsets, section_offset) = segment_offsets(executable, headers_end)?;

        // Секция лежит за последним сегментом, поэтому её байты не пересекают `PT_LOAD`.
        let names_offset = section_offset
            .checked_add(byte_len(executable.section)?)
            .ok_or_else(overflow)?;
        let (names, names_name) = section_names(executable.section_name)?;
        // Таблица секций выровнена по 8 байтам, как требует ELF64.
        let sections_offset = names_offset
            .checked_add(byte_len(&names)?)
            .and_then(|end| end.checked_next_multiple_of(SECTION_TABLE_ALIGN))
            .ok_or_else(overflow)?;

        Ok(Self {
            header_count,
            segment_offsets,
            section_offset,
            names,
            names_name,
            names_offset,
            sections_offset,
        })
    }
}

pub(crate) fn write_executable(executable: &Executable<'_>) -> Result<Vec<u8>, ProgramEncodeError> {
    let layout = FileLayout::new(executable)?;
    let segments = executable.segments.iter().zip(&layout.segment_offsets);

    let mut bytes = Vec::new();
    push_file_header(
        &mut bytes,
        executable.entry,
        layout.sections_offset,
        layout.header_count,
    );
    for (segment, offset) in segments.clone() {
        push_program_header(
            &mut bytes,
            ProgramHeader {
                kind: PT_LOAD,
                flags: segment.flags,
                offset: *offset,
                va_base: segment.va_base,
                file_size: byte_len(segment.bytes)?,
                mem_size: segment.mem_size,
                align: executable.segment_align,
            },
        );
    }
    push_program_header(
        &mut bytes,
        ProgramHeader {
            // Размер стека `PT_GNU_STACK` лежит в `p_memsz`, а в файле у него нет байтов.
            kind: PT_GNU_STACK,
            flags: PF_R | PF_W,
            offset: 0,
            va_base: 0,
            file_size: 0,
            mem_size: executable.stack_size,
            align: STACK_ALIGN,
        },
    );

    for (segment, offset) in segments {
        bytes.resize(usize::try_from(*offset).map_err(|_| overflow())?, 0);
        bytes.extend_from_slice(segment.bytes);
    }
    bytes.extend_from_slice(executable.section);
    bytes.extend_from_slice(&layout.names);
    bytes.resize(
        usize::try_from(layout.sections_offset).map_err(|_| overflow())?,
        0,
    );

    bytes.extend_from_slice(&[0; SECTION_HEADER_SIZE]);
    push_section_header(
        &mut bytes,
        SECTION_NAME_OFFSET,
        SHT_PROGBITS,
        layout.section_offset,
        byte_len(executable.section)?,
    );
    push_section_header(
        &mut bytes,
        layout.names_name,
        SHT_STRTAB,
        layout.names_offset,
        byte_len(&layout.names)?,
    );

    Ok(bytes)
}

fn segment_offsets(
    executable: &Executable<'_>,
    headers_end: u64,
) -> Result<(Vec<u64>, u64), ProgramEncodeError> {
    let mut cursor = headers_end;
    let mut offsets = Vec::with_capacity(executable.segments.len());
    for segment in executable.segments {
        let offset = cursor
            .checked_next_multiple_of(executable.segment_align)
            .ok_or_else(overflow)?;
        cursor = offset
            .checked_add(byte_len(segment.bytes)?)
            .ok_or_else(overflow)?;
        offsets.push(offset);
    }

    Ok((offsets, cursor))
}

fn section_names(section_name: &str) -> Result<(Vec<u8>, u32), ProgramEncodeError> {
    let mut names = alloc::vec![0u8];
    names.extend_from_slice(section_name.as_bytes());
    names.push(0);
    let names_name = u32::try_from(names.len()).map_err(|_| overflow())?;
    names.extend_from_slice(b".shstrtab\0");

    Ok((names, names_name))
}

fn byte_len(bytes: &[u8]) -> Result<u64, ProgramEncodeError> {
    u64::try_from(bytes.len()).map_err(|_| overflow())
}

fn overflow() -> ProgramEncodeError {
    ProgramEncodeError::SizeOverflow
}

#[allow(clippy::cast_possible_truncation)]
fn push_file_header(bytes: &mut Vec<u8>, entry: u64, sections_offset: u64, header_count: u16) {
    bytes.extend_from_slice(&ELF_MAGIC);
    bytes.extend_from_slice(&[ELFCLASS64, ELFDATA2LSB, EI_VERSION_CURRENT]);
    bytes.extend_from_slice(&[0; IDENT_PADDING]);
    bytes.extend_from_slice(&ET_EXEC.to_le_bytes());
    bytes.extend_from_slice(&EM_AARCH64.to_le_bytes());
    bytes.extend_from_slice(&EV_CURRENT.to_le_bytes());
    bytes.extend_from_slice(&entry.to_le_bytes());
    bytes.extend_from_slice(&(ELF_HEADER_SIZE as u64).to_le_bytes());
    bytes.extend_from_slice(&sections_offset.to_le_bytes());
    bytes.extend_from_slice(&0u32.to_le_bytes());
    bytes.extend_from_slice(&(ELF_HEADER_SIZE as u16).to_le_bytes());
    bytes.extend_from_slice(&(PROGRAM_HEADER_SIZE as u16).to_le_bytes());
    bytes.extend_from_slice(&header_count.to_le_bytes());
    bytes.extend_from_slice(&(SECTION_HEADER_SIZE as u16).to_le_bytes());
    bytes.extend_from_slice(&SECTION_COUNT.to_le_bytes());
    bytes.extend_from_slice(&SECTION_NAMES_INDEX.to_le_bytes());
}

fn push_program_header(bytes: &mut Vec<u8>, header: ProgramHeader) {
    bytes.extend_from_slice(&header.kind.to_le_bytes());
    bytes.extend_from_slice(&header.flags.to_le_bytes());
    bytes.extend_from_slice(&header.offset.to_le_bytes());
    // Загрузчик не читает физический адрес, он равен виртуальному.
    bytes.extend_from_slice(&header.va_base.to_le_bytes());
    bytes.extend_from_slice(&header.va_base.to_le_bytes());
    bytes.extend_from_slice(&header.file_size.to_le_bytes());
    bytes.extend_from_slice(&header.mem_size.to_le_bytes());
    bytes.extend_from_slice(&header.align.to_le_bytes());
}

fn push_section_header(bytes: &mut Vec<u8>, name: u32, kind: u32, offset: u64, size: u64) {
    bytes.extend_from_slice(&name.to_le_bytes());
    bytes.extend_from_slice(&kind.to_le_bytes());
    bytes.extend_from_slice(&0u64.to_le_bytes());
    bytes.extend_from_slice(&0u64.to_le_bytes());
    bytes.extend_from_slice(&offset.to_le_bytes());
    bytes.extend_from_slice(&size.to_le_bytes());
    bytes.extend_from_slice(&0u32.to_le_bytes());
    bytes.extend_from_slice(&0u32.to_le_bytes());
    bytes.extend_from_slice(&1u64.to_le_bytes());
    bytes.extend_from_slice(&0u64.to_le_bytes());
}

#[cfg(test)]
pub(crate) fn section_header_at(bytes: &[u8], index: usize) -> usize {
    let at = elf::FILE_SECTION_TABLE;
    let table = u64::from_le_bytes(bytes[at..at + 8].try_into().expect("section table offset"));

    usize::try_from(table).expect("offset fits usize") + index * SECTION_HEADER_SIZE
}

#[cfg(test)]
mod tests {
    use elf::{ElfError, ElfFile, FILE_PROGRAM_COUNT, PF_X, SECTION_SIZE};

    use super::*;

    const PAGE: u64 = 4096;
    const SECTION: &str = ".note.test";

    fn executable_bytes() -> Vec<u8> {
        let segments = [
            LoadSegment {
                flags: PF_R | PF_X,
                va_base: 0x4000_0000,
                mem_size: 0x1000,
                bytes: b"CODE",
            },
            LoadSegment {
                flags: PF_R | PF_W,
                va_base: 0x4000_1000,
                mem_size: 0x1000,
                bytes: b"RW",
            },
        ];
        write_executable(&Executable {
            entry: 0x4000_0000,
            stack_size: 0x4000,
            segments: &segments,
            segment_align: PAGE,
            section_name: SECTION,
            section: b"NOTE",
        })
        .expect("write executable")
    }

    fn put(bytes: &mut [u8], offset: usize, value: &[u8]) {
        bytes[offset..offset + value.len()].copy_from_slice(value);
    }

    #[test]
    fn round_trip_reads_headers_and_the_named_section() {
        let bytes = executable_bytes();
        let elf = ElfFile::parse(&bytes).expect("parse");

        assert_eq!(elf.entry(), 0x4000_0000);
        let headers: Vec<_> = elf.program_headers().collect();
        assert_eq!(
            headers.iter().map(|header| header.kind).collect::<Vec<_>>(),
            [PT_LOAD, PT_LOAD, PT_GNU_STACK]
        );
        assert_eq!(headers[0].offset, PAGE);
        assert_eq!(headers[1].offset, 2 * PAGE);
        assert_eq!(headers[2].mem_size, 0x4000);
        assert_eq!(elf.bytes(headers[0].offset, 4), Some(b"CODE".as_slice()));

        let range = elf
            .section_range(SECTION)
            .expect("section table")
            .expect("section");
        assert_eq!(elf.slice(range), Some(b"NOTE".as_slice()));
        assert_eq!(elf.section_range(".other").expect("section table"), None);
    }

    #[test]
    fn unaligned_segments_start_past_the_headers() {
        let segments = [LoadSegment {
            flags: PF_R | PF_X,
            va_base: 0x4000_0000,
            mem_size: 0x1000,
            bytes: b"CODE",
        }];
        let bytes = write_executable(&Executable {
            entry: 0x4000_0000,
            stack_size: 0x4000,
            segments: &segments,
            segment_align: 1,
            section_name: SECTION,
            section: b"NOTE",
        })
        .expect("write executable");

        let elf = ElfFile::parse(&bytes).expect("parse");
        let headers: Vec<_> = elf.program_headers().collect();
        assert_eq!(
            headers.iter().map(|header| header.kind).collect::<Vec<_>>(),
            [PT_LOAD, PT_GNU_STACK]
        );
        assert_eq!(elf.bytes(headers[0].offset, 4), Some(b"CODE".as_slice()));
    }

    #[test]
    fn alignment_covers_headers_larger_than_a_page() {
        let segments: Vec<_> = (0..103u64)
            .map(|index| LoadSegment {
                flags: PF_R | PF_X,
                va_base: 0x4000_0000 + index * PAGE,
                mem_size: PAGE,
                bytes: b"CODE",
            })
            .collect();
        let bytes = write_executable(&Executable {
            entry: 0x4000_0000,
            stack_size: PAGE,
            segments: &segments,
            segment_align: PAGE,
            section_name: SECTION,
            section: &[0xAA; 4096],
        })
        .expect("headers span pages");

        let elf = ElfFile::parse(&bytes).expect("parse");
        let headers_end = (ELF_HEADER_SIZE + 104 * PROGRAM_HEADER_SIZE) as u64;
        for header in elf
            .program_headers()
            .filter(|header| header.kind == PT_LOAD)
        {
            assert_eq!(header.offset % PAGE, 0);
            assert!(header.offset >= headers_end);
        }
    }

    #[test]
    fn rejects_truncated_program_headers() {
        let mut bytes = executable_bytes();
        put(&mut bytes, FILE_PROGRAM_COUNT, &1024u16.to_le_bytes());

        assert_eq!(
            ElfFile::parse(&bytes).expect_err("header table must fit the file"),
            ElfError::TooShort {
                needed: ELF_HEADER_SIZE + 1024 * PROGRAM_HEADER_SIZE,
                actual: bytes.len()
            }
        );
    }

    #[test]
    fn section_range_rejects_extent_past_the_file() {
        for size in [u64::MAX, 1 << 40] {
            let mut bytes = executable_bytes();
            let section = section_header_at(&bytes, 1);
            put(&mut bytes, section + SECTION_SIZE, &size.to_le_bytes());

            let elf = ElfFile::parse(&bytes).expect("parse");
            assert!(
                matches!(
                    elf.section_range(SECTION),
                    Err(ElfError::OutOfBounds { .. })
                ),
                "section size {size}"
            );
        }
    }
}
