//! E2E проверка глобального heap процесса из EL0: small-path, passthrough,
//! многопоточная контенция и возврат блоков, освобождённых другим потоком.

use alloc::{boxed::Box, string::String, vec::Vec};
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

use runtime::{Timeout, spawn};

use crate::{fixture_protocol::OP_HEAP_HANDOFF, resource_split::check_spare_pages_hold};

const JOIN_TIMEOUT: Timeout = Timeout::from_secs(5);

const HANDOFF_BLOCKS: u64 = 1024;
const HANDOFF_ROUNDS: usize = 4;
const HANDOFF_SLACK_BYTES: u64 = 1024 * 1024;

#[test_harness::test]
fn heap_basic() {
    let mut v: Vec<u64> = Vec::new();
    for i in 0..1000 {
        v.push(i);
    }
    let sum: u64 = v.iter().copied().sum();
    test_harness::check_eq!(sum, 999 * 1000 / 2);

    let boxed = Box::new(0xDEAD_BEEF_u64);
    test_harness::check_eq!(*boxed, 0xDEAD_BEEF_u64);

    let mut s = String::new();
    for _ in 0..64 {
        s.push_str("ab");
    }
    test_harness::check_eq!(s.len(), 128);
}

#[test_harness::test]
fn heap_threshold_boundary() {
    for size in [64 * 1024 - 1, 64 * 1024, 64 * 1024 + 1] {
        let mut v: Vec<u8> = Vec::with_capacity(size);
        v.resize(size, 0xA5);
        test_harness::check_eq!(v.len(), size);
        test_harness::check_eq!(v[0], 0xA5);
        test_harness::check_eq!(v[size - 1], 0xA5);
    }
}

#[test_harness::test]
fn heap_passthrough() {
    const BIG: usize = 128 * 1024;
    for round in 0..8u8 {
        let mut v: Vec<u8> = Vec::with_capacity(BIG);
        v.resize(BIG, round);
        test_harness::check_eq!(v.len(), BIG);
        test_harness::check_eq!(v[0], round);
        test_harness::check_eq!(v[BIG - 1], round);
    }
}

const WORKERS: u64 = 4;
const ITERS: u64 = 200;
const VECTOR_LEN: u64 = 64;

struct ConcurrentShared {
    total: AtomicU64,
}

extern "C" fn churn_worker(arg: usize) -> u32 {
    // SAFETY: arg - адрес ConcurrentShared в кадре спавнящего потока, живой до
    // завершения join, который выполняется до выхода из кадра.
    let shared = unsafe { &*(arg as *const ConcurrentShared) };
    for _ in 0..ITERS {
        let mut v: Vec<u64> = Vec::with_capacity(VECTOR_LEN as usize);
        for i in 0..VECTOR_LEN {
            v.push(i);
        }
        let sum: u64 = v.iter().copied().sum();
        shared.total.fetch_add(sum, Relaxed);
    }
    0
}

#[test_harness::test]
fn heap_concurrent() {
    let shared = ConcurrentShared {
        total: AtomicU64::new(0),
    };
    let arg = (&raw const shared) as usize;
    let mut threads: Vec<_> = Vec::new();
    for _ in 0..WORKERS {
        threads.push(spawn(churn_worker, arg).expect("spawn worker"));
    }
    for thread in threads {
        thread
            .join(JOIN_TIMEOUT)
            .expect("worker joins before timeout");
    }

    let per_iter = VECTOR_LEN * (VECTOR_LEN - 1) / 2;
    let expected = WORKERS * ITERS * per_iter;
    test_harness::check_eq!(shared.total.load(Relaxed), expected);
}

// Кеш освободившего потока должен вернуть блоки в доли при переполнении и выходе.
#[test_harness::test]
fn blocks_freed_by_an_exited_thread_return_to_the_heap() {
    check_spare_pages_hold(
        OP_HEAP_HANDOFF,
        HANDOFF_BLOCKS,
        HANDOFF_SLACK_BYTES,
        HANDOFF_ROUNDS,
    );
}
