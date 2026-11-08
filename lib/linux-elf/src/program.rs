use core::ops::Range;

use elf::{
    ElfError, ElfFile, ElfKind, PF_R, PF_W, PF_X, PROGRAM_HEADER_SIZE, PT_GNU_STACK, PT_INTERP,
    PT_LOAD, PT_PHDR, ProgramHeader, ProgramTableExtent,
};

const PAGE_SIZE: u64 = 4096;
#[allow(clippy::cast_possible_truncation)]
const PROGRAM_ENTRY_SIZE: u16 = PROGRAM_HEADER_SIZE as u16;

const ERROR_NO_SEGMENTS: &str = "no_load_segments";
const ERROR_SEGMENT_ALIGN: &str = "segment_align";
const ERROR_SEGMENT_FILE_SIZE: &str = "segment_file_size";
const ERROR_SEGMENT_END: &str = "segment_end";
const ERROR_SEGMENT_ORDER: &str = "segment_order";

/// Способ выбора адресов программы.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    /// Программа лежит по адресам своих сегментов.
    Fixed,
    /// Загрузчик выбирает базу, кратную `align`, и прибавляет её к адресам модели.
    Relocatable { align: u64 },
}

/// Права страниц сегмента.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    None,
    Read,
    ReadWrite,
    ReadExecute,
}

/// Сегмент `PT_LOAD` из страниц адресов и байтов файла, которые лежат в них с адреса
/// `bytes_va`. Остальная память страниц нулевая. У сегмента без памяти диапазон страниц пуст.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadSegment<'a> {
    pub pages: Range<u64>,
    pub bytes_va: u64,
    pub bytes: &'a [u8],
    pub access: Access,
}

/// Таблица программных заголовков в памяти программы, источник `AT_PHDR`, `AT_PHENT` и
/// `AT_PHNUM`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProgramTable {
    pub va: u64,
    pub entry_size: u16,
    pub count: u16,
}

/// Linux-программа, заимствующая байты ELF, из которых она разобрана.
#[derive(Debug, Clone)]
pub struct LinuxProgram<'a> {
    elf: ElfFile<'a>,
    placement: Placement,
    span: Range<u64>,
    program_table: Option<ProgramTable>,
}

struct HeaderScan<'a> {
    elf: ElfFile<'a>,
    span: Option<Range<u64>>,
    align: u64,
    header_va: Option<u64>,
    loaded_table_va: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinuxProgramError {
    /// Заголовок ELF не читается или вид файла не загружается.
    Elf(ElfError),
    /// Программа требует интерпретатор `PT_INTERP`.
    Interpreter,
    /// Сегмент требует записи и исполнения одновременно.
    WriteExecute,
    /// `PT_GNU_STACK` требует исполняемый стек.
    ExecutableStack,
    /// Раскладка сегментов нарушает указанное правило.
    Layout(&'static str),
    /// Байты сегмента выходят за пределы файла.
    OutOfBounds { offset: u64, size: u64 },
}

impl<'a> LinuxProgram<'a> {
    pub fn placement(&self) -> Placement {
        self.placement
    }

    /// Страницы от первого до последнего сегмента с памятью.
    pub fn span(&self) -> Range<u64> {
        self.span.clone()
    }

    pub fn entry(&self) -> u64 {
        self.elf.entry()
    }

    pub fn program_table(&self) -> Option<ProgramTable> {
        self.program_table
    }

    /// Сегменты `PT_LOAD` в порядке файла.
    pub fn segments(&self) -> impl Iterator<Item = LoadSegment<'a>> + use<'a> {
        // `decode` проверил каждый сегмент, и пропуск здесь не срабатывает.
        let elf = self.elf;
        elf.program_headers()
            .filter(|header| header.kind == PT_LOAD)
            .filter_map(move |header| load_segment(&elf, header).ok())
    }
}

impl<'a> HeaderScan<'a> {
    fn new(elf: ElfFile<'a>) -> Self {
        Self {
            elf,
            span: None,
            align: PAGE_SIZE,
            header_va: None,
            loaded_table_va: None,
        }
    }

    fn add(&mut self, header: ProgramHeader) -> Result<(), LinuxProgramError> {
        match header.kind {
            PT_INTERP => Err(LinuxProgramError::Interpreter),
            PT_GNU_STACK if header.flags & PF_X != 0 => Err(LinuxProgramError::ExecutableStack),
            PT_PHDR => {
                self.header_va.get_or_insert(header.va_base);
                Ok(())
            }
            PT_LOAD => self.add_load(header),
            _ => Ok(()),
        }
    }

    fn add_load(&mut self, header: ProgramHeader) -> Result<(), LinuxProgramError> {
        // Значения 0 и 1 не задают выравнивания.
        if header.align > 1 && !header.align.is_power_of_two() {
            return Err(LinuxProgramError::Layout(ERROR_SEGMENT_ALIGN));
        }
        self.align = self.align.max(header.align);

        let pages = load_segment(&self.elf, header)?.pages;
        if !pages.is_empty() {
            self.span = Some(extend_span(self.span.take(), pages)?);
        }

        if self.loaded_table_va.is_none() {
            self.loaded_table_va = table_in_segment(header, self.elf.program_table());
        }

        Ok(())
    }

    fn finish(self) -> Result<LinuxProgram<'a>, LinuxProgramError> {
        let span = self
            .span
            .ok_or(LinuxProgramError::Layout(ERROR_NO_SEGMENTS))?;
        let placement = match self.elf.kind() {
            ElfKind::Exec => Placement::Fixed,
            ElfKind::Dyn => Placement::Relocatable { align: self.align },
        };
        let program_table = self
            .header_va
            .or(self.loaded_table_va)
            .map(|va| ProgramTable {
                va,
                entry_size: PROGRAM_ENTRY_SIZE,
                count: self.elf.program_table().count,
            });

        Ok(LinuxProgram {
            elf: self.elf,
            placement,
            span,
            program_table,
        })
    }
}

impl From<ElfError> for LinuxProgramError {
    fn from(error: ElfError) -> Self {
        Self::Elf(error)
    }
}

pub fn decode(data: &[u8]) -> Result<LinuxProgram<'_>, LinuxProgramError> {
    let elf = ElfFile::parse(data)?;
    let mut scan = HeaderScan::new(elf);
    for header in elf.program_headers() {
        scan.add(header)?;
    }

    scan.finish()
}

fn load_segment<'a>(
    elf: &ElfFile<'a>,
    header: ProgramHeader,
) -> Result<LoadSegment<'a>, LinuxProgramError> {
    let access = access(header.flags)?;
    if header.file_size > header.mem_size {
        return Err(LinuxProgramError::Layout(ERROR_SEGMENT_FILE_SIZE));
    }
    let start = header.va_base - header.va_base % PAGE_SIZE;
    // Сегмент без памяти не занимает страниц.
    let end = if header.mem_size == 0 {
        start
    } else {
        header
            .va_base
            .checked_add(header.mem_size)
            .and_then(|end| end.checked_next_multiple_of(PAGE_SIZE))
            .ok_or(LinuxProgramError::Layout(ERROR_SEGMENT_END))?
    };
    let bytes =
        elf.bytes(header.offset, header.file_size)
            .ok_or(LinuxProgramError::OutOfBounds {
                offset: header.offset,
                size: header.file_size,
            })?;

    Ok(LoadSegment {
        pages: start..end,
        bytes_va: header.va_base,
        bytes,
        access,
    })
}

fn extend_span(
    span: Option<Range<u64>>,
    pages: Range<u64>,
) -> Result<Range<u64>, LinuxProgramError> {
    match span {
        None => Ok(pages),
        // Копия байтов даёт странице одни права, поэтому сегменты не делят страниц.
        Some(span) if pages.start >= span.end => Ok(span.start..pages.end),
        Some(_) => Err(LinuxProgramError::Layout(ERROR_SEGMENT_ORDER)),
    }
}

fn access(flags: u32) -> Result<Access, LinuxProgramError> {
    // Память процесса не бывает доступна на запись или исполнение без чтения, поэтому флаги
    // без `PF_R` получают чтение.
    match (flags & PF_W != 0, flags & PF_X != 0) {
        (true, true) => Err(LinuxProgramError::WriteExecute),
        (true, false) => Ok(Access::ReadWrite),
        (false, true) => Ok(Access::ReadExecute),
        (false, false) if flags & PF_R != 0 => Ok(Access::Read),
        (false, false) => Ok(Access::None),
    }
}

fn table_in_segment(header: ProgramHeader, table: ProgramTableExtent) -> Option<u64> {
    let offset = table.offset;
    let size = u64::from(table.count) * u64::from(PROGRAM_ENTRY_SIZE);
    let inside = offset >= header.offset
        && offset.checked_add(size)? <= header.offset.checked_add(header.file_size)?;

    inside.then(|| header.va_base.checked_add(offset - header.offset))?
}
