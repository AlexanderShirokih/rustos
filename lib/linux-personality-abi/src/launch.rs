//! Блок запуска начинается заголовком из шести слов little-endian. За ним лежат путь, аргументы
//! и переменные окружения, каждая строка с завершающим нулём, затем байты программы с
//! выравниванием `PROGRAM_ALIGN`.
//!
//! Слова заголовка по порядку хранят pid, число аргументов, число переменных, длину строк,
//! смещение программы и её длину. Блок без программы держит нулевые смещение и длину.

use alloc::vec::Vec;

const HEADER_WORDS: usize = 6;
const WORD_BYTES: usize = 4;
const HEADER_BYTES: usize = HEADER_WORDS * WORD_BYTES;
const PROGRAM_ALIGN: usize = 16;

/// Блок запуска, разобранный из заимствованных байтов.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LaunchBlock<'a> {
    pid: i32,
    path: &'a [u8],
    arguments: Strings<'a>,
    environment: Strings<'a>,
    program: &'a [u8],
}

/// Строки блока без завершающих нулей.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Strings<'a> {
    bytes: &'a [u8],
    count: usize,
}

impl<'a> LaunchBlock<'a> {
    /// Разбирает блок. `None` означает строку без завершающего нуля, счётчик, не совпадающий с
    /// числом строк, или программу за границей `bytes`.
    pub fn decode(bytes: &'a [u8]) -> Option<Self> {
        let (header, rest) = bytes.split_at_checked(HEADER_BYTES)?;
        let [pid, sizes @ ..] = header_words(header);
        let [
            arguments,
            environment,
            strings_bytes,
            program_offset,
            program_bytes,
        ] = sizes_of(sizes)?;
        let (path, arguments, environment) =
            split_strings(rest.get(..strings_bytes)?, arguments, environment)?;
        let program = program_bytes_of(
            bytes,
            HEADER_BYTES + strings_bytes,
            program_offset,
            program_bytes,
        )?;

        Some(Self {
            pid: pid.cast_signed(),
            path,
            arguments,
            environment,
            program,
        })
    }

    pub const fn pid(&self) -> i32 {
        self.pid
    }

    pub const fn path(&self) -> &'a [u8] {
        self.path
    }

    pub const fn arguments(&self) -> Strings<'a> {
        self.arguments
    }

    pub const fn environment(&self) -> Strings<'a> {
        self.environment
    }

    pub const fn program(&self) -> &'a [u8] {
        self.program
    }

    /// Собирает блок с теми же строками, pid `pid` и программой `program`. `None` означает
    /// размер за пределом слова заголовка либо нехватку памяти.
    pub fn with_program(&self, pid: i32, program: &[u8]) -> Option<Vec<u8>> {
        encode(
            pid,
            self.path,
            self.arguments.iter(),
            self.environment.iter(),
            program,
        )
    }
}

impl<'a> Strings<'a> {
    pub fn iter(&self) -> impl Iterator<Item = &'a [u8]> + Clone + use<'a> {
        self.bytes.split(|byte| *byte == 0).take(self.count)
    }
}

/// Собирает блок запроса `spawn` без pid и программы. `None` означает нуль внутри строки,
/// размер за пределом слова заголовка либо нехватку памяти.
pub fn encode_request(path: &[u8], arguments: &[&[u8]], environment: &[&[u8]]) -> Option<Vec<u8>> {
    encode(
        0,
        path,
        arguments.iter().copied(),
        environment.iter().copied(),
        &[],
    )
}

fn encode<'s>(
    pid: i32,
    path: &'s [u8],
    arguments: impl Iterator<Item = &'s [u8]> + Clone,
    environment: impl Iterator<Item = &'s [u8]> + Clone,
    program: &[u8],
) -> Option<Vec<u8>> {
    let strings = core::iter::once(path)
        .chain(arguments.clone())
        .chain(environment.clone());
    let strings_bytes = strings_bytes(strings.clone())?;
    let program_offset = match program.len() {
        0 => 0,
        _ => (HEADER_BYTES + strings_bytes).next_multiple_of(PROGRAM_ALIGN),
    };
    let words = header_of(
        pid,
        [
            arguments.count(),
            environment.count(),
            strings_bytes,
            program_offset,
            program.len(),
        ],
    )?;
    let mut block = Vec::new();
    block
        .try_reserve_exact(program_offset.max(HEADER_BYTES + strings_bytes) + program.len())
        .ok()?;
    for word in words {
        block.extend_from_slice(&word.to_le_bytes());
    }
    for string in strings {
        block.extend_from_slice(string);
        block.push(0);
    }
    block.resize(program_offset.max(block.len()), 0);
    block.extend_from_slice(program);

    Some(block)
}

fn strings_bytes<'s>(strings: impl Iterator<Item = &'s [u8]>) -> Option<usize> {
    strings
        .map(|string| (!string.contains(&0)).then_some(string.len() + 1))
        .sum()
}

fn header_of(pid: i32, sizes: [usize; HEADER_WORDS - 1]) -> Option<[u32; HEADER_WORDS]> {
    let mut words = [pid.cast_unsigned(); HEADER_WORDS];
    for (word, size) in words.iter_mut().skip(1).zip(sizes) {
        *word = u32::try_from(size).ok()?;
    }

    Some(words)
}

fn sizes_of(words: [u32; HEADER_WORDS - 1]) -> Option<[usize; HEADER_WORDS - 1]> {
    let mut sizes = [0; HEADER_WORDS - 1];
    for (size, word) in sizes.iter_mut().zip(words) {
        *size = usize::try_from(word).ok()?;
    }

    Some(sizes)
}

fn header_words(header: &[u8]) -> [u32; HEADER_WORDS] {
    let mut words = [0; HEADER_WORDS];
    for (word, raw) in words.iter_mut().zip(header.as_chunks::<WORD_BYTES>().0) {
        *word = u32::from_le_bytes(*raw);
    }

    words
}

fn split_strings(
    strings: &[u8],
    argument_count: usize,
    environment_count: usize,
) -> Option<(&[u8], Strings<'_>, Strings<'_>)> {
    let (path, strings) = take_strings(strings, 1)?;
    let (arguments, strings) = take_strings(strings, argument_count)?;
    let (environment, strings) = take_strings(strings, environment_count)?;

    strings
        .is_empty()
        .then_some((path.iter().next()?, arguments, environment))
}

fn program_bytes_of(
    bytes: &[u8],
    strings_end: usize,
    offset: usize,
    length: usize,
) -> Option<&[u8]> {
    match (offset, length) {
        (0, 0) => Some(&[]),
        _ if offset < strings_end => None,
        _ => bytes.get(offset..offset.checked_add(length)?),
    }
}

fn take_strings(bytes: &[u8], count: usize) -> Option<(Strings<'_>, &[u8])> {
    let mut rest = bytes;
    for _ in 0..count {
        let end = rest.iter().position(|byte| *byte == 0)?;
        rest = rest.get(end + 1..)?;
    }
    let (taken, rest) = bytes.split_at_checked(bytes.len() - rest.len())?;

    Some((
        Strings {
            bytes: taken,
            count,
        },
        rest,
    ))
}

#[cfg(test)]
mod tests {
    use std::vec::Vec;

    use super::*;

    const PATH: &[u8] = b"/boot/guests/start";
    const ARGUMENTS: [&[u8]; 2] = [b"first", b""];
    const ENVIRONMENT: [&[u8]; 1] = [b"NAME=value"];
    const PROGRAM: &[u8] = b"\x7fELF program bytes";

    fn request() -> Vec<u8> {
        encode_request(PATH, &ARGUMENTS, &ENVIRONMENT).unwrap()
    }

    fn set_word(block: &mut [u8], index: usize, value: u32) {
        block[index * WORD_BYTES..(index + 1) * WORD_BYTES].copy_from_slice(&value.to_le_bytes());
    }

    #[test]
    fn a_block_with_a_program_comes_back_with_its_strings() {
        let request = request();
        let requested = LaunchBlock::decode(&request).unwrap();
        let block = requested.with_program(7, PROGRAM).unwrap();
        let decoded = LaunchBlock::decode(&block).unwrap();

        assert_eq!(requested.pid(), 0);
        assert!(requested.program().is_empty());
        assert_eq!(decoded.pid(), 7);
        assert_eq!(decoded.path(), PATH);
        assert_eq!(decoded.arguments().iter().collect::<Vec<_>>(), ARGUMENTS);
        assert_eq!(
            decoded.environment().iter().collect::<Vec<_>>(),
            ENVIRONMENT
        );
        assert_eq!(decoded.program(), PROGRAM);
    }

    #[test]
    fn a_string_without_its_terminating_zero_is_rejected() {
        let mut block = request();
        let last = block.len() - 1;
        block[last] = b'x';

        assert_eq!(LaunchBlock::decode(&block), None);
    }

    #[test]
    fn a_count_beyond_the_strings_is_rejected() {
        let mut block = request();
        set_word(&mut block, 1, 3);

        assert_eq!(LaunchBlock::decode(&block), None);
    }

    #[test]
    fn a_program_past_the_region_is_rejected() {
        let mut block = LaunchBlock::decode(&request())
            .unwrap()
            .with_program(1, PROGRAM)
            .unwrap();
        let length = u32::try_from(PROGRAM.len()).unwrap();
        set_word(&mut block, 5, length + 1);

        assert_eq!(LaunchBlock::decode(&block), None);
    }

    #[test]
    fn a_program_right_after_aligned_strings_decodes() {
        // Заголовок и путь из восьми байт занимают 32 байта, и программа начинается сразу за ними.
        let request = encode_request(b"/guest7", &[], &[]).unwrap();
        let block = LaunchBlock::decode(&request)
            .unwrap()
            .with_program(1, PROGRAM)
            .unwrap();

        assert_eq!(LaunchBlock::decode(&block).unwrap().program(), PROGRAM);
    }

    #[test]
    fn a_zero_inside_a_string_is_not_encoded() {
        assert_eq!(encode_request(b"a\0b", &[], &[]), None);
    }
}
