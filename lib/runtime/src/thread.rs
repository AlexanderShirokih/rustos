//! Запуск потока в текущем процессе: стек отдельным регионом и вход по трамплину вызывающего.
//! Сон потока по монотонным часам.
//!
//! Стек - анонимный регион `MemoryAllocate`, и под его нижней границей ядро оставляет
//! неотображённую страницу. Запись в эту страницу завершает процесс отказом доступа. Rust-код
//! таргета пробует стек постранично, и кадр больше страницы тоже упирается в эту страницу. Над
//! стеком в том же регионе лежит блок TLS потока.
//!
//! Механизм - выдача стека и `ThreadCreate`, а что делает поток на выходе, решает трамплин
//! вызывающего. Поверх механизма лежат [`Builder`] и `spawn`. Они берут тело потока значением и
//! снимают с вызывающего передачу состояния через сырой указатель.

use alloc::{boxed::Box, vec};
use core::{fmt::Display, num::NonZeroU64, ptr::NonNull, slice, time::Duration};

use io::MemoryRange;
use syscall::{
    Handle, MEMORY_ALLOCATE_GUARD_PAGE, PAGE_SIZE, PageAlignedU64, Priority, SIGNALED,
    SyscallError, Timeout, UserMemFlags, kind,
};

use crate::{
    futex::{Deadline, Futex, wait_deadline},
    process::{finish, metering_handle},
    svc::{
        IssuedHandle, memory_allocate, memory_free, process_self, signal_wait_one, thread_create,
        thread_exit, thread_exit_code,
    },
    tls::run_destructors,
    tls_block::{self, BlockLayout},
};

const DEFAULT_STACK_BYTES: usize = 0x10000;
const DEFAULT_PRIORITY: Priority = Priority::new(1);

/// Поднятый поток: его handle и стек.
pub struct Spawned {
    thread: IssuedHandle<kind::Thread>,
    stack: NonNull<u8>,
    stack_bytes: usize,
}

impl Spawned {
    /// Handle поднятого потока.
    #[must_use]
    pub const fn thread(&self) -> Handle<kind::Thread> {
        self.thread.as_raw()
    }

    /// Владелец handle поднятого потока. Стек остаётся выданным.
    #[must_use]
    pub fn into_thread(self) -> IssuedHandle<kind::Thread> {
        self.thread
    }

    /// Нижняя граница стека потока. Под ней лежит защитная страница.
    #[must_use]
    pub const fn stack(&self) -> NonNull<u8> {
        self.stack
    }

    /// Размер региона в байтах, включая стек, блок TLS и отступы выравнивания.
    #[must_use]
    pub const fn stack_bytes(&self) -> usize {
        self.stack_bytes
    }
}

/// Размер стека и приоритет запускаемого потока.
#[derive(Debug, Clone, Copy)]
#[must_use]
pub struct Builder {
    stack_bytes: usize,
    priority: Priority,
}

impl Builder {
    /// Параметры по умолчанию.
    pub const fn new() -> Self {
        Self {
            stack_bytes: DEFAULT_STACK_BYTES,
            priority: DEFAULT_PRIORITY,
        }
    }

    /// Размер стека в байтах. Стек округляется вверх до страницы.
    pub const fn stack_bytes(self, stack_bytes: usize) -> Self {
        Self {
            stack_bytes,
            ..self
        }
    }

    /// Приоритет потока.
    pub const fn priority(self, priority: Priority) -> Self {
        Self { priority, ..self }
    }

    /// Запускает поток, который входит в `entry(arg)` и завершается её кодом возврата.
    pub fn spawn(
        self,
        entry: extern "C" fn(usize) -> u32,
        arg: usize,
    ) -> Result<JoinHandle, SyscallError> {
        let payload = Box::into_raw(Box::new(SpawnPayload { entry, arg })) as usize;

        match create(trampoline, payload, self.stack_bytes, self.priority) {
            Ok(Spawned {
                thread,
                stack,
                stack_bytes,
            }) => Ok(JoinHandle {
                thread,
                stack,
                stack_bytes,
            }),
            Err(error) => {
                // Поток не стартовал - трамплин payload не прочитает, освобождаем его;
                // стек освободил сам слой.
                // SAFETY: payload только что из Box::into_raw, нет других владельцев.
                drop(unsafe { Box::from_raw(payload as *mut SpawnPayload) });
                Err(error)
            }
        }
    }

    /// Запускает поток с телом `body`. Владение перенесённым в него состоянием берёт на себя
    /// поток.
    pub fn spawn_owned<F>(self, body: F) -> Result<JoinHandle, SyscallError>
    where
        F: FnOnce() -> u32 + Send + 'static,
    {
        let body: Box<dyn FnOnce() -> u32> = Box::new(body);
        let payload = Box::into_raw(Box::new(body)) as usize;

        match self.spawn(run_owned, payload) {
            Ok(thread) => Ok(thread),
            Err(error) => {
                // Поток не стартовал - тело его не прочитает.
                // SAFETY: указатель только что из Box::into_raw, нет других владельцев.
                drop(unsafe { Box::from_raw(payload as *mut Box<dyn FnOnce() -> u32>) });
                Err(error)
            }
        }
    }
}

impl Default for Builder {
    fn default() -> Self {
        Self::new()
    }
}

/// Инициализирует TLS главного потока. Точка входа программы вызывает функцию до первого
/// обращения к переменным `#[thread_local]`. Блок TLS сохраняется до завершения процесса.
pub fn enter_main() {
    let layout = BlockLayout::of_program();
    let memory = Box::leak(vec![0; layout.bytes() + layout.align()].into_boxed_slice());
    let offset = memory.as_ptr().align_offset(layout.align());
    let Some(block) = memory.get_mut(offset..offset + layout.bytes()) else {
        crate::exit(crate::FAILED_EXIT_CODE)
    };

    layout.write(block);
    tls_block::install(block);
}

/// Поднимает поток в текущем процессе. Выделяет стек `stack_bytes`, округлённый вверх до
/// страницы, с блоком TLS над ним и входит в `entry(arg)` с приоритетом `priority`.
///
/// На отказе выделенный стек освобождается.
pub fn create(
    entry: extern "C" fn(usize) -> !,
    arg: usize,
    stack_bytes: usize,
    priority: Priority,
) -> Result<Spawned, SyscallError> {
    let stack_bytes = stack_bytes
        .max(PAGE_SIZE)
        .checked_next_multiple_of(PAGE_SIZE)
        .ok_or(SyscallError::InvalidArgument)?;
    let layout = BlockLayout::of_program();
    // Регион выровнен по странице, и блок с большим выравниванием сдвигается внутри него.
    let bytes = stack_bytes
        .checked_add(layout.bytes())
        .and_then(|bytes| bytes.checked_add(layout.align().saturating_sub(PAGE_SIZE)))
        .and_then(|bytes| bytes.checked_next_multiple_of(PAGE_SIZE))
        .ok_or(SyscallError::InvalidArgument)?;

    let stack = allocate_stack(bytes)?;
    let block = stack
        .as_ptr()
        .map_addr(|address| (address + stack_bytes).next_multiple_of(layout.align()));

    // SAFETY: размер обнулённого региона `allocate_stack` включает блок и отступ выравнивания.
    // До запуска потока к блоку обращается только этот срез.
    let block = unsafe { slice::from_raw_parts_mut(block, layout.bytes()) };

    layout.write(block);
    let start = tls_block::entry_through(block, entry);

    let process = match process_self() {
        Ok(process) => process,
        Err(error) => {
            // SAFETY: стек только что выдан `allocate_stack` и никем не адресуется.
            unsafe { release_stack(stack, bytes) };
            return Err(error);
        }
    };
    // `ProcessSelf` ставит свежую запись таблицы handle на каждый вызов, и её закрывает
    // владелец `process`.
    let created = thread_create(
        process.as_raw(),
        start as *const () as u64,
        block.as_ptr().addr() as u64,
        arg as u64,
        u64::from(priority),
    );
    drop(process);

    match created {
        Ok(thread) => Ok(Spawned {
            thread,
            stack,
            stack_bytes: bytes,
        }),
        Err(error) => {
            // SAFETY: поток не стартовал, стек остался только у вызывающего.
            unsafe { release_stack(stack, bytes) };
            Err(error)
        }
    }
}

/// Снимает отображение стека потока и возвращает его регион ядру.
///
/// # Safety
///
/// Поток терминирован, его стек больше никем не адресуется, а `stack` и `stack_bytes` взяты
/// у одного [`Spawned`].
pub unsafe fn release_stack(stack: NonNull<u8>, stack_bytes: usize) {
    let pages = PageAlignedU64::new(stack.addr().get() as u64)
        .zip(NonZeroU64::new(stack_bytes as u64))
        .and_then(|(start, size)| MemoryRange::new(start, size));

    let _ = pages.map(memory_free);
}

fn allocate_stack(bytes: usize) -> Result<NonNull<u8>, SyscallError> {
    let resource = metering_handle().ok_or(SyscallError::OutOfMemory)?;

    let va = memory_allocate(
        resource,
        bytes as u64,
        UserMemFlags::ReadWrite.raw() | MEMORY_ALLOCATE_GUARD_PAGE,
    );
    if let Some(error) = SyscallError::from_return(va) {
        return Err(error);
    }

    let address = usize::try_from(va).map_err(|_| SyscallError::OutOfMemory)?;
    NonNull::new(address as *mut u8).ok_or(SyscallError::OutOfMemory)
}

struct SpawnPayload {
    entry: extern "C" fn(usize) -> u32,
    arg: usize,
}

extern "C" fn trampoline(payload: usize) -> ! {
    // SAFETY: payload получен из Box::into_raw в spawn и реконструируется ровно
    // один раз; разыменование освобождает аллокацию до расходящегося thread_exit.
    let SpawnPayload { entry, arg } = *unsafe { Box::from_raw(payload as *mut SpawnPayload) };
    exit(entry(arg))
}

/// Завершает текущий поток с кодом `code` после деструкторов его локальных данных.
pub fn exit(code: u32) -> ! {
    // Уход потока - последний момент, когда его локальные данные ещё адресуемы.
    run_destructors();
    exit_after_destructors(code)
}

/// Завершает текущий поток с кодом `code`, когда деструкторы его локальных данных уже
/// прогнаны. Кеш кучи потока перед выходом возвращается процессу.
pub fn exit_after_destructors(code: u32) -> ! {
    crate::heap::release_thread_cache();
    thread_exit(u64::from(code))
}

/// Запускает поток в текущем процессе с телом `body` и параметрами [`Builder::new`].
pub fn spawn_owned<F>(body: F) -> Result<JoinHandle, SyscallError>
where
    F: FnOnce() -> u32 + Send + 'static,
{
    Builder::new().spawn_owned(body)
}

/// Запускает поток с телом `body`, чей возврат завершает процесс как отказ `run`: причина
/// пишется в журнал строкой `stopped: {reason}`, и процесс завершается кодом
/// [`FAILED_EXIT_CODE`](crate::FAILED_EXIT_CODE).
pub fn spawn_bound<F, E>(body: F) -> Result<JoinHandle, SyscallError>
where
    F: FnOnce() -> E + Send + 'static,
    E: Display,
{
    spawn_owned(move || finish(Err::<(), E>(body())))
}

extern "C" fn run_owned(payload: usize) -> u32 {
    // SAFETY: payload получен из Box::into_raw в spawn_owned и реконструируется
    // ровно один раз: этот поток - единственный его владелец.
    let body = *unsafe { Box::from_raw(payload as *mut Box<dyn FnOnce() -> u32>) };
    body()
}

/// Запускает поток в текущем процессе с параметрами [`Builder::new`]. Поток входит в
/// `entry(arg)` и завершается её кодом возврата.
pub fn spawn(entry: extern "C" fn(usize) -> u32, arg: usize) -> Result<JoinHandle, SyscallError> {
    Builder::new().spawn(entry, arg)
}

/// Приостанавливает вызывающий поток не меньше чем на `duration` по монотонным часам.
pub fn sleep(duration: Duration) {
    // Адрес futex локален вызову, и ожидание истекает сроком. Ложное пробуждение возвращает
    // управление раньше, и ожидание продолжается до того же срока.
    let idle = Futex::new(0);
    let deadline = Deadline::after(Some(duration));
    while wait_deadline(&idle, 0, &deadline) {}
}

/// Дескриптор запущенного потока владеет его хэндлом и стеком.
///
/// `join` ждёт терминации и освобождает стек. Разрушение без `join` закрывает хэндл и оставляет
/// стек выданным.
pub struct JoinHandle {
    thread: IssuedHandle<kind::Thread>,
    stack: NonNull<u8>,
    stack_bytes: usize,
}

// SAFETY: поля описывают чужой поток и его стек, и владение ими переносится целиком; стек
// адресуется только при освобождении, когда поток уже терминирован.
unsafe impl Send for JoinHandle {}
// SAFETY: см. impl Send - по общей ссылке стек недоступен, а операции над потоком идут через
// его собственный хэндл.
unsafe impl Sync for JoinHandle {}

impl JoinHandle {
    pub const fn handle(&self) -> Handle<kind::Thread> {
        self.thread.as_raw()
    }

    /// Нижняя граница стека потока. Под ней лежит защитная страница.
    #[must_use]
    pub const fn stack(&self) -> NonNull<u8> {
        self.stack
    }

    /// Ждёт терминации потока до `timeout`. Ожидание, снятое запросом прерывания потока,
    /// продолжается с остатком срока.
    pub fn wait(&self, timeout: Timeout) -> Result<(), SyscallError> {
        let deadline = Deadline::after(
            (timeout != Timeout::INFINITE).then(|| Duration::from_nanos(timeout.raw())),
        );
        let mut remaining = timeout;

        loop {
            let observed = signal_wait_one(self.thread.as_raw(), SIGNALED, remaining);
            if observed >= 0 {
                return Ok(());
            }

            let error = SyscallError::from_return(observed).unwrap_or(SyscallError::Canceled);
            if error != SyscallError::Interrupted {
                return Err(error);
            }

            remaining = deadline.remaining().ok_or(SyscallError::Timeout)?;
        }
    }

    /// Ждёт терминации потока до `timeout` и освобождает его стек.
    ///
    /// Отказ ожидания потребляет `self`: хэндл закрывается, а стек остаётся выданным.
    pub fn join(self, timeout: Timeout) -> Result<(), SyscallError> {
        self.wait(timeout)?;
        // SAFETY: поток терминирован, и стек больше никем не адресуется; указатель и размер
        // взяты у одного запуска.
        unsafe { release_stack(self.stack, self.stack_bytes) };
        Ok(())
    }

    /// Финальный exit-код завершённого потока.
    pub fn exit_code(&self) -> Result<u32, SyscallError> {
        let code = thread_exit_code(self.thread.as_raw());
        if code < 0 {
            return Err(SyscallError::from_return(code).unwrap_or(SyscallError::BadHandle));
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        Ok((code as u64 & 0xFFFF_FFFF) as u32)
    }
}
