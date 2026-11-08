use alloc::sync::Arc;

use capability::{CancelTarget, ThreadObject};
use memory::{MemoryRegion, virtual_address::PageAlignedVirtualAddress};
use syscall::UserExceptionHandler;

use super::arch::{ArchContext, CpuId, ThreadStack};
use crate::{Priority, ProcessId, ThreadId};

/// Backing per-thread IPC-буфера: user-VA замапленной страницы и владение `MemoryRegion`.
///
/// `region` - одна из двух ссылок на регион. Фрейм освобождается только когда дропнуты
/// обе (вторая - `MappingTag` в `UserVmAllocator`). Изымать через [`Thread::take_ipc_buffer`].
pub struct IpcBufferSlot {
    user_va: PageAlignedVirtualAddress,
    #[allow(dead_code)]
    region: Arc<MemoryRegion>,
}

impl IpcBufferSlot {
    pub fn new(user_va: PageAlignedVirtualAddress, region: Arc<MemoryRegion>) -> Self {
        Self { user_va, region }
    }

    /// User-VA, по которому замаплен IPC-буфер текущего потока.
    pub fn user_va(&self) -> PageAlignedVirtualAddress {
        self.user_va
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThreadState {
    Ready,
    Running,
    Blocked,
    Sleeping { wakeup_at_ns: u64 },
    Terminated,
}

pub struct Thread<A: ArchContext> {
    id: ThreadId,
    process: ProcessId,
    cpu_affinity: CpuId,
    priority: Priority,
    state: ThreadState,
    time_slice_left: u32,
    arch: A,
    stack: ThreadStack,
    name: &'static str,
    target: Arc<ThreadObject>,
    ipc_buffer: Option<IpcBufferSlot>,
    blocked_cancel: Option<Arc<dyn CancelTarget>>,
    exit_request: Option<i32>,
    deferred_cleanup: usize,
    exception_handler: Option<UserExceptionHandler>,
    handling_exception: bool,
}

impl<A: ArchContext> Thread<A> {
    pub fn new(
        id: ThreadId,
        process: ProcessId,
        cpu_affinity: CpuId,
        priority: Priority,
        arch: A,
        stack: ThreadStack,
        name: &'static str,
    ) -> Self {
        Self {
            id,
            process,
            cpu_affinity,
            priority,
            state: ThreadState::Ready,
            time_slice_left: 0,
            arch,
            stack,
            name,
            target: ThreadObject::new(),
            ipc_buffer: None,
            blocked_cancel: None,
            exit_request: None,
            deferred_cleanup: 0,
            exception_handler: None,
            handling_exception: false,
        }
    }

    pub fn id(&self) -> ThreadId {
        self.id
    }

    pub fn process(&self) -> ProcessId {
        self.process
    }

    /// CPU, в очередь которого поток возвращают все пути пробуждения.
    pub fn cpu_affinity(&self) -> CpuId {
        self.cpu_affinity
    }

    pub fn set_cpu_affinity(&mut self, cpu_affinity: CpuId) {
        self.cpu_affinity = cpu_affinity;
    }

    pub fn priority(&self) -> Priority {
        self.priority
    }

    pub fn state(&self) -> ThreadState {
        self.state
    }

    pub fn set_state(&mut self, state: ThreadState) {
        self.state = state;
    }

    pub fn time_slice_left(&self) -> u32 {
        self.time_slice_left
    }

    pub fn set_time_slice_left(&mut self, time_slice_left: u32) {
        self.time_slice_left = time_slice_left;
    }

    pub fn arch(&self) -> &A {
        &self.arch
    }

    pub fn arch_mut(&mut self) -> &mut A {
        &mut self.arch
    }

    pub fn stack(&self) -> &ThreadStack {
        &self.stack
    }

    pub fn name(&self) -> &'static str {
        self.name
    }

    /// Lifecycle-capability target потока. Переживает удаление из `ThreadTable`.
    pub fn thread_object(&self) -> &Arc<ThreadObject> {
        &self.target
    }

    /// User-VA per-thread IPC-буфера. `None`, пока [`Self::set_ipc_buffer`]
    /// не вызван. Kernel-потокам буфер не назначают вовсе.
    pub fn ipc_buffer_va(&self) -> Option<PageAlignedVirtualAddress> {
        self.ipc_buffer.as_ref().map(IpcBufferSlot::user_va)
    }

    /// Прикрепляет backing IPC-буфера к потоку. Вызывается один раз при создании user-потока.
    pub fn set_ipc_buffer(&mut self, slot: IpcBufferSlot) {
        self.arch.set_ipc_buffer(Some(slot.user_va().as_virtual()));
        self.ipc_buffer = Some(slot);
    }

    /// Изымает backing IPC-буфера при терминации.
    pub fn take_ipc_buffer(&mut self) -> Option<IpcBufferSlot> {
        self.arch.set_ipc_buffer(None);
        self.ipc_buffer.take()
    }

    /// Привязывает cancel-хук активной блокировки.
    pub fn set_blocked_cancel(&mut self, cancel: Arc<dyn CancelTarget>) {
        self.blocked_cancel = Some(cancel);
    }

    /// Изымает cancel-хук блокировки (после resolve либо при запросе выхода).
    pub fn take_blocked_cancel(&mut self) -> Option<Arc<dyn CancelTarget>> {
        self.blocked_cancel.take()
    }

    /// Код выхода, с которым поток завершится на границе возврата в EL0.
    pub fn exit_request(&self) -> Option<i32> {
        self.exit_request
    }

    pub fn set_exit_request(&mut self, code: i32) {
        self.exit_request = Some(code);
    }

    /// Обработчик исключений потока. Новый поток создаётся без обработчика.
    pub fn exception_handler(&self) -> Option<UserExceptionHandler> {
        self.exception_handler
    }

    pub fn set_exception_handler(&mut self, handler: Option<UserExceptionHandler>) {
        self.exception_handler = handler;
    }

    /// Признак стоит от доставки исключения до возврата из обработчика.
    pub fn handling_exception(&self) -> bool {
        self.handling_exception
    }

    pub fn set_handling_exception(&mut self, handling: bool) {
        self.handling_exception = handling;
    }

    pub(super) fn defer_cleanup(&mut self) {
        // Счётчик отложенных очисток растёт на единицу за удержание потока и падает вместе с
        // ним: переполнить `u32` числом одновременных удержаний нечем.
        self.deferred_cleanup = self.deferred_cleanup.saturating_add(1);
    }

    pub(super) fn finish_deferred_cleanup(&mut self) {
        debug_assert!(
            self.deferred_cleanup > 0,
            "deferred cleanup counter underflow"
        );
        self.deferred_cleanup = self.deferred_cleanup.saturating_sub(1);
    }

    pub(super) fn cleanup_is_deferred(&self) -> bool {
        self.deferred_cleanup != 0
    }
}
