//! Stress прямого чтения на нескольких CPU. Фикстура читает файл блоками через `OpenNode`, пока
//! узлы других сессий растят файл с заменой хранилища, пишут блоки через scratch и окно и снимают
//! имя файла. Каждая запись заполняет блок одним значением байта, и смешанный блок означает
//! чтение посреди записи. Записи ложатся в блоки, которые фикстура перечитывает чаще остальных,
//! чтобы копии читателя и писателя пересекались.

use alloc::{sync::Arc, vec};
use core::sync::atomic::{
    AtomicU64,
    Ordering::{Acquire, Release},
};

use filesystem_abi::{AccessMode, OpenFlags};
use filesystem_client::{FileSystem, FileSystemEnvironment, OpenNode};
use kernel_objects::{Port, Process, Session};
use runtime::{Instant, JoinHandle, Timeout, spawn_owned, thread_yield};

use crate::{
    filesystem::root_view,
    filesystem_reader_protocol::{BLOCK_BYTES, FAILED_EXIT_CODE, FILE, HOT_BLOCKS, MARKER},
    fixture::spawn_entry,
    stress::{SplitMix64, StressPlan, log_pass, log_seed},
};

const READER_FIXTURE: &str = "/filesystem-reader-fixture/exec";

const BLOCKS_MAX: usize = 256;

const SCRATCH_BLOCKS_MAX: usize = 4;

const WINDOW_BLOCKS_MAX: usize = 8;

const LOADS: u64 = 3;

const MARKER_APPEARANCE_TIMEOUT: Timeout = Timeout::from_secs(5);

const UNLINK_TURN_TIMEOUT: Timeout = Timeout::from_secs(30);

const LOAD_EXIT_TIMEOUT: Timeout = Timeout::from_secs(60);

const LOAD_STEP_TIMEOUT: Timeout = Timeout::from_millis(10);

const READER_EXIT_TIMEOUT: Timeout = Timeout::from_secs(10);

mod stopped {
    pub(super) const OPEN: u32 = 1;
    pub(super) const SIZE: u32 = 2;
    pub(super) const GROWTH: u32 = 3;
    pub(super) const WRITE: u32 = 4;
    pub(super) const SHORT_WRITE: u32 = 5;
    pub(super) const TURN: u32 = 6;
    pub(super) const UNLINK: u32 = 7;
}

type Load = fn(&mut Elsewhere, SplitMix64, u64, &Progress) -> u32;

struct Elsewhere {
    filesystem: FileSystem<FileSystemEnvironment>,
    node: OpenNode<FileSystemEnvironment>,
}

struct Progress {
    opened: AtomicU64,
    written: AtomicU64,
}

#[test_harness::test(stress)]
fn filesystem_direct_read_stress() {
    let plan = StressPlan::load();
    for seed in plan.seeds() {
        log_seed(seed, plan.steps);
        run_seed(seed, plan.steps);
        log_pass(seed);
    }
}

fn run_seed(seed: u64, steps: u64) {
    let mut random = SplitMix64::new(seed);
    let mut filesystem = FileSystem::new(Session::from_handle(root_view()));
    let mut node = filesystem
        .open(
            FILE,
            AccessMode::ReadWrite,
            OpenFlags::CREATE | OpenFlags::TRUNCATE,
        )
        .expect("file of the seed");
    let first = vec![seed as u8; BLOCK_BYTES];
    test_harness::check_eq!(node.write(&first).expect("first blocks"), first.len());
    let reader = spawn_entry(READER_FIXTURE, root_view());
    await_marker(seed, &mut filesystem, &reader);

    let progress = Arc::new(Progress {
        opened: AtomicU64::new(0),
        written: AtomicU64::new(0),
    });
    let loads = [
        ("growth", spawn_load(&mut random, steps, &progress, grow)),
        (
            "write",
            spawn_load(&mut random, steps, &progress, write_blocks),
        ),
        (
            "unlink",
            spawn_load(&mut random, steps, &progress, unlink_midway),
        ),
    ];
    for (name, load) in loads {
        test_harness::check!(load.wait(for_steps(LOAD_EXIT_TIMEOUT, steps)).is_ok());
        let code = load.exit_code().expect("load exit code");
        if code != 0 {
            fail(seed, format_args!("{name} load stopped with code {code}"));
        }
        load.join(LOAD_EXIT_TIMEOUT).expect("load stack release");
    }

    filesystem.remove_file(MARKER).expect("marker removal");
    reader.join(READER_EXIT_TIMEOUT).expect("reader exits");
    let code = reader.exit_code().expect("reader exit code");
    match code {
        0 => {}
        // Код -1 ставит ядро процессу, завершённому исключением EL0.
        u32::MAX => fail(seed, format_args!("reader faulted")),
        FAILED_EXIT_CODE => fail(seed, format_args!("reader operation failed")),
        mixed => fail(seed, format_args!("reader saw {mixed} mixed blocks")),
    }

    node.seek(0);
    let mut block = vec![0; BLOCK_BYTES];
    test_harness::check!(node.read(&mut block).is_ok());
}

fn await_marker(seed: u64, filesystem: &mut FileSystem<FileSystemEnvironment>, reader: &Process) {
    let start = Instant::now();
    while filesystem.metadata(MARKER).is_err() {
        if Instant::now().since(start).raw() >= MARKER_APPEARANCE_TIMEOUT.raw() {
            fail(
                seed,
                format_args!("reader left no marker, exit code {:?}", reader.exit_code()),
            );
        }
        thread_yield();
    }
}

fn spawn_load(
    random: &mut SplitMix64,
    steps: u64,
    progress: &Arc<Progress>,
    load: Load,
) -> JoinHandle {
    let view = root_view();
    let seed = random.next();
    let progress = Arc::clone(progress);
    spawn_owned(move || run_load(view, seed, steps, &progress, load)).expect("load thread")
}

fn run_load(view: Port, seed: u64, steps: u64, progress: &Progress, load: Load) -> u32 {
    let mut filesystem = FileSystem::new(Session::from_handle(view));
    let Ok(node) = filesystem.open(FILE, AccessMode::ReadWrite, OpenFlags::NONE) else {
        return stopped::OPEN;
    };
    progress.opened.fetch_add(1, Release);

    load(
        &mut Elsewhere { filesystem, node },
        SplitMix64::new(seed),
        steps,
        progress,
    )
}

fn grow(elsewhere: &mut Elsewhere, _: SplitMix64, steps: u64, _: &Progress) -> u32 {
    let node = &mut elsewhere.node;
    for _ in 0..steps {
        let Ok(size) = node.size() else {
            return stopped::SIZE;
        };
        let blocks = size as usize / BLOCK_BYTES;
        // Ёмкость хранилища удваивается, и рост по блоку растягивает замены хранилища на первые
        // `BLOCKS_MAX` шагов. Срез на пределе меняет размер без замены.
        let next = if blocks >= BLOCKS_MAX { 1 } else { blocks + 1 };
        if node.set_size((next * BLOCK_BYTES) as u64).is_err() {
            return stopped::GROWTH;
        }
        thread_yield();
    }

    0
}

fn write_blocks(
    elsewhere: &mut Elsewhere,
    mut random: SplitMix64,
    steps: u64,
    progress: &Progress,
) -> u32 {
    let node = &mut elsewhere.node;
    let mut bytes = vec![0; WINDOW_BLOCKS_MAX * BLOCK_BYTES];
    for _ in 0..steps {
        // Половина записей помещается в scratch, остальные идут через окно.
        let blocks = if random.next().is_multiple_of(2) {
            1 + random.next() as usize % SCRATCH_BLOCKS_MAX
        } else {
            SCRATCH_BLOCKS_MAX
                + 1
                + random.next() as usize % (WINDOW_BLOCKS_MAX - SCRATCH_BLOCKS_MAX)
        };
        let first = random.next() as usize % (HOT_BLOCKS - blocks + 1);
        let payload = &mut bytes[..blocks * BLOCK_BYTES];
        for block in payload.chunks_mut(BLOCK_BYTES) {
            block.fill(random.next() as u8);
        }
        node.seek((first * BLOCK_BYTES) as u64);
        match node.write(payload) {
            Ok(count) if count == payload.len() => {}
            Ok(_) => return stopped::SHORT_WRITE,
            Err(_) => return stopped::WRITE,
        }
        progress.written.fetch_add(1, Release);
    }

    0
}

fn unlink_midway(
    elsewhere: &mut Elsewhere,
    mut random: SplitMix64,
    steps: u64,
    progress: &Progress,
) -> u32 {
    // Имя снимается после открытия файла всеми нагрузками и случайного числа записей.
    let turn = random.next() % steps.max(1);
    let timeout = for_steps(UNLINK_TURN_TIMEOUT, steps);
    let start = Instant::now();
    while progress.opened.load(Acquire) < LOADS || progress.written.load(Acquire) < turn {
        if Instant::now().since(start).raw() >= timeout.raw() {
            return stopped::TURN;
        }
        thread_yield();
    }
    if elsewhere.filesystem.remove_file(FILE).is_err() {
        return stopped::UNLINK;
    }

    0
}

fn for_steps(floor: Timeout, steps: u64) -> Timeout {
    floor.saturating_add(Timeout::from_ns(
        LOAD_STEP_TIMEOUT.raw().saturating_mul(steps),
    ))
}

fn fail(seed: u64, reason: core::fmt::Arguments<'_>) -> ! {
    test_harness::macros::fail(
        format_args!("direct read stress seed={seed}: {reason}"),
        file!(),
        line!(),
    )
}
