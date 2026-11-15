use alloc::sync::Arc;

use capability::{CancelTarget, ThreadObject};
use io::MemoryRange;
use memory::virtual_address::PageAlignedVirtualAddress;
use syscall::UserExceptionHandler;

use super::arch::{ArchContext, CpuId, ThreadStack};
use crate::{Priority, ProcessId, ThreadId};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThreadState {
    Ready,
    Running,
    Blocked,
    Sleeping { wakeup_at_ns: u64 },
    Terminated,
}

#[derive(Debug, Default)]
struct ThreadRequests {
    exit: Option<i32>,
    interrupt: Option<InterruptRequest>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InterruptRequest {
    Pending,
    WaitInterrupted,
    WaitConsumed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UserReturn {
    Resume,
    Exit(i32),
    Interrupt(UserExceptionHandler),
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
    ipc_buffer: Option<MemoryRange<PageAlignedVirtualAddress>>,
    blocked_cancel: Option<Arc<dyn CancelTarget>>,
    requests: ThreadRequests,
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
            requests: ThreadRequests::default(),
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
    pub fn ipc_buffer(&self) -> Option<MemoryRange<PageAlignedVirtualAddress>> {
        self.ipc_buffer
    }

    /// Прикрепляет IPC-буфер к потоку. Вызывается один раз при создании user-потока.
    pub fn set_ipc_buffer(&mut self, buffer: MemoryRange<PageAlignedVirtualAddress>) {
        self.arch.set_ipc_buffer(Some(buffer.start().as_virtual()));
        self.ipc_buffer = Some(buffer);
    }

    /// Снимает IPC-буфер с потока при терминации.
    pub fn take_ipc_buffer(&mut self) -> Option<MemoryRange<PageAlignedVirtualAddress>> {
        self.arch.set_ipc_buffer(None);
        self.ipc_buffer.take()
    }

    /// Привязывает cancel-хук активной блокировки. Возвращает хук обратно, если запрос потока
    /// снимает и это ожидание.
    pub fn arm_blocked_cancel(
        &mut self,
        cancel: Arc<dyn CancelTarget>,
    ) -> Option<Arc<dyn CancelTarget>> {
        if self.wait_canceled_by_request() {
            return Some(cancel);
        }

        self.blocked_cancel = Some(cancel);

        None
    }

    /// Снимает cancel-хук блокировки после её разрешения. `canceled` - ожидание разрешила
    /// отмена. `true`, если эту отмену вызвал запрос прерывания.
    pub fn disarm_blocked_cancel(&mut self, canceled: bool) -> bool {
        self.blocked_cancel = None;
        if self.requests.interrupt != Some(InterruptRequest::WaitInterrupted) {
            return false;
        }

        // Ожидание, разрешённое раньше отмены, прерыванием не считается, и запрос снимает
        // следующее ожидание.
        self.requests.interrupt = Some(if canceled {
            InterruptRequest::WaitConsumed
        } else {
            InterruptRequest::Pending
        });

        canceled
    }

    /// Изымает cancel-хук блокировки, которую снимает поставленный потоку запрос.
    pub fn take_requested_cancel(&mut self) -> Option<Arc<dyn CancelTarget>> {
        if self.blocked_cancel.is_none() || !self.wait_canceled_by_request() {
            return None;
        }

        self.blocked_cancel.take()
    }

    /// Код выхода, с которым поток завершится на границе возврата в код пользователя.
    pub fn exit_request(&self) -> Option<i32> {
        self.requests.exit
    }

    /// Ставит запрос выхода. `false`, если запрос уже стоит.
    pub fn request_exit(&mut self, code: i32) -> bool {
        if self.requests.exit.is_some() {
            return false;
        }

        self.requests.exit = Some(code);

        true
    }

    /// Ставит запрос прерывания. Запрос, который ещё не доставлен, поглощает новый.
    pub fn request_interrupt(&mut self) {
        if self.requests.interrupt.is_none() {
            self.requests.interrupt = Some(InterruptRequest::Pending);
        }
    }

    pub(crate) fn take_user_return(&mut self) -> UserReturn {
        if let Some(code) = self.requests.exit {
            return UserReturn::Exit(code);
        }

        if self.requests.interrupt.is_none() {
            return UserReturn::Resume;
        }
        let Some(handler) = self.interrupt_handler() else {
            return UserReturn::Resume;
        };

        self.requests.interrupt = None;
        self.handling_exception = true;

        UserReturn::Interrupt(handler)
    }

    fn wait_canceled_by_request(&mut self) -> bool {
        if self.requests.exit.is_some() {
            return true;
        }

        if self.interrupt_handler().is_none()
            || self.requests.interrupt != Some(InterruptRequest::Pending)
        {
            return false;
        }

        self.requests.interrupt = Some(InterruptRequest::WaitInterrupted);

        true
    }

    /// Обработчик, которому доставляется запрос прерывания. Поток в обработке получает событие
    /// после возврата в код пользователя, и его ожидания запрос не снимает.
    fn interrupt_handler(&self) -> Option<UserExceptionHandler> {
        self.exception_handler.filter(|_| !self.handling_exception)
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
