//! E2E проверка userspace futex из EL0: ожидание по адресу, адресное
//! пробуждение и парковка под контенцией.

use alloc::{sync::Arc, vec::Vec};
use core::{
    sync::atomic::{AtomicU32, Ordering},
    time::Duration,
};

use kernel_objects::Signal;
use runtime::{
    Futex, Instant, JoinHandle, Timeout, Wake, futex_bucket, futex_wait, futex_wait_interleaved,
    futex_wait_without_slot, futex_wake, futex_wake_all, futex_wake_at, spawn_owned, thread_yield,
};
use syscall::SIGNALED;

const JOIN_TIMEOUT: Timeout = Timeout::from_secs(10);

const PARK_LIMIT: Option<Duration> = Some(Duration::from_secs(10));

const PARKED: u32 = 1;

const RELEASED: u32 = 2;

const SETTLE_MS: u64 = 100;

const OBSERVE_MS: u64 = 300;

const WAITERS: usize = 3;

const RUNNERS: u32 = 4;

const LAPS: u32 = 50;

const CELLS: usize = 16;

struct Pack {
    futex: Futex,
    ready: AtomicU32,
    returned: AtomicU32,
}

struct Handoff {
    futex: Futex,
    stopped: AtomicU32,
    reached: Signal,
    wake_done: Signal,
    outcome: AtomicU32,
}

struct Colliding {
    cells: [Futex; CELLS],
    ready: AtomicU32,
    first_outcome: AtomicU32,
    second_outcome: AtomicU32,
}

struct Baton {
    turn: Futex,
    total: AtomicU32,
}

impl Pack {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            futex: Futex::new(PARKED),
            ready: AtomicU32::new(0),
            returned: AtomicU32::new(0),
        })
    }

    fn spawn_waiters(self: &Arc<Self>, count: usize) -> Vec<JoinHandle> {
        (0..count)
            .map(|_| {
                let pack = Arc::clone(self);
                spawn_owned(move || pack.wait_once()).expect("spawn waiter")
            })
            .collect()
    }

    fn wait_once(&self) -> u32 {
        self.ready.fetch_add(1, Ordering::AcqRel);
        let released = futex_wait(&self.futex, PARKED, PARK_LIMIT);
        self.returned
            .fetch_add(u32::from(released), Ordering::AcqRel);
        0
    }

    fn release(&self) {
        self.futex.store(RELEASED, Ordering::Release);
        futex_wake_all(&self.futex);
    }
}

fn pause(millis: u64) {
    let idle = Signal::create().expect("create idle signal");
    let _ = idle.wait(SIGNALED, Timeout::from_millis(millis));
}

fn wait_for(counter: &AtomicU32, target: u32, limit: Timeout) -> bool {
    let started = Instant::now();
    while counter.load(Ordering::Acquire) < target {
        if Instant::now().since(started) > limit {
            return false;
        }
        thread_yield();
    }
    true
}

fn join_all(threads: Vec<JoinHandle>) {
    for thread in threads {
        thread
            .join(JOIN_TIMEOUT)
            .expect("thread joins before timeout");
    }
}

#[test_harness::test]
fn wait_returns_at_once_when_the_value_differs() {
    let futex = Futex::new(RELEASED);
    let started = Instant::now();

    test_harness::check!(futex_wait(&futex, PARKED, PARK_LIMIT));
    test_harness::check!(Instant::now().since(started) < Timeout::from_secs(1));
}

#[test_harness::test]
fn wait_reports_the_timeout_it_was_given() {
    let futex = Futex::new(PARKED);
    let started = Instant::now();

    test_harness::check!(!futex_wait(&futex, PARKED, Some(Duration::from_millis(50))));
    test_harness::check!(Instant::now().since(started) >= Timeout::from_millis(40));
}

#[test_harness::test]
fn wake_addresses_a_parked_waiter() {
    let pack = Pack::new();
    let waiters = pack.spawn_waiters(1);

    test_harness::check!(wait_for(&pack.ready, 1, JOIN_TIMEOUT));
    pause(SETTLE_MS);

    let addressed = futex_wake(&pack.futex);
    let released = wait_for(&pack.returned, 1, Timeout::from_secs(2));

    pack.release();
    join_all(waiters);

    test_harness::check!(addressed);
    test_harness::check!(released);
}

#[test_harness::test]
fn wake_all_releases_every_waiter() {
    let pack = Pack::new();
    let waiters = pack.spawn_waiters(WAITERS);

    test_harness::check!(wait_for(&pack.ready, WAITERS as u32, JOIN_TIMEOUT));
    pause(SETTLE_MS);

    futex_wake_all(&pack.futex);
    let released_in_time = wait_for(&pack.returned, WAITERS as u32, Timeout::from_secs(2));

    pack.release();
    join_all(waiters);

    test_harness::check!(released_in_time);
}

fn run_interleaved_handoff(
    expected_wake: Wake,
    trigger: impl FnOnce(&Handoff) -> bool,
) -> (bool, u32) {
    let shared = Arc::new(Handoff {
        futex: Futex::new(PARKED),
        stopped: AtomicU32::new(0),
        reached: Signal::create().expect("create reached"),
        wake_done: Signal::create().expect("create wake_done"),
        outcome: AtomicU32::new(0),
    });

    let waiter = {
        let shared = Arc::clone(&shared);
        spawn_owned(move || {
            let outcome = futex_wait_interleaved(
                &shared.futex,
                PARKED,
                PARK_LIMIT,
                || shared.stopped.load(Ordering::SeqCst) != 0,
                || {
                    shared.reached.notify_all().expect("report the window");
                    shared
                        .wake_done
                        .wait(SIGNALED, JOIN_TIMEOUT)
                        .expect("wake lands before the park");
                },
            );
            shared
                .outcome
                .store(u32::from(outcome == expected_wake), Ordering::Release);
            0
        })
        .expect("spawn waiter")
    };

    shared
        .reached
        .wait(SIGNALED, JOIN_TIMEOUT)
        .expect("waiter reaches the window");
    let triggered = trigger(&shared);
    shared.wake_done.notify_all().expect("release the waiter");

    waiter
        .join(JOIN_TIMEOUT)
        .expect("waiter joins before timeout");

    (triggered, shared.outcome.load(Ordering::Acquire))
}

#[test_harness::test]
fn wake_inside_the_park_window_is_not_lost() {
    let (addressed, matched) =
        run_interleaved_handoff(Wake::Woken, |shared| futex_wake(&shared.futex));

    test_harness::check!(addressed);
    test_harness::check_eq!(matched, 1);
}

#[test_harness::test]
fn stop_inside_the_park_window_with_wake_at_reports_stopped() {
    let (detached, matched) = run_interleaved_handoff(Wake::Stopped, |shared| {
        shared.stopped.store(1, Ordering::SeqCst);
        futex_wake_at(core::ptr::from_ref(&shared.futex) as usize) == 1
    });

    test_harness::check!(detached);
    test_harness::check_eq!(matched, 1);
    test_harness::check_eq!(futex_wake_at(0), 0);
    test_harness::check_eq!(futex_wake_at(2), 0);
}

#[test_harness::test]
fn baton_under_contention_completes_every_lap() {
    let shared = Arc::new(Baton {
        turn: Futex::new(0),
        total: AtomicU32::new(0),
    });

    let runners: Vec<JoinHandle> = (0..RUNNERS)
        .map(|index| {
            let shared = Arc::clone(&shared);
            spawn_owned(move || {
                for _ in 0..LAPS {
                    loop {
                        let current = shared.turn.load(Ordering::Acquire);
                        if current == index {
                            break;
                        }
                        futex_wait(&shared.turn, current, PARK_LIMIT);
                    }
                    shared.total.fetch_add(1, Ordering::AcqRel);
                    shared.turn.store((index + 1) % RUNNERS, Ordering::Release);
                    futex_wake_all(&shared.turn);
                }
                0
            })
            .expect("spawn runner")
        })
        .collect();

    join_all(runners);

    test_harness::check_eq!(shared.total.load(Ordering::Acquire), RUNNERS * LAPS);
    test_harness::check_eq!(shared.turn.load(Ordering::Acquire), 0);
}

#[test_harness::test]
fn a_waiter_without_a_slot_follows_the_value() {
    let pack = Pack::new();
    let waiter = {
        let pack = Arc::clone(&pack);
        spawn_owned(move || {
            pack.ready.fetch_add(1, Ordering::AcqRel);
            let outcome = futex_wait_without_slot(&pack.futex, PARKED, PARK_LIMIT, || false);
            pack.returned
                .fetch_add(u32::from(outcome == Wake::Woken), Ordering::AcqRel);
            0
        })
        .expect("spawn waiter")
    };

    test_harness::check!(wait_for(&pack.ready, 1, JOIN_TIMEOUT));
    pause(SETTLE_MS);
    let parked_still = pack.returned.load(Ordering::Acquire);

    pack.release();
    waiter
        .join(JOIN_TIMEOUT)
        .expect("waiter joins before timeout");

    test_harness::check_eq!(parked_still, 0);
    test_harness::check_eq!(pack.returned.load(Ordering::Acquire), 1);
}

#[test_harness::test]
fn a_waiter_without_a_slot_reports_its_timeout() {
    let futex = Futex::new(PARKED);
    let stopped = Arc::new(AtomicU32::new(0));
    let started = Instant::now();

    test_harness::check_eq!(
        futex_wait_without_slot(&futex, PARKED, Some(Duration::from_millis(50)), || false),
        Wake::TimedOut
    );
    test_harness::check!(Instant::now().since(started) >= Timeout::from_millis(40));

    let waiter = {
        let stopped = Arc::clone(&stopped);
        spawn_owned(move || {
            let local = Futex::new(PARKED);
            u32::from(
                futex_wait_without_slot(&local, PARKED, PARK_LIMIT, || {
                    stopped.load(Ordering::Acquire) != 0
                }) == Wake::Stopped,
            )
        })
        .expect("spawn slotless waiter")
    };
    pause(20);
    stopped.store(1, Ordering::Release);
    waiter.wait(JOIN_TIMEOUT).expect("slotless waiter stops");
    test_harness::check_eq!(waiter.exit_code(), Ok(1));
    waiter.join(JOIN_TIMEOUT).expect("join slotless waiter");
}

fn colliding_pair(cells: &[Futex]) -> Option<(usize, usize)> {
    for first in 0..cells.len() {
        for second in (first + 1)..cells.len() {
            if futex_bucket(&cells[first]) == futex_bucket(&cells[second]) {
                return Some((first, second));
            }
        }
    }
    None
}

#[test_harness::test]
fn a_wake_leaves_a_colliding_address_parked() {
    let shared = Arc::new(Colliding {
        cells: [const { Futex::new(PARKED) }; CELLS],
        ready: AtomicU32::new(0),
        first_outcome: AtomicU32::new(0),
        second_outcome: AtomicU32::new(0),
    });
    let (first, second) = colliding_pair(&shared.cells).expect("two of the cells share one bucket");

    let waiters: Vec<JoinHandle> = [(first, true), (second, false)]
        .into_iter()
        .map(|(cell, is_first)| {
            let shared = Arc::clone(&shared);
            spawn_owned(move || {
                shared.ready.fetch_add(1, Ordering::AcqRel);
                let released = futex_wait(&shared.cells[cell], PARKED, PARK_LIMIT);
                let outcome = if is_first {
                    &shared.first_outcome
                } else {
                    &shared.second_outcome
                };
                outcome.store(u32::from(released), Ordering::Release);
                0
            })
            .expect("spawn waiter")
        })
        .collect();

    test_harness::check!(wait_for(&shared.ready, 2, JOIN_TIMEOUT));
    pause(SETTLE_MS);

    futex_wake(&shared.cells[first]);
    pause(OBSERVE_MS);
    let woken = shared.first_outcome.load(Ordering::Acquire);
    let untouched = shared.second_outcome.load(Ordering::Acquire);

    shared.cells[second].store(RELEASED, Ordering::Release);
    futex_wake_all(&shared.cells[second]);
    join_all(waiters);

    test_harness::check_eq!(woken, 1);
    test_harness::check_eq!(untouched, 0);
}
