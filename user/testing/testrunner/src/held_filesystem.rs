//! Том в памяти без окон хранилища, файлы которого сервер читает только через бекенд. Чтение
//! узла `/held` ждёт поиска `/release` в любой сессии тома либо истечения срока.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::vec::Vec;
use core::{
    cell::{Cell, RefCell},
    future::poll_fn,
    task::{Poll, Waker},
};

use component_startup::component_manifest;
use filesystem::NodeId;
use filesystem_abi::{Path, file_system};
use filesystem_server::serve_volumes;
use runtime::{Timeout, log_line};
use syscall::{Handle, kind};

mod probed_ram;

use probed_ram::{Probe, ProbedRam};

component_manifest! {
    exports: [file_system::Protocol => [{ fs = "held" }]],
}

const HELD_PATH: &str = "/held";
const RELEASE_PATH: &str = "/release";
const HELD_LINE: &str = "read held";
const HOLD_LIMIT: Timeout = Timeout::from_secs(5);

#[derive(Default)]
struct Held {
    node: Cell<Option<NodeId>>,
    released: Cell<bool>,
    waiters: RefCell<Vec<Waker>>,
}

impl Held {
    async fn wait_release(&self) {
        poll_fn(|cx| {
            if self.released.get() {
                return Poll::Ready(());
            }

            self.waiters.borrow_mut().push(cx.waker().clone());
            Poll::Pending
        })
        .await;
    }
}

impl Probe for Held {
    fn looked_up(&self, path: Path<'_>) {
        if path.as_str() != RELEASE_PATH {
            return;
        }

        self.released.set(true);
        for waker in self.waiters.take() {
            waker.wake();
        }
    }

    fn named(&self, path: Path<'_>, node: NodeId) {
        if path.as_str() == HELD_PATH {
            self.node.set(Some(node));
        }
    }

    fn windows(&self) -> bool {
        false
    }

    async fn reading(&self, node: NodeId) {
        if self.node.get() == Some(node) && !self.released.get() {
            log_line(HELD_LINE);
            let _ = executor::timeout(HOLD_LIMIT, self.wait_release()).await;
        }
    }
}

#[program_entry::component]
fn run(parent: Handle<kind::Port>) -> filesystem_server::Result<()> {
    let Err(error) = serve_volumes(parent, async |_| Ok(ProbedRam::new(Held::default())));
    Err(error)
}
