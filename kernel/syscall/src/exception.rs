//! Доставка синхронных исключений EL0 и события прерывания обработчику потока и возврат из
//! обработчика.
//!
//! Решение о доставке синхронного исключения, признак обработки, размещение кадра и
//! копирование в память пользователя лежат здесь. Событие прерывания выдаёт рантайм
//! ([`crate::SyscallRuntime::user_return`]). Перенос регистрового состояния между кадром
//! исключения ядра и [`UserExceptionFrame`] и допустимый `PSTATE` задаёт платформа через
//! [`UserExceptionContext`].

use memory::{UserVmContext, memory_mapper::UserCopyError, virtual_address::VirtualAddress};
use syscall::{
    SyscallError, USER_EXCEPTION_FRAME_SIZE, UserExceptionFrame, UserExceptionHandler,
    UserExceptionKind, UserFrameAddress,
};

use super::{
    runtime::{installed_runtime, runtime as syscall_runtime},
    user_io::user_copy_err,
};

/// Код выхода процесса, исключение которого не досталось обработчику.
pub const USER_EXCEPTION_EXIT_CODE: i32 = -1;

/// Перенос регистрового состояния EL0 между кадром исключения ядра и
/// [`UserExceptionFrame`]. Реализуется платформенным слоем для своего trap-фрейма.
pub trait UserExceptionContext {
    /// Регистровое состояние EL0 на момент исключения вместе с его синдромом и адресом
    /// ошибки доступа.
    fn save_user_state(&self) -> UserExceptionFrame;

    /// Загружает регистровое состояние EL0 из кадра. Из `pstate` принимаются только флаги
    /// условий, поток возобновляется в EL0 без маски прерываний.
    fn load_user_state(&mut self, frame: &UserExceptionFrame);

    /// Направляет возврат из исключения в обработчик. Поток продолжает работу с входа
    /// обработчика в EL0 без маски прерываний, `x0` и `sp` равны адресу кадра, `TPIDR_EL0`
    /// равен `tls` обработчика.
    fn enter_handler(&mut self, handler: &UserExceptionHandler, frame: &WrittenFrame);
}

/// Кадр, записанный на стек обработчика. Его создаёт только доставка после записи кадра.
#[derive(Debug)]
pub struct WrittenFrame(UserFrameAddress);

/// Причина, по которой исключение не досталось обработчику.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryRefusal {
    /// У потока нет обработчика.
    NoHandler,
    /// Поток уже работает в обработчике.
    Handling,
    /// Кадр не записался на стек обработчика.
    StackUnavailable,
}

/// Доставляет исключение текущего потока его обработчику. Отказ без обработчика у `svc #0`
/// даёт `BadSyscall`, остальные отказы завершают процесс кодом [`USER_EXCEPTION_EXIT_CODE`].
pub fn deliver_user_exception(
    context: &mut dyn UserExceptionContext,
) -> Result<(), DeliveryRefusal> {
    let runtime = syscall_runtime();
    if runtime.current_handling_exception() {
        return Err(DeliveryRefusal::Handling);
    }

    let handler = runtime
        .current_exception_handler()
        .ok_or(DeliveryRefusal::NoHandler)?;

    let mut frame = context.save_user_state();
    frame.kind = UserExceptionKind::SYNCHRONOUS;
    enter_handler(context, &handler, &frame)?;
    runtime.set_current_handling_exception(true);

    Ok(())
}

/// Возврат текущего потока в код пользователя. Поток с запросом выхода завершается здесь.
/// Поток, которому досталось событие прерывания, продолжает работу в обработчике с кадром вида
/// [`UserExceptionKind::INTERRUPT`]. Кадр, не записавшийся на стек обработчика, завершает
/// процесс кодом [`USER_EXCEPTION_EXIT_CODE`]. Без установленного рантайма возвращается.
pub fn user_return(context: &mut dyn UserExceptionContext) {
    let Some(handler) = installed_runtime().and_then(|runtime| runtime.user_return()) else {
        return;
    };

    let mut frame = context.save_user_state();
    frame.kind = UserExceptionKind::INTERRUPT;
    frame.esr = 0;
    frame.far = 0;

    if enter_handler(context, &handler, &frame).is_err() {
        capability::process_exit(USER_EXCEPTION_EXIT_CODE);
    }
}

fn enter_handler(
    context: &mut dyn UserExceptionContext,
    handler: &UserExceptionHandler,
    frame: &UserExceptionFrame,
) -> Result<(), DeliveryRefusal> {
    let address = handler
        .frame_address()
        .ok_or(DeliveryRefusal::StackUnavailable)?;
    let user_vm = syscall_runtime()
        .current_user_vm()
        .ok_or(DeliveryRefusal::StackUnavailable)?;
    let written =
        copy_frame_out(&user_vm, address, frame).map_err(|_| DeliveryRefusal::StackUnavailable)?;

    context.enter_handler(handler, &written);

    Ok(())
}

pub(crate) fn sys_exception_handler_set(
    entry: u64,
    stack_top: u64,
    tls: u64,
) -> Result<u64, SyscallError> {
    let handler = match entry {
        0 => None,
        _ => Some(
            UserExceptionHandler::new(entry, stack_top, tls)
                .ok_or(SyscallError::InvalidArgument)?,
        ),
    };
    syscall_runtime().set_current_exception_handler(handler);

    Ok(0)
}

pub(crate) fn sys_exception_return(
    context: &mut dyn UserExceptionContext,
    frame_va: u64,
) -> Result<(), SyscallError> {
    let address = UserFrameAddress::new(frame_va).ok_or(SyscallError::InvalidArgument)?;
    let runtime = syscall_runtime();
    let user_vm = runtime.current_user_vm().ok_or(SyscallError::WrongType)?;
    let frame = copy_frame_in(&user_vm, address).map_err(user_copy_err)?;

    context.load_user_state(&frame);
    runtime.set_current_handling_exception(false);

    Ok(())
}

fn copy_frame_out(
    user_vm: &UserVmContext,
    address: UserFrameAddress,
    frame: &UserExceptionFrame,
) -> Result<WrittenFrame, UserCopyError> {
    user_vm
        .mapper()
        .copy_user_out(virtual_address(address)?, &frame.to_bytes())?;

    Ok(WrittenFrame(address))
}

fn copy_frame_in(
    user_vm: &UserVmContext,
    address: UserFrameAddress,
) -> Result<UserExceptionFrame, UserCopyError> {
    let mut bytes = [0u8; USER_EXCEPTION_FRAME_SIZE];
    user_vm
        .mapper()
        .copy_user_in(virtual_address(address)?, &mut bytes)?;

    Ok(UserExceptionFrame::from_bytes(&bytes))
}

impl WrittenFrame {
    pub fn address(&self) -> u64 {
        self.0.get()
    }
}

fn virtual_address(address: UserFrameAddress) -> Result<VirtualAddress, UserCopyError> {
    let va = usize::try_from(address.get()).map_err(|_| UserCopyError::NotMapped)?;

    Ok(VirtualAddress::new(va))
}
