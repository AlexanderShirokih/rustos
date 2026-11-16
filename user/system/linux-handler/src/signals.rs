//! Состояние сигналов процесса и потока: действия, маски, ожидающие наборы и альтернативный
//! стек.

use ::linux_process::{
    Action, AltStack, DefaultAction, Disposition, InfoDetail, MaskHow, SA_NODEFER, SA_ONSTACK,
    SA_RESETHAND, SI_TKILL, SI_USER, Signal, SignalInfo, SignalSet,
};
use spin::Mutex;

use crate::arch;

const SIGNAL_COUNT: usize = 64;

static STATE: Mutex<State> = Mutex::new(State::new());

struct State {
    process: Process,
    thread: Thread,
}

struct Process {
    actions: [Action; SIGNAL_COUNT],
    pending: SignalSet,
}

struct Thread {
    mask: SignalSet,
    pending: SignalSet,
    stack: AltStack,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Target {
    Process,
    Thread,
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

impl State {
    const fn new() -> Self {
        Self {
            process: Process {
                actions: [Action {
                    disposition: Disposition::Default,
                    flags: 0,
                    restorer: 0,
                    mask: SignalSet::EMPTY,
                }; SIGNAL_COUNT],
                pending: SignalSet::EMPTY,
            },
            thread: Thread {
                mask: SignalSet::EMPTY,
                pending: SignalSet::EMPTY,
                stack: AltStack::DISABLED,
            },
        }
    }

    fn action(&self, signal: Signal) -> Action {
        self.process
            .actions
            .get(signal.index())
            .copied()
            .unwrap_or_default()
    }

    fn set_action(&mut self, signal: Signal, action: Action) -> Action {
        let Some(slot) = self.process.actions.get_mut(signal.index()) else {
            return Action::default();
        };
        let previous = *slot;
        *slot = action;
        if action.disposition == Disposition::Ignore {
            self.process.pending.remove(signal);
            self.thread.pending.remove(signal);
        }

        previous
    }

    fn take_deliverable(&mut self, pid: i32) -> Option<SignalInfo> {
        let combined = self
            .process
            .pending
            .union(self.thread.pending)
            .without(self.thread.mask);
        let signal = combined.lowest()?;
        let code = if self.thread.pending.contains(signal) {
            self.thread.pending.remove(signal);
            self.process.pending.remove(signal);
            SI_TKILL
        } else {
            self.process.pending.remove(signal);
            SI_USER
        };

        Some(SignalInfo {
            signal,
            code,
            detail: InfoDetail::Sender { pid },
        })
    }

    fn prepare_handler(&mut self, info: SignalInfo, action: Action, current_sp: u64) -> Outcome {
        if action.flags & SA_RESETHAND != 0
            && let Some(slot) = self.process.actions.get_mut(info.signal.index())
        {
            slot.disposition = Disposition::Default;
        }
        let Disposition::Handler(handler) = action.disposition else {
            return Outcome::FrameOverflow;
        };

        let stack = self.thread.stack;
        let top = if action.flags & SA_ONSTACK != 0 && !stack.contains(current_sp) {
            stack.top().unwrap_or(current_sp)
        } else {
            current_sp
        };
        let Some(frame_sp) = arch::signal_frame_sp(top) else {
            return Outcome::FrameOverflow;
        };

        let prior_mask = self.thread.mask;
        let mut next_mask = prior_mask.union(action.mask);
        if action.flags & SA_NODEFER == 0 {
            next_mask.insert(info.signal);
        }
        self.thread.mask = next_mask.blockable();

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
    STATE.lock().action(signal)
}

pub(crate) fn set_action(signal: Signal, action: Action) -> Action {
    STATE.lock().set_action(signal, action)
}

pub(crate) fn change_mask(how: Option<(MaskHow, SignalSet)>) -> SignalSet {
    let mut state = STATE.lock();
    let previous = state.thread.mask;
    if let Some((how, set)) = how {
        let updated = match how {
            MaskHow::Block => previous.union(set),
            MaskHow::Unblock => previous.without(set),
            MaskHow::Set => set,
        };
        state.thread.mask = updated.blockable();
    }

    previous
}

pub(crate) fn pending_blocked() -> SignalSet {
    let state = STATE.lock();
    state
        .process
        .pending
        .union(state.thread.pending)
        .without(SignalSet::from_bits(!state.thread.mask.bits()))
}

pub(crate) fn get_altstack() -> AltStack {
    STATE.lock().thread.stack
}

pub(crate) fn set_altstack(stack: AltStack) {
    STATE.lock().thread.stack = stack;
}

pub(crate) fn restore(mask: SignalSet, stack: Option<AltStack>, current_sp: u64) {
    let mut state = STATE.lock();
    state.thread.mask = mask.blockable();
    if let Some(stack) = stack
        && !state.thread.stack.contains(current_sp)
    {
        state.thread.stack = stack;
    }
}

pub(crate) fn enqueue(signal: Signal, target: Target) {
    let mut state = STATE.lock();
    if state.action(signal).disposition == Disposition::Ignore && !signal.is_unblockable() {
        return;
    }
    match target {
        Target::Process => state.process.pending.insert(signal),
        Target::Thread => state.thread.pending.insert(signal),
    }
}

pub(crate) fn next_pending(pid: i32, current_sp: u64) -> Option<Outcome> {
    let mut state = STATE.lock();
    loop {
        let info = state.take_deliverable(pid)?;
        let action = state.action(info.signal);
        match action.disposition {
            Disposition::Ignore => {}
            Disposition::Default => match info.signal.default_action() {
                DefaultAction::Discard => {}
                DefaultAction::Terminate => return Some(Outcome::Terminate(info.signal)),
            },
            Disposition::Handler(_) => {
                return Some(state.prepare_handler(info, action, current_sp));
            }
        }
    }
}

pub(crate) fn prepare_fault(info: SignalInfo, current_sp: u64) -> Outcome {
    let mut state = STATE.lock();
    if state.thread.mask.contains(info.signal) {
        return Outcome::Terminate(info.signal);
    }
    let action = state.action(info.signal);
    match action.disposition {
        Disposition::Default | Disposition::Ignore => Outcome::Terminate(info.signal),
        Disposition::Handler(_) => state.prepare_handler(info, action, current_sp),
    }
}
