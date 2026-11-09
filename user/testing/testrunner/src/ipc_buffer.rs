//! E2E проверка per-thread IPC-буфера из EL0:
//! - main-поток получает адрес буфера через `ipc_buffer_ptr()`, пишет паттерн
//!   в `data`/`tag`/`caps` и читает обратно (round-trip);
//! - `ipc_buffer_ptr()` каждого потока совпадает с адресом из syscall
//!   `ipc_buffer_addr()`, а адреса двух потоков одного процесса различаются;
//! - вызовы памяти процесса не снимают и не меняют IPC-буфер потока, а его VA
//!   освобождается с завершением потока.

use core::sync::atomic::{
    AtomicBool, AtomicU64,
    Ordering::{Acquire, Relaxed, Release},
};

use kernel_objects::Resource;
use runtime::{
    Timeout, UserMemFlags, ipc_buffer_addr, ipc_buffer_ptr, memory_allocate_at, memory_free,
    memory_remap, memory_reserve, memory_unmap, spawn, thread_yield,
};
use syscall::{IPC_BUFFER_DATA_MAX, MEMORY_MAP_REPLACE, SyscallError, encode_tag};

use crate::vm::pages;

const JOIN_TIMEOUT: Timeout = Timeout::from_secs(5);
const PAGE_SIZE: u64 = syscall::PAGE_SIZE as u64;

static SIBLING_VA: AtomicU64 = AtomicU64::new(0);
static HELD_VA: AtomicU64 = AtomicU64::new(0);
static HELD_RELEASED: AtomicBool = AtomicBool::new(false);

#[test_harness::test]
fn ipc_buffer_roundtrip() {
    let ptr = ipc_buffer_ptr().expect("user thread must have an ipc buffer");
    test_harness::check!(!ptr.is_null());

    // SAFETY: ядро замаппило IPC-буфер user-RW размером в одну страницу;
    // запись/чтение полей структуры лежат в его границах. Поток - единственный
    // владелец буфера, гонки исключены.
    unsafe {
        let buf = &mut *ptr;
        buf.tag = encode_tag(IPC_BUFFER_DATA_MAX, 2);
        buf.caps[0] = 0xAABB_CCDD;
        buf.caps[1] = 0x1122_3344;
        for (i, slot) in buf.data.iter_mut().enumerate() {
            *slot = (i as u8) ^ 0x5A;
        }

        test_harness::check_eq!(buf.tag, encode_tag(IPC_BUFFER_DATA_MAX, 2));
        test_harness::check_eq!(buf.caps[0], 0xAABB_CCDD);
        test_harness::check_eq!(buf.caps[1], 0x1122_3344);
        for (i, slot) in buf.data.iter().enumerate() {
            test_harness::check_eq!(*slot, (i as u8) ^ 0x5A);
        }
    }
}

extern "C" fn sibling_worker(_arg: usize) -> u32 {
    let ret = ipc_buffer_addr();
    let va = u64::try_from(ret).unwrap_or(0);
    if ipc_buffer_ptr().map(|ptr| ptr as u64) != Some(va) {
        return 3;
    }

    // Round-trip по собственному буферу, чтобы убедиться, что VA рабочий.
    if va != 0 {
        let ptr = va as *mut u8;
        // SAFETY: собственный per-thread буфер потока, user-RW, одна страница.
        unsafe {
            ptr.write_volatile(0xC3);
            if ptr.read_volatile() != 0xC3 {
                return 2;
            }
        }
    }

    SIBLING_VA.store(va, Relaxed);
    0
}

#[test_harness::test]
fn ipc_buffer_per_thread_distinct() {
    let main_ret = ipc_buffer_addr();
    test_harness::check!(main_ret > 0);
    let main_va = u64::try_from(main_ret).expect("positive va fits u64");
    test_harness::check_eq!(ipc_buffer_ptr().map(|ptr| ptr as u64), Some(main_va));

    let thread = spawn(sibling_worker, 0).expect("spawn sibling worker");
    thread
        .join(JOIN_TIMEOUT)
        .expect("sibling joins before timeout");

    let sibling_va = SIBLING_VA.load(Relaxed);
    test_harness::check!(sibling_va > 0);
    test_harness::check!(sibling_va != main_va);
}

extern "C" fn held_worker(_arg: usize) -> u32 {
    let va = u64::try_from(ipc_buffer_addr()).unwrap_or(0);
    HELD_VA.store(va, Release);
    while !HELD_RELEASED.load(Acquire) {
        thread_yield();
    }

    0
}

#[test_harness::test]
fn memory_calls_leave_thread_ipc_buffer_alone() {
    let thread = spawn(held_worker, 0).expect("spawn held worker");
    let mut va = HELD_VA.load(Acquire);
    while va == 0 {
        thread_yield();
        va = HELD_VA.load(Acquire);
    }

    test_harness::check_eq!(
        memory_remap(pages(va, PAGE_SIZE), UserMemFlags::ReadOnly.raw()),
        SyscallError::NotFound.as_return_value()
    );
    test_harness::check_eq!(
        memory_free(pages(va, PAGE_SIZE)),
        SyscallError::NotFound.as_return_value()
    );
    test_harness::check_eq!(
        memory_reserve(pages(va, PAGE_SIZE)),
        SyscallError::NotFound.as_return_value()
    );
    test_harness::check_eq!(
        memory_unmap(pages(va, PAGE_SIZE)),
        SyscallError::NotFound.as_return_value()
    );
    let resource = Resource::self_resource().expect("self metering resource");
    test_harness::check_eq!(
        memory_allocate_at(
            resource.as_raw(),
            pages(va, PAGE_SIZE),
            UserMemFlags::ReadWrite.raw() | MEMORY_MAP_REPLACE
        ),
        SyscallError::NotFound.as_return_value()
    );

    HELD_RELEASED.store(true, Release);
    thread.join(JOIN_TIMEOUT).expect("held worker joins");

    test_harness::check_eq!(
        memory_reserve(pages(va, PAGE_SIZE)),
        i64::try_from(va).expect("va fits i64")
    );
    test_harness::check_eq!(memory_free(pages(va, PAGE_SIZE)), 0);
}
