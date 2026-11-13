//! Блок ChaCha20 по RFC 8439.

pub(crate) const KEY_WORDS: usize = 8;

pub(crate) const BLOCK_BYTES: usize = 64;

const CONSTANTS: [u32; 4] = [0x6170_7865, 0x3320_646e, 0x7962_2d32, 0x6b20_6574];

const DOUBLE_ROUNDS: usize = 10;

pub(crate) fn block(key: &[u32; KEY_WORDS], counter: u32, nonce: [u32; 3]) -> [u8; BLOCK_BYTES] {
    let [k0, k1, k2, k3, k4, k5, k6, k7] = *key;
    let [c0, c1, c2, c3] = CONSTANTS;
    let [n0, n1, n2] = nonce;
    let initial = [
        c0, c1, c2, c3, k0, k1, k2, k3, k4, k5, k6, k7, counter, n0, n1, n2,
    ];
    let mut state = initial;
    for _ in 0..DOUBLE_ROUNDS {
        double_round(&mut state);
    }

    let mut out = [0; BLOCK_BYTES];
    for ((chunk, word), start) in out
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(state)
        .zip(initial)
    {
        *chunk = word.wrapping_add(start).to_le_bytes();
    }

    out
}

fn double_round(state: &mut [u32; 16]) {
    // Индексы - константы раунда, каждый меньше длины массива состояния.
    quarter_round(state, 0, 4, 8, 12);
    quarter_round(state, 1, 5, 9, 13);
    quarter_round(state, 2, 6, 10, 14);
    quarter_round(state, 3, 7, 11, 15);
    quarter_round(state, 0, 5, 10, 15);
    quarter_round(state, 1, 6, 11, 12);
    quarter_round(state, 2, 7, 8, 13);
    quarter_round(state, 3, 4, 9, 14);
}

#[allow(clippy::indexing_slicing)]
fn quarter_round(state: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
    state[a] = state[a].wrapping_add(state[b]);
    state[d] = (state[d] ^ state[a]).rotate_left(16);
    state[c] = state[c].wrapping_add(state[d]);
    state[b] = (state[b] ^ state[c]).rotate_left(12);
    state[a] = state[a].wrapping_add(state[b]);
    state[d] = (state[d] ^ state[a]).rotate_left(8);
    state[c] = state[c].wrapping_add(state[d]);
    state[b] = (state[b] ^ state[c]).rotate_left(7);
}

#[cfg(test)]
mod tests {
    use super::*;

    // RFC 8439, раздел 2.3.2.
    #[test]
    fn block_matches_rfc_vector() {
        let mut key = [0; KEY_WORDS];
        for (index, word) in key.iter_mut().enumerate() {
            let base = u8::try_from(index * 4).unwrap();
            *word = u32::from_le_bytes([base, base + 1, base + 2, base + 3]);
        }
        let nonce = [0x0900_0000, 0x4a00_0000, 0];

        let out = block(&key, 1, nonce);

        let expected: [u8; BLOCK_BYTES] = [
            0x10, 0xf1, 0xe7, 0xe4, 0xd1, 0x3b, 0x59, 0x15, 0x50, 0x0f, 0xdd, 0x1f, 0xa3, 0x20,
            0x71, 0xc4, 0xc7, 0xd1, 0xf4, 0xc7, 0x33, 0xc0, 0x68, 0x03, 0x04, 0x22, 0xaa, 0x9a,
            0xc3, 0xd4, 0x6c, 0x4e, 0xd2, 0x82, 0x64, 0x46, 0x07, 0x9f, 0xaa, 0x09, 0x14, 0xc2,
            0xd7, 0x05, 0xd9, 0x8b, 0x02, 0xa2, 0xb5, 0x12, 0x9c, 0xd1, 0xde, 0x16, 0x4e, 0xb9,
            0xcb, 0xd0, 0x83, 0xe8, 0xa2, 0x50, 0x3c, 0x4e,
        ];
        assert_eq!(out, expected);
    }
}
