//! Ожидание по адресу и адресное пробуждение поверх сигнального объекта.
//!
//! Адрес отображается в бакет фиксированной таблицы, бит бакетного сигнала
//! отдаётся ждущему в личное владение на время парковки. Пробуждение, пришедшее
//! в окно между проверкой значения и парковкой, остаётся на липком бите и
//! снимает парковку сразу.
//!
//! Пробуждение поднимает биты всех слотов своего адреса, и ждущие на других
//! адресах того же бакета остаются в ожидании.
//!
//! Слот освобождает его владелец. Слот потока, снятого во время парковки, занят
//! до конца процесса. Бакет без свободных слотов переводит ожидание в опрос
//! значения.

use core::{
    ptr,
    sync::atomic::{
        AtomicU32, AtomicU64,
        Ordering::{AcqRel, Acquire, Relaxed, Release, SeqCst},
        fence,
    },
    time::Duration,
};

use syscall::{Handle, SYSCALL_RETURN_TIMEOUT, Timeout, WakeCount, kind};

use crate::{
    clock::Instant,
    svc::{signal_create, signal_set, signal_wait_one, thread_yield},
};

/// Слово, по адресу которого ждут и будят.
pub type Futex = AtomicU32;

/// Значение [`Futex`].
pub type Primitive = u32;

/// Слово компактного примитива синхронизации.
pub type SmallFutex = AtomicU32;

/// Значение [`SmallFutex`].
pub type SmallPrimitive = u32;

/// Исход ожидания [`futex_wait_until`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wake {
    Woken,
    TimedOut,
    Stopped,
}

const BUCKETS: usize = 8;

const SLOTS: u32 = 31;

const IDLE_BIT: u32 = 1 << SLOTS;

const SLOT_FREE: u64 = 0;

const SLOT_OWNED: u64 = 1;

const SLOTLESS_PAUSE: Timeout = Timeout::from_micros(200);

const GOLDEN_RATIO: u64 = 0x9E37_79B9_7F4A_7C15;

const _: () = assert!(BUCKETS.is_power_of_two());

struct Bucket {
    signal: AtomicU32,
    slots: [AtomicU64; SLOTS as usize],
}

struct Parked<'a> {
    bucket: &'static Bucket,
    signal: Handle<kind::Signal>,
    slot: u32,
    address: u64,
    futex: &'a Futex,
    expected: Primitive,
}

pub(crate) enum Deadline {
    Infinite,
    Until(Instant),
}

static TABLE: [Bucket; BUCKETS] = [const { Bucket::new() }; BUCKETS];

impl Bucket {
    const fn new() -> Self {
        Self {
            signal: AtomicU32::new(0),
            slots: [const { AtomicU64::new(SLOT_FREE) }; SLOTS as usize],
        }
    }

    fn signal(&self) -> Option<Handle<kind::Signal>> {
        crate::restore(self.signal.load(Acquire))
    }

    fn signal_installed(&self) -> Option<Handle<kind::Signal>> {
        if let Some(handle) = self.signal() {
            return Some(handle);
        }

        let created = signal_create().ok()?;
        match self
            .signal
            .compare_exchange(0, created.as_raw().raw(), AcqRel, Acquire)
        {
            // Сигнал бакета нужен до завершения процесса.
            Ok(_) => Some(created.leak()),
            // Гонку выиграл другой поток, и владелец закрывает лишний хэндл.
            Err(existing) => crate::restore(existing),
        }
    }

    fn claim(&self) -> Option<u32> {
        for (index, slot) in self.slots.iter().enumerate() {
            if take_slot(slot, SLOT_FREE) {
                return u32::try_from(index).ok();
            }
        }
        None
    }

    fn detach(&self, address: u64) -> u32 {
        let mut mask = 0;
        for (index, slot) in self.slots.iter().enumerate() {
            if take_slot(slot, address) {
                mask |= 1 << index;
            }
        }
        mask
    }
}

impl Deadline {
    pub(crate) fn after(timeout: Option<Duration>) -> Self {
        timeout
            .and_then(|limit| Instant::now().checked_add(limit))
            .map_or(Self::Infinite, Self::Until)
    }

    pub(crate) fn remaining(&self) -> Option<Timeout> {
        match *self {
            Self::Infinite => Some(Timeout::INFINITE),
            Self::Until(end) => {
                let left = end.since(Instant::now());
                (left > Timeout::POLL).then_some(left)
            }
        }
    }
}

/// Ждёт, пока значение `futex` не перестанет быть `expected` или не придёт
/// пробуждение по его адресу. `None` - ждать бессрочно. `false` - истёк
/// `timeout`, `true` - любой другой исход (в том числе ложное пробуждение).
pub fn futex_wait(futex: &Futex, expected: Primitive, timeout: Option<Duration>) -> bool {
    futex_wait_until(futex, expected, timeout, || false) != Wake::TimedOut
}

/// Как [`futex_wait`], но возвращает [`Wake::Stopped`], когда `stop` истинно.
pub fn futex_wait_until(
    futex: &Futex,
    expected: Primitive,
    timeout: Option<Duration>,
    stop: impl Fn() -> bool,
) -> Wake {
    wait_until(futex, expected, &Deadline::after(timeout), stop, || {})
}

pub(crate) fn wait_deadline(futex: &Futex, expected: Primitive, deadline: &Deadline) -> bool {
    wait_until(futex, expected, deadline, || false, || {}) != Wake::TimedOut
}

/// Тестовый разрез [`futex_wait_until`]: `between` вызывается в окне между
/// проверкой значения и парковкой.
#[doc(hidden)]
pub fn futex_wait_interleaved(
    futex: &Futex,
    expected: Primitive,
    timeout: Option<Duration>,
    stop: impl Fn() -> bool,
    between: impl FnOnce(),
) -> Wake {
    wait_until(futex, expected, &Deadline::after(timeout), stop, between)
}

/// Тестовый разрез [`futex_wait_until`]: ожидание без слота в бакете - путь, на
/// который сходит waiter, когда слоты бакета заняты.
#[doc(hidden)]
pub fn futex_wait_without_slot(
    futex: &Futex,
    expected: Primitive,
    timeout: Option<Duration>,
    stop: impl Fn() -> bool,
) -> Wake {
    let bucket = bucket_for(address_of(futex));
    let deadline = Deadline::after(timeout);

    loop {
        if let Some(outcome) = slotless_round(futex, expected, bucket, &deadline, &stop) {
            return outcome;
        }
    }
}

/// Тестовый разрез: индекс бакета, обслуживающего адрес `futex`.
#[doc(hidden)]
pub fn futex_bucket(futex: &Futex) -> usize {
    bucket_index(address_of(futex))
}

/// Будит ждущих по адресу `futex`. `true`, если пробуждение кому-то адресовано.
pub fn futex_wake(futex: &Futex) -> bool {
    wake_published(address_of(futex)) != 0
}

/// Будит всех ждущих по адресу `futex`.
pub fn futex_wake_all(futex: &Futex) {
    wake_published(address_of(futex));
}

/// Будит ждущих по адресу `address`, кратному 4 и отличному от нуля.
/// Возвращает число снятых слотов.
pub fn futex_wake_at(address: usize) -> u32 {
    if address == 0 || !address.is_multiple_of(align_of::<Futex>()) {
        return 0;
    }
    wake_published(address as u64).count_ones()
}

fn wait_until(
    futex: &Futex,
    expected: Primitive,
    deadline: &Deadline,
    stop: impl Fn() -> bool,
    between: impl FnOnce(),
) -> Wake {
    let address = address_of(futex);
    let bucket = bucket_for(address);
    let mut between = Some(between);

    loop {
        if let Some(signal) = bucket.signal_installed()
            && let Some(slot) = bucket.claim()
        {
            let parked = Parked {
                bucket,
                signal,
                slot,
                address,
                futex,
                expected,
            };
            let outcome = park(&parked, deadline, &stop, &mut between);
            if let Some(taken) = bucket.slots.get(slot as usize) {
                taken.store(SLOT_FREE, Release);
            }
            return outcome;
        }

        if let Some(outcome) = slotless_round(futex, expected, bucket, deadline, &stop) {
            return outcome;
        }
    }
}

fn slotless_round(
    futex: &Futex,
    expected: Primitive,
    bucket: &Bucket,
    deadline: &Deadline,
    stop: impl Fn() -> bool,
) -> Option<Wake> {
    if stop() {
        return Some(Wake::Stopped);
    }
    if futex.load(SeqCst) != expected {
        return Some(Wake::Woken);
    }

    let Some(remaining) = deadline.remaining() else {
        return Some(Wake::TimedOut);
    };

    match bucket.signal() {
        Some(signal) => {
            // Никто не поднимает IDLE_BIT, поэтому ожидание на нём истекает только по тайм-ауту.
            let _ = signal_wait_one(signal, IDLE_BIT, remaining.min(SLOTLESS_PAUSE));
        }
        None => thread_yield(),
    }
    None
}

fn park(
    parked: &Parked<'_>,
    deadline: &Deadline,
    stop: impl Fn() -> bool,
    between: &mut Option<impl FnOnce()>,
) -> Wake {
    let bit = 1 << parked.slot;
    let Some(slot) = parked.bucket.slots.get(parked.slot as usize) else {
        return Wake::TimedOut;
    };

    loop {
        // Слот в SLOT_OWNED невиден будящим, и бит снимает только его владелец.
        let _ = signal_set(parked.signal, 0, bit, WakeCount::None);
        // Адрес futex ненулевой и выровнен на 4: со служебными значениями слота
        // он не совпадает.
        slot.store(parked.address, Release);
        fence(SeqCst);

        if stop() {
            take_slot(slot, parked.address);
            return Wake::Stopped;
        }
        if parked.futex.load(SeqCst) != parked.expected {
            take_slot(slot, parked.address);
            return Wake::Woken;
        }
        if let Some(run) = between.take() {
            run();
        }

        let Some(remaining) = deadline.remaining() else {
            return if take_slot(slot, parked.address) {
                Wake::TimedOut
            } else if stop() {
                Wake::Stopped
            } else {
                Wake::Woken
            };
        };
        let outcome = signal_wait_one(parked.signal, bit, remaining);
        if !take_slot(slot, parked.address) {
            return if stop() { Wake::Stopped } else { Wake::Woken };
        }
        if outcome == SYSCALL_RETURN_TIMEOUT {
            return Wake::TimedOut;
        }
    }
}

fn take_slot(slot: &AtomicU64, expected: u64) -> bool {
    // Чтение до CAS: скан чужих слотов не пишет в их строки кэша.
    slot.load(Acquire) == expected
        && slot
            .compare_exchange(expected, SLOT_OWNED, AcqRel, Relaxed)
            .is_ok()
}

fn wake_published(address: u64) -> u32 {
    let bucket = bucket_for(address);

    // Ждущий публикует слот до чтения значения и условия остановки, будящий меняет
    // их до чтения слотов. Общий порядок SeqCst не даёт разойтись обеим парам.
    fence(SeqCst);
    let mask = bucket.detach(address);
    if mask != 0
        && let Some(signal) = bucket.signal()
    {
        let _ = signal_set(signal, mask, 0, WakeCount::All);
    }
    mask
}

fn address_of(futex: &Futex) -> u64 {
    ptr::from_ref(futex) as usize as u64
}

#[allow(clippy::indexing_slicing)]
fn bucket_for(address: u64) -> &'static Bucket {
    // Сдвиг в `bucket_index` оставляет ровно `log2(BUCKETS)` бит, и индекс лежит в таблице.
    &TABLE[bucket_index(address)]
}

fn bucket_index(address: u64) -> usize {
    ((address >> 2).wrapping_mul(GOLDEN_RATIO) >> (u64::BITS - BUCKETS.ilog2())) as usize
}
