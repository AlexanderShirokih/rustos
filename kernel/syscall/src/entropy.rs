//! Пул энтропии системы: один генератор `entropy` на ядро под замком.
//!
//! Каждая выдача и каждое подмешивание добавляют к входу монотонное время ядра.

use entropy::Generator;
use kbase::{LockCell, MutexCell};

const INPUT_BYTES: usize = 32;

const WORD_BYTES: usize = 8;

static POOL: MutexCell<Generator> = MutexCell::new(Generator::unseeded());

/// Подмешивает в пул байты загрузочного засева блоками по 256 бит, последний неполный блок
/// дополняется нулями.
pub fn seed(bytes: &[u8]) {
    seed_blocks(bytes).for_each(mix);
}

pub(crate) fn mix_words(words: [u64; 4]) {
    let mut input = [0; INPUT_BYTES];
    for (target, word) in input.as_chunks_mut::<WORD_BYTES>().0.iter_mut().zip(words) {
        *target = word.to_le_bytes();
    }
    mix(input);
}

pub(crate) fn draw() -> u64 {
    let time = now_input();
    let mut out = [0; WORD_BYTES];
    POOL.with_lock(|pool| {
        pool.mix(&time);
        pool.fill(&mut out);
    });

    u64::from_le_bytes(out)
}

fn mix(mut input: [u8; INPUT_BYTES]) {
    for (byte, time) in input.iter_mut().zip(now_input()) {
        *byte ^= time;
    }
    POOL.with_lock(|pool| pool.mix(&input));
}

fn seed_blocks(bytes: &[u8]) -> impl Iterator<Item = [u8; INPUT_BYTES]> + '_ {
    bytes.chunks(INPUT_BYTES).map(|chunk| {
        let mut input = [0; INPUT_BYTES];
        if let Some(target) = input.get_mut(..chunk.len()) {
            target.copy_from_slice(chunk);
        }

        input
    })
}

fn now_input() -> [u8; INPUT_BYTES] {
    let mut input = [0; INPUT_BYTES];
    if let Some(time) = input.first_chunk_mut::<WORD_BYTES>() {
        *time = capability::runtime().now_ns().to_le_bytes();
    }

    input
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seed_splits_into_blocks_and_pads_the_last_one() {
        let bytes: [u8; 40] = core::array::from_fn(|index| u8::try_from(index + 1).unwrap());

        let blocks: std::vec::Vec<_> = seed_blocks(&bytes).collect();

        let mut tail = [0; INPUT_BYTES];
        tail[..8].copy_from_slice(&bytes[32..]);
        assert_eq!(blocks, [bytes[..32].try_into().unwrap(), tail]);
    }
}
