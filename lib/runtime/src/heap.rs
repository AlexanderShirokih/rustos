//! Куча процесса поверх анонимных регионов ядра и объявление глобального аллокатора.
//!
//! Блоки до размера чанка обслуживают списки свободных по классам размера, крупные идут прямо
//! к ядру. Класс подбирается по большему из размера и выравнивания. Блок класса выровнен по
//! своей границе, а класс от страницы и выше - по странице. Чанк приходит от ядра
//! страничновыровненным, и класс делит его нацело.
//!
//! Чанк под класс ядру не возвращается. Освобождённый блок уходит в список своего класса и
//! ждёт следующей аллокации. Ядру возвращаются только крупные блоки.
//!
//! Списки классов лежат в кеше потока и в долях процесса, у каждой доли свой мьютекс. Кеш
//! обменивается с долями пачками. Обработчик исключений, вошедший в кучу посреди её операции,
//! работает с долями без кеша и не ждёт их мьютексов. Ненулевой `TPIDR_EL0` куча считает адресом
//! блока TLS.

use core::{
    alloc::{GlobalAlloc, Layout},
    cell::UnsafeCell,
    num::NonZeroU64,
    sync::atomic::{AtomicBool, Ordering, compiler_fence},
};

use io::MemoryRange;
use syscall::{PAGE_SIZE, PageAlignedU64, UserMemFlags};

use crate::{
    svc::{memory_allocate, memory_free},
    sync::{Mutex, MutexGuard},
    tls_block,
};

const CLASS_COUNT: usize = 13;

const MIN_CLASS: usize = 16;

const MAX_CLASS: usize = MIN_CLASS << (CLASS_COUNT - 1);

const CHUNK: usize = MAX_CLASS;

const CACHE_CLASS_BYTES: usize = 8 * 1024;

const SHARD_COUNT: usize = PAGE_SIZE / size_of::<Shard>();

const FIBONACCI_HASH_MULTIPLIER: usize = 0x9E37_79B9_7F4A_7C15;

const _: () = assert!(MIN_CLASS >= size_of::<*mut u8>());
const _: () = assert!(MIN_CLASS >= align_of::<*mut u8>());
const _: () = assert!(SHARD_COUNT > 0);

static SHARDS: [Shard; SHARD_COUNT] = [const { Shard::new() }; SHARD_COUNT];

#[thread_local]
static CACHE: ThreadCache = ThreadCache::new();

#[derive(Clone, Copy)]
struct Chain {
    head: *mut u8,
    tail: *mut u8,
    len: usize,
}

#[repr(align(64))]
struct Shard {
    lists: Mutex<[Chain; CLASS_COUNT]>,
}

struct ThreadCache {
    lists: UnsafeCell<[Chain; CLASS_COUNT]>,
    inside: AtomicBool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Entry {
    Owner,
    Nested,
    Bare,
}

// SAFETY: блоки принадлежат процессу целиком. Список доли меняется под её мьютексом, список
// кеша - только потоком-владельцем.
unsafe impl Send for Chain {}

impl Chain {
    const EMPTY: Self = Self {
        head: core::ptr::null_mut(),
        tail: core::ptr::null_mut(),
        len: 0,
    };

    fn of(block: *mut u8) -> Self {
        let mut chain = Self::EMPTY;
        chain.push(block);

        chain
    }

    fn carve(base: *mut u8, size: usize, first: usize, end: usize) -> Self {
        let mut chain = Self::EMPTY;
        for index in first..end {
            chain.push(base.wrapping_add(index * size));
        }

        chain
    }

    fn pop(&mut self) -> Option<*mut u8> {
        if self.head.is_null() {
            return None;
        }
        let block = self.head;
        // SAFETY: блок списка свободен, и его первое слово хранит следующий блок либо ноль.
        self.head = unsafe { next_of(block) };
        self.len = self.len.saturating_sub(1);

        Some(block)
    }

    fn push(&mut self, block: *mut u8) {
        if self.len == 0 {
            self.tail = block;
        }
        // SAFETY: блок класса свободен и отдан куче.
        unsafe { set_next(block, self.head) };
        self.head = block;
        self.len = self.len.saturating_add(1);
    }

    fn take(&mut self, count: usize) -> Self {
        let mut taken = Self::EMPTY;
        while taken.len < count
            && let Some(block) = self.pop()
        {
            taken.push(block);
        }

        taken
    }

    fn put(&mut self, chain: Self) {
        if chain.len == 0 {
            return;
        }
        if self.len == 0 {
            self.tail = chain.tail;
        }
        // SAFETY: последний блок цепочки свободен и отдан куче.
        unsafe { set_next(chain.tail, self.head) };
        self.head = chain.head;
        self.len = self.len.saturating_add(chain.len);
    }

    fn keep(&mut self, block: *mut u8, capacity: usize) -> Self {
        let spilled = if self.len >= capacity {
            self.take(capacity.div_ceil(2))
        } else {
            Self::EMPTY
        };
        self.push(block);

        spilled
    }
}

impl Shard {
    const fn new() -> Self {
        Self {
            lists: Mutex::new([Chain::EMPTY; CLASS_COUNT]),
        }
    }
}

impl ThreadCache {
    const fn new() -> Self {
        Self {
            lists: UnsafeCell::new([Chain::EMPTY; CLASS_COUNT]),
            inside: AtomicBool::new(false),
        }
    }
}

/// Выделяет блок под `size` байт с выравниванием `align`. Ноль означает отказ.
///
/// # Safety
///
/// Контракт `GlobalAlloc`: `size` ненулевой, `align` - степень двойки.
pub unsafe fn alloc(size: usize, align: usize) -> *mut u8 {
    let Some(class) = class_of(size, align) else {
        return large_alloc(size, align);
    };

    let entry = enter();
    let capacity = cache_capacity(class);
    let block = if entry == Entry::Owner && capacity > 0 {
        // SAFETY: поток вошёл в кучу как `Entry::Owner`.
        let cached = unsafe { with_list(class, Chain::pop) }.flatten();
        cached.or_else(|| refill(class, capacity))
    } else {
        fetch(class, 1, entry).pop()
    };
    leave(entry);

    block.unwrap_or_default()
}

/// Возвращает блок, выданный [`alloc()`] с теми же `size` и `align`.
///
/// # Safety
///
/// `block` выдан [`alloc()`] с этими `size` и `align` и ещё не освобождался.
pub unsafe fn dealloc(block: *mut u8, size: usize, align: usize) {
    let Some(class) = class_of(size, align) else {
        let _ = large_pages(block, size).map(memory_free);
        return;
    };

    let entry = enter();
    let capacity = cache_capacity(class);
    let spilled = if entry == Entry::Owner && capacity > 0 {
        // SAFETY: поток вошёл в кучу как `Entry::Owner`.
        unsafe { with_list(class, |list| list.keep(block, capacity)) }
    } else {
        None
    };
    deposit(class, spilled.unwrap_or_else(|| Chain::of(block)), entry);
    leave(entry);
}

pub(crate) fn release_thread_cache() {
    let entry = enter();
    if entry == Entry::Owner {
        for class in 0..CLASS_COUNT {
            // SAFETY: поток вошёл в кучу как `Entry::Owner`.
            if let Some(batch) = unsafe { with_list(class, |list| list.take(usize::MAX)) } {
                deposit(class, batch, entry);
            }
        }
    }
    leave(entry);
}

fn enter() -> Entry {
    if tls_block::address() == 0 {
        return Entry::Bare;
    }
    // Флаг меняют только поток и его обработчик, а обработчик завершается раньше, чем поток
    // продолжится. Поэтому хватает загрузки и записи без атомарного обмена.
    if CACHE.inside.load(Ordering::Relaxed) {
        return Entry::Nested;
    }
    CACHE.inside.store(true, Ordering::Relaxed);
    compiler_fence(Ordering::SeqCst);

    Entry::Owner
}

fn leave(entry: Entry) {
    if entry == Entry::Owner {
        compiler_fence(Ordering::SeqCst);
        CACHE.inside.store(false, Ordering::Relaxed);
    }
}

unsafe fn with_list<R>(class: usize, f: impl FnOnce(&mut Chain) -> R) -> Option<R> {
    // SAFETY: caller вошёл в кучу как `Entry::Owner`, поэтому блок TLS установлен и кеш
    // принадлежит текущему потоку. Обработчик исключений входит в кучу как `Entry::Nested` и кеша
    // не касается, а ссылка действует только внутри `f`.
    let lists = unsafe { &mut *CACHE.lists.get() };

    lists.get_mut(class).map(f)
}

fn refill(class: usize, capacity: usize) -> Option<*mut u8> {
    let mut chain = fetch(class, capacity.div_ceil(2), Entry::Owner);
    let block = chain.pop();
    // SAFETY: `refill` вызывается внутри входа `Entry::Owner`.
    unsafe { with_list(class, |list| list.put(chain)) };

    block
}

fn home_shard() -> usize {
    let page = tls_block::address() / PAGE_SIZE;

    (page.wrapping_mul(FIBONACCI_HASH_MULTIPLIER) >> 32) % SHARD_COUNT
}

fn shards_from_home() -> impl Iterator<Item = &'static Shard> {
    let home = home_shard();
    (0..SHARD_COUNT).filter_map(move |offset| SHARDS.get((home + offset) % SHARD_COUNT))
}

fn fetch(class: usize, count: usize, entry: Entry) -> Chain {
    for shard in shards_from_home() {
        let taken = lock_shard(shard, entry)
            .and_then(|mut lists| lists.get_mut(class).map(|list| list.take(count)));
        if let Some(taken) = taken
            && taken.len > 0
        {
            return taken;
        }
    }

    let size = class_size(class);
    let Some(base) = request_bytes(CHUNK) else {
        return Chain::EMPTY;
    };
    let blocks = CHUNK / size;
    let kept = count.min(blocks);
    deposit(class, Chain::carve(base, size, kept, blocks), entry);

    Chain::carve(base, size, 0, kept)
}

fn deposit(class: usize, chain: Chain, entry: Entry) {
    if chain.len == 0 {
        return;
    }
    loop {
        if let Some(mut lists) = shards_from_home().find_map(|shard| lock_shard(shard, entry)) {
            if let Some(list) = lists.get_mut(class) {
                list.put(chain);
            }
            return;
        }
        core::hint::spin_loop();
    }
}

fn lock_shard(shard: &Shard, entry: Entry) -> Option<MutexGuard<'_, [Chain; CLASS_COUNT]>> {
    if entry == Entry::Nested {
        shard.lists.try_lock()
    } else {
        Some(shard.lists.lock())
    }
}

fn large_alloc(size: usize, align: usize) -> *mut u8 {
    if align > PAGE_SIZE {
        return core::ptr::null_mut();
    }
    request_bytes(page_aligned(size)).unwrap_or_default()
}

fn request_bytes(bytes: usize) -> Option<*mut u8> {
    let resource = crate::process::metering_handle()?;
    let va = memory_allocate(resource, bytes as u64, UserMemFlags::ReadWrite.raw());
    let address = usize::try_from(va).ok().filter(|value| *value != 0)?;
    Some(address as *mut u8)
}

fn large_pages(block: *mut u8, size: usize) -> Option<MemoryRange<PageAlignedU64>> {
    let bytes = MemoryRange::new(block as usize as u64, NonZeroU64::new(size as u64)?)?;

    MemoryRange::enclosing(&bytes)
}

// SAFETY: `block` - свободный блок класса: не меньше `MIN_CLASS` и выровнен по классу, а класс
// не меньше размера и выравнивания указателя (проверки в голове модуля).
unsafe fn next_of(block: *mut u8) -> *mut u8 {
    let link: *mut *mut u8 = block.cast();
    // SAFETY: см. контракт функции.
    unsafe { link.read() }
}

// SAFETY: как у `next_of`.
unsafe fn set_next(block: *mut u8, next: *mut u8) {
    let link: *mut *mut u8 = block.cast();
    // SAFETY: см. контракт функции.
    unsafe { link.write(next) };
}

const fn page_aligned(size: usize) -> usize {
    size.next_multiple_of(PAGE_SIZE)
}

const fn class_size(class: usize) -> usize {
    MIN_CLASS << class
}

const fn cache_capacity(class: usize) -> usize {
    (CACHE_CLASS_BYTES / MIN_CLASS) >> class
}

fn class_of(size: usize, align: usize) -> Option<usize> {
    // У чанка нет выравниваний строже страницы.
    if align > PAGE_SIZE {
        return None;
    }
    let want = size.max(align).max(MIN_CLASS);
    if want > MAX_CLASS {
        return None;
    }
    Some((want.next_power_of_two() / MIN_CLASS).trailing_zeros() as usize)
}

/// Глобальный аллокатор поверх кучи процесса.
pub struct ProcessHeap;

// SAFETY: обе операции идут в кучу процесса с тем же размером и выравниванием, с каким блок
// был выдан.
unsafe impl GlobalAlloc for ProcessHeap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: `GlobalAlloc` гарантирует ненулевой размер и выравнивание степенью двойки.
        unsafe { alloc(layout.size(), layout.align()) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: блок выдан этой же кучей с тем же размером и выравниванием.
        unsafe { dealloc(ptr, layout.size(), layout.align()) };
    }
}

/// Объявляет глобальный аллокатор программы поверх кучи процесса.
///
/// Ставится в корне программы, собранной без стандартной библиотеки.
#[macro_export]
macro_rules! process_heap {
    () => {
        #[global_allocator]
        static PROCESS_HEAP: $crate::ProcessHeap = $crate::ProcessHeap;
    };
}
