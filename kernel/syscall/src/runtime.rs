use alloc::sync::Arc;

use capability::{
    HandleTable, IpcError, LoadImageError, ProcessObject, SpawnError, StartProcessError,
    ThreadObject, UserImageInstall, UserStartSpec, UserThreadEntry,
};
use kbase::MutexCell;
use memory::{UserVmContext, frame_allocator::FrameAllocator};
use spin::Once;
use syscall::UserExceptionHandler;

/// Снимок IPC-контекста текущего потока: user-VM его процесса, VA IPC-буфера
/// и handle-таблица.
pub struct CurrentIpcContext {
    pub user_vm: UserVmContext,
    pub ipc_buffer_va: u64,
    pub handle_table: Arc<MutexCell<HandleTable>>,
}

pub trait SyscallRuntime: Send + Sync {
    fn current_user_vm(&self) -> Option<UserVmContext>;

    /// User-VA per-thread IPC-буфера текущего потока, либо `None`, если у
    /// потока нет буфера (kernel-поток).
    fn current_ipc_buffer_va(&self) -> Option<u64>;

    /// Снимок IPC-контекста текущего потока. Реализация по умолчанию собирает
    /// его по частям, без общей атомарности.
    fn current_ipc_context(&self) -> Option<CurrentIpcContext> {
        Some(CurrentIpcContext {
            user_vm: self.current_user_vm()?,
            ipc_buffer_va: self.current_ipc_buffer_va()?,
            handle_table: capability::runtime().current_handle_table()?,
        })
    }

    /// Аллокатор фреймов для anonymous Memory CapabilityTarget. `None` до
    /// регистрации - соответствующие syscall вернут `OutOfMemory`.
    fn frame_allocator(&self) -> Option<&'static (dyn FrameAllocator + Send + Sync)>;

    /// `Arc<ThreadObject>` текущего потока. `None`, если планировщик ещё
    /// не инициализирован и текущий поток не определён.
    fn current_thread_object(&self) -> Option<Arc<ThreadObject>>;

    /// `Arc<ProcessObject>` процесса, к которому привязан текущий поток.
    /// `None`, если планировщик ещё не инициализирован и текущий процесс не
    /// определён.
    fn current_process_object(&self) -> Option<Arc<ProcessObject>>;

    fn current_exception_handler(&self) -> Option<UserExceptionHandler>;

    /// Ставит обработчик исключений текущего потока либо снимает его при `None`.
    fn set_current_exception_handler(&self, handler: Option<UserExceptionHandler>);

    fn current_handling_exception(&self) -> bool;

    fn set_current_handling_exception(&self, handling: bool);

    /// Принадлежит ли поток процессу текущего потока. `None`, если поток или текущий поток
    /// уже убран из таблицы потоков.
    fn thread_in_current_process(&self, thread: &Arc<ThreadObject>) -> Option<bool>;

    /// Создаёт user-процесс с пустым адресным пространством и handle-таблицей.
    fn create_empty_process(&self, name: &str) -> Result<Arc<ProcessObject>, SpawnError>;

    /// Создаёт user-поток в указанном процессе и помещает его в ready-queue.
    fn create_user_thread(
        &self,
        process: &Arc<ProcessObject>,
        entry: UserThreadEntry,
    ) -> Result<Arc<ThreadObject>, SpawnError>;

    /// Ставит потоку запрос прерывания и снимает ожидание, которое запрос прерывает. Запрос к
    /// завершённому потоку не действует.
    fn interrupt_thread(&self, thread: &Arc<ThreadObject>);

    /// Опрос возврата текущего потока в код пользователя. Поток с запросом выхода завершается
    /// здесь. Возвращает обработчик, если потоку досталось событие прерывания. Поток к этому
    /// моменту находится в обработке, а запрос прерывания снят.
    fn user_return(&self) -> Option<UserExceptionHandler>;

    /// Ставит потоку запрос выхода. Поток завершается на границе возврата в код пользователя,
    /// процесс - с уходом последнего потока.
    fn terminate_thread(&self, thread: &Arc<ThreadObject>, exit_code: i32) -> Result<(), IpcError>;

    /// Снимает процесс, ставя всем его потокам запрос выхода. Поток завершается на границе
    /// возврата в код пользователя, процесс - с уходом последнего потока.
    fn terminate_process(
        &self,
        process: &Arc<ProcessObject>,
        exit_code: i32,
    ) -> Result<(), IpcError>;

    /// Устанавливает сегменты образа в child AS и прикрепляет per-process
    /// `UserVmAllocator` для его user-VA диапазона.
    fn load_user_image_into(
        &self,
        process: &Arc<ProcessObject>,
        install: &UserImageInstall,
    ) -> Result<(), LoadImageError>;

    /// Вставляет bootstrap-handle в child-table и создаёт первый
    /// user-поток.
    fn start_user_process(
        &self,
        process: &Arc<ProcessObject>,
        spec: UserStartSpec,
    ) -> Result<Arc<ThreadObject>, StartProcessError>;
}

static RUNTIME: Once<Arc<dyn SyscallRuntime>> = Once::new();

pub fn install_runtime(runtime: Arc<dyn SyscallRuntime>) {
    assert!(
        RUNTIME.get().is_none(),
        "SyscallRuntime is already installed"
    );
    let _ = RUNTIME.call_once(|| runtime);
}

pub(crate) fn installed_runtime() -> Option<&'static Arc<dyn SyscallRuntime>> {
    RUNTIME.get()
}

#[allow(clippy::expect_used)]
pub(crate) fn runtime() -> &'static Arc<dyn SyscallRuntime> {
    // Runtime ставится один раз на раннем шаге загрузки, до первого системного вызова, и его
    // отсутствие здесь означает сломанный порядок загрузки.
    RUNTIME
        .get()
        .expect("SyscallRuntime must be installed before syscall dispatch")
}
