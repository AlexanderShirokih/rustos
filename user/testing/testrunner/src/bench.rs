//! Подготовка окна замера.
//!
//! `settle` возвращается, когда уступки процессора `SETTLE_QUIET_NS` подряд возвращаются
//! быстрее `SETTLE_BUSY_YIELD_NS`. Долгая уступка означает, что работал другой поток, например
//! выводивший журнал в UART. Ожидание длится от `SETTLE_MIN_NS` до `SETTLE_MAX_NS`.

use runtime::{Instant, thread_yield};

const SETTLE_MIN_NS: u64 = 5_000_000;

const SETTLE_QUIET_NS: u64 = 2_000_000;

const SETTLE_BUSY_YIELD_NS: u64 = 50_000;

const SETTLE_MAX_NS: u64 = 200_000_000;

pub(crate) fn settle() {
    let begin = Instant::now().as_nanos();
    let mut quiet_since = begin;

    loop {
        let before = Instant::now().as_nanos();
        // Уступка держит процессор занятым, и простой не снижает его частоту к началу окна.
        thread_yield();
        let after = Instant::now().as_nanos();

        if after.saturating_sub(before) > SETTLE_BUSY_YIELD_NS {
            quiet_since = after;
        }

        let elapsed = after.saturating_sub(begin);
        if (elapsed >= SETTLE_MIN_NS && after.saturating_sub(quiet_since) >= SETTLE_QUIET_NS)
            || elapsed >= SETTLE_MAX_NS
        {
            return;
        }
    }
}

pub(crate) fn nanos_per_op(rounds: u64, mut operation: impl FnMut()) -> u64 {
    settle();
    let start = Instant::now();
    for _ in 0..rounds {
        operation();
    }
    let elapsed = Instant::now().as_nanos().saturating_sub(start.as_nanos());

    elapsed / rounds
}
