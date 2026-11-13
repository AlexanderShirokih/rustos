#![allow(dead_code)]
#![allow(clippy::unwrap_used)]
#![allow(clippy::indexing_slicing, clippy::panic)]

use core::{
    num::{NonZeroU64, NonZeroUsize},
    sync::atomic::AtomicU32,
};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use capability::{
    CancelTarget, HandleTable, IpcError, KernelRuntime, LoadImageError, ProcessObject, SpawnError,
    StartProcessError, ThreadObject, UserImageInstall, UserStartSpec, UserThreadEntry, WaitToken,
    install_runtime,
};
use io::MemoryRange;
use kbase::MutexCell;
use memory::{
    UserVmContext, frame_allocator::FrameAllocator, memory_mapper::MemoryMapper,
    physical_address::PageAlignedAddress, user_vm_allocator::UserVmAllocator,
    virtual_address::PageAlignedVirtualAddress,
};
use syscall::{UserExceptionFrame, UserExceptionHandler};
use syscall_kernel::{
    Origin, SyscallError, SyscallFrame, SyscallOp, SyscallRuntime, UserExceptionContext,
    WrittenFrame,
};

pub(crate) const USER_VM_ARENA_BASE: usize = 0x1000_0000;
pub(crate) const USER_VM_ARENA_END: usize = 0x1100_0000;

type UserVm = (
    Arc<dyn MemoryMapper + Send + Sync>,
    Arc<MutexCell<UserVmAllocator>>,
);

pub(crate) struct TableRuntime {
    handle_table: Mutex<Option<Arc<MutexCell<HandleTable>>>>,
}

#[derive(Default)]
pub(crate) struct StubSyscallRuntime {
    user_vm: Mutex<Option<UserVm>>,
    ipc_buffer_va: Mutex<Option<u64>>,
    frame_allocator: Mutex<Option<&'static (dyn FrameAllocator + Send + Sync)>>,
    exception_handler: Mutex<Option<UserExceptionHandler>>,
    handling_exception: Mutex<bool>,
    interrupt_pending: Mutex<bool>,
    interrupted: Mutex<Vec<Arc<ThreadObject>>>,
}

pub(crate) struct TestFrame {
    pub(crate) op: u16,
    pub(crate) args: [u64; 6],
    pub(crate) ret: i64,
    pub(crate) secondary: u64,
    pub(crate) user: UserExceptionFrame,
}

impl TableRuntime {
    fn new() -> Self {
        Self {
            handle_table: Mutex::new(None),
        }
    }

    pub(crate) fn set_handle_table(&self, table: Arc<MutexCell<HandleTable>>) {
        *self.handle_table.lock().unwrap() = Some(table);
    }
}

impl KernelRuntime for TableRuntime {
    fn current_wait_token(&self) -> WaitToken {
        WaitToken::new(NonZeroU64::new(1).unwrap())
    }
    fn now_ns(&self) -> u64 {
        0
    }
    fn current_handle_table(&self) -> Option<Arc<MutexCell<HandleTable>>> {
        self.handle_table.lock().unwrap().clone()
    }
    fn exit_current_thread(&self, _exit_code: i32) -> ! {
        panic!("exit_current_thread must not be called");
    }
    fn exit_current_process(&self, _exit_code: i32) -> ! {
        panic!("exit_current_process must not be called");
    }
    fn yield_current(&self) {}
    fn block_current_until(&self, _ready_flag: &AtomicU32, _timeout_ns: Option<u64>) {}
    fn unblock(&self, _token: WaitToken) {}
    fn set_blocked_cancel(&self, _cancel: Arc<dyn CancelTarget>) {}
    fn clear_blocked_cancel(&self, _canceled: bool) -> bool {
        false
    }
    fn release_process_holder(&self, _process: &Arc<ProcessObject>) {}
}

impl StubSyscallRuntime {
    pub(crate) fn set_mapper(&self, mapper: Arc<dyn MemoryMapper + Send + Sync>) {
        self.set_user_vm(mapper, user_vm_allocator());
    }

    pub(crate) fn set_user_vm(
        &self,
        mapper: Arc<dyn MemoryMapper + Send + Sync>,
        allocator: Arc<MutexCell<UserVmAllocator>>,
    ) {
        *self.user_vm.lock().unwrap() = Some((mapper, allocator));
    }

    pub(crate) fn clear_user_vm(&self) {
        *self.user_vm.lock().unwrap() = None;
    }

    pub(crate) fn set_ipc_buffer_va(&self, va: u64) {
        *self.ipc_buffer_va.lock().unwrap() = Some(va);
    }

    pub(crate) fn set_handling_exception(&self, handling: bool) {
        *self.handling_exception.lock().unwrap() = handling;
    }

    pub(crate) fn set_interrupt_pending(&self, pending: bool) {
        *self.interrupt_pending.lock().unwrap() = pending;
    }

    pub(crate) fn take_interrupted(&self) -> Vec<Arc<ThreadObject>> {
        core::mem::take(&mut *self.interrupted.lock().unwrap())
    }

    pub(crate) fn set_frame_allocator(
        &self,
        allocator: &'static (dyn FrameAllocator + Send + Sync),
    ) {
        *self.frame_allocator.lock().unwrap() = Some(allocator);
    }
}

impl SyscallRuntime for StubSyscallRuntime {
    fn current_user_vm(&self) -> Option<UserVmContext> {
        let (mapper, allocator) = self.user_vm.lock().unwrap().clone()?;
        Some(UserVmContext::new(mapper, allocator))
    }
    fn current_ipc_buffer_va(&self) -> Option<u64> {
        *self.ipc_buffer_va.lock().unwrap()
    }
    fn frame_allocator(&self) -> Option<&'static (dyn FrameAllocator + Send + Sync)> {
        *self.frame_allocator.lock().unwrap()
    }
    fn current_thread_object(&self) -> Option<Arc<ThreadObject>> {
        None
    }
    fn current_process_object(&self) -> Option<Arc<ProcessObject>> {
        None
    }
    fn current_exception_handler(&self) -> Option<UserExceptionHandler> {
        *self.exception_handler.lock().unwrap()
    }
    fn set_current_exception_handler(&self, handler: Option<UserExceptionHandler>) {
        *self.exception_handler.lock().unwrap() = handler;
    }
    fn current_handling_exception(&self) -> bool {
        *self.handling_exception.lock().unwrap()
    }
    fn set_current_handling_exception(&self, handling: bool) {
        self.set_handling_exception(handling);
    }
    fn thread_in_current_process(&self, _thread: &Arc<ThreadObject>) -> Option<bool> {
        None
    }
    fn create_empty_process(&self, _name: &str) -> Result<Arc<ProcessObject>, SpawnError> {
        Ok(ProcessObject::new())
    }
    fn create_user_thread(
        &self,
        _process: &Arc<ProcessObject>,
        _entry: UserThreadEntry,
    ) -> Result<Arc<ThreadObject>, SpawnError> {
        Ok(ThreadObject::new())
    }
    fn interrupt_thread(&self, thread: &Arc<ThreadObject>) {
        self.interrupted.lock().unwrap().push(thread.clone());
    }
    fn user_return(&self) -> Option<UserExceptionHandler> {
        let handler = self.current_exception_handler()?;
        if self.current_handling_exception() {
            return None;
        }
        if !core::mem::take(&mut *self.interrupt_pending.lock().unwrap()) {
            return None;
        }
        self.set_handling_exception(true);

        Some(handler)
    }
    fn terminate_thread(&self, _thread: &Arc<ThreadObject>, _code: i32) -> Result<(), IpcError> {
        Ok(())
    }
    fn terminate_process(&self, _process: &Arc<ProcessObject>, _code: i32) -> Result<(), IpcError> {
        Ok(())
    }
    fn load_user_image_into(
        &self,
        _process: &Arc<ProcessObject>,
        _install: &UserImageInstall,
    ) -> Result<(), LoadImageError> {
        Ok(())
    }
    fn start_user_process(
        &self,
        _process: &Arc<ProcessObject>,
        _spec: UserStartSpec,
    ) -> Result<Arc<ThreadObject>, StartProcessError> {
        Ok(ThreadObject::new())
    }
}

impl TestFrame {
    pub(crate) fn new(op: u16, args: [u64; 6]) -> Self {
        Self {
            op,
            args,
            ret: 0,
            secondary: 0,
            user: UserExceptionFrame::zeroed(),
        }
    }
}

impl UserExceptionContext for TestFrame {
    fn save_user_state(&self) -> UserExceptionFrame {
        self.user
    }
    fn load_user_state(&mut self, frame: &UserExceptionFrame) {
        self.user = *frame;
    }
    fn enter_handler(&mut self, handler: &UserExceptionHandler, frame: &WrittenFrame) {
        self.user.pc = handler.entry();
        self.user.regs[0] = frame.address();
        self.user.sp = frame.address();
        self.user.tpidr_el0 = handler.tls();
    }
}

impl SyscallFrame for TestFrame {
    fn op_raw(&self) -> u16 {
        self.op
    }
    fn arg(&self, idx: usize) -> u64 {
        self.args[idx]
    }
    fn set_return(&mut self, value: i64) {
        self.ret = value;
    }
    fn set_secondary_return(&mut self, value: u64) {
        self.secondary = value;
    }
    fn origin(&self) -> Origin {
        Origin::User
    }
}

pub(crate) fn install(syscall: Arc<dyn SyscallRuntime>) -> Arc<TableRuntime> {
    let kernel = Arc::new(TableRuntime::new());
    let dyn_kernel: Arc<dyn KernelRuntime> = kernel.clone();
    install_runtime(dyn_kernel);
    syscall_kernel::install_runtime(syscall);
    kernel
}

pub(crate) fn runtimes() -> &'static (Arc<TableRuntime>, Arc<StubSyscallRuntime>) {
    static RUNTIMES: OnceLock<(Arc<TableRuntime>, Arc<StubSyscallRuntime>)> = OnceLock::new();
    RUNTIMES.get_or_init(|| {
        let stub = Arc::new(StubSyscallRuntime::default());
        (install(stub.clone()), stub)
    })
}

pub(crate) fn user_vm_allocator() -> Arc<MutexCell<UserVmAllocator>> {
    let arena = MemoryRange::from_bounds(
        PageAlignedVirtualAddress::from_usize(USER_VM_ARENA_BASE).unwrap(),
        PageAlignedVirtualAddress::from_usize(USER_VM_ARENA_END).unwrap(),
    )
    .unwrap();

    Arc::new(MutexCell::new(UserVmAllocator::new(arena)))
}

pub(crate) fn va_range(start: usize, size: usize) -> MemoryRange<PageAlignedVirtualAddress> {
    PageAlignedVirtualAddress::from_usize(start)
        .zip(NonZeroUsize::new(size))
        .and_then(|(start, size)| MemoryRange::new(start, size))
        .unwrap()
}

pub(crate) fn pa_range(start: usize, size: usize) -> MemoryRange<PageAlignedAddress> {
    PageAlignedAddress::from_usize(start)
        .zip(NonZeroUsize::new(size))
        .and_then(|(start, size)| MemoryRange::new(start, size))
        .unwrap()
}

pub(crate) fn test_lock() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn dispatch(op: SyscallOp, args: [u64; 6]) -> Result<u64, i64> {
    let mut frame = TestFrame::new(op as u16, args);
    syscall_kernel::dispatch(&mut frame);
    u64::try_from(frame.ret).map_err(|_| frame.ret)
}

pub(crate) fn dispatch_pair(op: SyscallOp, args: [u64; 6]) -> (i64, u64) {
    let mut frame = TestFrame::new(op as u16, args);
    syscall_kernel::dispatch(&mut frame);
    (frame.ret, frame.secondary)
}

pub(crate) fn err(error: SyscallError) -> Result<u64, i64> {
    Err(error.as_return_value())
}

pub(crate) fn reserve(va: usize, size: usize) -> Result<u64, i64> {
    dispatch(
        SyscallOp::MemoryReserve,
        [va as u64, size as u64, 0, 0, 0, 0],
    )
}
