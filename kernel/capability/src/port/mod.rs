//! `Port` держит очередь сторон, ожидающих рандеву:
//! либо отправителей, либо получателей - но никогда оба одновременно.
//!
//! Кадр хранится в IPC-буфере потока либо отложенной операции `Pending`.
//! Рандеву копирует тело между буферами сторон.
//! Хендлы переносятся кросс-процессно через handle-таблицы
//! (см. [`ipc_buffer_xfer`](super::ipc_buffer_xfer)).
//!
//! Парковка/пробуждение используют [`ParkWaker`](super::wait). CAS на `state` (REGISTERED ->
//! SIGNALED/CANCELED) выбирает ровно одного победителя в гонке match/cancel.
//!
//! Порт считает своих держателей: получателей (capability с правом `READ`) и отправителей каждого
//! значка (capability со значком и правом `WRITE`). Учёт находится под локом очереди, и
//! изменение множества и разбор очереди атомарны. Операция удерживает учёт своей стороны от
//! снимка capability до доставки или постановки в очередь ([`OperationHold`]).

mod outcome;
mod state;
mod transport;

use alloc::{sync::Arc, vec::Vec};
use core::{
    num::NonZeroU64,
    sync::atomic::{AtomicU8, Ordering},
};

use kbase::{LockCell, MutexCell};
use syscall::Rights;

#[cfg(test)]
use self::state::DEPARTED_BADGE_LIMIT;
use self::state::{PendingWake, PortState, ReceiverWaiter, RecvPick, SenderWaiter, Waiter};
pub use self::transport::{KernelIpcBuffer, ThreadTransport};
pub(crate) use self::{
    outcome::{OutcomeSlot, RendezvousOutcome, SendKind},
    transport::BufferAccess,
};
use super::{
    errors::IpcError,
    ipc_buffer_xfer::{SenderCaps, transfer_rendezvous, write_badge},
    reply::{Reply, ReplySlot},
    rev_node::RevocationHook,
    runtime::{KernelRuntime, ParkState},
    target::{HolderTicket, OperationHold},
    wait::{
        CancelTarget, ParkWaker, Waitable, Waker, deadline_after, disarm_wait, park_until_deadline,
        remaining_until,
    },
};

/// Объект синхронного обмена сообщениями. Отправитель и получатель встречаются на нём рандеву,
/// и сообщение переносится напрямую между их IPC-буферами.
///
/// Порт держит очередь ожидающих сторон одного рода. Пока у порта есть держатели с
/// правом [`Rights::READ`], отправитель встаёт в очередь. Когда таких держателей не остаётся,
/// отправка отвергается кодом [`IpcError::PeerClosed`], а очередь снимается - её стороны
/// будятся тем же кодом.
///
/// Порт ожидаем как [`Waitable`] по биту [`syscall::READABLE`].
///
/// [`IpcError`] здесь и ниже - ошибки операций над объектами ядра из этого крейта. Слой
/// контрактов `ipc` держит собственный одноимённый wire-тип.
pub struct Port {
    inner: MutexCell<PortState>,
}

const HOLDER_UNCOUNTED: u8 = 0;
const HOLDER_COUNTED: u8 = 1;
const HOLDER_RELEASED: u8 = 2;

struct PortHolder {
    port: Arc<Port>,
    receiver: bool,
    badge: Option<NonZeroU64>,
    state: AtomicU8,
}

impl PortHolder {
    fn uncount(&self, state: &mut PortState, wakes: &mut Vec<PendingWake>) {
        if self.receiver {
            state.release_receiver(wakes);
        }
        if let Some(badge) = self.badge {
            state.release_badge(badge.get(), wakes);
        }
    }
}

impl HolderTicket for PortHolder {
    fn activate(&self) -> Result<(), IpcError> {
        self.port.activate_holder(self)
    }

    fn release(&self) {
        // Учёт снимает только тот вызов, который застал его поднятым. Параллельная активация
        // сама снимает свой учёт на неудачном CAS.
        if self.state.swap(HOLDER_RELEASED, Ordering::AcqRel) != HOLDER_COUNTED {
            return;
        }
        self.port.release_holder(self);
    }

    fn reacquire(&self) -> Option<Arc<dyn HolderTicket>> {
        self.port.reacquire_holder(self)
    }
}

impl RevocationHook for PortHolder {
    fn revoke(&self) {
        self.release();
    }
}

/// Снимок port-capability на одну операцию. Держит объект, значок хендла и учёт той стороны
/// порта, которую этот хендл представляет.
pub struct PortAccess {
    pub port: Arc<Port>,
    pub badge: u64,
    pub hold: Option<OperationHold>,
}

pub(crate) struct ParkCtx {
    waker: Arc<ParkWaker>,
    outcome: Arc<OutcomeSlot>,
}

impl ParkCtx {
    pub(crate) fn for_current(runtime: &Arc<dyn KernelRuntime>) -> Self {
        // `current_wait_token` берёт scheduler-лок, а под локом порта он запрещён так же, как
        // пробуждения сторон. Поэтому вызов идёт вне лока порта.
        let token = runtime.current_wait_token();
        Self {
            waker: Arc::new(ParkWaker::new(super::wait::WakeTarget::Thread {
                runtime: runtime.clone(),
                token,
            })),
            outcome: OutcomeSlot::new(),
        }
    }
}

pub(crate) enum SendAction {
    Park {
        waker: Arc<ParkWaker>,
        outcome: Arc<OutcomeSlot>,
    },
    Done,
    Failed(IpcError),
}

pub(crate) enum CallAction {
    Park {
        waker: Arc<ParkWaker>,
        outcome: Arc<OutcomeSlot>,
    },
    Failed(IpcError),
}

pub(crate) enum RecvAction {
    Park {
        waker: Arc<ParkWaker>,
        outcome: Arc<OutcomeSlot>,
        reply_slot: Arc<ReplySlot>,
    },
    Done {
        reply: Option<Arc<Reply>>,
    },
    SenderGone {
        badge: u64,
    },
    Failed(IpcError),
}

enum SenderPlacement {
    Matched(ReceiverWaiter),
    Queued(ParkCtx),
    Failed(IpcError),
}

impl SenderPlacement {
    fn into_send(self, sender: &ThreadTransport) -> SendAction {
        match self {
            Self::Matched(receiver) => deliver_send(sender, &receiver),
            Self::Queued(ctx) => SendAction::Park {
                waker: ctx.waker,
                outcome: ctx.outcome,
            },
            Self::Failed(e) => SendAction::Failed(e),
        }
    }

    fn into_call(self, caller: &ThreadTransport, runtime: &Arc<dyn KernelRuntime>) -> CallAction {
        match self {
            // Вызывающая сторона паркуется до reply и на синхронном матче, и `Reply` ссылается
            // на её park-ctx.
            Self::Matched(receiver) => {
                deliver_call(caller, &receiver, ParkCtx::for_current(runtime))
            }
            Self::Queued(ctx) => CallAction::Park {
                waker: ctx.waker,
                outcome: ctx.outcome,
            },
            Self::Failed(e) => CallAction::Failed(e),
        }
    }
}

impl Port {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: MutexCell::new(PortState::new()),
        })
    }

    pub(super) fn holder_ticket(self: &Arc<Self>, rights: Rights) -> Option<Arc<dyn HolderTicket>> {
        rights
            .contains(Rights::READ)
            .then(|| self.make_ticket(true, None, HOLDER_UNCOUNTED))
    }

    pub(super) fn counted_holder_ticket(
        self: &Arc<Self>,
        rights: Rights,
    ) -> Option<Arc<dyn HolderTicket>> {
        if !rights.contains(Rights::READ) {
            return None;
        }
        self.with_state(|state, _| state.add_receiver());
        Some(self.make_ticket(true, None, HOLDER_COUNTED))
    }

    pub(super) fn badged_holder_ticket(
        self: &Arc<Self>,
        rights: Rights,
        badge: NonZeroU64,
    ) -> Option<Arc<dyn HolderTicket>> {
        if !rights.contains(Rights::WRITE) {
            return self.holder_ticket(rights);
        }
        Some(self.make_ticket(rights.contains(Rights::READ), Some(badge), HOLDER_UNCOUNTED))
    }

    fn make_ticket(
        self: &Arc<Self>,
        receiver: bool,
        badge: Option<NonZeroU64>,
        state: u8,
    ) -> Arc<dyn HolderTicket> {
        Arc::new(PortHolder {
            port: self.clone(),
            receiver,
            badge,
            state: AtomicU8::new(state),
        })
    }

    fn activate_holder(&self, holder: &PortHolder) -> Result<(), IpcError> {
        self.with_state(|state, wakes| {
            // Значок учитывается до получателя, поэтому его отказ оставляет множество получателей
            // нетронутым.
            if let Some(badge) = holder.badge {
                state.register_badge(badge.get())?;
            }
            if holder.receiver {
                state.add_receiver();
            }
            // Отзыв читает состояние вне лока и до подъёма учёта его не снимает, поэтому билет,
            // отозванный между созданием и активацией, забирает поднятый учёт обратно под тем
            // же локом.
            if holder
                .state
                .compare_exchange(
                    HOLDER_UNCOUNTED,
                    HOLDER_COUNTED,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_err()
            {
                holder.uncount(state, wakes);
                return Err(IpcError::Revoked);
            }
            Ok(())
        })
    }

    fn reacquire_holder(self: &Arc<Self>, holder: &PortHolder) -> Option<Arc<dyn HolderTicket>> {
        let counted = self.with_state(|state, _| {
            // Снятый учёт вторым токеном не оживает. `release` помечает билет снятым до захвата
            // лока, поэтому HOLDER_COUNTED под локом означает живого держателя.
            if holder.state.load(Ordering::Acquire) != HOLDER_COUNTED {
                return false;
            }
            // Запись живого значка существует, поэтому в ней учтён как минимум сам холдер.
            if let Some(badge) = holder.badge
                && state.register_badge(badge.get()).is_err()
            {
                return false;
            }
            if holder.receiver {
                state.add_receiver();
            }
            true
        });
        counted.then(|| self.make_ticket(holder.receiver, holder.badge, HOLDER_COUNTED))
    }

    fn release_holder(&self, holder: &PortHolder) {
        self.with_state(|state, wakes| holder.uncount(state, wakes));
    }

    /// Ставит запрос без парковки потока. Закрытие возвращённого handle отменяет запрос.
    pub fn call_async(
        self: &Arc<Self>,
        caller: &ThreadTransport,
        hold: Option<OperationHold>,
    ) -> Result<crate::HandleId, IpcError> {
        crate::pending::Pending::start(self, SendKind::Call, caller, hold)
    }

    /// Ставит отправку без парковки потока. Недоставленные capability возвращает `Pending::take`.
    pub fn send_async(
        self: &Arc<Self>,
        sender: &ThreadTransport,
        hold: Option<OperationHold>,
    ) -> Result<crate::HandleId, IpcError> {
        crate::pending::Pending::start(self, SendKind::Send, sender, hold)
    }

    pub(crate) fn has_receivers(&self) -> bool {
        self.with_state(|state, _| state.has_receivers())
    }

    pub(crate) fn enqueue_pending(&self, pending: &crate::pending::Pending) {
        let placement = self.place_sender(
            pending.kind,
            &pending.transport,
            || ParkCtx {
                waker: pending.waker.clone(),
                outcome: pending.outcome.clone(),
            },
            || false,
            Some(&pending.caps),
        );
        match placement {
            SenderPlacement::Queued(_) => {}
            SenderPlacement::Failed(_) => {
                pending.outcome.set(RendezvousOutcome::PeerGone);
                pending.waker.cancel();
            }
            SenderPlacement::Matched(receiver) => {
                let waiter = Waiter {
                    kind: pending.kind,
                    transport: pending.transport.clone(),
                    staged: Some(pending.caps.clone()),
                    waker: pending.waker.clone(),
                    outcome: pending.outcome.clone(),
                    reply_slot: ReplySlot::new(),
                };
                match deliver_recv(waiter, &receiver.transport) {
                    RecvAction::Done { reply } => {
                        if let Some(reply) = reply {
                            receiver.reply_slot.install(reply);
                        }
                        receiver.outcome.set(RendezvousOutcome::Delivered);
                    }
                    _ => receiver
                        .outcome
                        .set(RendezvousOutcome::TransferFailed(IpcError::ShouldWait)),
                }
                receiver.waker.signal_match();
            }
        }
    }

    pub(crate) fn send(
        &self,
        sender: &ThreadTransport,
        runtime: &Arc<dyn KernelRuntime>,
        deadline_ns: Option<u64>,
        hold: Option<OperationHold>,
    ) -> SendAction {
        let action = self
            .place_thread_sender(SendKind::Send, sender, runtime, deadline_ns)
            .into_send(sender);
        // Уход значка застаёт кадр доставленным либо waiter в очереди.
        drop(hold);
        action
    }

    pub(crate) fn call(
        &self,
        caller: &ThreadTransport,
        runtime: &Arc<dyn KernelRuntime>,
        deadline_ns: Option<u64>,
        hold: Option<OperationHold>,
    ) -> CallAction {
        let action = self
            .place_thread_sender(SendKind::Call, caller, runtime, deadline_ns)
            .into_call(caller, runtime);
        drop(hold);
        action
    }

    pub(crate) fn recv(
        &self,
        receiver: &ThreadTransport,
        runtime: &Arc<dyn KernelRuntime>,
        deadline_ns: Option<u64>,
        hold: Option<OperationHold>,
    ) -> RecvAction {
        let action = loop {
            match self.with_state(|state, _| state.pick_for_receiver()) {
                RecvPick::DepartedBadge(badge) => break RecvAction::SenderGone { badge },
                RecvPick::Sender(sender) => break deliver_recv(sender, receiver),
                RecvPick::Nothing if remaining_until(runtime, deadline_ns) == Some(0) => {
                    break RecvAction::Failed(IpcError::Timeout);
                }
                RecvPick::Nothing => {}
            }

            let ctx = ParkCtx::for_current(runtime);
            let reply_slot = ReplySlot::new();
            let waiter = Waiter {
                kind: (),
                staged: None,
                transport: receiver.clone(),
                waker: ctx.waker.clone(),
                outcome: ctx.outcome.clone(),
                reply_slot: reply_slot.clone(),
            };
            if self
                .with_state(|state, _| state.try_push_receiver(waiter))
                .is_ok()
            {
                break RecvAction::Park {
                    waker: ctx.waker,
                    outcome: ctx.outcome,
                    reply_slot,
                };
            }
        };
        // Обнуление множества получателей застаёт приём завершённым либо waiter в очереди.
        drop(hold);
        action
    }

    /// Будит всех ждущих с исходом `PeerGone`, и их операции возвращают
    /// [`IpcError::PeerClosed`]. Очередь порта остаётся пустой, учёт держателей не трогается.
    /// Пробуждение идёт вне лока порта. Вызывается и по `Drop` порта.
    pub fn cancel_all(&self) {
        self.with_state(PortState::break_all);
    }

    pub(crate) fn remove_waiter(&self, waker: &Arc<ParkWaker>) -> bool {
        // Waiter не освобождается под локом порта, потому что его транспорт держит
        // capability-таблицу.
        let removed = self.with_state(|state, _| state.take_by_waker(waker));
        removed.is_some()
    }

    #[cfg(test)]
    pub(crate) fn queue_is_empty(&self) -> bool {
        self.with_state(|state, _| state.queue_is_empty())
    }

    fn place_thread_sender(
        &self,
        kind: SendKind,
        sender: &ThreadTransport,
        runtime: &Arc<dyn KernelRuntime>,
        deadline_ns: Option<u64>,
    ) -> SenderPlacement {
        self.place_sender(
            kind,
            sender,
            || ParkCtx::for_current(runtime),
            || remaining_until(runtime, deadline_ns) == Some(0),
            None,
        )
    }

    fn place_sender(
        &self,
        kind: SendKind,
        sender: &ThreadTransport,
        make_ctx: impl Fn() -> ParkCtx,
        expired: impl Fn() -> bool,
        staged: Option<&Arc<MutexCell<crate::pending::StagedCaps>>>,
    ) -> SenderPlacement {
        loop {
            match self.with_state(|state, _| state.take_receiver()) {
                Err(e) => return SenderPlacement::Failed(e),
                Ok(Some(receiver)) => return SenderPlacement::Matched(receiver),
                Ok(None) if expired() => {
                    return SenderPlacement::Failed(IpcError::Timeout);
                }
                Ok(None) => {}
            }

            // Поточная операция получает wait-token у планировщика, поэтому контекст создаётся
            // вне лока порта. Изменение очереди за это окно отвергает постановку и повторяет матч.
            let ctx = make_ctx();
            let waiter = Waiter {
                kind,
                staged: staged.cloned(),
                transport: sender.clone(),
                waker: ctx.waker.clone(),
                outcome: ctx.outcome.clone(),
                reply_slot: ReplySlot::new(),
            };
            if self
                .with_state(|state, _| state.try_push_sender(waiter))
                .is_ok()
            {
                return SenderPlacement::Queued(ctx);
            }
        }
    }

    fn with_state<T>(&self, f: impl FnOnce(&mut PortState, &mut Vec<PendingWake>) -> T) -> T {
        let (out, wakes) = self.inner.with_lock(|state| {
            let mut wakes = Vec::new();
            let before = state.readable();
            let out = f(state, &mut wakes);
            let raised = state.readable() & !before;

            if raised != 0 {
                state.take_readable_waiters(raised, &mut wakes);
            }
            (out, wakes)
        });
        for wake in wakes {
            wake.wake();
        }
        out
    }
}

impl Waitable for Port {
    fn peek(&self) -> u32 {
        self.with_state(|state, _| state.readable())
    }

    fn register_waiter(&self, mask: u32, waker: Arc<dyn Waker>) {
        self.with_state(|state, wakes| state.push_readable_waiter(mask, waker, wakes));
    }

    fn remove_waiter(&self, waker: &Arc<dyn Waker>) -> bool {
        let removed = self.with_state(|state, _| state.remove_readable_waiter(waker));
        removed.is_some()
    }
}

fn deliver_send(sender: &ThreadTransport, receiver: &ReceiverWaiter) -> SendAction {
    match transfer_rendezvous(sender, &receiver.transport, SenderCaps::Table) {
        Ok(()) => {
            receiver.outcome.set(RendezvousOutcome::Delivered);
            receiver.waker.signal_match();
            SendAction::Done
        }
        Err(e) => {
            receiver
                .outcome
                .set(RendezvousOutcome::TransferFailed(IpcError::ShouldWait));
            receiver.waker.signal_match();
            SendAction::Failed(e)
        }
    }
}

fn deliver_call(caller: &ThreadTransport, receiver: &ReceiverWaiter, ctx: ParkCtx) -> CallAction {
    match transfer_rendezvous(caller, &receiver.transport, SenderCaps::Table) {
        Ok(()) => {
            ctx.outcome.set_awaiting_reply();
            let reply = Reply::new(caller.clone(), ctx.waker.clone(), ctx.outcome.clone());
            receiver.reply_slot.install(reply);
            receiver.outcome.set(RendezvousOutcome::Delivered);
            // Вызыватель паркуется до ответа сразу после доставки, и его CPU достаётся
            // получателю.
            receiver.waker.signal_handoff();
            CallAction::Park {
                waker: ctx.waker,
                outcome: ctx.outcome,
            }
        }
        Err(e) => {
            receiver
                .outcome
                .set(RendezvousOutcome::TransferFailed(IpcError::ShouldWait));
            receiver.waker.signal_match();
            CallAction::Failed(e)
        }
    }
}

fn transfer_sender(sender: &SenderWaiter, receiver: &ThreadTransport) -> Result<(), IpcError> {
    let Some(staged) = &sender.staged else {
        return transfer_rendezvous(&sender.transport, receiver, SenderCaps::Table);
    };
    let mut caps = staged.with_lock(|state| core::mem::take(&mut state.caps));
    let result = transfer_rendezvous(&sender.transport, receiver, SenderCaps::Staged(&mut caps));
    let returns = staged.with_lock(|state| {
        state.caps = caps;
        if result.is_ok() {
            core::mem::take(&mut state.returns)
        } else {
            Vec::new()
        }
    });
    sender.transport.handle_table.with_lock(|table| {
        for reservation in returns {
            table.release_reservation(reservation);
        }
    });
    result
}

fn deliver_recv(sender: SenderWaiter, receiver: &ThreadTransport) -> RecvAction {
    match transfer_sender(&sender, receiver) {
        Ok(()) => match sender.kind {
            SendKind::Send => {
                sender.outcome.set(RendezvousOutcome::Delivered);
                sender.waker.signal_match();
                RecvAction::Done { reply: None }
            }
            SendKind::Call => {
                sender.outcome.set_awaiting_reply();
                let reply = Reply::new(sender.transport, sender.waker, sender.outcome);
                RecvAction::Done { reply: Some(reply) }
            }
        },
        Err(e) => {
            sender.outcome.set(RendezvousOutcome::TransferFailed(e));
            sender.waker.signal_match();
            RecvAction::Failed(IpcError::ShouldWait)
        }
    }
}

fn outcome_to_result(outcome: &Arc<OutcomeSlot>) -> Result<(), IpcError> {
    match outcome.try_get() {
        Ok(Some(RendezvousOutcome::Delivered)) => Ok(()),
        Ok(Some(RendezvousOutcome::PeerGone)) => Err(IpcError::PeerClosed),
        Ok(Some(RendezvousOutcome::TransferFailed(error))) => Err(error),
        Ok(Some(RendezvousOutcome::SenderGone(_))) => Err(IpcError::SenderGone),
        // Парковка завершилась без публикации исхода - трактуем как Canceled.
        Ok(None) | Err(_) => Err(IpcError::Canceled),
    }
}

const EXPIRED_RECHECK_NS: u64 = 1_000_000;

fn wait_resolved(runtime: &Arc<dyn KernelRuntime>, waker: &Arc<ParkWaker>) {
    while waker.state().load(Ordering::Acquire) == ParkState::REGISTERED {
        runtime.block_current_until(waker.state(), None);
    }
}

fn resolve_send_recv(
    port: &Arc<Port>,
    runtime: &Arc<dyn KernelRuntime>,
    waker: &Arc<ParkWaker>,
    outcome: &Arc<OutcomeSlot>,
    deadline_ns: Option<u64>,
) -> Result<(), IpcError> {
    park_until_deadline(runtime, waker, deadline_ns);
    if waker.state().load(Ordering::Acquire) == ParkState::REGISTERED {
        if port.remove_waiter(waker) {
            waker.claim_timeout();
            return Err(IpcError::Timeout);
        }
        // Waiter забран матчером, поэтому исход публикуется, дожидаемся сигнала.
        wait_resolved(runtime, waker);
    }
    outcome_to_result(outcome)
}

/// Реализует send из IPC-буфера отправителя. `hold` - удержание учёта его стороны, снимаемое после
/// доставки или постановки в очередь.
///
/// `timeout_ns = None` держит отправителя в очереди бессрочно, `Some(d)` ограничивает ожидание
/// `d` наносекундами, `Some(0)` оставляет только немедленную доставку. Истечение срока даёт
/// [`IpcError::Timeout`]. Порт без держателей с правом `READ` отвечает [`IpcError::PeerClosed`],
/// и уход последнего такого держателя из-под ждущего отправителя даёт тот же код.
pub fn port_send(
    port: &Arc<Port>,
    sender: &ThreadTransport,
    runtime: &Arc<dyn KernelRuntime>,
    timeout_ns: Option<u64>,
    hold: Option<OperationHold>,
) -> Result<(), IpcError> {
    let deadline_ns = deadline_after(runtime, timeout_ns);
    match port.send(sender, runtime, deadline_ns, hold) {
        SendAction::Done => Ok(()),
        SendAction::Failed(e) => Err(e),
        SendAction::Park { waker, outcome } => {
            arm_port_cancel(port, runtime, &waker, &outcome);
            let result = resolve_send_recv(port, runtime, &waker, &outcome, deadline_ns);
            disarm_wait(runtime, result)
        }
    }
}

/// Реализует call, блокирующий поток до reply. Ответ оказывается в IPC-буфере вызывателя.
/// `timeout_ns` ограничивает всю операцию (ожидание получателя + ожидание reply). Семантика
/// значений и `hold` - как у [`port_send`]. На истечении - [`IpcError::Timeout`].
pub fn port_call(
    port: &Arc<Port>,
    caller: &ThreadTransport,
    runtime: &Arc<dyn KernelRuntime>,
    timeout_ns: Option<u64>,
    hold: Option<OperationHold>,
) -> Result<(), IpcError> {
    let deadline_ns = deadline_after(runtime, timeout_ns);
    match port.call(caller, runtime, deadline_ns, hold) {
        CallAction::Failed(e) => Err(e),
        CallAction::Park { waker, outcome } => {
            arm_port_cancel(port, runtime, &waker, &outcome);
            let result = resolve_call(port, runtime, &waker, &outcome, deadline_ns);
            disarm_wait(runtime, result)
        }
    }
}

fn resolve_call(
    port: &Arc<Port>,
    runtime: &Arc<dyn KernelRuntime>,
    waker: &Arc<ParkWaker>,
    outcome: &Arc<OutcomeSlot>,
    deadline_ns: Option<u64>,
) -> Result<(), IpcError> {
    loop {
        match outcome.raw() {
            OutcomeSlot::PENDING | OutcomeSlot::DELIVERING => {
                let park_ns = match remaining_until(runtime, deadline_ns) {
                    // Истёкший дедлайн уводит из очереди. В переносе уйти нельзя и на нём, поэтому
                    // парковка перевзводится коротким шагом.
                    Some(0) => {
                        if port.remove_waiter(waker) {
                            waker.claim_timeout();
                            return Err(IpcError::Timeout);
                        }
                        Some(EXPIRED_RECHECK_NS)
                    }
                    remaining => remaining,
                };
                runtime.block_current_until(waker.state(), park_ns);
            }
            OutcomeSlot::AWAITING_REPLY => match remaining_until(runtime, deadline_ns) {
                Some(0) => {
                    if outcome.try_timeout() {
                        waker.claim_timeout();
                        return Err(IpcError::Timeout);
                    }
                    // Иначе сервер закоммитил reply (DELIVERING) - дочитываем.
                }
                // Разбужены до дедлайна - досыпаем остаток, ранний Timeout запрещён.
                remaining => runtime.block_current_until(waker.state(), remaining),
            },
            OutcomeSlot::TIMEDOUT => return Err(IpcError::Timeout),
            _ => return outcome_to_result(outcome),
        }
    }
}

/// `recv`: блокирующая. Возвращает `Some(reply)`, если встречным был `call`. `hold` - как у
/// [`port_send`]. `deadline_ns` - момент истечения срока по часам `runtime` ([`deadline_after`]),
/// `None` - ожидание без срока. На истечении - [`IpcError::Timeout`]. [`IpcError::SenderGone`] -
/// нет кадра, а в `IpcBuffer.badge` лежит значок, чьи отправители исчезли.
///
/// [`IpcError::ShouldWait`] - перенос кадра отправителя не удался. Вызывающий код повторяет
/// приём с тем же `deadline_ns`.
pub fn port_recv(
    port: &Arc<Port>,
    receiver: &ThreadTransport,
    runtime: &Arc<dyn KernelRuntime>,
    deadline_ns: Option<u64>,
    hold: Option<OperationHold>,
) -> Result<Option<Arc<Reply>>, IpcError> {
    match port.recv(receiver, runtime, deadline_ns, hold) {
        RecvAction::Done { reply } => Ok(reply),
        RecvAction::Failed(e) => Err(e),
        RecvAction::SenderGone { badge } => Err(publish_departed_badge(receiver, badge)),
        RecvAction::Park {
            waker,
            outcome,
            reply_slot,
        } => {
            arm_port_cancel(port, runtime, &waker, &outcome);
            let resolved = resolve_send_recv(port, runtime, &waker, &outcome, deadline_ns);

            let resolved = match outcome.try_get() {
                Ok(Some(RendezvousOutcome::SenderGone(badge))) => {
                    Err(publish_departed_badge(receiver, badge))
                }
                Err(_) => Err(IpcError::Canceled),
                _ => resolved,
            };
            disarm_wait(runtime, resolved)?;

            Ok(reply_slot.take())
        }
    }
}

fn publish_departed_badge(receiver: &ThreadTransport, badge: u64) -> IpcError {
    match write_badge(receiver, badge) {
        Ok(()) => IpcError::SenderGone,
        Err(e) => e,
    }
}

impl Drop for Port {
    fn drop(&mut self) {
        self.cancel_all();
    }
}

struct PortCancel {
    port: Arc<Port>,
    waker: Arc<ParkWaker>,
    outcome: Arc<OutcomeSlot>,
}

impl CancelTarget for PortCancel {
    fn cancel(&self) {
        if self.port.remove_waiter(&self.waker) {
            self.outcome.cancel_queued();
        } else {
            self.outcome.cancel_after_dequeue();
        }
        CancelTarget::cancel(self.waker.as_ref());
    }
}

fn arm_port_cancel(
    port: &Arc<Port>,
    runtime: &Arc<dyn KernelRuntime>,
    waker: &Arc<ParkWaker>,
    outcome: &Arc<OutcomeSlot>,
) {
    let cancel: Arc<dyn CancelTarget> = Arc::new(PortCancel {
        port: port.clone(),
        waker: waker.clone(),
        outcome: outcome.clone(),
    });
    runtime.set_blocked_cancel(cancel);
}

#[cfg(test)]
mod tests {
    use alloc::sync::Arc;
    use core::{
        num::NonZeroU64,
        sync::atomic::{AtomicBool, AtomicU32, Ordering},
    };

    use kbase::MutexCell;
    use memory::{MemFlags, testing::PageMapper, virtual_address::VirtualAddress};
    use syscall::{READABLE, encode_tag};

    use super::{
        super::{
            CancelTarget, DrainedHandles, HandleTable,
            handle::Capability,
            rev_node::revoke_subtree,
            runtime::{KernelRuntime, WaitToken},
            target::CapabilityTarget,
            wait::MockWaker,
        },
        *,
    };

    const BASE_A: usize = 0x4000_0000;
    const BASE_B: usize = 0x5000_0000;
    const BADGE_A: u64 = 0xA1;
    const BADGE_B: u64 = 0xB2;

    struct StubRuntime {
        unblocks: AtomicU32,
        wakes: std::sync::Mutex<Vec<bool>>,
    }

    impl StubRuntime {
        fn arc() -> Arc<dyn KernelRuntime> {
            Self::recording()
        }

        fn recording() -> Arc<Self> {
            Arc::new(Self {
                unblocks: AtomicU32::new(0),
                wakes: std::sync::Mutex::new(Vec::new()),
            })
        }

        fn take_wakes(&self) -> Vec<bool> {
            core::mem::take(&mut *self.wakes.lock().unwrap())
        }
    }

    impl KernelRuntime for StubRuntime {
        fn current_wait_token(&self) -> WaitToken {
            WaitToken::new(NonZeroU64::new(1).unwrap())
        }
        fn now_ns(&self) -> u64 {
            0
        }
        fn current_handle_table(&self) -> Option<Arc<MutexCell<HandleTable>>> {
            None
        }
        fn exit_current_thread(&self, _c: i32) -> ! {
            unreachable!()
        }
        fn exit_current_process(&self, _c: i32) -> ! {
            unreachable!("not used in port tests")
        }
        fn yield_current(&self) {}
        fn block_current_until(&self, _f: &AtomicU32, _t: Option<u64>) {}
        fn unblock(&self, _t: WaitToken) {
            self.unblocks.fetch_add(1, Ordering::AcqRel);
            self.wakes.lock().unwrap().push(false);
        }
        fn unblock_handoff(&self, _t: WaitToken) {
            self.unblocks.fetch_add(1, Ordering::AcqRel);
            self.wakes.lock().unwrap().push(true);
        }
        fn set_blocked_cancel(&self, _cancel: Arc<dyn CancelTarget>) {}
        fn clear_blocked_cancel(&self, _canceled: bool) -> bool {
            false
        }
        fn release_process_holder(&self, _process: &Arc<crate::ProcessObject>) {}
    }

    struct DeadlineRuntime {
        now: core::sync::atomic::AtomicU64,
        parks: std::sync::Mutex<Vec<Option<u64>>>,
        on_first_park: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
        blocked_cancel: std::sync::Mutex<Option<Arc<dyn CancelTarget>>>,
        interrupted: AtomicBool,
    }

    impl DeadlineRuntime {
        fn arc(now: u64) -> Arc<Self> {
            Arc::new(Self {
                now: core::sync::atomic::AtomicU64::new(now),
                parks: std::sync::Mutex::new(Vec::new()),
                on_first_park: std::sync::Mutex::new(None),
                blocked_cancel: std::sync::Mutex::new(None),
                interrupted: AtomicBool::new(false),
            })
        }

        fn interrupt_blocked(&self) {
            self.interrupted.store(true, Ordering::Release);
            let cancel = self.blocked_cancel.lock().unwrap().clone();
            cancel.expect("blocked cancel is armed").cancel();
        }

        fn set_first_park_hook(&self, hook: Box<dyn FnOnce() + Send>) {
            *self.on_first_park.lock().unwrap() = Some(hook);
        }

        fn parks(&self) -> Vec<Option<u64>> {
            self.parks.lock().unwrap().clone()
        }
    }

    impl KernelRuntime for DeadlineRuntime {
        fn current_wait_token(&self) -> WaitToken {
            WaitToken::new(NonZeroU64::new(1).unwrap())
        }
        fn now_ns(&self) -> u64 {
            self.now.load(Ordering::Acquire)
        }
        fn current_handle_table(&self) -> Option<Arc<MutexCell<HandleTable>>> {
            None
        }
        fn exit_current_thread(&self, _c: i32) -> ! {
            unreachable!()
        }
        fn exit_current_process(&self, _c: i32) -> ! {
            unreachable!("not used in port tests")
        }
        fn yield_current(&self) {}
        fn block_current_until(&self, _f: &AtomicU32, timeout_ns: Option<u64>) {
            self.parks.lock().unwrap().push(timeout_ns);
            if let Some(timeout) = timeout_ns {
                self.now.fetch_add(timeout, Ordering::AcqRel);
            }
            if let Some(hook) = self.on_first_park.lock().unwrap().take() {
                hook();
            }
        }
        fn unblock(&self, _t: WaitToken) {}
        fn set_blocked_cancel(&self, cancel: Arc<dyn CancelTarget>) {
            *self.blocked_cancel.lock().unwrap() = Some(cancel);
        }
        fn clear_blocked_cancel(&self, _canceled: bool) -> bool {
            *self.blocked_cancel.lock().unwrap() = None;
            self.interrupted.swap(false, Ordering::AcqRel)
        }
        fn release_process_holder(&self, _process: &Arc<crate::ProcessObject>) {}
    }

    fn transport(base: usize) -> ThreadTransport {
        use memory::memory_mapper::MemoryMapper;

        let mapper = PageMapper::with_mapping(base, 1, &[], MemFlags::user_rw()).unwrap();
        let table = Arc::new(MutexCell::new(HandleTable::new()));

        mapper
            .copy_user_out(VirtualAddress::new(base), &encode_tag(3, 0).to_le_bytes())
            .unwrap();
        mapper
            .copy_user_out(VirtualAddress::new(base + 24), b"abc")
            .unwrap();
        ThreadTransport::new(mapper, VirtualAddress::new(base), table)
    }

    fn receiver_capability(port: &Arc<Port>) -> Capability {
        Capability::new(CapabilityTarget::Port(port.clone()), Rights::READ)
    }

    fn root_capability(port: &Arc<Port>) -> Capability {
        Capability::new(
            CapabilityTarget::Port(port.clone()),
            Rights::READ | Rights::WRITE | Rights::DUPLICATE,
        )
    }

    fn badged_capability(root: &Capability, badge: u64) -> Capability {
        root.duplicate(Rights::WRITE, badge)
            .expect("mint badged capability")
    }

    #[test]
    fn recv_with_no_sender_parks_as_receiver() {
        let rt = StubRuntime::arc();
        let ep = Port::new();
        let action = ep.recv(&transport(BASE_B), &rt, None, None);
        assert!(matches!(action, RecvAction::Park { .. }));
        assert!(!ep.queue_is_empty());
    }

    #[test]
    fn send_matches_parked_receiver_and_delivers() {
        let rt = StubRuntime::arc();
        let ep = Port::new();
        let _receiver = receiver_capability(&ep);

        // Получатель паркуется.
        let recv_action = ep.recv(&transport(BASE_B), &rt, None, None);
        let RecvAction::Park {
            outcome: recv_outcome,
            reply_slot: recv_reply_slot,
            ..
        } = recv_action
        else {
            panic!("recv must park");
        };
        assert!(recv_outcome.get().is_none());

        // Отправитель встречает получателя: матч, доставка, queue пуст.
        let send_action = ep.send(&transport(BASE_A), &rt, None, None);
        assert!(matches!(send_action, SendAction::Done));
        assert_eq!(recv_outcome.get(), Some(RendezvousOutcome::Delivered));
        assert!(ep.queue_is_empty());
        // send -> recv: reply отсутствует.
        assert!(recv_reply_slot.take().is_none());
    }

    #[test]
    fn send_with_no_receiver_parks_as_sender() {
        let rt = StubRuntime::arc();
        let ep = Port::new();
        let _receiver = receiver_capability(&ep);
        let action = ep.send(&transport(BASE_A), &rt, None, None);
        assert!(matches!(action, SendAction::Park { .. }));
        assert!(!ep.queue_is_empty());
    }

    #[test]
    fn recv_matches_parked_sender() {
        let rt = StubRuntime::arc();
        let ep = Port::new();
        let _receiver = receiver_capability(&ep);
        let send_action = ep.send(&transport(BASE_A), &rt, None, None);
        let SendAction::Park {
            outcome: send_outcome,
            ..
        } = send_action
        else {
            panic!("send must park");
        };

        let recv_action = ep.recv(&transport(BASE_B), &rt, None, None);
        assert!(matches!(recv_action, RecvAction::Done { reply: None }));
        assert_eq!(send_outcome.get(), Some(RendezvousOutcome::Delivered));
        assert!(ep.queue_is_empty());
    }

    #[test]
    fn call_matched_by_recv_yields_reply() {
        let rt = StubRuntime::arc();
        let ep = Port::new();
        let _receiver = receiver_capability(&ep);
        // вызывающая сторона паркуется (call всегда паркуется).
        let CallAction::Park { outcome, .. } = ep.call(&transport(BASE_A), &rt, None, None) else {
            panic!("call must park");
        };

        // Получатель смэтчил call -> получает Reply, вызывающая сторона остаётся
        // заблокированным (outcome ещё pending).
        let recv_action = ep.recv(&transport(BASE_B), &rt, None, None);
        let RecvAction::Done { reply: Some(reply) } = recv_action else {
            panic!("recv must return a reply for call");
        };
        assert!(outcome.get().is_none(), "caller stays blocked until reply");

        // reply доставляет ответ вызывателю -> outcome Delivered.
        let server = transport(BASE_B);
        reply.reply(&server).expect("reply ok");
        assert_eq!(outcome.get(), Some(RendezvousOutcome::Delivered));
        // one-shot: повторный reply отвергнут.
        assert_eq!(reply.reply(&server).unwrap_err(), IpcError::BadHandle);
    }

    #[test]
    fn only_a_parking_caller_hands_its_cpu_to_the_receiver() {
        let stub = StubRuntime::recording();
        let rt: Arc<dyn KernelRuntime> = stub.clone();
        let ep = Port::new();
        let _receiver = receiver_capability(&ep);
        let park_receiver = || {
            let RecvAction::Park { reply_slot, .. } = ep.recv(&transport(BASE_B), &rt, None, None)
            else {
                panic!("recv must park");
            };
            reply_slot
        };

        park_receiver();
        assert!(matches!(
            ep.send(&transport(BASE_A), &rt, None, None),
            SendAction::Done
        ));
        assert_eq!(stub.take_wakes(), [false]);

        park_receiver();
        let (caller, _caller_table) = transport_with_signal(BASE_A, Rights::READ);
        assert!(matches!(
            ep.call(&caller, &rt, None, None),
            CallAction::Failed(IpcError::AccessDenied)
        ));
        assert_eq!(stub.take_wakes(), [false]);

        let reply_slot = park_receiver();
        assert!(matches!(
            ep.call(&transport(BASE_A), &rt, None, None),
            CallAction::Park { .. }
        ));
        assert_eq!(stub.take_wakes(), [true]);

        let reply = reply_slot.take().expect("reply of the matched call");
        reply.reply(&transport(BASE_B)).expect("reply ok");
        assert_eq!(stub.take_wakes(), [false]);

        park_receiver();
        let sender = transport(BASE_A);
        let pending = ep.call_async(&sender, None).expect("call_async");
        assert_eq!(stub.take_wakes(), [false]);
        sender
            .handle_table
            .with_lock(|table| table.remove(pending))
            .unwrap()
            .release();
    }

    #[test]
    fn cancel_all_wakes_waiters_peer_gone() {
        let rt = StubRuntime::arc();
        let ep = Port::new();
        let action = ep.recv(&transport(BASE_B), &rt, None, None);
        let RecvAction::Park { outcome, .. } = action else {
            panic!("recv must park");
        };
        ep.cancel_all();
        assert_eq!(outcome.get(), Some(RendezvousOutcome::PeerGone));
        assert!(ep.queue_is_empty());
    }

    #[test]
    fn drop_port_cancels_parked_waiter() {
        let rt = StubRuntime::arc();
        let ep = Port::new();
        let action = ep.recv(&transport(BASE_B), &rt, None, None);
        let RecvAction::Park { outcome, .. } = action else {
            panic!("recv must park");
        };
        drop(ep);
        assert_eq!(outcome.get(), Some(RendezvousOutcome::PeerGone));
    }

    #[test]
    fn port_cancel_removes_queued_waiter() {
        let rt = StubRuntime::arc();
        let ep = Port::new();
        let RecvAction::Park { waker, outcome, .. } = ep.recv(&transport(BASE_B), &rt, None, None)
        else {
            panic!("recv must park");
        };
        assert!(!ep.queue_is_empty());

        // Отмена ожидания снимает Waiter с очереди - матчер позже не доставит в ушедший
        // поток.
        let cancel = PortCancel {
            port: ep.clone(),
            waker: waker.clone(),
            outcome: outcome.clone(),
        };
        CancelTarget::cancel(&cancel);
        assert!(ep.queue_is_empty());

        // Идемпотентность: повторный cancel - no-op.
        CancelTarget::cancel(&cancel);
        assert!(ep.queue_is_empty());
    }

    #[test]
    fn port_cancel_waits_for_dequeued_transfer() {
        let rt = StubRuntime::arc();
        let ep = Port::new();
        let _receiver = receiver_capability(&ep);
        let RecvAction::Park { waker, outcome, .. } = ep.recv(&transport(BASE_B), &rt, None, None)
        else {
            panic!("recv must park");
        };
        let receiver = ep
            .inner
            .with_lock(PortState::take_receiver)
            .expect("receiver set remains live")
            .expect("parked receiver is dequeued");
        assert_eq!(outcome.raw(), OutcomeSlot::DELIVERING);

        let cancel = PortCancel {
            port: ep,
            waker,
            outcome: outcome.clone(),
        };
        let completed = Arc::new(AtomicBool::new(false));
        let completed_by_cancel = completed.clone();
        let cancel_thread = std::thread::spawn(move || {
            CancelTarget::cancel(&cancel);
            completed_by_cancel.store(true, Ordering::Release);
        });

        while outcome.cancel_waiter_count() == 0 {
            std::thread::yield_now();
        }
        assert!(!completed.load(Ordering::Acquire));

        receiver.outcome.set(RendezvousOutcome::Delivered);
        receiver.waker.signal_match();
        cancel_thread.join().expect("cancel joins");
        assert!(completed.load(Ordering::Acquire));
    }

    #[test]
    fn port_cancel_phase2_cancels_caller_and_rejects_late_reply() {
        let rt = StubRuntime::arc();
        let ep = Port::new();
        let _receiver = receiver_capability(&ep);
        // вызывающая сторона паркуется (call всегда паркуется до reply).
        let CallAction::Park { waker, outcome } = ep.call(&transport(BASE_A), &rt, None, None)
        else {
            panic!("call must park");
        };

        // Получатель забрал запрос -> вызывающая сторона в фазе 2 (AWAITING_REPLY). Его Waiter уже
        // не в очереди, поэтому remove_waiter в cancel - no-op.
        let RecvAction::Done { reply: Some(reply) } = ep.recv(&transport(BASE_B), &rt, None, None)
        else {
            panic!("recv must return a reply for call");
        };
        assert_eq!(outcome.raw(), OutcomeSlot::AWAITING_REPLY);

        // Отмена переводит слот в CANCELED - поздний reply сервера не пишет в IPC-буфер
        // ушедшего вызывателя.
        let cancel = PortCancel {
            port: ep.clone(),
            waker: waker.clone(),
            outcome: outcome.clone(),
        };
        CancelTarget::cancel(&cancel);
        assert_eq!(outcome.raw(), OutcomeSlot::CANCELED);
        assert_eq!(waker.state().load(Ordering::Acquire), ParkState::CANCELED);
        assert_eq!(outcome_to_result(&outcome), Err(IpcError::Canceled));

        // Поздний reply отвергнут - сервер получает PeerClosed.
        let server = transport(BASE_B);
        assert_eq!(reply.reply(&server).unwrap_err(), IpcError::PeerClosed);

        // Идемпотентность: повторный cancel - no-op.
        CancelTarget::cancel(&cancel);
        assert_eq!(outcome.raw(), OutcomeSlot::CANCELED);
    }

    #[test]
    fn port_call_interrupted_after_accept_rejects_the_late_reply() {
        let rt = DeadlineRuntime::arc(0);
        let dyn_rt: Arc<dyn KernelRuntime> = rt.clone();
        let ep = Port::new();
        let _receiver = receiver_capability(&ep);
        let accepted = Arc::new(std::sync::Mutex::new(None));

        let (server_port, server_rt, slot) = (ep.clone(), dyn_rt.clone(), accepted.clone());
        let interrupter = Arc::downgrade(&rt);
        rt.set_first_park_hook(Box::new(move || {
            let RecvAction::Done { reply: Some(reply) } =
                server_port.recv(&transport(BASE_B), &server_rt, None, None)
            else {
                panic!("recv must accept the call");
            };
            *slot.lock().unwrap() = Some(reply);
            interrupter.upgrade().unwrap().interrupt_blocked();
        }));

        let result = port_call(&ep, &transport(BASE_A), &dyn_rt, None, None);

        assert_eq!(result, Err(IpcError::Interrupted));
        let reply = accepted.lock().unwrap().take().unwrap();
        assert_eq!(
            reply.reply(&transport(BASE_B)).unwrap_err(),
            IpcError::PeerClosed
        );
    }

    #[test]
    fn port_cancel_of_a_queued_caller_resolves_its_wait() {
        let rt = StubRuntime::arc();
        let dyn_rt: Arc<dyn KernelRuntime> = rt.clone();
        let ep = Port::new();
        let _receiver = receiver_capability(&ep);
        let CallAction::Park { waker, outcome } = ep.call(&transport(BASE_A), &rt, None, None)
        else {
            panic!("call must park");
        };

        let cancel = PortCancel {
            port: ep.clone(),
            waker: waker.clone(),
            outcome: outcome.clone(),
        };
        CancelTarget::cancel(&cancel);

        assert_eq!(outcome.raw(), OutcomeSlot::CANCELED);
        assert_eq!(waker.state().load(Ordering::Acquire), ParkState::CANCELED);
        assert_eq!(
            resolve_call(&ep, &dyn_rt, &waker, &outcome, None),
            Err(IpcError::Canceled)
        );
    }

    #[test]
    fn port_cancel_after_match_leaves_the_reply_to_the_receiver() {
        let rt = StubRuntime::arc();
        let ep = Port::new();
        let _receiver = receiver_capability(&ep);
        let RecvAction::Park {
            waker: receiver_waker,
            outcome: receiver_outcome,
            reply_slot,
        } = ep.recv(&transport(BASE_B), &rt, None, None)
        else {
            panic!("recv must park with a reply slot");
        };

        let CallAction::Park {
            outcome: caller_outcome,
            ..
        } = ep.call(&transport(BASE_A), &rt, None, None)
        else {
            panic!("call must park");
        };
        assert_eq!(caller_outcome.raw(), OutcomeSlot::AWAITING_REPLY);

        // Отмена получателя после матча не отнимает у него доставленный кадр, потому что
        // поток разбужен доставкой и сам забирает reply.
        let cancel = PortCancel {
            port: ep.clone(),
            waker: receiver_waker.clone(),
            outcome: receiver_outcome.clone(),
        };
        CancelTarget::cancel(&cancel);
        assert_eq!(receiver_outcome.get(), Some(RendezvousOutcome::Delivered));
        assert_eq!(
            receiver_waker.state().load(Ordering::Acquire),
            ParkState::SIGNALED
        );
        let reply = reply_slot.take();
        assert!(reply.is_some());
        assert_eq!(caller_outcome.raw(), OutcomeSlot::AWAITING_REPLY);
    }

    #[test]
    fn remove_waiter_is_arbiter_and_idempotent() {
        let rt = StubRuntime::arc();
        let ep = Port::new();
        let RecvAction::Park { waker, .. } = ep.recv(&transport(BASE_B), &rt, None, None) else {
            panic!("recv must park");
        };
        assert!(!ep.queue_is_empty());
        // Снятие найденного waiter -> true, очередь пустеет.
        assert!(ep.remove_waiter(&waker));
        assert!(ep.queue_is_empty());
        // Идемпотентность: повторное снятие -> false.
        assert!(!ep.remove_waiter(&waker));
    }

    #[test]
    fn port_send_poll_without_receiver_is_timeout() {
        let rt = StubRuntime::arc();
        let ep = Port::new();
        let _receiver = receiver_capability(&ep);
        // poll (Some(0)) без получателя не блокируется - сразу Timeout, и
        // отправитель снят с очереди.
        assert_eq!(
            port_send(&ep, &transport(BASE_A), &rt, Some(0), None),
            Err(IpcError::Timeout)
        );
        assert!(ep.queue_is_empty());
    }

    #[test]
    fn port_recv_at_the_current_moment_without_sender_is_timeout() {
        let rt = StubRuntime::arc();
        let ep = Port::new();
        assert_eq!(
            port_recv(&ep, &transport(BASE_B), &rt, Some(0), None).map(|_| ()),
            Err(IpcError::Timeout)
        );
        assert!(ep.queue_is_empty());
    }

    #[test]
    fn port_send_poll_matches_parked_receiver() {
        let rt = StubRuntime::arc();
        let ep = Port::new();
        let _receiver = receiver_capability(&ep);
        // Получатель уже припаркован - poll-send встречает его немедленно.
        let RecvAction::Park {
            outcome: recv_outcome,
            ..
        } = ep.recv(&transport(BASE_B), &rt, None, None)
        else {
            panic!("recv must park");
        };
        assert_eq!(
            port_send(&ep, &transport(BASE_A), &rt, Some(0), None),
            Ok(())
        );
        assert_eq!(recv_outcome.get(), Some(RendezvousOutcome::Delivered));
        assert!(ep.queue_is_empty());
    }

    #[test]
    fn outcome_slot_reply_timeout_arbitration() {
        let a = OutcomeSlot::new();
        a.set_awaiting_reply();
        assert!(a.try_timeout());
        assert!(!a.try_begin_reply()); // reply отклонён - вызывающая сторона ушёл

        let b = OutcomeSlot::new();
        b.set_awaiting_reply();
        assert!(b.try_begin_reply());
        assert!(!b.try_timeout()); // тайм-аут проиграл - reply коммитнут
    }

    #[test]
    fn resolve_call_woken_early_sleeps_the_remainder_before_timing_out() {
        let rt = DeadlineRuntime::arc(500);
        let dyn_rt: Arc<dyn KernelRuntime> = rt.clone();
        let ep = Port::new();
        let ctx = ParkCtx::for_current(&dyn_rt);
        ctx.outcome.set_awaiting_reply();

        let result = resolve_call(&ep, &dyn_rt, &ctx.waker, &ctx.outcome, Some(1000));

        assert_eq!(result, Err(IpcError::Timeout));
        // Единственная перепарковка - на остаток до дедлайна (1000 - 500).
        assert_eq!(rt.parks(), alloc::vec![Some(500)]);
        assert_eq!(ctx.outcome.raw(), OutcomeSlot::TIMEDOUT);
    }

    /// Тихий переход в AWAITING_REPLY вызывателя не будит и переобнаруживается
    /// коротким шагом перепарковки.
    #[test]
    fn resolve_call_expired_deadline_waits_out_an_in_flight_transfer() {
        let rt = DeadlineRuntime::arc(2000);
        let dyn_rt: Arc<dyn KernelRuntime> = rt.clone();
        let ep = Port::new();
        let ctx = ParkCtx::for_current(&dyn_rt);
        let outcome = ctx.outcome.clone();
        rt.set_first_park_hook(Box::new(move || outcome.set_awaiting_reply()));

        let result = resolve_call(&ep, &dyn_rt, &ctx.waker, &ctx.outcome, Some(1000));

        assert_eq!(result, Err(IpcError::Timeout));
        assert_eq!(rt.parks(), alloc::vec![Some(EXPIRED_RECHECK_NS)]);
        assert_eq!(ctx.outcome.raw(), OutcomeSlot::TIMEDOUT);
    }

    /// Пробуждение, заставшее waiter бессрочного приёма в очереди, возвращает поток в
    /// ожидание.
    #[test]
    fn resolve_recv_without_deadline_waits_out_a_wake_without_resolution() {
        let rt = DeadlineRuntime::arc(0);
        let dyn_rt: Arc<dyn KernelRuntime> = rt.clone();
        let ep = Port::new();
        let _receiver = receiver_capability(&ep);
        let RecvAction::Park { waker, outcome, .. } =
            ep.recv(&transport(BASE_B), &dyn_rt, None, None)
        else {
            panic!("recv must park");
        };

        // Разрешение приходит встречным отправителем на следующей парковке.
        let (matcher, matcher_rt) = (ep.clone(), dyn_rt.clone());
        rt.set_first_park_hook(Box::new(move || {
            assert!(matches!(
                matcher.send(&transport(BASE_A), &matcher_rt, None, None),
                SendAction::Done
            ));
        }));

        let result = resolve_send_recv(&ep, &dyn_rt, &waker, &outcome, None);

        assert_eq!(result, Ok(()));
        assert_eq!(rt.parks(), alloc::vec![None]);
    }

    /// Отправитель на бессрочной операции ведёт себя так же.
    #[test]
    fn resolve_send_without_deadline_waits_out_a_wake_without_resolution() {
        let rt = DeadlineRuntime::arc(0);
        let dyn_rt: Arc<dyn KernelRuntime> = rt.clone();
        let ep = Port::new();
        let _receiver = receiver_capability(&ep);
        let SendAction::Park { waker, outcome } = ep.send(&transport(BASE_A), &dyn_rt, None, None)
        else {
            panic!("send must park");
        };

        let (matcher, matcher_rt) = (ep.clone(), dyn_rt.clone());
        rt.set_first_park_hook(Box::new(move || {
            assert!(matches!(
                matcher.recv(&transport(BASE_B), &matcher_rt, None, None),
                RecvAction::Done { reply: None }
            ));
        }));

        let result = resolve_send_recv(&ep, &dyn_rt, &waker, &outcome, None);

        assert_eq!(result, Ok(()));
        assert_eq!(rt.parks(), alloc::vec![None]);
    }

    /// Бессрочный `call`, разбуженный в очереди отправителей, возвращается в ожидание.
    #[test]
    fn resolve_call_without_deadline_waits_out_a_wake_without_resolution() {
        let rt = DeadlineRuntime::arc(0);
        let dyn_rt: Arc<dyn KernelRuntime> = rt.clone();
        let ep = Port::new();
        let _receiver = receiver_capability(&ep);
        let CallAction::Park { waker, outcome } = ep.call(&transport(BASE_A), &dyn_rt, None, None)
        else {
            panic!("call must park");
        };

        // Разрешение приходит следующей парковкой. Сервер забирает запрос и отвечает.
        let (server, server_rt) = (ep.clone(), dyn_rt.clone());
        rt.set_first_park_hook(Box::new(move || {
            let RecvAction::Done { reply: Some(reply) } =
                server.recv(&transport(BASE_B), &server_rt, None, None)
            else {
                panic!("recv must return a reply for call");
            };
            reply.reply(&transport(BASE_B)).expect("reply ok");
        }));

        let result = resolve_call(&ep, &dyn_rt, &waker, &outcome, None);

        assert_eq!(result, Ok(()));
        assert_eq!(rt.parks(), alloc::vec![None]);
    }

    /// Приём со сроком. Пробуждение раньше дедлайна досыпает остаток.
    #[test]
    fn resolve_recv_woken_early_sleeps_the_remainder_before_timing_out() {
        let rt = DeadlineRuntime::arc(500);
        let dyn_rt: Arc<dyn KernelRuntime> = rt.clone();
        let ep = Port::new();
        let RecvAction::Park { waker, outcome, .. } =
            ep.recv(&transport(BASE_B), &dyn_rt, None, None)
        else {
            panic!("recv must park");
        };

        let result = resolve_send_recv(&ep, &dyn_rt, &waker, &outcome, Some(1000));

        assert_eq!(result, Err(IpcError::Timeout));
        // Единственная перепарковка - на остаток до дедлайна (1000 - 500).
        assert_eq!(rt.parks(), alloc::vec![Some(500)]);
        assert!(ep.queue_is_empty());
    }

    #[test]
    fn call_caller_timeout_before_reply_rejects_server_reply() {
        let rt = StubRuntime::arc();
        let ep = Port::new();
        let _receiver = receiver_capability(&ep);
        // вызывающая сторона паркуется (call всегда паркуется до reply).
        let CallAction::Park { waker, outcome } = ep.call(&transport(BASE_A), &rt, None, None)
        else {
            panic!("call must park");
        };

        let RecvAction::Done { reply: Some(reply) } = ep.recv(&transport(BASE_B), &rt, None, None)
        else {
            panic!("recv must return a reply for call");
        };
        assert_eq!(outcome.raw(), OutcomeSlot::AWAITING_REPLY);

        assert!(outcome.try_timeout());
        assert!(waker.claim_timeout());

        let server = transport(BASE_B);
        assert_eq!(reply.reply(&server).unwrap_err(), IpcError::PeerClosed);
        assert_eq!(outcome.raw(), OutcomeSlot::TIMEDOUT);
    }

    #[test]
    fn send_and_call_without_receivers_are_refused_before_parking() {
        let rt = StubRuntime::arc();
        let ep = Port::new();

        let sent = ep.send(&transport(BASE_A), &rt, None, None);
        assert!(matches!(sent, SendAction::Failed(IpcError::PeerClosed)));
        assert!(ep.queue_is_empty());

        let called = ep.call(&transport(BASE_A), &rt, None, None);
        assert!(matches!(called, CallAction::Failed(IpcError::PeerClosed)));
        assert!(ep.queue_is_empty());
    }

    #[test]
    fn last_receiver_capability_wakes_parked_sender() {
        let rt = StubRuntime::arc();
        let ep = Port::new();
        let receiver = receiver_capability(&ep);
        let SendAction::Park { outcome, .. } = ep.send(&transport(BASE_A), &rt, None, None) else {
            panic!("send must park");
        };

        drop(receiver);

        assert_eq!(outcome.get(), Some(RendezvousOutcome::PeerGone));
        assert!(ep.queue_is_empty());
    }

    #[test]
    fn last_receiver_capability_wakes_parked_receiver() {
        let rt = StubRuntime::arc();
        let ep = Port::new();
        let receiver = receiver_capability(&ep);
        let RecvAction::Park { outcome, .. } = ep.recv(&transport(BASE_B), &rt, None, None) else {
            panic!("recv must park");
        };

        // Бессрочная парковка не имеет дедлайна, поэтому само обнуление множества обязано разбудить
        // получателя.
        drop(receiver);

        assert_eq!(outcome.get(), Some(RendezvousOutcome::PeerGone));
        assert!(ep.queue_is_empty());
    }

    #[test]
    fn departed_badge_waits_for_the_next_receiver() {
        let rt = StubRuntime::arc();
        let ep = Port::new();
        let root = root_capability(&ep);
        let client = badged_capability(&root, BADGE_A);

        // В момент ухода нет получателя - событие ждёт очередного recv.
        drop(client);

        let picked = ep.recv(&transport(BASE_B), &rt, None, None);
        assert!(matches!(picked, RecvAction::SenderGone { badge } if badge == BADGE_A));
        // Событие одноразовое.
        assert!(matches!(
            ep.recv(&transport(BASE_B), &rt, None, None),
            RecvAction::Park { .. }
        ));
    }

    #[test]
    fn departed_badge_reaches_exactly_one_of_two_receivers() {
        let rt = StubRuntime::arc();
        let ep = Port::new();
        let root = root_capability(&ep);
        let client = badged_capability(&root, BADGE_A);
        let RecvAction::Park { outcome: first, .. } = ep.recv(&transport(BASE_B), &rt, None, None)
        else {
            panic!("first recv must park");
        };
        let RecvAction::Park {
            outcome: second, ..
        } = ep.recv(&transport(BASE_B), &rt, None, None)
        else {
            panic!("second recv must park");
        };

        drop(client);

        let outcomes = [first.get(), second.get()];
        assert_eq!(
            outcomes
                .iter()
                .filter(|o| matches!(o, Some(RendezvousOutcome::SenderGone(BADGE_A))))
                .count(),
            1
        );
        // Второй остался припаркованным - событие не размножается.
        assert!(outcomes.contains(&None));
        assert!(!ep.queue_is_empty());
    }

    #[test]
    fn departed_badge_precedes_a_parked_sender() {
        let rt = StubRuntime::arc();
        let ep = Port::new();
        let root = root_capability(&ep);
        let live = badged_capability(&root, BADGE_A);
        let leaving = badged_capability(&root, BADGE_B);
        let SendAction::Park {
            outcome: sender, ..
        } = ep.send(&transport(BASE_A).with_badge(BADGE_A), &rt, None, None)
        else {
            panic!("send must park");
        };

        drop(leaving);

        // Событие идёт впереди очереди отправителей, начатый кадр не тронут.
        let picked = ep.recv(&transport(BASE_B), &rt, None, None);
        assert!(matches!(picked, RecvAction::SenderGone { badge } if badge == BADGE_B));
        assert!(sender.get().is_none());

        // Кадр забирает следующий recv.
        assert!(matches!(
            ep.recv(&transport(BASE_B), &rt, None, None),
            RecvAction::Done { reply: None }
        ));
        assert_eq!(sender.get(), Some(RendezvousOutcome::Delivered));
        drop(live);
    }

    #[test]
    fn departed_badge_removes_its_parked_senders() {
        let rt = StubRuntime::arc();
        let ep = Port::new();
        let root = root_capability(&ep);
        let client = badged_capability(&root, BADGE_A);
        let SendAction::Park {
            outcome: sender, ..
        } = ep.send(&transport(BASE_A).with_badge(BADGE_A), &rt, None, None)
        else {
            panic!("send must park");
        };

        // Кадр снесённой сессии не достаётся серверу.
        drop(client);

        assert_eq!(sender.get(), Some(RendezvousOutcome::PeerGone));
        assert!(ep.queue_is_empty());
        let picked = ep.recv(&transport(BASE_B), &rt, None, None);
        assert!(matches!(picked, RecvAction::SenderGone { badge } if badge == BADGE_A));
    }

    #[test]
    fn minting_a_badge_again_retracts_its_unread_event() {
        let rt = StubRuntime::arc();
        let ep = Port::new();
        let root = root_capability(&ep);
        let client = badged_capability(&root, BADGE_A);
        drop(client);

        let _revived = badged_capability(&root, BADGE_A);

        assert!(matches!(
            ep.recv(&transport(BASE_B), &rt, None, None),
            RecvAction::Park { .. }
        ));
    }

    #[test]
    fn badge_recycling_keeps_the_departure_ledger_consistent() {
        let rt = StubRuntime::arc();
        let ep = Port::new();
        let root = root_capability(&ep);

        // Уход без получателя, затем минт того же значения и второй уход - уже
        // при припаркованном получателе.
        drop(badged_capability(&root, BADGE_A));
        let revived = badged_capability(&root, BADGE_A);
        let RecvAction::Park { outcome, .. } = ep.recv(&transport(BASE_B), &rt, None, None) else {
            panic!("recv must park");
        };
        drop(revived);
        assert_eq!(outcome.get(), Some(RendezvousOutcome::SenderGone(BADGE_A)));

        // Непрочтённых событий не осталось - следующий recv паркуется.
        assert!(matches!(
            ep.recv(&transport(BASE_B), &rt, None, None),
            RecvAction::Park { .. }
        ));
        // Значение остаётся переиспользуемым.
        drop(badged_capability(&root, BADGE_A));
    }

    fn accumulate_departed_badges(root: &Capability, count: u64) {
        for badge in 1..=count {
            drop(badged_capability(root, badge));
        }
    }

    const EXTRA_BADGE: u64 = DEPARTED_BADGE_LIMIT as u64 + 1;

    #[test]
    fn a_new_badge_is_refused_when_departed_events_are_unread() {
        let ep = Port::new();
        let root = root_capability(&ep);
        accumulate_departed_badges(&root, DEPARTED_BADGE_LIMIT as u64);

        assert_eq!(
            root.duplicate(Rights::WRITE, EXTRA_BADGE).err(),
            Some(IpcError::ResourceExhausted)
        );
        // Значение с уже заведённой записью оживает и на потолке.
        let _revived = badged_capability(&root, 1);
    }

    #[test]
    fn reading_a_departed_badge_frees_its_record() {
        let rt = StubRuntime::arc();
        let ep = Port::new();
        let root = root_capability(&ep);
        accumulate_departed_badges(&root, DEPARTED_BADGE_LIMIT as u64);

        assert!(matches!(
            ep.recv(&transport(BASE_B), &rt, None, None),
            RecvAction::SenderGone { .. }
        ));
        let _fresh = badged_capability(&root, EXTRA_BADGE);
    }

    #[test]
    fn the_limit_counts_departed_badges_and_not_live_ones() {
        let ep = Port::new();
        let root = root_capability(&ep);

        // Записи с держателями не ограничены потолком.
        let live: Vec<Capability> = (1..=EXTRA_BADGE)
            .map(|badge| badged_capability(&root, badge))
            .collect();

        // Те же записи, оставшись без держателей, упирают порт в потолок.
        drop(live);
        assert_eq!(
            root.duplicate(Rights::WRITE, EXTRA_BADGE + 1).err(),
            Some(IpcError::ResourceExhausted)
        );
    }

    #[test]
    fn two_capabilities_of_one_badge_form_one_set() {
        let rt = StubRuntime::arc();
        let ep = Port::new();
        let root = root_capability(&ep);
        let first = badged_capability(&root, BADGE_A);
        let second = badged_capability(&root, BADGE_A);

        drop(first);
        let RecvAction::Park { outcome, .. } = ep.recv(&transport(BASE_B), &rt, None, None) else {
            panic!("half-empty badge set raises no event");
        };

        // Уход объявляется, когда исчезла вторая capability того же значка.
        drop(second);
        assert_eq!(outcome.get(), Some(RendezvousOutcome::SenderGone(BADGE_A)));
        assert!(ep.queue_is_empty());
    }

    #[test]
    fn transfer_between_tables_keeps_holder_sets() {
        let rt = StubRuntime::arc();
        let ep = Port::new();
        let mut source = HandleTable::new();
        let mut destination = HandleTable::new();
        let id = source
            .insert(Capability::new(
                CapabilityTarget::Port(ep.clone()),
                Rights::READ | Rights::TRANSFER,
            ))
            .expect("insert receiver capability");

        let mut drained = DrainedHandles::empty();
        source
            .try_drain_for_transfer(&[id], Rights::TRANSFER, &mut drained)
            .expect("transfer the receiver capability");
        let moved = drained.take_handles();
        drained.release();
        destination
            .insert(moved.into_iter().next().expect("single capability"))
            .expect("insert into destination");

        // Перенос переместил значение - множество получателей не изменилось.
        assert!(matches!(
            ep.send(&transport(BASE_A), &rt, None, None),
            SendAction::Park { .. }
        ));

        drop(destination);
        assert!(matches!(
            ep.send(&transport(BASE_A), &rt, None, None),
            SendAction::Failed(IpcError::PeerClosed)
        ));
    }

    #[test]
    fn revoked_capability_stops_counting_as_receiver() {
        let rt = StubRuntime::arc();
        let ep = Port::new();
        let mut grantor = HandleTable::new();
        let mut recipient = HandleTable::new();
        let root = grantor
            .insert(Capability::new(
                CapabilityTarget::Port(ep.clone()),
                Rights::READ | Rights::DUPLICATE | Rights::TRANSFER,
            ))
            .expect("insert receiver capability");
        let derived = grantor
            .duplicate(root, Rights::READ | Rights::TRANSFER, 0)
            .expect("derive receiver capability");
        let mut drained = DrainedHandles::empty();
        grantor
            .try_drain_for_transfer(&[derived], Rights::TRANSFER, &mut drained)
            .expect("hand the derived capability over");
        let moved = drained.take_handles();
        drained.release();
        recipient
            .insert(moved.into_iter().next().expect("single capability"))
            .expect("insert into recipient");

        // Отзыв снимает учёт. Производная капа жива у получателя, но её держатель уже снят каскадом
        // от закрытого корня.
        grantor
            .remove(root)
            .expect("remove the root capability")
            .release();
        assert!(matches!(
            ep.send(&transport(BASE_A), &rt, None, None),
            SendAction::Failed(IpcError::PeerClosed)
        ));

        // Дроп после отзыва учёта второй раз не снимает.
        drop(recipient);
        assert!(matches!(
            ep.send(&transport(BASE_A), &rt, None, None),
            SendAction::Failed(IpcError::PeerClosed)
        ));
    }

    #[test]
    fn a_port_lookup_hands_the_operation_its_hold() {
        let rt = StubRuntime::arc();
        let ep = Port::new();
        let mut table = HandleTable::new();
        let id = table
            .insert(Capability::new(
                CapabilityTarget::Port(ep.clone()),
                Rights::READ,
            ))
            .expect("insert receiver capability");

        let access = table.get_port(id, Rights::READ).expect("port is readable");
        assert!(access.hold.is_some());

        // Пока удержание живо, закрытие последней capability не обнуляет множества получателей.
        table
            .remove(id)
            .expect("remove the receiver capability")
            .release();
        assert!(matches!(
            ep.send(&transport(BASE_A), &rt, None, None),
            SendAction::Park { .. }
        ));

        drop(access);
        assert!(matches!(
            ep.send(&transport(BASE_A), &rt, None, None),
            SendAction::Failed(IpcError::PeerClosed)
        ));
    }

    /// Гонка revoke между регистрацией хука и активацией.
    #[test]
    fn releasing_an_unactivated_ticket_neither_uncounts_nor_wakes() {
        let rt = StubRuntime::arc();
        let ep = Port::new();
        let _receiver = receiver_capability(&ep);
        let SendAction::Park {
            outcome: sender, ..
        } = ep.send(&transport(BASE_A), &rt, None, None)
        else {
            panic!("send must park");
        };

        let ticket = ep
            .holder_ticket(Rights::READ)
            .expect("port hands out receiver tickets");
        ticket.release();

        // Множество получателей не обнулялось - отправитель остаётся в очереди.
        assert!(sender.get().is_none());
        assert!(!ep.queue_is_empty());

        assert_eq!(ticket.activate().unwrap_err(), IpcError::Revoked);
        assert!(sender.get().is_none());
    }

    #[test]
    fn an_unactivated_ticket_leaves_the_receiver_accounting_intact() {
        let rt = StubRuntime::arc();
        let ep = Port::new();
        let receiver = receiver_capability(&ep);
        let ticket = ep
            .holder_ticket(Rights::READ)
            .expect("port hands out receiver tickets");
        ticket.release();

        let SendAction::Park {
            outcome: sender, ..
        } = ep.send(&transport(BASE_A), &rt, None, None)
        else {
            panic!("send must park");
        };

        drop(receiver);
        assert_eq!(sender.get(), Some(RendezvousOutcome::PeerGone));
        assert!(ep.queue_is_empty());
    }

    #[test]
    fn releasing_an_unactivated_badged_ticket_leaves_a_co_held_badge_intact() {
        let rt = StubRuntime::arc();
        let ep = Port::new();
        let root = root_capability(&ep);
        let sender = badged_capability(&root, BADGE_A);
        let RecvAction::Park {
            outcome: receiver, ..
        } = ep.recv(&transport(BASE_B), &rt, None, None)
        else {
            panic!("recv must park");
        };

        let ticket = ep
            .badged_holder_ticket(
                Rights::WRITE,
                NonZeroU64::new(BADGE_A).expect("nonzero badge"),
            )
            .expect("port hands out badged tickets");
        ticket.release();
        assert_eq!(ticket.activate().unwrap_err(), IpcError::Revoked);

        assert!(receiver.get().is_none());

        // Откат вернул учёт значка к одному держателю, поэтому его закрытие - уход значка.
        drop(sender);
        assert_eq!(receiver.get(), Some(RendezvousOutcome::SenderGone(BADGE_A)));
    }

    #[test]
    fn a_revoked_capability_hands_out_no_hold() {
        let rt = StubRuntime::arc();
        let ep = Port::new();
        let receiver = receiver_capability(&ep);

        // Отзыв снял учёт этой capability, и удержание не оживляет его.
        revoke_subtree(receiver.node());

        assert!(receiver.hold_for_operation().is_none());
        assert!(matches!(
            ep.send(&transport(BASE_A), &rt, None, None),
            SendAction::Failed(IpcError::PeerClosed)
        ));
    }

    #[test]
    fn an_in_flight_recv_holds_its_role_until_it_is_queued() {
        let rt = StubRuntime::arc();
        let ep = Port::new();
        let receiver = receiver_capability(&ep);

        // Последняя capability получателя закрывается, когда recv уже начат и ещё не в очереди.
        let hold = receiver.hold_for_operation();
        drop(receiver);

        let RecvAction::Park { outcome, .. } = ep.recv(&transport(BASE_B), &rt, None, hold) else {
            panic!("recv must park");
        };

        // Обнуление множества застало waiter в очереди, а не пустой порт.
        assert_eq!(outcome.get(), Some(RendezvousOutcome::PeerGone));
        assert!(ep.queue_is_empty());
    }

    #[test]
    fn an_in_flight_send_delivers_its_frame_before_its_badge_departs() {
        let rt = StubRuntime::arc();
        let ep = Port::new();
        let root = root_capability(&ep);
        let client = badged_capability(&root, BADGE_A);
        let RecvAction::Park {
            outcome: server, ..
        } = ep.recv(&transport(BASE_B), &rt, None, None)
        else {
            panic!("recv must park");
        };

        // Последняя capability значка закрывается, когда send уже начат.
        let hold = client.hold_for_operation();
        drop(client);

        let sent = ep.send(&transport(BASE_A).with_badge(BADGE_A), &rt, None, hold);

        // Сервер получает кадр, а событие об уходе - следующим.
        assert!(matches!(sent, SendAction::Done));
        assert_eq!(server.get(), Some(RendezvousOutcome::Delivered));
        assert!(
            matches!(ep.recv(&transport(BASE_B), &rt, None, None), RecvAction::SenderGone { badge } if badge == BADGE_A)
        );
    }

    #[test]
    fn an_in_flight_send_queues_no_frame_past_its_badge_departure() {
        let rt = StubRuntime::arc();
        let ep = Port::new();
        let root = root_capability(&ep);
        let client = badged_capability(&root, BADGE_A);

        let hold = client.hold_for_operation();
        drop(client);

        // Нет получателя, поэтому кадр встаёт в очередь, и уход значка снимает его оттуда.
        let SendAction::Park {
            outcome: sender, ..
        } = ep.send(&transport(BASE_A).with_badge(BADGE_A), &rt, None, hold)
        else {
            panic!("send must park");
        };
        assert_eq!(sender.get(), Some(RendezvousOutcome::PeerGone));

        // Событие об уходе достаётся серверу, за ним нет кадра снесённой сессии.
        assert!(
            matches!(ep.recv(&transport(BASE_B), &rt, None, None), RecvAction::SenderGone { badge } if badge == BADGE_A)
        );
        assert!(matches!(
            ep.recv(&transport(BASE_B), &rt, None, None),
            RecvAction::Park { .. }
        ));
    }

    #[test]
    fn an_in_flight_call_delivers_its_frame_before_its_badge_departs() {
        let rt = StubRuntime::arc();
        let ep = Port::new();
        let root = root_capability(&ep);
        let client = badged_capability(&root, BADGE_A);
        let RecvAction::Park {
            outcome: server,
            reply_slot,
            ..
        } = ep.recv(&transport(BASE_B), &rt, None, None)
        else {
            panic!("recv must park");
        };

        let hold = client.hold_for_operation();
        drop(client);

        let called = ep.call(&transport(BASE_A).with_badge(BADGE_A), &rt, None, hold);

        assert!(matches!(called, CallAction::Park { .. }));
        assert_eq!(server.get(), Some(RendezvousOutcome::Delivered));
        assert!(reply_slot.take().is_some());
    }

    #[test]
    fn port_recv_publishes_departed_badge_into_buffer() {
        use memory::memory_mapper::MemoryMapper;

        let rt = StubRuntime::arc();
        let ep = Port::new();
        let root = root_capability(&ep);
        drop(badged_capability(&root, BADGE_A));

        let mapper = PageMapper::with_mapping(BASE_B, 1, &[], MemFlags::user_rw()).unwrap();
        let table = Arc::new(MutexCell::new(HandleTable::new()));
        let receiver = ThreadTransport::new(mapper.clone(), VirtualAddress::new(BASE_B), table);

        assert_eq!(
            port_recv(&ep, &receiver, &rt, Some(0), None).map(|_| ()),
            Err(IpcError::SenderGone)
        );

        let mut raw = [0u8; 8];
        let badge_offset = core::mem::offset_of!(syscall::IpcBuffer, badge);
        mapper
            .copy_user_in(VirtualAddress::new(BASE_B + badge_offset), &mut raw)
            .expect("read badge back");
        assert_eq!(u64::from_le_bytes(raw), BADGE_A);
    }

    fn transport_with_signal(
        base: usize,
        rights: Rights,
    ) -> (ThreadTransport, Arc<MutexCell<HandleTable>>) {
        use memory::memory_mapper::MemoryMapper;

        let mapper = PageMapper::with_mapping(base, 1, &[], MemFlags::user_rw()).unwrap();
        let table = Arc::new(MutexCell::new(HandleTable::new()));

        let id = table
            .with_lock(|tbl| {
                tbl.insert(Capability::new(
                    CapabilityTarget::Signal(crate::Signal::new()),
                    rights,
                ))
            })
            .unwrap();

        mapper
            .copy_user_out(VirtualAddress::new(base), &encode_tag(0, 1).to_le_bytes())
            .unwrap();
        mapper
            .copy_user_out(VirtualAddress::new(base + 8), &id.raw().get().to_le_bytes())
            .unwrap();

        let transport = ThreadTransport::new(mapper, VirtualAddress::new(base), table.clone());
        (transport, table)
    }

    #[test]
    fn a_failed_send_transfer_leaves_the_parked_receiver_waiting() {
        let rt = StubRuntime::arc();
        let ep = Port::new();
        let _receiver = receiver_capability(&ep);
        let RecvAction::Park {
            outcome: recv_outcome,
            ..
        } = ep.recv(&transport(BASE_B), &rt, None, None)
        else {
            panic!("recv must park");
        };
        let (sender, sender_table) = transport_with_signal(BASE_A, Rights::READ);

        let action = ep.send(&sender, &rt, None, None);

        assert!(matches!(action, SendAction::Failed(IpcError::AccessDenied)));
        assert_eq!(
            recv_outcome.get(),
            Some(RendezvousOutcome::TransferFailed(IpcError::ShouldWait))
        );
        assert_eq!(sender_table.with_lock(|t| t.live_count()), 1);
    }

    #[test]
    fn a_failed_call_transfer_leaves_the_parked_receiver_waiting() {
        let rt = StubRuntime::arc();
        let ep = Port::new();
        let _receiver = receiver_capability(&ep);
        let RecvAction::Park {
            outcome: recv_outcome,
            reply_slot,
            ..
        } = ep.recv(&transport(BASE_B), &rt, None, None)
        else {
            panic!("recv must park");
        };
        let (caller, caller_table) = transport_with_signal(BASE_A, Rights::READ);

        let action = ep.call(&caller, &rt, None, None);

        assert!(matches!(action, CallAction::Failed(IpcError::AccessDenied)));
        assert_eq!(
            recv_outcome.get(),
            Some(RendezvousOutcome::TransferFailed(IpcError::ShouldWait))
        );
        assert!(reply_slot.take().is_none());
        assert_eq!(caller_table.with_lock(|t| t.live_count()), 1);
    }

    #[test]
    fn a_failed_transfer_of_a_queued_sender_is_should_wait_for_the_receiver() {
        let rt = StubRuntime::arc();
        let ep = Port::new();
        let _receiver = receiver_capability(&ep);
        let (sender, sender_table) = transport_with_signal(BASE_A, Rights::READ);
        let SendAction::Park {
            outcome: send_outcome,
            ..
        } = ep.send(&sender, &rt, None, None)
        else {
            panic!("send must park");
        };

        let action = ep.recv(&transport(BASE_B), &rt, None, None);

        assert!(matches!(action, RecvAction::Failed(IpcError::ShouldWait)));
        assert_eq!(
            send_outcome.get(),
            Some(RendezvousOutcome::TransferFailed(IpcError::AccessDenied))
        );
        assert_eq!(sender_table.with_lock(|t| t.live_count()), 1);
        assert!(ep.queue_is_empty());
    }

    #[test]
    fn port_recv_past_its_deadline_without_a_sender_is_timeout() {
        let rt = DeadlineRuntime::arc(1_000);
        let runtime: Arc<dyn KernelRuntime> = rt.clone();
        let ep = Port::new();
        let _receiver = receiver_capability(&ep);

        assert_eq!(
            port_recv(&ep, &transport(BASE_B), &runtime, Some(500), None).map(|_| ()),
            Err(IpcError::Timeout)
        );
        assert!(rt.parks().is_empty());
        assert!(ep.queue_is_empty());
    }

    #[test]
    fn a_reply_to_a_caller_with_a_full_table_fails_for_both_sides() {
        let rt = StubRuntime::arc();
        let ep = Port::new();
        let _receiver = receiver_capability(&ep);
        let caller = ThreadTransport::new(
            PageMapper::with_mapping(BASE_A, 1, &[], MemFlags::user_rw()).unwrap(),
            VirtualAddress::new(BASE_A),
            Arc::new(MutexCell::new(HandleTable::with_capacity(0))),
        );
        let CallAction::Park {
            outcome: caller_outcome,
            ..
        } = ep.call(&caller, &rt, None, None)
        else {
            panic!("call must park");
        };
        let RecvAction::Done { reply: Some(reply) } = ep.recv(&transport(BASE_B), &rt, None, None)
        else {
            panic!("recv must return a reply for call");
        };
        let (server, server_table) = transport_with_signal(BASE_B, Rights::READ | Rights::TRANSFER);

        assert_eq!(reply.reply(&server), Err(IpcError::OutOfHandles));
        assert_eq!(
            caller_outcome.get(),
            Some(RendezvousOutcome::TransferFailed(IpcError::OutOfHandles))
        );
        assert_eq!(server_table.with_lock(|t| t.live_count()), 1);
    }

    fn observe_readable(port: &Port) -> Arc<MockWaker> {
        let observer = MockWaker::new();
        Waitable::register_waiter(port, READABLE, observer.clone());
        observer
    }

    #[test]
    fn readable_follows_queued_senders_and_unread_departures() {
        let rt = StubRuntime::arc();
        let ep = Port::new();
        let root = root_capability(&ep);
        assert_eq!(ep.peek(), 0);

        let RecvAction::Park { waker, .. } = ep.recv(&transport(BASE_B), &rt, None, None) else {
            panic!("recv must park");
        };
        assert_eq!(ep.peek(), 0);
        assert!(ep.remove_waiter(&waker));

        assert!(matches!(
            ep.send(&transport(BASE_A), &rt, None, None),
            SendAction::Park { .. }
        ));
        assert_eq!(ep.peek(), READABLE);
        assert!(matches!(
            ep.recv(&transport(BASE_B), &rt, None, None),
            RecvAction::Done { reply: None }
        ));
        assert_eq!(ep.peek(), 0);

        drop(badged_capability(&root, BADGE_A));
        assert_eq!(ep.peek(), READABLE);
        assert!(matches!(
            ep.recv(&transport(BASE_B), &rt, None, None),
            RecvAction::SenderGone { badge: BADGE_A }
        ));
        assert_eq!(ep.peek(), 0);
    }

    #[test]
    fn raising_readable_wakes_its_observers() {
        let rt = StubRuntime::arc();
        let ep = Port::new();
        let root = root_capability(&ep);

        let observer = observe_readable(&ep);
        assert!(!observer.was_woken());
        assert!(matches!(
            ep.send(&transport(BASE_A), &rt, None, None),
            SendAction::Park { .. }
        ));
        assert!(observer.was_woken());
        assert_eq!(observer.observed(), READABLE);

        assert!(matches!(
            ep.recv(&transport(BASE_B), &rt, None, None),
            RecvAction::Done { reply: None }
        ));
        let observer = observe_readable(&ep);
        drop(badged_capability(&root, BADGE_A));
        assert!(observer.was_woken());
        assert_eq!(observer.observed(), READABLE);
    }

    #[test]
    fn an_observer_of_a_raised_readable_is_woken_at_registration() {
        let rt = StubRuntime::arc();
        let ep = Port::new();
        let _receiver = receiver_capability(&ep);
        assert!(matches!(
            ep.send(&transport(BASE_A), &rt, None, None),
            SendAction::Park { .. }
        ));

        let observer = observe_readable(&ep);

        assert!(observer.was_woken());
        let observer: Arc<dyn Waker> = observer;
        assert!(!Waitable::remove_waiter(&*ep, &observer));
    }

    #[test]
    fn a_removed_readable_observer_stays_asleep() {
        let rt = StubRuntime::arc();
        let ep = Port::new();
        let _receiver = receiver_capability(&ep);
        let observer = observe_readable(&ep);
        let registered: Arc<dyn Waker> = observer.clone();

        assert!(Waitable::remove_waiter(&*ep, &registered));
        assert!(matches!(
            ep.send(&transport(BASE_A), &rt, None, None),
            SendAction::Park { .. }
        ));

        assert!(!observer.was_woken());
        assert!(!Waitable::remove_waiter(&*ep, &registered));
    }

    #[test]
    fn polling_send_and_call_leave_readable_observers_asleep() {
        let rt = DeadlineRuntime::arc(1_000);
        let runtime: Arc<dyn KernelRuntime> = rt.clone();
        let ep = Port::new();
        let _receiver = receiver_capability(&ep);

        let send_observer = observe_readable(&ep);
        assert_eq!(
            port_send(&ep, &transport(BASE_A), &runtime, Some(0), None),
            Err(IpcError::Timeout)
        );
        let call_observer = observe_readable(&ep);
        assert_eq!(
            port_call(&ep, &transport(BASE_A), &runtime, Some(0), None),
            Err(IpcError::Timeout)
        );

        assert!(!send_observer.was_woken());
        assert!(!call_observer.was_woken());
        assert!(rt.parks().is_empty());
    }

    #[test]
    fn race_sender_departure_and_observer_registration_keep_readable_observed() {
        use std::{
            sync::{Arc as StdArc, Barrier},
            thread,
        };

        for _ in 0..128 {
            let ep = Port::new();
            let _receiver = receiver_capability(&ep);
            let observer = MockWaker::new();
            let barrier = StdArc::new(Barrier::new(4));

            let (staying_port, staying_barrier) = (ep.clone(), barrier.clone());
            let staying = thread::spawn(move || {
                let rt = StubRuntime::arc();
                let sender = transport(BASE_A);
                staying_barrier.wait();
                let action = staying_port.send(&sender, &rt, None, None);
                assert!(matches!(action, SendAction::Park { .. }));
            });

            let (leaving_port, leaving_barrier) = (ep.clone(), barrier.clone());
            let leaving = thread::spawn(move || {
                let rt = StubRuntime::arc();
                let sender = transport(BASE_B);
                leaving_barrier.wait();
                let SendAction::Park { waker, .. } = leaving_port.send(&sender, &rt, None, None)
                else {
                    panic!("send must park");
                };
                assert!(leaving_port.remove_waiter(&waker));
            });

            let (observed_port, observing_barrier) = (ep.clone(), barrier.clone());
            let registered: Arc<dyn Waker> = observer.clone();
            let observing = thread::spawn(move || {
                observing_barrier.wait();
                Waitable::register_waiter(&*observed_port, READABLE, registered);
            });

            barrier.wait();
            staying.join().expect("staying sender joins");
            leaving.join().expect("leaving sender joins");
            observing.join().expect("observer joins");

            assert_eq!(ep.peek(), READABLE);
            assert!(observer.was_woken());
        }
    }

    fn pending_object(sender: &ThreadTransport, id: crate::HandleId) -> Arc<crate::Pending> {
        sender
            .handle_table
            .with_lock(|table| table.get_object::<crate::Pending>(id, Rights::READ))
            .unwrap()
    }

    fn take_pending(sender: &ThreadTransport, id: crate::HandleId) -> Result<(), IpcError> {
        let result = pending_object(sender, id).take(sender);
        if result != Err(IpcError::ShouldWait) {
            sender
                .handle_table
                .with_lock(|table| table.remove(id))
                .unwrap()
                .release();
        }
        result
    }

    #[test]
    fn async_send_delivers_to_a_waiting_receiver_and_signals() {
        let port = Port::new();
        let _receiver = receiver_capability(&port);
        let rt = StubRuntime::arc();
        let RecvAction::Park { waker, outcome, .. } =
            port.recv(&transport(BASE_B), &rt, None, None)
        else {
            panic!("receiver must park")
        };
        let sender = transport(BASE_A);
        let id = port.send_async(&sender, None).unwrap();
        assert_eq!(outcome.get(), Some(RendezvousOutcome::Delivered));
        assert_eq!(waker.resolve(), crate::wait::ParkResolution::Signaled);
        assert_eq!(pending_object(&sender, id).peek(), syscall::SIGNALED);
        assert_eq!(take_pending(&sender, id), Ok(()));
    }

    #[test]
    fn async_call_queues_without_a_thread_and_returns_a_reply_capability_once() {
        let port = Port::new();
        let _receiver = receiver_capability(&port);
        let caller = transport(BASE_A);
        let id = port.call_async(&caller, None).unwrap();
        assert_eq!(port.peek(), READABLE);
        assert_eq!(take_pending(&caller, id), Err(IpcError::ShouldWait));
        let server = transport(BASE_B);
        let RecvAction::Done { reply: Some(reply) } =
            port.recv(&server, &StubRuntime::arc(), Some(0), None)
        else {
            panic!("call must match")
        };
        assert_eq!(port.peek(), 0);
        let signal_id = server
            .handle_table
            .with_lock(|table| {
                table.insert(Capability::new_with_default_rights(crate::Signal::new()))
            })
            .unwrap();
        crate::ipc_buffer_xfer::write_caps(&server, &[signal_id]).unwrap();
        crate::ipc_buffer_xfer::write_tag(&server, encode_tag(0, 1)).unwrap();
        reply.reply(&server).unwrap();
        assert_eq!(take_pending(&caller, id), Ok(()));
        assert!(matches!(
            caller
                .handle_table
                .with_lock(|table| table.get_object::<crate::Pending>(id, Rights::READ)),
            Err(IpcError::BadHandle)
        ));
        let raw = crate::ipc_buffer_xfer::read_caps(&caller, 1).unwrap()[0];
        let received = crate::HandleId::from_raw(core::num::NonZeroU32::new(raw).unwrap());
        caller
            .handle_table
            .with_lock(|table| table.remove(received))
            .unwrap()
            .release();
    }

    #[test]
    fn async_send_reserves_return_slots_against_a_full_table() {
        let port = Port::new();
        let receiver = receiver_capability(&port);
        let (sender, table) = transport_with_signal(BASE_A, Rights::READ | Rights::TRANSFER);
        let second = table
            .with_lock(|table| {
                table.insert(Capability::new_with_default_rights(crate::Signal::new()))
            })
            .unwrap();
        let raw = crate::ipc_buffer_xfer::read_caps(&sender, 1).unwrap()[0];
        let first = crate::HandleId::from_raw(core::num::NonZeroU32::new(raw).unwrap());
        crate::ipc_buffer_xfer::write_caps(&sender, &[first, second]).unwrap();
        crate::ipc_buffer_xfer::write_tag(&sender, encode_tag(0, 2)).unwrap();
        let id = port.send_async(&sender, None).unwrap();
        assert!(matches!(
            table.with_lock(|table| table.remove(first)),
            Err(IpcError::BadHandle)
        ));
        while table
            .with_lock(|table| {
                table.insert(Capability::new_with_default_rights(crate::Signal::new()))
            })
            .is_ok()
        {}
        drop(receiver);
        assert_eq!(take_pending(&sender, id), Err(IpcError::PeerClosed));
        let restored = crate::ipc_buffer_xfer::read_caps(&sender, 2).unwrap();
        for raw in restored {
            let id = crate::HandleId::from_raw(core::num::NonZeroU32::new(raw).unwrap());
            table
                .with_lock(|table| table.get_object::<crate::Signal>(id, Rights::READ))
                .unwrap();
        }
        table.with_lock(HandleTable::drain).release();
    }

    #[test]
    fn async_cancellation_removes_queue_and_rejects_a_late_reply() {
        let port = Port::new();
        let _receiver = receiver_capability(&port);
        let caller = transport(BASE_A);
        let id = port.call_async(&caller, None).unwrap();
        caller
            .handle_table
            .with_lock(|table| table.remove(id))
            .unwrap()
            .release();
        assert_eq!(port.peek(), 0);
        assert!(matches!(
            port.recv(&transport(BASE_B), &StubRuntime::arc(), Some(0), None),
            RecvAction::Failed(IpcError::Timeout)
        ));
        let id = port.call_async(&caller, None).unwrap();
        let server = transport(BASE_B);
        let RecvAction::Done { reply: Some(reply) } =
            port.recv(&server, &StubRuntime::arc(), Some(0), None)
        else {
            panic!("call must match")
        };
        caller
            .handle_table
            .with_lock(|table| table.remove(id))
            .unwrap()
            .release();
        let (server_caps, table) = transport_with_signal(BASE_B, Rights::READ | Rights::TRANSFER);
        assert_eq!(reply.reply(&server_caps), Err(IpcError::PeerClosed));
        assert_eq!(table.with_lock(|table| table.live_count()), 1);
    }

    #[test]
    fn async_rejected_staging_keeps_every_capability() {
        let port = Port::new();
        let _receiver = receiver_capability(&port);
        let (sender, table) = transport_with_signal(BASE_A, Rights::READ);
        assert_eq!(port.send_async(&sender, None), Err(IpcError::AccessDenied));
        assert_eq!(table.with_lock(|table| table.live_count()), 1);
        assert_eq!(port.peek(), 0);
        let empty = Port::new();
        assert_eq!(empty.call_async(&sender, None), Err(IpcError::PeerClosed));
        assert_eq!(table.with_lock(|table| table.live_count()), 1);
    }

    #[test]
    fn async_closing_an_unclaimed_reply_releases_its_capabilities() {
        let port = Port::new();
        let _receiver = receiver_capability(&port);
        let caller = transport(BASE_A);
        let id = port.call_async(&caller, None).unwrap();
        let server = transport(BASE_B);
        let RecvAction::Done { reply: Some(reply) } =
            port.recv(&server, &StubRuntime::arc(), Some(0), None)
        else {
            panic!("call must match")
        };
        let watched = Port::new();
        let root = Capability::new(
            CapabilityTarget::Port(watched.clone()),
            Rights::READ | Rights::WRITE | Rights::DUPLICATE | Rights::TRANSFER,
        );
        let cap = root
            .duplicate(Rights::WRITE | Rights::TRANSFER, BADGE_A)
            .unwrap();
        let handle = server
            .handle_table
            .with_lock(|table| table.insert(cap))
            .unwrap();
        crate::ipc_buffer_xfer::write_caps(&server, &[handle]).unwrap();
        crate::ipc_buffer_xfer::write_tag(&server, encode_tag(0, 1)).unwrap();
        reply.reply(&server).unwrap();
        caller
            .handle_table
            .with_lock(|table| table.remove(id))
            .unwrap()
            .release();
        assert!(matches!(
            watched.recv(&server, &StubRuntime::arc(), Some(0), None),
            RecvAction::SenderGone { badge: BADGE_A }
        ));
    }

    #[test]
    fn async_server_closing_reply_signals_peer_closed() {
        let port = Port::new();
        let _receiver = receiver_capability(&port);
        let caller = transport(BASE_A);
        let id = port.call_async(&caller, None).unwrap();
        let RecvAction::Done { reply } =
            port.recv(&transport(BASE_B), &StubRuntime::arc(), Some(0), None)
        else {
            panic!("call must match")
        };
        drop(reply);
        assert_eq!(pending_object(&caller, id).peek(), syscall::SIGNALED);
        assert_eq!(take_pending(&caller, id), Err(IpcError::PeerClosed));
    }

    #[test]
    fn race_async_delivery_and_cancel_share_one_resource_owner() {
        for _ in 0..64 {
            let port = Port::new();
            let _receiver = receiver_capability(&port);
            let (sender, table) = transport_with_signal(BASE_A, Rights::READ | Rights::TRANSFER);
            let raw = crate::ipc_buffer_xfer::read_caps(&sender, 1).unwrap()[0];
            let cap_id = crate::HandleId::from_raw(core::num::NonZeroU32::new(raw).unwrap());
            let signal = table
                .with_lock(|table| table.get_object::<crate::Signal>(cap_id, Rights::READ))
                .unwrap();
            let lifetime = Arc::downgrade(&signal);
            drop(signal);
            let id = port.send_async(&sender, None).unwrap();
            let barrier = Arc::new(std::sync::Barrier::new(2));
            let receiving = barrier.clone();
            let other = port.clone();
            let server = transport(BASE_B);
            let received = server.handle_table.clone();
            let receive = std::thread::spawn(move || {
                receiving.wait();
                other.recv(&server, &StubRuntime::arc(), Some(0), None)
            });
            barrier.wait();
            table.with_lock(|table| table.remove(id)).unwrap().release();
            let _ = receive.join().unwrap();
            assert_eq!(port.peek(), 0);
            assert_eq!(
                lifetime.strong_count(),
                received.with_lock(|table| table.live_count())
            );
            received.with_lock(HandleTable::drain).release();
            assert!(lifetime.upgrade().is_none());
            assert_eq!(table.with_lock(|table| table.live_count()), 0);
        }
    }

    #[test]
    fn async_receiver_exhaustion_returns_the_staged_capability() {
        let port = Port::new();
        let _receiver = receiver_capability(&port);
        let (sender, _) = transport_with_signal(BASE_A, Rights::READ | Rights::TRANSFER);
        let id = port.send_async(&sender, None).unwrap();
        let mut server = transport(BASE_B);
        server.handle_table = Arc::new(MutexCell::new(HandleTable::with_capacity(0)));
        assert!(matches!(
            port.recv(&server, &StubRuntime::arc(), Some(0), None),
            RecvAction::Failed(IpcError::ShouldWait)
        ));
        assert_eq!(take_pending(&sender, id), Err(IpcError::OutOfHandles));
        let raw = crate::ipc_buffer_xfer::read_caps(&sender, 1).unwrap()[0];
        let returned = crate::HandleId::from_raw(core::num::NonZeroU32::new(raw).unwrap());
        sender
            .handle_table
            .with_lock(|table| table.get_object::<crate::Signal>(returned, Rights::READ))
            .unwrap();
    }

    #[test]
    fn async_wait_snapshot_does_not_delay_cancellation_on_handle_close() {
        let port = Port::new();
        let _receiver = receiver_capability(&port);
        let caller = transport(BASE_A);
        let id = port.call_async(&caller, None).unwrap();
        let source = caller
            .handle_table
            .with_lock(|table| table.clone_target(id, Rights::READ))
            .unwrap()
            .as_waitable()
            .unwrap();
        caller
            .handle_table
            .with_lock(|table| table.remove(id))
            .unwrap()
            .release();
        assert_eq!(port.peek(), 0);
        drop(source);
    }
    #[test]
    fn async_discarded_caps_revoke_root_and_descendant_hooks() {
        use core::sync::atomic::{AtomicBool, Ordering};

        use crate::rev_node::{RevNode, RevocationHook};

        struct Hook(AtomicBool);
        impl RevocationHook for Hook {
            fn revoke(&self) {
                self.0.store(true, Ordering::Release);
            }
        }

        for (send, consume) in [(false, false), (true, false), (false, true), (true, true)] {
            let port = Port::new();
            let receiver = receiver_capability(&port);
            let sender = transport(BASE_A);
            let cap = Capability::new_with_default_rights(crate::Signal::new());
            let child = RevNode::new_child(cap.node()).unwrap();
            let root_hook: Arc<Hook> = Arc::new(Hook(AtomicBool::new(false)));
            let child_hook: Arc<Hook> = Arc::new(Hook(AtomicBool::new(false)));
            let root_dyn: Arc<dyn RevocationHook> = root_hook.clone();
            let child_dyn: Arc<dyn RevocationHook> = child_hook.clone();
            cap.node().register_hook(Arc::downgrade(&root_dyn)).unwrap();
            child.register_hook(Arc::downgrade(&child_dyn)).unwrap();
            let handle = sender
                .handle_table
                .with_lock(|table| table.insert(cap))
                .unwrap();
            crate::ipc_buffer_xfer::write_caps(&sender, &[handle]).unwrap();
            crate::ipc_buffer_xfer::write_tag(&sender, encode_tag(0, 1)).unwrap();
            let pending = if send {
                port.send_async(&sender, None)
            } else {
                port.call_async(&sender, None)
            }
            .unwrap();
            assert!(!root_hook.0.load(Ordering::Acquire));
            if consume {
                drop(receiver);
                assert_eq!(take_pending(&sender, pending), Err(IpcError::PeerClosed));
            } else {
                sender
                    .handle_table
                    .with_lock(|table| table.remove(pending))
                    .unwrap()
                    .release();
            }
            let discarded = !(send && consume);
            assert_eq!(root_hook.0.load(Ordering::Acquire), discarded);
            assert_eq!(child_hook.0.load(Ordering::Acquire), discarded);
            sender.handle_table.with_lock(HandleTable::drain).release();
        }
    }
}
