//! Состояние сигналов процесса и потоков: общие действия и набор процесса, доставка и выбор
//! получателя.

use alloc::sync::Arc;
use core::sync::atomic::{AtomicU64, Ordering::SeqCst};

use ::linux_process::{
    Action, AltStack, DefaultAction, Disposition, InfoDetail, MaskHow, SA_NODEFER, SA_ONSTACK,
    SA_RESETHAND, SI_TKILL, SI_USER, Signal, SignalInfo, SignalSet,
};
use runtime::process_exit;
use spin::Mutex;

use crate::{
    arch,
    threads::{self, GuestThread},
};

const SIGNAL_COUNT: usize = 64;

static PROCESS: Mutex<ProcessSignals> = Mutex::new(ProcessSignals::new());
static PROCESS_PENDING: AtomicU64 = AtomicU64::new(0);

struct ProcessSignals {
    actions: [Action; SIGNAL_COUNT],
    pending: SignalSet,
}

#[derive(Clone, Copy)]
pub(crate) struct HandlerSetup {
    pub(crate) info: SignalInfo,
    pub(crate) handler: u64,
    pub(crate) restorer: u64,
    pub(crate) frame_sp: u64,
    pub(crate) prior_mask: SignalSet,
    pub(crate) stack: AltStack,
}

#[derive(Clone, Copy)]
pub(crate) enum Outcome {
    Terminate(Signal),
    FrameOverflow,
    Handle(HandlerSetup),
}

impl ProcessSignals {
    const fn new() -> Self {
        Self {
            actions: [Action {
                disposition: Disposition::Default,
                flags: 0,
                restorer: 0,
                mask: SignalSet::EMPTY,
            }; SIGNAL_COUNT],
            pending: SignalSet::EMPTY,
        }
    }

    fn action(&self, signal: Signal) -> Action {
        self.actions
            .get(signal.index())
            .copied()
            .unwrap_or_default()
    }

    fn set_action(&mut self, signal: Signal, action: Action) -> Action {
        let Some(slot) = self.actions.get_mut(signal.index()) else {
            return Action::default();
        };
        let previous = *slot;
        *slot = action;
        if action.disposition == Disposition::Ignore {
            self.pending.remove(signal);
            self.publish_pending();
        }

        previous
    }

    fn effective(&self, signal: Signal) -> Disposition {
        if signal.is_unblockable() {
            Disposition::Default
        } else {
            self.action(signal).disposition
        }
    }

    fn first_deliverable(&self, thread: &GuestThread) -> Option<(Signal, Disposition)> {
        let mut set = self
            .pending
            .union(thread.signals.pending())
            .without(thread.signals.mask());
        while let Some(signal) = set.lowest() {
            set.remove(signal);
            let disposition = self.effective(signal);
            if !discard_immediately(signal, disposition, false) {
                return Some((signal, disposition));
            }
        }

        None
    }

    fn publish_pending(&self) {
        PROCESS_PENDING.store(self.pending.bits(), SeqCst);
    }

    fn take_deliverable(&mut self, thread: &GuestThread, pid: i32) -> Option<SignalInfo> {
        let combined = self
            .pending
            .union(thread.signals.pending())
            .without(thread.signals.mask());
        let signal = combined.lowest()?;
        let code = if thread.signals.remove_pending(signal) {
            SI_TKILL
        } else {
            SI_USER
        };
        self.pending.remove(signal);
        self.publish_pending();

        Some(SignalInfo {
            signal,
            code,
            detail: InfoDetail::Sender { pid },
        })
    }

    fn prepare_handler(
        &mut self,
        thread: &GuestThread,
        info: SignalInfo,
        action: Action,
        current_sp: u64,
    ) -> Outcome {
        if action.flags & SA_RESETHAND != 0
            && let Some(slot) = self.actions.get_mut(info.signal.index())
        {
            slot.disposition = Disposition::Default;
        }
        let Disposition::Handler(handler) = action.disposition else {
            return Outcome::FrameOverflow;
        };

        let stack = threads::altstack();
        let top = if action.flags & SA_ONSTACK != 0 && !stack.contains(current_sp) {
            stack.top().unwrap_or(current_sp)
        } else {
            current_sp
        };
        let Some(frame_sp) = arch::signal_frame_sp(top) else {
            return Outcome::FrameOverflow;
        };

        let prior_mask = thread.signals.mask();
        let mut next_mask = prior_mask.union(action.mask);
        if action.flags & SA_NODEFER == 0 {
            next_mask.insert(info.signal);
        }
        thread.signals.set_mask(next_mask);

        Outcome::Handle(HandlerSetup {
            info,
            handler,
            restorer: action.restorer,
            frame_sp,
            prior_mask,
            stack,
        })
    }
}

pub(crate) fn get_action(signal: Signal) -> Action {
    PROCESS.lock().action(signal)
}

pub(crate) fn set_action(signal: Signal, action: Action) -> Action {
    let previous = PROCESS.lock().set_action(signal, action);
    if action.disposition == Disposition::Ignore && !signal.is_unblockable() {
        threads::with_threads(|table| {
            for thread in table.values() {
                let _ = thread.signals.remove_pending(signal);
            }
        });
    }

    previous
}

pub(crate) fn change_mask(how: Option<(MaskHow, SignalSet)>) -> SignalSet {
    let thread = threads::current();
    let previous = thread.signals.mask();
    if let Some((how, set)) = how {
        let updated = match how {
            MaskHow::Block => previous.union(set),
            MaskHow::Unblock => previous.without(set),
            MaskHow::Set => set,
        };
        thread.signals.set_mask(updated.blockable());
        on_mask_updated(&thread);
    }

    previous
}

pub(crate) fn pending_blocked() -> SignalSet {
    let thread = threads::current();
    let mask = thread.signals.mask();

    PROCESS
        .lock()
        .pending
        .union(thread.signals.pending())
        .without(SignalSet::from_bits(!mask.bits()))
}

pub(crate) fn get_altstack() -> AltStack {
    threads::altstack()
}

pub(crate) fn set_altstack(stack: AltStack) {
    threads::set_altstack(stack);
}

pub(crate) fn restore(mask: SignalSet, stack: Option<AltStack>, current_sp: u64) {
    let thread = threads::current();
    thread.signals.set_mask(mask);
    if let Some(stack) = stack
        && !threads::altstack().contains(current_sp)
    {
        threads::set_altstack(stack);
    }
    on_mask_updated(&thread);
}

pub(crate) fn send_to_thread(target: &GuestThread, signal: Signal) {
    let (disposition, blocked) = {
        let process = PROCESS.lock();
        let disposition = process.effective(signal);
        let blocked = target.signals.mask().contains(signal);
        if discard_immediately(signal, disposition, blocked) {
            return;
        }
        target.signals.insert_pending(signal);
        (disposition, blocked)
    };
    if !blocked {
        notify_recipient(target, threads::current().tid(), signal, disposition);
    }
}

pub(crate) fn send_to_process(signal: Signal) {
    let caller = threads::current();
    let (disposition, recipient) = {
        let mut process = PROCESS.lock();
        let disposition = process.effective(signal);
        if matches!(disposition, Disposition::Ignore) {
            return;
        }
        let recipient = select_recipient(&caller, signal);
        if recipient.is_some() && discard_immediately(signal, disposition, false) {
            return;
        }
        process.pending.insert(signal);
        process.publish_pending();
        (disposition, recipient)
    };
    if let Some(target) = recipient {
        notify_recipient(&target, caller.tid(), signal, disposition);
    }
}

pub(crate) fn retarget_process_pending() {
    wake_recipient_for(PROCESS.lock().pending, None);
}

pub(crate) fn has_unblocked(thread: &GuestThread) -> bool {
    PROCESS.lock().first_deliverable(thread).is_some()
}

pub(crate) fn next_pending(pid: i32, current_sp: u64) -> Option<Outcome> {
    // Точка доставки стоит после каждого вызова гостя, и вызов без доставляемых сигналов лок
    // не берёт. Сброс `notified` идёт до чтения наборов, поэтому сигнал, поставленный после
    // чтения, снова поднимет признак, и его увидит возврат в заглушку. Копию набора процесса
    // `ProcessSignals` обновляет под локом при каждом изменении.
    let idle = threads::with_current(|thread| {
        thread.notified.store(0, SeqCst);
        SignalSet::from_bits(PROCESS_PENDING.load(SeqCst))
            .union(thread.signals.pending())
            .without(thread.signals.mask())
            .lowest()
            .is_none()
    });
    if idle {
        return None;
    }

    let thread = threads::current();
    let mut process = PROCESS.lock();
    loop {
        let info = process.take_deliverable(&thread, pid)?;
        let action = process.action(info.signal);
        match process.effective(info.signal) {
            Disposition::Ignore => {}
            Disposition::Default => match info.signal.default_action() {
                DefaultAction::Discard => {}
                DefaultAction::Terminate => return Some(Outcome::Terminate(info.signal)),
            },
            Disposition::Handler(_) => {
                return Some(process.prepare_handler(&thread, info, action, current_sp));
            }
        }
    }
}

pub(crate) fn prepare_fault(info: SignalInfo, current_sp: u64) -> Outcome {
    let thread = threads::current();
    let mut process = PROCESS.lock();
    if thread.signals.mask().contains(info.signal) {
        return Outcome::Terminate(info.signal);
    }
    let action = process.action(info.signal);
    match process.effective(info.signal) {
        Disposition::Default | Disposition::Ignore => Outcome::Terminate(info.signal),
        Disposition::Handler(_) => process.prepare_handler(&thread, info, action, current_sp),
    }
}

fn notify_recipient(
    target: &GuestThread,
    caller_tid: i32,
    signal: Signal,
    disposition: Disposition,
) {
    if terminates(signal, disposition) {
        process_exit(u64::from(signal.exit_code()));
    }
    if target.tid() != caller_tid {
        target.wake();
    }
}

const fn terminates(signal: Signal, disposition: Disposition) -> bool {
    matches!(disposition, Disposition::Default)
        && matches!(signal.default_action(), DefaultAction::Terminate)
}

const fn discard_immediately(signal: Signal, disposition: Disposition, blocked: bool) -> bool {
    matches!(disposition, Disposition::Ignore)
        || (!blocked
            && matches!(disposition, Disposition::Default)
            && matches!(signal.default_action(), DefaultAction::Discard))
}

fn select_recipient(caller: &Arc<GuestThread>, signal: Signal) -> Option<Arc<GuestThread>> {
    if !caller.signals.mask().contains(signal) {
        return Some(Arc::clone(caller));
    }
    threads::with_threads(|table| {
        table
            .values()
            .find(|thread| !thread.signals.mask().contains(signal))
            .cloned()
    })
}

fn on_mask_updated(thread: &GuestThread) {
    let (fatal, blocked_process) = {
        let process = PROCESS.lock();
        let mask = thread.signals.mask();
        let mut set = process
            .pending
            .union(thread.signals.pending())
            .without(mask);
        let mut fatal = None;
        while let Some(signal) = set.lowest() {
            set.remove(signal);
            if terminates(signal, process.effective(signal)) {
                fatal = Some(signal);
                break;
            }
        }
        (
            fatal,
            process.pending.without(process.pending.without(mask)),
        )
    };
    if let Some(signal) = fatal {
        process_exit(u64::from(signal.exit_code()));
    }
    wake_recipient_for(blocked_process, Some(thread.tid()));
}

fn wake_recipient_for(mut signals: SignalSet, skip_tid: Option<i32>) {
    while let Some(signal) = signals.lowest() {
        signals.remove(signal);
        let recipient = threads::with_threads(|table| {
            table
                .values()
                .find(|candidate| {
                    skip_tid != Some(candidate.tid()) && !candidate.signals.mask().contains(signal)
                })
                .cloned()
        });
        if let Some(other) = recipient {
            other.wake();
        }
    }
}
