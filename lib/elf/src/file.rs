use core::ops::Range;

pub const ELF_HEADER_SIZE: usize = 64;
pub const PROGRAM_HEADER_SIZE: usize = 56;
pub const SECTION_HEADER_SIZE: usize = 64;

pub const ELF_MAGIC: [u8; 4] = *b"\x7fELF";
pub const ELFCLASS64: u8 = 2;
pub const ELFDATA2LSB: u8 = 1;
pub const EV_CURRENT: u32 = 1;
pub const ET_EXEC: u16 = 2;
pub const ET_DYN: u16 = 3;
pub const EM_AARCH64: u16 = 183;

pub const PT_LOAD: u32 = 1;
pub const PT_INTERP: u32 = 3;
pub const PT_PHDR: u32 = 6;
pub const PT_GNU_STACK: u32 = 0x6474_e551;
pub const PF_X: u32 = 1;
pub const PF_W: u32 = 2;
pub const PF_R: u32 = 4;

const SHT_NOBITS: u32 = 8;

pub(crate) const ERROR_HEADER: &str = "elf_header";
pub(crate) const ERROR_PROGRAM_HEADERS_OVERFLOW: &str = "program_headers_overflow";
pub(crate) const ERROR_PROGRAM_HEADER_SIZE: &str = "program_header_size";
pub(crate) const ERROR_SECTION_HEADER_SIZE: &str = "section_header_size";
pub(crate) const ERROR_SECTION_HEADERS_OVERFLOW: &str = "section_headers_overflow";
pub(crate) const ERROR_SECTION_HEADERS: &str = "section_headers";
pub(crate) const ERROR_SECTION_NAMES: &str = "section_names";
pub(crate) const ERROR_SECTION_WITHOUT_BYTES: &str = "section_without_bytes";
pub(crate) const ERROR_MAGIC: &str = "elf_magic";
pub(crate) const ERROR_CLASS: &str = "elf_class";
pub(crate) const ERROR_BYTE_ORDER: &str = "elf_data";
pub(crate) const ERROR_VERSION: &str = "elf_version";
pub const ERROR_TYPE: &str = "elf_type";
pub const ERROR_MACHINE: &str = "elf_machine";

pub(crate) const FILE_CLASS: usize = 4;
pub(crate) const FILE_BYTE_ORDER: usize = 5;
pub const FILE_TYPE: usize = 16;
pub const FILE_MACHINE: usize = 18;
pub(crate) const FILE_VERSION: usize = 20;
pub(crate) const FILE_ENTRY: usize = 24;
pub(crate) const FILE_PROGRAM_TABLE: usize = 32;
pub const FILE_SECTION_TABLE: usize = 40;
pub(crate) const FILE_PROGRAM_HEADER_SIZE: usize = 54;
pub const FILE_PROGRAM_COUNT: usize = 56;
pub(crate) const FILE_SECTION_HEADER_SIZE: usize = 58;
pub(crate) const FILE_SECTION_COUNT: usize = 60;
pub(crate) const FILE_SECTION_NAMES_INDEX: usize = 62;

pub const PROGRAM_KIND: usize = 0;
pub(crate) const PROGRAM_FLAGS: usize = 4;
pub const PROGRAM_OFFSET: usize = 8;
pub const PROGRAM_VA_BASE: usize = 16;
pub const PROGRAM_FILE_SIZE: usize = 32;
pub const PROGRAM_MEM_SIZE: usize = 40;
pub(crate) const PROGRAM_ALIGN: usize = 48;

pub(crate) const SECTION_NAME: usize = 0;
pub(crate) const SECTION_KIND: usize = 4;
pub const SECTION_OFFSET: usize = 24;
pub const SECTION_SIZE: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ElfError {
    /// Буфер не вмещает заголовок файла или объявленную им таблицу программных заголовков
    /// либо секций.
    TooShort { needed: usize, actual: usize },
    /// Заголовок нарушает указанное правило формата.
    Layout(&'static str),
    /// Диапазон байтов секции выходит за пределы файла.
    OutOfBounds { offset: u64, size: u64 },
}

/// Вид файла из заголовка ELF.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ElfKind {
    /// Файл `ET_EXEC`, сегменты которого лежат по адресам из заголовков.
    Exec,
    /// Файл `ET_DYN`, адреса сегментов которого отсчитываются от базы, выбранной загрузчиком.
    Dyn,
}

/// Положение таблицы программных заголовков в файле.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProgramTableExtent {
    pub offset: u64,
    pub count: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProgramHeader {
    pub kind: u32,
    pub flags: u32,
    pub offset: u64,
    pub va_base: u64,
    pub file_size: u64,
    pub mem_size: u64,
    pub align: u64,
}

impl ProgramHeader {
    fn read(bytes: &[u8]) -> Option<Self> {
        Some(Self {
            kind: u32_at(bytes, PROGRAM_KIND)?,
            flags: u32_at(bytes, PROGRAM_FLAGS)?,
            offset: u64_at(bytes, PROGRAM_OFFSET)?,
            va_base: u64_at(bytes, PROGRAM_VA_BASE)?,
            file_size: u64_at(bytes, PROGRAM_FILE_SIZE)?,
            mem_size: u64_at(bytes, PROGRAM_MEM_SIZE)?,
            align: u64_at(bytes, PROGRAM_ALIGN)?,
        })
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ElfFile<'a> {
    data: &'a [u8],
    kind: ElfKind,
    program_table: ProgramTableExtent,
    programs: &'a [u8],
}

struct SectionTable {
    offset: usize,
    count: usize,
    names_index: usize,
}

impl<'a> ElfFile<'a> {
    pub fn parse(data: &'a [u8]) -> Result<Self, ElfError> {
        let header = data.get(..ELF_HEADER_SIZE).ok_or(ElfError::TooShort {
            needed: ELF_HEADER_SIZE,
            actual: data.len(),
        })?;
        let kind = check_identity(header)?;

        let program_count =
            u16_at(header, FILE_PROGRAM_COUNT).ok_or(ElfError::Layout(ERROR_HEADER))?;
        let program_offset =
            u64_at(header, FILE_PROGRAM_TABLE).ok_or(ElfError::Layout(ERROR_HEADER))?;
        let program_table = usize::try_from(program_offset)
            .map_err(|_| ElfError::Layout(ERROR_PROGRAM_HEADERS_OVERFLOW))?;

        let table_end = usize::from(program_count)
            .checked_mul(PROGRAM_HEADER_SIZE)
            .and_then(|size| size.checked_add(program_table))
            .ok_or(ElfError::Layout(ERROR_PROGRAM_HEADERS_OVERFLOW))?;
        let programs = data
            .get(program_table..table_end)
            .ok_or(ElfError::TooShort {
                needed: table_end,
                actual: data.len(),
            })?;

        Ok(Self {
            data,
            kind,
            program_table: ProgramTableExtent {
                offset: program_offset,
                count: program_count,
            },
            programs,
        })
    }

    pub fn kind(&self) -> ElfKind {
        self.kind
    }

    pub fn program_table(&self) -> ProgramTableExtent {
        self.program_table
    }

    pub fn data_len(&self) -> usize {
        self.data.len()
    }

    pub fn entry(&self) -> u64 {
        u64_at(self.data, FILE_ENTRY).unwrap_or(0)
    }

    pub fn program_headers(&self) -> impl Iterator<Item = ProgramHeader> + use<'a> {
        self.programs
            .as_chunks::<PROGRAM_HEADER_SIZE>()
            .0
            .iter()
            .map_while(|bytes| ProgramHeader::read(bytes))
    }

    pub fn bytes(&self, offset: u64, size: u64) -> Option<&'a [u8]> {
        // У пустого диапазона смещение ничего не задаёт.
        if size == 0 {
            return Some(&[]);
        }
        let start = usize::try_from(offset).ok()?;

        self.data
            .get(start..start.checked_add(usize::try_from(size).ok()?)?)
    }

    pub fn slice(&self, range: Range<usize>) -> Option<&'a [u8]> {
        self.data.get(range)
    }

    pub fn section_range(&self, name: &str) -> Result<Option<Range<usize>>, ElfError> {
        let data = self.data;
        let table = SectionTable::read(data)?;

        // Имена секций лежат в секции с индексом из заголовка файла.
        let names = data
            .get(section_extent(data, table.offset, table.names_index)?)
            .ok_or(ElfError::Layout(ERROR_SECTION_NAMES))?;

        for index in 0..table.count {
            if names_entry_is(names, section_name_offset(data, table.offset, index)?, name) {
                return section_extent(data, table.offset, index).map(Some);
            }
        }

        Ok(None)
    }
}

impl SectionTable {
    fn read(data: &[u8]) -> Result<Self, ElfError> {
        let count =
            usize::from(u16_at(data, FILE_SECTION_COUNT).ok_or(ElfError::Layout(ERROR_HEADER))?);
        let names_index = usize::from(
            u16_at(data, FILE_SECTION_NAMES_INDEX).ok_or(ElfError::Layout(ERROR_HEADER))?,
        );
        if usize::from(u16_at(data, FILE_SECTION_HEADER_SIZE).unwrap_or(0)) != SECTION_HEADER_SIZE {
            return Err(ElfError::Layout(ERROR_SECTION_HEADER_SIZE));
        }

        let offset = u64_at(data, FILE_SECTION_TABLE)
            .and_then(|offset| usize::try_from(offset).ok())
            .ok_or(ElfError::Layout(ERROR_SECTION_HEADERS_OVERFLOW))?;
        let end = count
            .checked_mul(SECTION_HEADER_SIZE)
            .and_then(|size| size.checked_add(offset))
            .ok_or(ElfError::Layout(ERROR_SECTION_HEADERS_OVERFLOW))?;
        if end > data.len() {
            return Err(ElfError::TooShort {
                needed: end,
                actual: data.len(),
            });
        }
        if names_index >= count {
            return Err(ElfError::Layout(ERROR_SECTION_NAMES));
        }

        Ok(Self {
            offset,
            count,
            names_index,
        })
    }
}

fn check_identity(header: &[u8]) -> Result<ElfKind, ElfError> {
    let kind = u16_at(header, FILE_TYPE);
    let rules = [
        (
            header.get(..ELF_MAGIC.len()) == Some(ELF_MAGIC.as_slice()),
            ERROR_MAGIC,
        ),
        (header.get(FILE_CLASS) == Some(&ELFCLASS64), ERROR_CLASS),
        (
            header.get(FILE_BYTE_ORDER) == Some(&ELFDATA2LSB),
            ERROR_BYTE_ORDER,
        ),
        (
            u32_at(header, FILE_VERSION) == Some(EV_CURRENT),
            ERROR_VERSION,
        ),
        (matches!(kind, Some(ET_EXEC | ET_DYN)), ERROR_TYPE),
        (
            u16_at(header, FILE_MACHINE) == Some(EM_AARCH64),
            ERROR_MACHINE,
        ),
        (
            usize::from(u16_at(header, FILE_PROGRAM_HEADER_SIZE).unwrap_or(0))
                == PROGRAM_HEADER_SIZE,
            ERROR_PROGRAM_HEADER_SIZE,
        ),
    ];
    if let Some(&(_, rule)) = rules.iter().find(|(holds, _)| !holds) {
        return Err(ElfError::Layout(rule));
    }

    Ok(if kind == Some(ET_DYN) {
        ElfKind::Dyn
    } else {
        ElfKind::Exec
    })
}

fn section_extent(data: &[u8], table: usize, index: usize) -> Result<Range<usize>, ElfError> {
    let section = index
        .checked_mul(SECTION_HEADER_SIZE)
        .and_then(|offset| offset.checked_add(table))
        .and_then(|offset| data.get(offset..))
        .ok_or(ElfError::Layout(ERROR_SECTION_HEADERS))?;
    let kind = u32_at(section, SECTION_KIND).ok_or(ElfError::Layout(ERROR_SECTION_HEADERS))?;
    let offset = u64_at(section, SECTION_OFFSET).ok_or(ElfError::Layout(ERROR_SECTION_HEADERS))?;
    let size = u64_at(section, SECTION_SIZE).ok_or(ElfError::Layout(ERROR_SECTION_HEADERS))?;
    // Секция без байтов в файле не может нести данные, которые читает вызывающий.
    if kind == SHT_NOBITS {
        return Err(ElfError::Layout(ERROR_SECTION_WITHOUT_BYTES));
    }

    usize::try_from(offset)
        .ok()
        .zip(usize::try_from(size).ok())
        .and_then(|(start, size)| Some(start..start.checked_add(size)?))
        .filter(|range| range.end <= data.len())
        .ok_or(ElfError::OutOfBounds { offset, size })
}

fn section_name_offset(data: &[u8], table: usize, index: usize) -> Result<usize, ElfError> {
    index
        .checked_mul(SECTION_HEADER_SIZE)
        .and_then(|offset| offset.checked_add(table))
        .and_then(|base| data.get(base..))
        .and_then(|section| u32_at(section, SECTION_NAME))
        .and_then(|offset| usize::try_from(offset).ok())
        .ok_or(ElfError::Layout(ERROR_SECTION_HEADERS))
}

fn names_entry_is(names: &[u8], offset: usize, name: &str) -> bool {
    // Имя в таблице строк оканчивается нулём: префикс без него совпал бы с более длинным именем.
    names
        .get(offset..)
        .and_then(|candidate| candidate.strip_prefix(name.as_bytes()))
        .is_some_and(|rest| rest.first() == Some(&0))
}

fn field<const N: usize>(bytes: &[u8], offset: usize) -> Option<[u8; N]> {
    bytes.get(offset..offset.checked_add(N)?)?.try_into().ok()
}

fn u16_at(bytes: &[u8], offset: usize) -> Option<u16> {
    field(bytes, offset).map(u16::from_le_bytes)
}

fn u32_at(bytes: &[u8], offset: usize) -> Option<u32> {
    field(bytes, offset).map(u32::from_le_bytes)
}

fn u64_at(bytes: &[u8], offset: usize) -> Option<u64> {
    field(bytes, offset).map(u64::from_le_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(kind: u16) -> Vec<u8> {
        let mut bytes = vec![0; ELF_HEADER_SIZE];
        bytes[..ELF_MAGIC.len()].copy_from_slice(&ELF_MAGIC);
        bytes[FILE_CLASS] = ELFCLASS64;
        bytes[FILE_BYTE_ORDER] = ELFDATA2LSB;
        put(&mut bytes, FILE_TYPE, &kind.to_le_bytes());
        put(&mut bytes, FILE_MACHINE, &EM_AARCH64.to_le_bytes());
        put(&mut bytes, FILE_VERSION, &EV_CURRENT.to_le_bytes());
        put(
            &mut bytes,
            FILE_PROGRAM_TABLE,
            &(ELF_HEADER_SIZE as u64).to_le_bytes(),
        );
        let entry_size = u16::try_from(PROGRAM_HEADER_SIZE).expect("entry size fits u16");
        put(
            &mut bytes,
            FILE_PROGRAM_HEADER_SIZE,
            &entry_size.to_le_bytes(),
        );

        bytes
    }

    fn put(bytes: &mut [u8], offset: usize, value: &[u8]) {
        bytes[offset..offset + value.len()].copy_from_slice(value);
    }

    const NAMES: &[u8] = b"\0.note.x\0.shstrtab\0";
    const SECTION_DATA: &[u8] = b"DATA";

    fn with_sections(names_index: u16) -> Vec<u8> {
        let table = ELF_HEADER_SIZE;
        let names = table + 3 * SECTION_HEADER_SIZE;
        let data = names + NAMES.len();
        let sections = [
            (0u32, 0usize, 0usize),
            (1, data, SECTION_DATA.len()),
            (9, names, NAMES.len()),
        ];

        let mut bytes = header(ET_EXEC);
        put(
            &mut bytes,
            FILE_SECTION_TABLE,
            &(table as u64).to_le_bytes(),
        );
        put(&mut bytes, FILE_SECTION_COUNT, &3u16.to_le_bytes());
        put(
            &mut bytes,
            FILE_SECTION_NAMES_INDEX,
            &names_index.to_le_bytes(),
        );
        put(&mut bytes, FILE_SECTION_HEADER_SIZE, &64u16.to_le_bytes());
        for (name, offset, size) in sections {
            let mut section = [0; SECTION_HEADER_SIZE];
            put(&mut section, SECTION_NAME, &name.to_le_bytes());
            put(&mut section, SECTION_OFFSET, &(offset as u64).to_le_bytes());
            put(&mut section, SECTION_SIZE, &(size as u64).to_le_bytes());
            bytes.extend_from_slice(&section);
        }
        bytes.extend_from_slice(NAMES);
        bytes.extend_from_slice(SECTION_DATA);

        bytes
    }

    #[test]
    fn section_range_matches_the_whole_name_up_to_the_end_of_the_file() {
        let bytes = with_sections(2);
        let elf = ElfFile::parse(&bytes).expect("parse");

        let range = elf
            .section_range(".note.x")
            .expect("section table")
            .expect("section");
        assert_eq!(elf.slice(range), Some(SECTION_DATA));
        assert_eq!(elf.section_range(".note").expect("section table"), None);
    }

    #[test]
    fn section_range_rejects_names_index_past_the_table() {
        let bytes = with_sections(3);

        assert_eq!(
            ElfFile::parse(&bytes)
                .expect("parse")
                .section_range(".note.x"),
            Err(ElfError::Layout(ERROR_SECTION_NAMES))
        );
    }

    #[test]
    fn accepts_fixed_and_position_independent_executables() {
        for (kind, expected) in [(ET_EXEC, ElfKind::Exec), (ET_DYN, ElfKind::Dyn)] {
            let bytes = header(kind);
            let elf = ElfFile::parse(&bytes).expect("parse");

            assert_eq!(elf.kind(), expected);
            assert_eq!(
                elf.program_table(),
                ProgramTableExtent {
                    offset: ELF_HEADER_SIZE as u64,
                    count: 0,
                }
            );
        }
    }

    #[test]
    fn rejects_foreign_bytes_architecture_and_object_kind() {
        const ET_REL: u16 = 1;

        assert_eq!(
            ElfFile::parse(b"plain file bytes").expect_err("short bytes are not ELF"),
            ElfError::TooShort {
                needed: ELF_HEADER_SIZE,
                actual: 16,
            }
        );

        for (offset, value, rule) in [
            (0, b"X".as_slice(), ERROR_MAGIC),
            (FILE_CLASS, &[1], ERROR_CLASS),
            (FILE_BYTE_ORDER, &[2], ERROR_BYTE_ORDER),
            (FILE_VERSION, &2u32.to_le_bytes(), ERROR_VERSION),
            (FILE_TYPE, &ET_REL.to_le_bytes(), ERROR_TYPE),
            (FILE_MACHINE, &243u16.to_le_bytes(), ERROR_MACHINE),
            (
                FILE_PROGRAM_HEADER_SIZE,
                &64u16.to_le_bytes(),
                ERROR_PROGRAM_HEADER_SIZE,
            ),
        ] {
            let mut bytes = header(ET_EXEC);
            put(&mut bytes, offset, value);

            assert_eq!(
                ElfFile::parse(&bytes).expect_err("foreign header"),
                ElfError::Layout(rule),
                "patch at {offset}"
            );
        }
    }
}
