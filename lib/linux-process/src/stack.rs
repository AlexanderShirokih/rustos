use alloc::vec::Vec;

use crate::auxv::{AT_EXECFN, AT_NULL, AT_RANDOM};

const WORD_BYTES: usize = 8;
const STACK_ALIGN: u64 = 16;
const RANDOM_BYTES: usize = 16;

/// Содержимое начального стека.
#[derive(Debug, Clone, Copy)]
pub struct StackInput<'a> {
    pub arguments: &'a [&'a [u8]],
    pub environment: &'a [&'a [u8]],
    /// Пары auxv без `AT_RANDOM`, `AT_EXECFN` и `AT_NULL`.
    pub vector: &'a [(u64, u64)],
    pub random: [u8; RANDOM_BYTES],
    pub path: &'a [u8],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StackError {
    /// Образ стека не помещается в память стека.
    TooSmall,
}

struct Image<'m> {
    memory: &'m mut [u8],
    base: u64,
    top: usize,
}

impl Image<'_> {
    fn address(&self, offset: usize) -> Result<u64, StackError> {
        let offset = u64::try_from(offset).map_err(|_| StackError::TooSmall)?;
        self.base.checked_add(offset).ok_or(StackError::TooSmall)
    }

    fn push(&mut self, bytes: &[u8], terminated: bool) -> Result<u64, StackError> {
        let length = bytes.len() + usize::from(terminated);
        let start = self.top.checked_sub(length).ok_or(StackError::TooSmall)?;
        let target = self
            .memory
            .get_mut(start..self.top)
            .ok_or(StackError::TooSmall)?;
        let (body, terminator) = target.split_at_mut(bytes.len());
        body.copy_from_slice(bytes);
        terminator.fill(0);
        self.top = start;

        self.address(start)
    }

    fn push_words(&mut self, words: &[u64]) -> Result<u64, StackError> {
        let words_bytes = words.len() * WORD_BYTES;
        let lowest = self.address(
            self.top
                .checked_sub(words_bytes)
                .ok_or(StackError::TooSmall)?,
        )?;
        let start = lowest - lowest % STACK_ALIGN;
        let offset = start.checked_sub(self.base).ok_or(StackError::TooSmall)?;
        let offset = usize::try_from(offset).map_err(|_| StackError::TooSmall)?;
        let target = self
            .memory
            .get_mut(offset..offset + words_bytes)
            .ok_or(StackError::TooSmall)?;
        for (slot, word) in target.as_chunks_mut::<WORD_BYTES>().0.iter_mut().zip(words) {
            slot.copy_from_slice(&word.to_le_bytes());
        }
        self.top = offset;

        Ok(start)
    }
}

/// Пишет образ начального стека Linux в конец `memory`, отображённой по адресу `base`, и
/// возвращает начальный `sp`, кратный 16. По `sp` лежат `argc`, указатели аргументов, нуль,
/// указатели окружения, нуль и auxv из пар `vector`, `AT_RANDOM` с адресом байтов `random`,
/// `AT_EXECFN` с адресом пути и `AT_NULL`.
pub fn write_initial_stack(
    memory: &mut [u8],
    base: u64,
    input: &StackInput<'_>,
) -> Result<u64, StackError> {
    let top = memory.len();
    let mut image = Image { memory, base, top };

    let path = image.push(input.path, true)?;
    let random = image.push(&input.random, false)?;
    let arguments = push_strings(&mut image, input.arguments)?;
    let environment = push_strings(&mut image, input.environment)?;

    let mut words = Vec::new();
    words.push(u64::try_from(arguments.len()).map_err(|_| StackError::TooSmall)?);
    words.extend(arguments);
    words.push(0);
    words.extend(environment);
    words.push(0);
    for (tag, value) in input.vector {
        words.extend([*tag, *value]);
    }
    words.extend([AT_RANDOM, random, AT_EXECFN, path, AT_NULL, 0]);
    let sp = image.push_words(&words)?;

    Ok(sp)
}

fn push_strings(image: &mut Image<'_>, strings: &[&[u8]]) -> Result<Vec<u64>, StackError> {
    strings
        .iter()
        .map(|string| image.push(string, true))
        .collect()
}

#[cfg(test)]
mod tests {
    use std::vec::Vec;

    use super::*;
    use crate::auxv::{AT_PAGESZ, AT_PHNUM};

    const BASE: u64 = 0x7000_0000;
    const MEMORY_BYTES: usize = 4096;
    const ARGUMENTS: [&[u8]; 3] = [b"/guests/start", b"one", b"two"];
    const ENVIRONMENT: [&[u8]; 1] = [b"NAME=value"];
    const VECTOR: [(u64, u64); 2] = [(AT_PAGESZ, 4096), (AT_PHNUM, 9)];
    const RANDOM: [u8; RANDOM_BYTES] = *b"0123456789abcdef";
    const PATH: &[u8] = b"/boot/guests/start";

    struct Stack {
        memory: Vec<u8>,
        sp: u64,
    }

    impl Stack {
        fn word(&self, index: u64) -> u64 {
            let offset = usize::try_from(self.sp - BASE + index * 8).unwrap();
            u64::from_le_bytes(self.memory[offset..offset + 8].try_into().unwrap())
        }

        fn string(&self, address: u64) -> &[u8] {
            let start = usize::try_from(address - BASE).unwrap();
            let length = self.memory[start..]
                .iter()
                .position(|byte| *byte == 0)
                .unwrap();
            &self.memory[start..start + length]
        }

        fn bytes(&self, address: u64, length: usize) -> &[u8] {
            let start = usize::try_from(address - BASE).unwrap();
            &self.memory[start..start + length]
        }
    }

    fn input() -> StackInput<'static> {
        StackInput {
            arguments: &ARGUMENTS,
            environment: &ENVIRONMENT,
            vector: &VECTOR,
            random: RANDOM,
            path: PATH,
        }
    }

    fn written() -> Stack {
        let mut memory = std::vec![0xAA; MEMORY_BYTES];
        let sp = write_initial_stack(&mut memory, BASE, &input()).unwrap();
        Stack { memory, sp }
    }

    #[test]
    fn stack_pointer_is_aligned_to_sixteen() {
        assert_eq!(written().sp % 16, 0);
    }

    #[test]
    fn arguments_and_environment_follow_the_count_with_null_ends() {
        let stack = written();
        let argc = stack.word(0);
        let arguments: Vec<&[u8]> = (1..=argc)
            .map(|index| stack.string(stack.word(index)))
            .collect();

        assert_eq!(arguments, ARGUMENTS);
        assert_eq!(stack.word(argc + 1), 0);
        assert_eq!(stack.string(stack.word(argc + 2)), ENVIRONMENT[0]);
        assert_eq!(stack.word(argc + 3), 0);
    }

    #[test]
    fn vector_holds_the_given_pairs_random_bytes_path_and_null() {
        let stack = written();
        let first = stack.word(0) + 4;
        let pairs: Vec<(u64, u64)> = (0..5)
            .map(|pair| {
                (
                    stack.word(first + pair * 2),
                    stack.word(first + pair * 2 + 1),
                )
            })
            .collect();

        assert_eq!(pairs[..2], VECTOR);
        assert_eq!(pairs[2].0, AT_RANDOM);
        assert_eq!(stack.bytes(pairs[2].1, RANDOM_BYTES), RANDOM);
        assert_eq!(pairs[3].0, AT_EXECFN);
        assert_eq!(stack.string(pairs[3].1), PATH);
        assert_eq!(pairs[4], (AT_NULL, 0));
    }

    #[test]
    fn memory_smaller_than_the_image_is_refused() {
        let mut memory = std::vec![0; 128];

        assert_eq!(
            write_initial_stack(&mut memory, BASE, &input()),
            Err(StackError::TooSmall)
        );
    }
}
