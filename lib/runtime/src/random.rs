//! Случайные байты процесса.
//!
//! Генератор процесса - ChaCha20 из `entropy`, засеянный 256 битами пула энтропии системы при
//! первом обращении. После каждой выдачи ключ генератора заменяется, и по выданным байтам
//! выданные раньше не восстанавливаются. Обращения потоков идут под замком и получают
//! непересекающиеся байты. Потомок процесса не наследует состояние и сам засевает генератор.

use entropy::Generator;

use crate::{entropy_draw, sync::Mutex};

const SEED_WORDS: usize = 4;

static GENERATOR: Mutex<Option<Generator>> = Mutex::new(None);

/// Заполняет буфер случайными байтами генератора процесса.
///
/// Отказ выдачи пула при засеве завершает процесс паникой. У генератора нет запасного засева.
pub fn fill_bytes(bytes: &mut [u8]) {
    let mut generator = GENERATOR.lock();
    generator.get_or_insert_with(seeded).fill(bytes);
}

fn seeded() -> Generator {
    let mut seed = [0; SEED_WORDS * 8];
    for chunk in seed.as_chunks_mut::<8>().0 {
        *chunk = draw().to_le_bytes();
    }
    let mut generator = Generator::unseeded();
    generator.mix(&seed);

    generator
}

#[allow(clippy::panic)]
fn draw() -> u64 {
    match entropy_draw() {
        Ok(bits) => bits,
        Err(error) => panic!("entropy draw failed: {error:?}"),
    }
}
