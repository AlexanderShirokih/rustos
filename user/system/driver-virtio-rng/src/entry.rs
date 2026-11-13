//! Обслуживание источника энтропии задачами одного executor. Первая заявка подключает
//! устройство, сессии читают его по очереди.

use alloc::rc::Rc;
use core::{cell::RefCell, fmt};

use component_startup::{
    AsyncStartup, Requirements as _, SessionError, SessionPort, StartupError, component_manifest,
    serve_component,
};
use entropy_source_abi::{Sample, entropy_source};
use executor::{Executor, Mutex, PortChannel};
use runtime::{FAILED_EXIT_CODE, Timeout, exit, log_fmt};
use syscall::{Handle, kind};
use virtio_mmio_abi::virtio_mmio;

use crate::device::Device;

const BUS_CALL_TIMEOUT: Timeout = Timeout::from_secs(2);

component_manifest! {
    struct VirtioRngStartup {
        requirements: { virtio: session(virtio_mmio::Protocol) },
        features: ["virtio,mmio"],
        exports: [entropy_source::Protocol],
    }
}

#[derive(Debug)]
enum Stopped {
    Startup(StartupError),
    Kernel(kernel_objects::Error),
    ServicePortClosed,
}

struct Source {
    device: Mutex<Device>,
}

impl fmt::Display for Stopped {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Startup(error) => error.fmt(formatter),
            Self::Kernel(error) => error.fmt(formatter),
            Self::ServicePortClosed => formatter.write_str("service port closed"),
        }
    }
}

impl<F: ipc::ReceivedResources> entropy_source::Service<F> for Source {
    async fn read(&self, _frame: &F) -> Sample {
        let mut device = self.device.lock().await;
        match device.read().await {
            Ok(sample) => sample,
            // Контракт не допускает ответа без байтов устройства, поэтому отказ завершает
            // драйвер и закрывает сессии клиентов.
            Err(failure) => {
                log_fmt(format_args!("entropy read failed: {failure:?}"));
                exit(FAILED_EXIT_CODE)
            }
        }
    }
}

#[program_entry::component]
fn run(parent: Handle<kind::Port>) -> Result<(), Stopped> {
    let requirements = VirtioRngStartup::from_parent(parent);
    let bus = requirements.virtio.open().map_err(Stopped::Startup)?;
    let bus = PortChannel::client(bus).with_wait(BUS_CALL_TIMEOUT);

    let executor = Rc::new(Executor::new().map_err(Stopped::Kernel)?);
    let sessions = Rc::new(SessionPort::create().map_err(Stopped::Kernel)?);
    let source = Rc::new(RefCell::new(None::<Rc<Source>>));

    let export = sessions.clone();
    let bound = source.clone();

    let served = serve_component::<entropy_source::Protocol, _>(
        &executor,
        AsyncStartup::new(PortChannel::new(parent)),
        sessions,
        move |frame| {
            let source = source.borrow().clone();
            let source = source.ok_or(ipc::wire::IpcError::PeerClosed)?;
            entropy_source::serve(&source, frame)
        },
        async move |_| {
            if bound.borrow().is_none() {
                let device = Device::connect(&bus).await.map_err(|refusal| {
                    log_fmt(format_args!("entropy device refused: {refusal:?}"));
                    SessionError::Refused
                })?;
                *bound.borrow_mut() = Some(Rc::new(Source {
                    device: Mutex::new(device),
                }));
                log_fmt(format_args!("entropy device attached"));
            }

            export.open_session()
        },
        |_| {},
    );

    let _ = executor.block_on(served);
    Err(Stopped::ServicePortClosed)
}
