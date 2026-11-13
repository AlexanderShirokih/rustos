//! Генератор со стиранием ключа после каждой операции.

use crate::chacha::{self, BLOCK_BYTES, KEY_WORDS};

const KEY_BYTES: usize = KEY_WORDS * 4;

/// Генератор случайных байтов на ChaCha20.
///
/// Каждая операция заменяет ключ блоком от прежнего ключа. По выданным байтам и новому ключу
/// прежний ключ и выданный раньше поток не восстанавливаются.
pub struct Generator {
    key: [u32; KEY_WORDS],
    counter: u64,
}

impl Generator {
    /// Генератор с нулевым ключом. До подмешивания его выдача предсказуема.
    pub const fn unseeded() -> Self {
        Self {
            key: [0; KEY_WORDS],
            counter: 0,
        }
    }

    /// Подмешивает 256 бит, заменяя ключ блоком от `key ^ input`.
    pub fn mix(&mut self, input: &[u8; KEY_BYTES]) {
        for (word, bytes) in self.key.iter_mut().zip(input.as_chunks::<4>().0) {
            *word ^= u32::from_le_bytes(*bytes);
        }
        self.rekey();
    }

    /// Заполняет буфер и заменяет ключ следующим блоком.
    pub fn fill(&mut self, out: &mut [u8]) {
        for chunk in out.chunks_mut(BLOCK_BYTES) {
            let block = self.next_block();
            if let Some(source) = block.get(..chunk.len()) {
                chunk.copy_from_slice(source);
            }
        }
        self.rekey();
    }

    fn rekey(&mut self) {
        let block = self.next_block();
        for (word, bytes) in self.key.iter_mut().zip(block.as_chunks::<4>().0) {
            *word = u32::from_le_bytes(*bytes);
        }
    }

    fn next_block(&mut self) -> [u8; BLOCK_BYTES] {
        let counter = self.counter;
        self.counter = self.counter.wrapping_add(1);
        let [b0, b1, b2, b3, b4, b5, b6, b7] = counter.to_le_bytes();
        let nonce = [
            u32::from_le_bytes([b0, b1, b2, b3]),
            u32::from_le_bytes([b4, b5, b6, b7]),
            0,
        ];

        chacha::block(&self.key, 0, nonce)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Ожидаемые байты посчитаны независимой реализацией ChaCha20: засев нулевого ключа
    // байтами 0..32 и две выдачи по 32 байта.
    #[test]
    fn fills_match_the_reference_stream() {
        let mut generator = Generator::unseeded();
        generator.mix(&core::array::from_fn(|index| u8::try_from(index).unwrap()));
        let mut first = [0; 32];
        let mut second = [0; 32];

        generator.fill(&mut first);
        generator.fill(&mut second);

        assert_eq!(
            first,
            [
                0x1f, 0xc7, 0xec, 0xe0, 0x20, 0x6c, 0x2b, 0x12, 0xa6, 0x55, 0x6e, 0x3c, 0x89, 0x98,
                0x58, 0xfb, 0x91, 0x25, 0x79, 0xcf, 0xd5, 0x8f, 0x4b, 0x68, 0xaf, 0x67, 0x4f, 0x4c,
                0x99, 0x5c, 0xce, 0xae,
            ]
        );
        assert_eq!(
            second,
            [
                0x24, 0x5c, 0x66, 0x0c, 0xf3, 0x07, 0xd2, 0x30, 0xb9, 0x7d, 0x4e, 0x9b, 0x9d, 0xc1,
                0x2a, 0x77, 0x12, 0xcb, 0x37, 0x6e, 0xf2, 0x09, 0xce, 0x3f, 0x00, 0x7c, 0x18, 0xb7,
                0xc6, 0xbf, 0xf4, 0xe5,
            ]
        );
    }
}
