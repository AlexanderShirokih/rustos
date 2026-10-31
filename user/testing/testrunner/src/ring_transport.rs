//! E2E проверка и замер `RingProducer`/`RingConsumer` из EL0: концы над общим
//! регионом-кольцом (`SpscRing`) в shared memory и одним "data"-сигналом.
//!
//! Главный поток выступает стороной producer, рабочий поток - стороной
//! consumer. Регион создаётся через `Resource`/`MemoryRegion`, consumer получает
//! копии региона и сигнала, и каждый конец отображает регион у себя. Consumer
//! вызовами `pop` выгребает `FRAMES` кадров, producer шлёт те же `FRAMES`
//! (повтор на `Full`). Проверяем, что все кадры получены по порядку.
//!
//! Замер гоняет кадр файлового обмена через пару колец между двумя потоками одного
//! процесса. Глубина обмена равна одному, и следующий кадр уходит после ответа на
//! предыдущий.

use core::sync::atomic::Ordering;

use filesystem_abi::IO_FRAME_BYTES;
use ipc::wire::IpcError;
use kernel_objects::{MemoryRegion, Resource, RingConsumer, RingProducer, Signal};
use runtime::{Instant, MemoryAccess, Timeout, spawn_owned};
use syscall::Rights;

const SLOT_PAYLOAD: usize = 4;
const FRAMES: u32 = 4096;
const ROUND_TRIPS: u32 = 256;

const JOIN_TIMEOUT: Timeout = Timeout::from_secs(5);
const WAIT_TIMEOUT: Timeout = Timeout::from_secs(1);

const PAGE_SIZE: u64 = syscall::PAGE_SIZE as u64;
const RING_BYTES: usize = syscall::PAGE_SIZE;
const PREFIX_BYTES: usize = 512;
const RING_HEADER_BYTES: usize = 8;
const SLOT_LEN_BYTES: usize = 4;

fn drain(consumer: &RingConsumer) -> u32 {
    for next in 0..FRAMES {
        let mut buf = [0u8; SLOT_PAYLOAD];
        match consumer.pop(&mut buf, WAIT_TIMEOUT) {
            Ok(SLOT_PAYLOAD) if u32::from_le_bytes(buf) == next => {}
            _ => return 1,
        }
    }
    0
}

fn echo(requests: &RingConsumer, replies: &RingProducer) -> u32 {
    let mut frame = [0u8; IO_FRAME_BYTES];
    for _ in 0..ROUND_TRIPS {
        if requests.pop(&mut frame, WAIT_TIMEOUT) != Ok(IO_FRAME_BYTES)
            || replies.push(&frame).is_err()
        {
            return 1;
        }
    }

    0
}

struct RingPair {
    producer: RingProducer,
    consumer: RingConsumer,
    roots: (MemoryRegion, Signal),
}

fn ring_pair(payload: usize) -> RingPair {
    let resource = Resource::self_resource().expect("self metering resource");
    let region = resource
        .create_virtual(PAGE_SIZE, MemoryAccess::RW)
        .expect("region");
    let signal = Signal::create().expect("signal create");
    let duplicate = || {
        (
            region
                .duplicate(Rights::READ | Rights::WRITE, None)
                .expect("duplicate region"),
            signal
                .duplicate(Rights::READ | Rights::WRITE, None)
                .expect("duplicate data signal"),
        )
    };

    let (consumer_region, consumer_signal) = duplicate();
    let consumer = RingConsumer::new(consumer_region, RING_BYTES, payload, consumer_signal)
        .expect("consumer ring");
    let (producer_region, producer_signal) = duplicate();
    let producer = RingProducer::new(producer_region, RING_BYTES, payload, producer_signal)
        .expect("producer ring");

    // Закрытие корня отзывает дубликаты концов, и вызывающий держит корни, пока работают концы.
    RingPair {
        producer,
        consumer,
        roots: (region, signal),
    }
}

#[test_harness::test]
fn ring_transport_round_trip() {
    let RingPair {
        producer,
        consumer,
        roots: _roots,
    } = ring_pair(SLOT_PAYLOAD);

    let thread = spawn_owned(move || drain(&consumer)).expect("spawn consumer worker");

    let mut sent = 0u32;
    while sent < FRAMES {
        match producer.push(&sent.to_le_bytes()) {
            Ok(()) => sent += 1,
            Err(IpcError::ResourceExhausted) => core::hint::spin_loop(),
            Err(_) => test_harness::check!(false),
        }
    }

    thread
        .wait(JOIN_TIMEOUT)
        .expect("consumer finishes before timeout");
    test_harness::check_eq!(thread.exit_code().expect("consumer exit code"), 0);
    thread.join(JOIN_TIMEOUT).expect("consumer joins");
}

#[test_harness::test(bench)]
fn bench_ring_round_trip() {
    let RingPair {
        producer: requests,
        consumer: served,
        roots: _request_roots,
    } = ring_pair(IO_FRAME_BYTES);
    let RingPair {
        producer: answers,
        consumer: replies,
        roots: _reply_roots,
    } = ring_pair(IO_FRAME_BYTES);
    let worker = spawn_owned(move || echo(&served, &answers)).expect("spawn echo worker");

    let frame = [0x5A_u8; IO_FRAME_BYTES];
    let mut reply = [0_u8; IO_FRAME_BYTES];
    crate::bench::settle();
    let start = Instant::now();
    for _ in 0..ROUND_TRIPS {
        test_harness::check_eq!(requests.push(&frame), Ok(()));
        test_harness::check_eq!(replies.pop(&mut reply, WAIT_TIMEOUT), Ok(IO_FRAME_BYTES));
    }
    let elapsed = Instant::now().as_nanos().saturating_sub(start.as_nanos());

    worker.wait(JOIN_TIMEOUT).expect("echo worker finishes");
    test_harness::check_eq!(worker.exit_code().expect("echo worker exit code"), 0);
    worker.join(JOIN_TIMEOUT).expect("echo worker joins");
    test_harness::check_eq!(reply, frame);
    test_harness::report!(
        "ring round_trip bytes={IO_FRAME_BYTES} ns_per_op={}",
        elapsed / u64::from(ROUND_TRIPS)
    );
}

#[test_harness::test]
fn a_ring_over_a_page_prefix_leaves_the_trailer_outside_its_frames() {
    let resource = Resource::self_resource().expect("resource");
    let region = resource
        .create_virtual(PAGE_SIZE, MemoryAccess::RW)
        .expect("region");
    let signal = Signal::create().expect("signal");
    let duplicate = || {
        (
            region
                .duplicate(Rights::READ | Rights::WRITE, None)
                .expect("duplicate region"),
            signal
                .duplicate(Rights::READ | Rights::WRITE, None)
                .expect("duplicate signal"),
        )
    };

    for refused in [RING_BYTES + PREFIX_BYTES, PREFIX_BYTES + 4] {
        let (region, signal) = duplicate();
        test_harness::check!(RingProducer::new(region, refused, SLOT_PAYLOAD, signal).is_none());
    }

    let (producer_region, producer_signal) = duplicate();
    let producer = RingProducer::new(producer_region, PREFIX_BYTES, SLOT_PAYLOAD, producer_signal)
        .expect("producer over the prefix");
    let (consumer_region, consumer_signal) = duplicate();
    let consumer = RingConsumer::new(consumer_region, PREFIX_BYTES, SLOT_PAYLOAD, consumer_signal)
        .expect("consumer over the prefix");
    test_harness::check_eq!(
        producer.trailer().len(),
        (RING_BYTES - PREFIX_BYTES) / size_of::<u64>()
    );

    let mut pushed = 0u32;
    while producer.push(&pushed.to_le_bytes()).is_ok() {
        pushed += 1;
    }
    test_harness::check!(pushed > 0);
    test_harness::check!(
        RING_HEADER_BYTES + pushed as usize * (SLOT_LEN_BYTES + SLOT_PAYLOAD) <= PREFIX_BYTES
    );
    for word in producer.trailer() {
        word.store(u64::MAX, Ordering::Relaxed);
    }

    let mut bytes = [0; SLOT_PAYLOAD];
    for frame in 0..pushed {
        test_harness::check_eq!(consumer.try_pop(&mut bytes), Ok(Some(SLOT_PAYLOAD)));
        test_harness::check_eq!(u32::from_le_bytes(bytes), frame);
    }
    test_harness::check_eq!(consumer.try_pop(&mut bytes), Ok(None));
}

#[test_harness::test]
fn ring_transport_reports_failed_notification_after_publication() {
    let resource = Resource::self_resource().expect("resource");
    let region = resource
        .create_virtual(PAGE_SIZE, MemoryAccess::RW)
        .expect("region");
    let other = region
        .duplicate(Rights::READ | Rights::WRITE, None)
        .expect("receiver region");
    let signal = Signal::create().expect("signal");
    let read_only = signal
        .duplicate(Rights::READ, None)
        .expect("read-only signal");
    let consumer = RingConsumer::new(other, RING_BYTES, SLOT_PAYLOAD, signal).expect("consumer");
    let producer =
        RingProducer::new(region, RING_BYTES, SLOT_PAYLOAD, read_only).expect("producer");
    test_harness::check_eq!(
        producer.push(&42u32.to_le_bytes()),
        Err(IpcError::PeerClosed)
    );
    let mut bytes = [0; SLOT_PAYLOAD];
    test_harness::check_eq!(consumer.try_pop(&mut bytes), Ok(Some(SLOT_PAYLOAD)));
    test_harness::check_eq!(u32::from_le_bytes(bytes), 42);
    test_harness::check_eq!(consumer.try_pop(&mut bytes), Ok(None));
}
