//! Чтение ELF64 для AArch64 в порядке байт little-endian без аллокации.
//!
//! [`ElfFile::parse`] проверяет заголовок файла и границы таблицы программных заголовков и
//! принимает виды `ET_EXEC` и `ET_DYN`. [`ElfFile`] отдаёт вид файла, точку входа, положение
//! и записи таблицы программных заголовков и диапазон байт секции по имени. Допустимый вид
//! файла, права сегментов, выравнивание их смещений и смысл секций определяет вызывающий.

#![cfg_attr(not(test), no_std)]

mod file;

pub use file::{
    ELF_HEADER_SIZE, ELF_MAGIC, ELFCLASS64, ELFDATA2LSB, EM_AARCH64, ERROR_MACHINE, ERROR_TYPE,
    ET_DYN, ET_EXEC, EV_CURRENT, ElfError, ElfFile, ElfKind, FILE_MACHINE, FILE_PROGRAM_COUNT,
    FILE_SECTION_TABLE, FILE_TYPE, PF_R, PF_W, PF_X, PROGRAM_FILE_SIZE, PROGRAM_HEADER_SIZE,
    PROGRAM_KIND, PROGRAM_MEM_SIZE, PROGRAM_OFFSET, PROGRAM_VA_BASE, PT_GNU_STACK, PT_INTERP,
    PT_LOAD, PT_PHDR, ProgramHeader, ProgramTableExtent, SECTION_HEADER_SIZE, SECTION_OFFSET,
    SECTION_SIZE,
};
