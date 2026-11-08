//! Хелперы для инициализации scheduler-а из platform-independent кода.

use alloc::sync::Arc;

use capability::{
    IpcError, LoadImageError, ProcessObject, SpawnError, StartProcessError, ThreadObject,
    UserImageInstall, UserStartSpec, UserThreadEntry,
};
use drivers_common::services::timer::{TickHandler, TimerService};
use memory::{UserVmContext, frame_allocator::FrameAllocator};
use scheduler::{
    ArchContext, Bootstrapped, Scheduler, SchedulerConfig, SchedulerHandle, SchedulerService,
    TimerSource, Uninit,
};
use syscall::UserExceptionHandler;

use crate::{
    kernel_context::KernelContext,
    sched_bridge::{self, RescheduleTarget},
    syscall_bridge,
};

/// Адаптер `TimerService` (capability) -> `TimerSource`.
pub struct KernelTimerSource(Arc<dyn TimerService>);

impl KernelTimerSource {
    pub fn new(timer: Arc<dyn TimerService>) -> Self {
        Self(timer)
    }
}

impl TimerSource for KernelTimerSource {
    fn now_ns(&self) -> u64 {
        self.0.now_ns()
    }

    fn schedule_next(&self, deadline_ns: u64) {
        self.0.schedule_next(deadline_ns);
    }
}

struct SchedulerTickHandler<A, T>
where
    A: ArchContext,
    T: TimerSource,
{
    handle: SchedulerHandle<A, T>,
}

impl<A, T> TickHandler for SchedulerTickHandler<A, T>
where
    A: ArchContext,
    T: TimerSource,
{
    fn on_tick(&self, now_ns: u64) {
        self.handle.on_timer_tick(now_ns);
    }
}

impl<A, T> RescheduleTarget for SchedulerTickHandler<A, T>
where
    A: ArchContext,
    T: TimerSource,
{
    fn on_reschedule(&self) {
        self.handle.on_reschedule();
    }
}

struct SchedulerSyscallRuntime<A, T>
where
    A: ArchContext,
    T: TimerSource,
{
    handle: SchedulerHandle<A, T>,
}

impl<A, T> syscall_kernel::SyscallRuntime for SchedulerSyscallRuntime<A, T>
where
    A: ArchContext,
    T: TimerSource,
{
    fn current_user_vm(&self) -> Option<UserVmContext> {
        self.handle.current_user_vm()
    }

    fn current_ipc_buffer_va(&self) -> Option<u64> {
        self.handle
            .current_ipc_buffer_va()
            .map(|va| va.as_usize() as u64)
    }

    fn current_ipc_context(&self) -> Option<syscall_kernel::CurrentIpcContext> {
        let context = self.handle.current_ipc_context()?;
        Some(syscall_kernel::CurrentIpcContext {
            user_vm: context.user_vm,
            ipc_buffer_va: context.ipc_buffer_va.as_usize() as u64,
            handle_table: context.handle_table,
        })
    }

    fn frame_allocator(&self) -> Option<&'static (dyn FrameAllocator + Send + Sync)> {
        syscall_bridge::frame_allocator()
    }

    fn current_thread_object(&self) -> Option<Arc<ThreadObject>> {
        self.handle.current_thread_object()
    }

    fn current_process_object(&self) -> Option<Arc<ProcessObject>> {
        self.handle.current_process_object()
    }

    fn current_exception_handler(&self) -> Option<UserExceptionHandler> {
        self.handle.current_exception_handler()
    }

    fn set_current_exception_handler(&self, handler: Option<UserExceptionHandler>) {
        self.handle.set_current_exception_handler(handler);
    }

    fn current_handling_exception(&self) -> bool {
        self.handle.current_handling_exception()
    }

    fn set_current_handling_exception(&self, handling: bool) {
        self.handle.set_current_handling_exception(handling);
    }

    fn thread_in_current_process(&self, thread: &Arc<ThreadObject>) -> Option<bool> {
        self.handle.thread_in_current_process(thread)
    }

    fn create_empty_process(&self, name: &str) -> Result<Arc<ProcessObject>, SpawnError> {
        self.handle.create_empty_process(name)
    }

    fn create_user_thread(
        &self,
        process: &Arc<ProcessObject>,
        entry: UserThreadEntry,
    ) -> Result<Arc<ThreadObject>, SpawnError> {
        self.handle.create_user_thread(process, entry)
    }

    fn interrupt_thread(&self, thread: &Arc<ThreadObject>) {
        self.handle.interrupt_thread(thread);
    }

    fn user_return(&self) -> Option<UserExceptionHandler> {
        self.handle.user_return()
    }

    fn terminate_thread(&self, thread: &Arc<ThreadObject>, exit_code: i32) -> Result<(), IpcError> {
        self.handle.terminate_thread(thread, exit_code)
    }

    fn terminate_process(
        &self,
        process: &Arc<ProcessObject>,
        exit_code: i32,
    ) -> Result<(), IpcError> {
        self.handle.terminate_process(process, exit_code)
    }

    fn load_user_image_into(
        &self,
        process: &Arc<ProcessObject>,
        install: &UserImageInstall,
    ) -> Result<(), LoadImageError> {
        self.handle.load_user_image_into(process, install)
    }

    fn start_user_process(
        &self,
        process: &Arc<ProcessObject>,
        spec: UserStartSpec,
    ) -> Result<Arc<ThreadObject>, StartProcessError> {
        self.handle.start_user_process(process, spec)
    }
}

/// Создаёт scheduler, делает bootstrap, регистрирует `SchedulerService` в
/// bootstrap services и привязывает `TickHandler` к `TimerService`.
///
/// Возвращает scheduler в состоянии [`Bootstrapped`] - вызывающий должен
/// зарегистрировать начальные потоки и перевести scheduler в [`scheduler::Running`]
/// через [`Scheduler::start`].
pub fn bootstrap_scheduler<A>(
    kernel: &mut KernelContext,
    config: SchedulerConfig,
) -> Result<Scheduler<A, KernelTimerSource, Bootstrapped>, BootstrapSchedulerError>
where
    A: ArchContext,
{
    let timer = kernel
        .with_runtime_state(|services, _| services.require_timer())
        .map_err(BootstrapSchedulerError::TimerUnavailable)?;

    let factory = Some(kernel.address_space_factory());

    let scheduler = Scheduler::<A, KernelTimerSource, Uninit>::with_address_space_factory(
        KernelTimerSource::new(timer.clone()),
        config,
        factory,
    )
    .bootstrap()
    .map_err(|(_, e)| BootstrapSchedulerError::IdleThread(e))?;

    if let Some(fa) = syscall_bridge::frame_allocator() {
        scheduler.set_frame_allocator(fa);
    }

    let handle = scheduler.handle();
    let service: Arc<dyn SchedulerService> = Arc::new(handle.clone());
    let ticks = Arc::new(SchedulerTickHandler {
        handle: handle.clone(),
    });
    let tick_handler: Arc<dyn TickHandler> = ticks.clone();
    let capability_runtime: Arc<dyn capability::KernelRuntime> = Arc::new(handle.clone());
    let cpu_entry = handle.clone();
    let syscall_runtime: Arc<dyn syscall_kernel::SyscallRuntime> =
        Arc::new(SchedulerSyscallRuntime { handle });

    kernel
        .with_runtime_state(|services, _| services.set_scheduler(service.clone()))
        .map_err(BootstrapSchedulerError::ServiceRegistration)?;
    timer.set_handler(tick_handler);
    capability::install_runtime(capability_runtime);
    syscall_kernel::install_runtime(syscall_runtime);
    syscall_bridge::install_scheduler(service);

    // Привязка reschedule-IPI и публикация входа идут до подъёма вторичных
    // CPU: стартующий CPU входит в планировщик сразу, а линия IPI приватна и
    // включается на каждом CPU его же per-CPU инициализацией.
    let interrupts = kernel
        .with_runtime_state(|services, _| services.require_interrupts())
        .map_err(BootstrapSchedulerError::InterruptsUnavailable)?;
    sched_bridge::bind_reschedule_ipi(&interrupts, ticks)
        .map_err(BootstrapSchedulerError::RescheduleIpi)?;
    sched_bridge::install_cpu_entry(Arc::new(cpu_entry));

    Ok(scheduler)
}

/// Причина отказа [`bootstrap_scheduler`].
#[derive(Debug)]
pub enum BootstrapSchedulerError {
    /// Таймер недоступен. Планировщику не на чем считать кванты.
    TimerUnavailable(drivers_common::BootServicesError),
    /// Не удалось создать per-CPU состояние планировщика на boot CPU.
    IdleThread(scheduler::CpuBootstrapError),
    /// `SchedulerService` уже зарегистрирован.
    ServiceRegistration(drivers_common::BootServicesError),
    /// Контроллер прерываний недоступен. Без него CPU не разбудить.
    InterruptsUnavailable(drivers_common::BootServicesError),
    /// Не удалось привязать reschedule-IPI.
    RescheduleIpi(drivers_common::services::interrupts::IrqRegistrationError),
}

impl core::fmt::Display for BootstrapSchedulerError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            BootstrapSchedulerError::TimerUnavailable(e) => {
                write!(f, "TimerService is unavailable: {e:?}")
            }
            BootstrapSchedulerError::IdleThread(e) => write!(f, "idle thread spawn failed: {e:?}"),
            BootstrapSchedulerError::ServiceRegistration(e) => {
                write!(f, "SchedulerService registration failed: {e:?}")
            }
            BootstrapSchedulerError::InterruptsUnavailable(e) => {
                write!(f, "InterruptsService is unavailable: {e:?}")
            }
            BootstrapSchedulerError::RescheduleIpi(e) => {
                write!(f, "reschedule IPI binding failed: {e:?}")
            }
        }
    }
}
