//! Слоты состояния открытых узлов в хвосте страницы кольца ответов сессии.
//!
//! Сервер публикует размер и поколение хранилища каждого читаемого дескриптора файла в слоте с
//! номером слота дескриптора. Слот состоит из трёх слов `u64`. Слово `seq` равно нулю у
//! неопубликованного слота, нечётно на время изменяющей узел операции и чётно у опубликованного
//! состояния. Нулевое поколение значит, что клиент не читает байты узла напрямую.

use core::{
    mem::size_of,
    sync::atomic::{AtomicU64, Ordering, fence},
};

use crate::IO_FRAME_BYTES;

/// Длина страницы каждого кольца обмена.
pub const IO_RING_BYTES: usize = syscall::PAGE_SIZE;

/// Число слотов на странице ответов и предел дескрипторов одной сессии.
pub const NODE_SLOT_COUNT: usize = 64;

/// Число слов `u64` в слоте.
pub const NODE_SLOT_WORDS: usize = 3;

/// Смещение первого слота от начала страницы ответов.
pub const NODE_SLOTS_OFFSET: usize =
    IO_RING_BYTES - NODE_SLOT_COUNT * NODE_SLOT_WORDS * size_of::<u64>();

/// Длина кольца ответов. Кольцо занимает префикс страницы до слотов.
pub const IO_RESPONSE_RING_BYTES: usize = NODE_SLOTS_OFFSET;

const RESPONSE_RING_CAPACITY: usize = 8;

const _: () = assert!(
    ::io::SpscRing::region_bytes(RESPONSE_RING_CAPACITY, IO_FRAME_BYTES) <= IO_RESPONSE_RING_BYTES
);

/// Индекс слова `seq` в слоте.
pub const SEQ: usize = 0;

/// Индекс слова размера узла в слоте.
pub const SIZE: usize = 1;

/// Индекс слова поколения хранилища в слоте.
pub const GENERATION: usize = 2;

/// Опубликованное состояние узла.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NodeState {
    /// Длина файла в байтах.
    pub size: u64,
    /// Поколение хранилища узла либо ноль без прямого пути к байтам.
    pub generation: u64,
}

/// Запись слотов в хвост страницы ответов, начиная со смещения [`NODE_SLOTS_OFFSET`].
///
/// Читатель загружает `seq` (`Relaxed`) и выполняет `fence(Acquire)`, затем загружает размер и
/// поколение, выполняет `fence(Acquire)` и загружает `seq` снова. Значение принято, если оба
/// `seq` равны, чётны и не равны нулю.
pub struct NodeSlotWriter<'a>(&'a [AtomicU64]);

impl<'a> NodeSlotWriter<'a> {
    /// Запись над словами хвоста страницы ответов.
    #[must_use]
    pub const fn new(tail: &'a [AtomicU64]) -> Self {
        Self(tail)
    }

    /// Открывает скобку слота нечётным `seq`. Записи после вызова упорядочены после `seq`.
    pub fn begin(&self, slot: u32, seq: u64) {
        if let Some(word) = self.word(slot, SEQ) {
            word.store(seq, Ordering::Relaxed);
            fence(Ordering::Release);
        }
    }

    /// Публикует состояние `state` под чётным `seq`.
    pub fn publish(&self, slot: u32, seq: u64, state: NodeState) {
        let (Some(sequence), Some(size), Some(generation)) = (
            self.word(slot, SEQ),
            self.word(slot, SIZE),
            self.word(slot, GENERATION),
        ) else {
            return;
        };

        size.store(state.size, Ordering::Relaxed);
        generation.store(state.generation, Ordering::Relaxed);
        sequence.store(seq, Ordering::Release);
    }

    /// Снимает публикацию слота нулевым `seq` и обнуляет его поля.
    pub fn clear(&self, slot: u32) {
        self.begin(slot, 0);
        for field in [SIZE, GENERATION] {
            if let Some(word) = self.word(slot, field) {
                word.store(0, Ordering::Relaxed);
            }
        }
    }

    fn word(&self, slot: u32, field: usize) -> Option<&AtomicU64> {
        let index = word(slot, field)?.checked_sub(NODE_SLOTS_OFFSET / size_of::<u64>())?;
        self.0.get(index)
    }
}

/// Индекс слова `field` слота `slot`, отсчитанный в словах `u64` от начала страницы ответов.
/// `None` означает слот или поле вне разметки.
#[must_use]
pub const fn word(slot: u32, field: usize) -> Option<usize> {
    let slot = slot as usize;
    if slot >= NODE_SLOT_COUNT || field >= NODE_SLOT_WORDS {
        return None;
    }

    Some(NODE_SLOTS_OFFSET / size_of::<u64>() + slot * NODE_SLOT_WORDS + field)
}

#[cfg(test)]
mod tests {
    use std::vec::Vec;

    use super::*;

    fn tail() -> Vec<AtomicU64> {
        (0..NODE_SLOT_COUNT * NODE_SLOT_WORDS)
            .map(|_| AtomicU64::new(7))
            .collect()
    }

    fn slot(words: &[AtomicU64], slot: usize) -> [u64; NODE_SLOT_WORDS] {
        core::array::from_fn(|field| words[slot * NODE_SLOT_WORDS + field].load(Ordering::Relaxed))
    }

    #[test]
    fn slots_fill_the_tail_of_the_response_page() {
        assert_eq!(word(0, SEQ), Some(NODE_SLOTS_OFFSET / 8));
        assert_eq!(
            word(NODE_SLOT_COUNT as u32 - 1, GENERATION),
            Some(IO_RING_BYTES / 8 - 1)
        );
        assert_eq!(word(NODE_SLOT_COUNT as u32, SEQ), None);
        assert_eq!(word(0, NODE_SLOT_WORDS), None);
    }

    #[test]
    fn publish_writes_only_its_slot() {
        let words = tail();
        let writer = NodeSlotWriter::new(&words);

        writer.publish(
            3,
            4,
            NodeState {
                size: 11,
                generation: 5,
            },
        );

        assert_eq!(slot(&words, 3), [4, 11, 5]);
        assert_eq!(slot(&words, 2), [7; NODE_SLOT_WORDS]);
        assert_eq!(slot(&words, 4), [7; NODE_SLOT_WORDS]);
    }

    #[test]
    fn begin_changes_only_seq() {
        let words = tail();
        let writer = NodeSlotWriter::new(&words);

        writer.begin(1, 9);

        assert_eq!(slot(&words, 1), [9, 7, 7]);
    }

    #[test]
    fn clear_zeroes_the_slot_and_keeps_its_neighbours() {
        let words = tail();
        let writer = NodeSlotWriter::new(&words);

        writer.clear(5);

        assert_eq!(slot(&words, 5), [0; NODE_SLOT_WORDS]);
        assert_eq!(slot(&words, 4), [7; NODE_SLOT_WORDS]);
        assert_eq!(slot(&words, 6), [7; NODE_SLOT_WORDS]);
    }

    #[test]
    fn a_slot_outside_the_layout_is_ignored() {
        let words = tail();
        let writer = NodeSlotWriter::new(&words);

        writer.clear(NODE_SLOT_COUNT as u32);

        assert!(words.iter().all(|word| word.load(Ordering::Relaxed) == 7));
    }
}
