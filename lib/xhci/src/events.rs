//! Чтение кольца событий одной задачей и передача завершений ждущим по адресу TRB
//! (спецификация xHCI 1.2, раздел 4.9.4).

use alloc::{rc::Rc, vec::Vec};
use core::{
    cell::RefCell,
    future::poll_fn,
    task::{Poll, Waker},
};

use kernel_objects::IrqLine;
use runtime::{Timeout, log_fmt};
use syscall::{SIGNALED, WaitItem};

use crate::{
    controller::{CODE_SHORT_PACKET, CODE_SUCCESS, Completion, Failure},
    registers::{ERDP_BUSY, IMAN_ENABLE, IMAN_PENDING, Registers, USBSTS_EVENT_INTERRUPT},
    ring::{Event, EventRing, TYPE_COMMAND_COMPLETION, TYPE_TRANSFER_EVENT},
};

#[derive(Default)]
pub(crate) struct Waiters(RefCell<Vec<Rc<Waiter>>>);

struct Waiter {
    trbs: Vec<u64>,
    progress: RefCell<Progress>,
}

#[derive(Default)]
struct Progress {
    residual: u32,
    completion: Option<Completion>,
    waker: Option<Waker>,
}

pub(crate) struct Expected<'a> {
    waiters: &'a Waiters,
    waiter: Rc<Waiter>,
}

impl Waiters {
    pub(crate) fn expect(&self, trbs: Vec<u64>) -> Expected<'_> {
        let waiter = Rc::new(Waiter {
            trbs,
            progress: RefCell::default(),
        });
        self.0.borrow_mut().push(waiter.clone());

        Expected {
            waiters: self,
            waiter,
        }
    }

    fn deliver(&self, event: Event) {
        if !matches!(event.kind(), TYPE_TRANSFER_EVENT | TYPE_COMMAND_COMPLETION) {
            return;
        }

        let found = self
            .0
            .borrow()
            .iter()
            .find(|waiter| waiter.trbs.contains(&event.pointer))
            .cloned();
        let Some(waiter) = found else {
            return;
        };

        let code = event.code();
        let waker = {
            let mut progress = waiter.progress.borrow_mut();
            if code == CODE_SHORT_PACKET {
                progress.residual = event.residual();
            }

            let last = waiter.trbs.last() == Some(&event.pointer);
            if !last && matches!(code, CODE_SUCCESS | CODE_SHORT_PACKET) {
                return;
            }

            progress.completion = Some(Completion {
                code,
                residual: progress.residual,
                slot: event.slot(),
            });
            progress.waker.take()
        };
        self.forget(&waiter);
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    fn forget(&self, waiter: &Rc<Waiter>) {
        self.0
            .borrow_mut()
            .retain(|registered| !Rc::ptr_eq(registered, waiter));
    }
}

impl Expected<'_> {
    pub(crate) async fn wait(self, timeout: Option<Timeout>) -> Result<Completion, Failure> {
        let completion = poll_fn(|cx| {
            let mut progress = self.waiter.progress.borrow_mut();
            if let Some(completion) = progress.completion {
                return Poll::Ready(completion);
            }

            progress.waker = Some(cx.waker().clone());
            Poll::Pending
        });

        match timeout {
            Some(timeout) => executor::timeout(timeout, completion)
                .await
                .ok_or(Failure::Timeout),
            None => Ok(completion.await),
        }
    }
}

impl Drop for Expected<'_> {
    fn drop(&mut self) {
        self.waiters.forget(&self.waiter);
    }
}

pub(crate) async fn read(
    registers: Registers,
    line: IrqLine,
    mut events: EventRing,
    waiters: Rc<Waiters>,
) {
    drain(&registers, &mut events, &waiters);
    loop {
        let fired = executor::wait(WaitItem::new(line.as_raw(), SIGNALED)).await;
        if let Err(error) = fired {
            log_fmt(format_args!("event line failed: {error}"));
            return;
        }

        registers.set_interrupter(IMAN_PENDING | IMAN_ENABLE);
        registers.clear_status(USBSTS_EVENT_INTERRUPT);
        drain(&registers, &mut events, &waiters);
        if let Err(error) = line.ack() {
            log_fmt(format_args!("event line not acknowledged: {error}"));
            return;
        }
    }
}

fn drain(registers: &Registers, events: &mut EventRing, waiters: &Waiters) {
    while let Some(event) = events.next() {
        waiters.deliver(event);
    }

    registers.set_event_dequeue(events.dequeue_pointer() | ERDP_BUSY);
}
