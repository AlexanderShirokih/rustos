//! Сервер персональности Linux запускает Linux-программы по пути и ждёт их кода выхода.
//!
//! Сервер читает файл программы, собирает регион с блоком запуска и программой и создаёт
//! процесс с обработчиком `linux-handler`, который получает регион сессией `LinuxProcess` под
//! значком, равным pid.
#![no_std]
#![no_main]

extern crate alloc;

mod server;

use alloc::{boxed::Box, rc::Rc};
use core::{fmt, task::Poll};

use bootstrap_abi::image;
use component_startup::{
    AsyncStartup, Import, Requirements as _, SessionPort, component_manifest, serve_calls,
    serve_component,
};
use executor::{Executor, PortChannel};
use filesystem_abi::namespace;
use filesystem_client::FileSystem;
use kernel_objects::{MemoryRegion, ReadOnlyMapping, Resource};
use linux_personality_abi::{linux, linux_process};
use rtc_abi::rtc;
use syscall::{Handle, kind};

use crate::server::{Handler, ROOT_SESSION_TIMEOUT, Server, root_session};

component_manifest! {
    struct PersonalityStartup {
        requirements: {
            namespace: session(namespace::Protocol),
            image: session(image::Protocol),
            rtc: session(rtc::Protocol),
        },
        exports: [linux::Protocol],
    }
}

#[derive(Debug)]
enum Stopped {
    Kernel(kernel_objects::Error),
    Startup(component_startup::StartupError),
    Image,
    Namespace,
    ClientsClosed,
    ProcessesClosed,
}

impl fmt::Display for Stopped {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Kernel(error) => error.fmt(formatter),
            Self::Startup(error) => error.fmt(formatter),
            Self::Image => formatter.write_str("linux-handler not found in the image"),
            Self::Namespace => formatter.write_str("namespace root session refused"),
            Self::ClientsClosed => formatter.write_str("client port closed"),
            Self::ProcessesClosed => formatter.write_str("process port closed"),
        }
    }
}

impl From<kernel_objects::Error> for Stopped {
    fn from(error: kernel_objects::Error) -> Self {
        Self::Kernel(error)
    }
}

impl From<component_startup::StartupError> for Stopped {
    fn from(error: component_startup::StartupError) -> Self {
        Self::Startup(error)
    }
}

async fn find_handler(image: &Import<image::Protocol>) -> Result<Handler, Stopped> {
    let image = PortChannel::client(image.open_async().await?);
    let region = image
        .region()
        .await
        .map(MemoryRegion::from)
        .map_err(|_| Stopped::Image)?;
    let mapping: &'static ReadOnlyMapping = Box::leak(Box::new(
        ReadOnlyMapping::new(region).map_err(|_| Stopped::Image)?,
    ));

    Handler::find(mapping).ok_or(Stopped::Image)
}

#[program_entry::component]
fn run(parent: Handle<kind::Port>) -> Result<(), Stopped> {
    let requirements = PersonalityStartup::from_parent(parent);
    let executor = Rc::new(Executor::new()?);
    let clients = Rc::new(SessionPort::create()?);
    let processes = Rc::new(SessionPort::create()?);

    executor.block_on(async {
        let handler = find_handler(&requirements.image).await?;
        let namespace = requirements
            .namespace
            .open_async()
            .await?
            .client()
            .with_wait(ROOT_SESSION_TIMEOUT);
        let files = FileSystem::new(root_session(&namespace).ok_or(Stopped::Namespace)?);
        let server = Rc::new(Server::new(
            handler,
            namespace,
            files,
            clients.clone(),
            processes.clone(),
            Resource::self_resource()?,
            requirements.rtc,
        ));

        let dispatch = server.clone();
        let opened = server.clone();
        let closed = server.clone();
        let clients = serve_component::<linux::Protocol, _>(
            &executor,
            AsyncStartup::new(PortChannel::new(parent)),
            clients,
            move |frame| linux::serve(&dispatch, frame),
            async move |_| opened.open_client(),
            move |badge| closed.client_gone(badge),
        );

        let dispatch = server.clone();
        let gone = server.clone();
        let processes = serve_calls(
            &executor,
            processes,
            move |frame| linux_process::serve(&dispatch, frame),
            move |badge| gone.process_gone(badge),
        );

        let mut clients = core::pin::pin!(clients);
        let mut processes = core::pin::pin!(processes);
        let stopped = core::future::poll_fn(|cx| {
            if clients.as_mut().poll(cx).is_ready() {
                return Poll::Ready(Stopped::ClientsClosed);
            }

            if processes.as_mut().poll(cx).is_ready() {
                return Poll::Ready(Stopped::ProcessesClosed);
            }

            Poll::Pending
        })
        .await;

        Err(stopped)
    })
}
