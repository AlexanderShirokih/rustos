#![allow(unsafe_code)]

use alloc::boxed::Box;
use core::{marker::PhantomData, mem::size_of, ptr::NonNull};

use memory::{memory_mapper::AddressSpaceHandle, virtual_address::VirtualAddress};

use crate::UserEntry;

/// Верхний предел числа CPU: [`CpuId`] за него не выходит, и им
/// ограничены и per-CPU таблицы платформенного слоя, и очередь готовых потоков
/// на CPU внутри планировщика.
pub const MAX_CPUS: usize = 16;

/// Идентификатор CPU. Всегда меньше [`MAX_CPUS`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(transparent)]
pub struct CpuId(u16);

impl CpuId {
    /// Boot CPU: он существует в любой конфигурации.
    pub const ZERO: Self = Self(0);

    /// `None` - идентификатор не меньше [`MAX_CPUS`]: такой CPU ядру неизвестен.
    pub const fn new(raw: u16) -> Option<Self> {
        if (raw as usize) < MAX_CPUS {
            Some(Self(raw))
        } else {
            None
        }
    }

    pub const fn raw(self) -> u16 {
        self.0
    }

    pub const fn as_index(self) -> usize {
        self.0 as usize
    }
}

/// Ошибки выделения стека.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StackError {
    InvalidSize,
    OutOfMemory,
    Unsupported,
}

/// Функция trampoline для первого запуска потока.
pub type TrampolineFn = unsafe extern "C" fn(arg: *mut ()) -> !;

const STACK_CANARY_VALUE: u128 = 0xDEAD_C0DE_FACE_FEED_BEEF_BAD0_DEAD_F00Du128;

/// Размер canary в байтах.
pub const STACK_CANARY_SIZE: usize = size_of::<u128>();
/// Байтовое представление canary в little-endian.
pub const STACK_CANARY: [u8; STACK_CANARY_SIZE] = STACK_CANARY_VALUE.to_le_bytes();

struct PreemptionGuard<C: ArchCpu> {
    was_enabled: bool,
    _marker: PhantomData<C>,
}

impl<C: ArchCpu> Drop for PreemptionGuard<C> {
    fn drop(&mut self) {
        if self.was_enabled {
            C::enable_preemption();
        }
    }
}

/// Выполняет `f` с выключенным preemption и восстанавливает исходное состояние.
pub fn with_preemption_disabled<C: ArchCpu, R>(f: impl FnOnce() -> R) -> R {
    let was_enabled = C::preemption_enabled();
    C::disable_preemption();
    let _guard = PreemptionGuard::<C> {
        was_enabled,
        _marker: PhantomData,
    };
    f()
}

/// Владеющий стек потока с canary в начале (low addresses).
pub struct ThreadStack {
    bytes: Box<[u8]>,
    top: NonNull<u8>,
    canary_addr: NonNull<u8>,
    cleanup: Option<Box<dyn FnOnce() + Send + 'static>>,
}

// SAFETY: ThreadStack владеет памятью стека и не предоставляет aliasing access к её содержимому.
unsafe impl Send for ThreadStack {}
// SAFETY: доступ к стеку синхронизируется владением Thread в scheduler, cached pointer read-only.
unsafe impl Sync for ThreadStack {}

impl ThreadStack {
    pub fn from_boxed_bytes(bytes: Box<[u8]>) -> Result<Self, StackError> {
        Self::with_cleanup(bytes, None)
    }

    pub fn with_cleanup(
        mut bytes: Box<[u8]>,
        cleanup: Option<Box<dyn FnOnce() + Send + 'static>>,
    ) -> Result<Self, StackError> {
        if bytes.len() < STACK_CANARY_SIZE {
            return Err(StackError::InvalidSize);
        }

        let base = bytes.as_mut_ptr();
        // SAFETY: запись STACK_CANARY_SIZE байт в начало живого Box<[u8]>; границы
        // проверены выше через bytes.len() >= STACK_CANARY_SIZE.
        unsafe {
            core::ptr::copy_nonoverlapping(STACK_CANARY.as_ptr(), base, STACK_CANARY_SIZE);
        }
        // SAFETY: base != null, так как Box<[u8]> жив и не пуст.
        let canary_addr = unsafe { NonNull::new_unchecked(base) };
        let top = NonNull::new(base.wrapping_add(bytes.len())).ok_or(StackError::InvalidSize)?;

        Ok(Self {
            bytes,
            top,
            canary_addr,
            cleanup,
        })
    }

    pub fn top(&self) -> NonNull<u8> {
        self.top
    }

    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    /// `true`, если стек пуст (согласованность с `len()`).
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// `true`, если canary в основании стека не повреждён.
    pub fn check_canary(&self) -> bool {
        let mut actual = [0u8; STACK_CANARY_SIZE];
        // SAFETY: canary_addr указывает в начало живого Box<[u8]> длиной >= STACK_CANARY_SIZE.
        unsafe {
            core::ptr::copy_nonoverlapping(
                self.canary_addr.as_ptr(),
                actual.as_mut_ptr(),
                STACK_CANARY_SIZE,
            );
        }
        actual == STACK_CANARY
    }

    /// Адрес начала стека (low addresses) для диагностических сообщений.
    pub fn base_addr(&self) -> usize {
        self.canary_addr.as_ptr() as usize
    }
}

impl Drop for ThreadStack {
    fn drop(&mut self) {
        if let Some(cleanup) = self.cleanup.take() {
            cleanup();
        }
    }
}

/// Контекст потока, зависящий от целевой архитектуры.
pub trait ArchContext: Sized + Send + 'static {
    type Cpu: ArchCpu;
    type Stack: ThreadStackAllocator;

    /// Верхняя (exclusive) граница user-адресного пространства.
    const USER_VA_END: usize;

    fn init(stack_top: NonNull<u8>, entry: TrampolineFn, arg: *mut ()) -> Self;

    /// Инициализирует контекст для первого входа в user-режим.
    fn init_user(entry: UserEntry) -> Self;

    /// Не возвращается: первый прыжок в стек выбранного потока.
    ///
    /// # Safety
    /// Должен вызываться ровно один раз на CPU при замаскированных IRQ. `next`
    /// должен указывать на инициализированный контекст, валидный пока поток жив.
    unsafe fn start(next: &Self) -> !;

    /// Сохраняет регистры `prev` и восстанавливает регистры `next`.
    ///
    /// # Safety
    /// Вызывается только планировщиком при выключенном preemption и эксклюзивном
    /// владении обоими контекстами через отложенный `ScheduleAction`.
    /// Оба указателя должны указывать на живые `ThreadStack`-владеемые контексты.
    unsafe fn switch(prev: &mut Self, next: &Self);

    /// Переключает трансляцию адресов на `next`. `None` - kernel-only режим.
    /// Гарантирует, что после возврата трансляции предыдущего AS не видны.
    fn switch_address_space(_next: Option<AddressSpaceHandle>) {}

    /// Задаёт адрес IPC-буфера, видимый потоку в user-режиме. `None` снимает адрес. Новое
    /// значение действует со следующего переключения на поток.
    fn set_ipc_buffer(&mut self, _va: Option<VirtualAddress>) {}

    /// `sp` кода пользователя из кадра входа под вершиной стека ядра.
    ///
    /// # Safety
    /// `kernel_stack_top` - вершина стека ядра текущего потока, и поток вошёл в ядро из кода
    /// пользователя.
    unsafe fn user_stack_pointer(kernel_stack_top: NonNull<u8>) -> u64;
}

/// Платформенный слой не принял per-CPU состояние планировщика.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CpuLocalError {
    /// Блок текущего CPU не установлен. Планировщику некуда положить своё
    /// состояние, и найти его обратно он не сможет.
    NotInstalled,
}

impl core::fmt::Display for CpuLocalError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            CpuLocalError::NotInstalled => {
                f.write_str("the platform has no per-CPU block for this CPU")
            }
        }
    }
}

/// Операции CPU, необходимые планировщику.
pub trait ArchCpu: Send + Sync + 'static {
    fn current_id() -> CpuId;

    /// Сохраняет указатель на per-CPU состояние в CPU-local регистре.
    ///
    /// Отказ означает, что планировщик на этом CPU не поднимется. Свой
    /// `Cpu` он находит только через этот указатель.
    ///
    /// # Safety
    /// Указатель должен жить всё время жизни CPU.
    unsafe fn install_cpu_local(_cpu: *mut ()) -> Result<(), CpuLocalError> {
        Ok(())
    }

    fn cpu_local_ptr() -> *mut () {
        core::ptr::null_mut()
    }

    /// Поднимает остальные CPU системы. Вызывается один раз boot CPU, после
    /// того как планировщик готов принимать CPU: стартующий CPU входит в него
    /// сразу.
    fn start_secondaries() {}

    /// Просит `target` перевыбрать поток: у него или у загруженного соседа появилась
    /// работа, а он мог уйти в idle. Вызывается вне scheduler-лока. `target` может
    /// быть текущим CPU.
    fn send_reschedule(_target: CpuId) {}

    fn idle() -> !;

    fn enable_preemption() {}

    fn disable_preemption() {}

    fn preemption_enabled() -> bool {
        true
    }
}

/// Аллокатор стека потока.
pub trait ThreadStackAllocator: Send + Sync + 'static {
    fn allocate(pages: usize) -> Result<ThreadStack, StackError>;
}

/// Монотонный источник времени.
pub trait TimerSource: Send + Sync + 'static {
    fn now_ns(&self) -> u64;

    /// Взводит таймер текущего CPU на абсолютный срок. Срок `u64::MAX` за время
    /// работы системы не наступает и оставляет CPU без прерываний таймера.
    fn schedule_next(&self, deadline_ns: u64);
}
