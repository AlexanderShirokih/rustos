#![allow(unsafe_code)]

use core::marker::PhantomData;

/// Типы, допустимые для volatile-доступа (целые 8/16/32/64).
///
/// `Default` требуется отказавшим чтением: вернуть значение оно обязано, а
/// прочитать его неоткуда.
///
/// # Safety
///
/// Реализации должны гарантировать, что тип:
/// - Имеет размер и выравнивание, поддерживаемые для volatile операций (1/2/4/8 байт)
/// - Безопасен для побитового чтения/записи (не содержит padding или инвариантов)
pub unsafe trait VolatileInt: Copy + Default {}
// SAFETY: примитивный целый тип без padding, размер корректен для volatile-операций.
unsafe impl VolatileInt for u8 {}
// SAFETY: примитивный целый тип без padding, размер корректен для volatile-операций.
unsafe impl VolatileInt for u16 {}
// SAFETY: примитивный целый тип без padding, размер корректен для volatile-операций.
unsafe impl VolatileInt for u32 {}
// SAFETY: примитивный целый тип без padding, размер корректен для volatile-операций.
unsafe impl VolatileInt for u64 {}

/// Простая обёртка над базовым адресом MMIO.
#[derive(Copy, Clone)]
pub struct Mmio {
    base: *mut u8, // базовый указатель на регистры
}

// SAFETY: Mmio использует только volatile операции, которые атомарны
// на уровне аппаратной шины и не требуют синхронизации.
unsafe impl Sync for Mmio {}

impl Mmio {
    /// Создаёт хэндлер по виртуальному адресу базы.
    pub const fn new(base_addr: usize) -> Self {
        Self {
            base: base_addr as *mut u8,
        }
    }

    /// Volatile-чтение типа `T` по смещению (в байтах).
    /// Требует корректного выравнивания и валидного диапазона.
    #[inline(always)]
    pub fn read<T: VolatileInt>(&self, offset: usize) -> T {
        // SAFETY: вызывающий гарантирует, что `base + offset` лежит в окне регистров.
        let p = unsafe { self.base.add(offset) }.cast::<T>();
        // SAFETY: адрес лежит в окне регистров и выровнен под `T` по контракту вызывающего.
        unsafe { core::ptr::read_volatile(p) }
    }

    /// Volatile-запись типа `T` по смещению (в байтах).
    /// Требует корректного выравнивания и валидного диапазона.
    #[inline(always)]
    pub fn write<T: VolatileInt>(&self, offset: usize, value: T) {
        // SAFETY: вызывающий гарантирует, что `base + offset` лежит в окне регистров.
        let p = unsafe { self.base.add(offset) }.cast::<T>();
        // SAFETY: адрес лежит в окне регистров и выровнен под `T` по контракту вызывающего.
        unsafe { core::ptr::write_volatile(p, value) };
    }

    #[inline(always)]
    pub fn read_reg<T: VolatileInt>(&self, reg: Reg<T>) -> T {
        self.read::<T>(reg.offset)
    }

    #[inline(always)]
    pub fn write_reg<T: VolatileInt>(&self, reg: Reg<T>, v: T) {
        self.write::<T>(reg.offset, v);
    }
}

impl From<Mmio> for usize {
    fn from(val: Mmio) -> Self {
        val.base as usize
    }
}

/// Типобезопасный дескриптор регистра со смещением и ожидаемым типом.
pub struct Reg<T> {
    /// Смещение регистра относительно базового адреса MMIO (в байтах).
    pub offset: usize,

    _t: PhantomData<T>,
}

// `T` участвует только в `PhantomData`, поэтому Reg<T> Copy/Clone безусловно.
impl<T> Copy for Reg<T> {}
impl<T> Clone for Reg<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Reg<T> {
    pub const fn new(offset: usize) -> Self {
        Self {
            offset,
            _t: PhantomData,
        }
    }

    pub const fn with_offset(&self, additional: usize) -> Self {
        Self::new(self.offset + additional)
    }
}

/// Дожидается завершения записей текущего ядра в память до следующей записи в регистр устройства.
/// Устройство или удалённый процессор, который читает память после этой записи, наблюдает все
/// записи до барьера, в том числе записи `WriteCombining`.
#[inline(always)]
pub fn complete_memory_writes() {
    #[cfg(target_arch = "aarch64")]
    // SAFETY: `dsb st` не обращается к памяти и упорядочивает только завершение записей.
    unsafe {
        core::arch::asm!("dsb st", options(nostack, preserves_flags));
    }
    #[cfg(not(target_arch = "aarch64"))]
    core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
}
