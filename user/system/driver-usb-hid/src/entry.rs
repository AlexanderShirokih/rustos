use alloc::{
    boxed::Box,
    rc::{Rc, Weak},
    vec::Vec,
};
use core::{
    cell::{Cell, RefCell},
    fmt,
};

use component_startup::{
    AsyncStartup, Requirements as _, SessionPort, StartupError, component_manifest,
    serve_component, whole_export,
};
use driver_usb_hid::{DescribeError, Device};
use executor::{Executor, JoinHandle, Mutex, PortChannel};
use input_abi::{AttachError, DeviceNumber, RecordsError, UpdateError, input_inject, input_source};
use ipc::{CallError, wire::IpcError};
use kernel_objects::{Delivery, Mapping, MemoryRegion, ReceivedSession, Session, SessionTransport};
use runtime::{FAILED_EXIT_CODE, Timeout, UserMemFlags, exit, log_fmt};
use syscall::{Handle, PAGE_SIZE, kind};
use usb_abi::{
    BufferError, ControlError, ReportError, Setup, UsbHostError, usb_host, usb_interface,
};

const CALL_TIMEOUT: Timeout = Timeout::from_secs(2);

const HID_CLASS: u8 = 3;
const BOOT_SUBCLASS: u8 = 1;

const GET_DESCRIPTOR: u8 = 0x06;
const SET_PROTOCOL: u8 = 0x0B;
const INTERFACE_IN: u8 = 0x81;
const CLASS_INTERFACE_OUT: u8 = 0x21;
const REPORT_DESCRIPTOR: u16 = 0x22 << 8;
const REPORT_PROTOCOL: u16 = 1;

const DESCRIPTOR_OFFSET: usize = 0;
const REPORT_OFFSET: usize = PAGE_SIZE / 2;
const HALF_BUFFER_BYTES: usize = PAGE_SIZE / 2;

type Interface = usb_interface::Client<PortChannel<SessionTransport>>;
type Inject = input_inject::Client<PortChannel<SessionTransport>>;

component_manifest! {
    struct UsbHidStartup {
        requirements: { usb: session(usb_host::Protocol) },
        exports: [input_source::Protocol],
    }
}

#[derive(Debug)]
enum Stopped {
    Startup(StartupError),
    ServicePort,
    Executor,
    ServicePortClosed,
}

#[derive(Debug, PartialEq)]
enum Failure {
    Interface(IpcError),
    Buffer(CallError<BufferError>),
    Mapping(kernel_objects::Error),
    Control(CallError<ControlError>),
    Describe(DescribeError),
    ReportTooLong(usize),
    Report(CallError<ReportError>),
    Records(RecordsError),
    Update(CallError<UpdateError>),
}

struct Source {
    owner: Weak<Source>,
    host: usb_host::Client<PortChannel<SessionTransport>>,
    attached: Mutex<bool>,
    refused: Cell<bool>,
    executor: Weak<Executor>,
    workers: RefCell<Vec<JoinHandle<()>>>,
}

struct Hid {
    interface: Interface,
    buffer: Mapping,
    device: Device,
}

impl fmt::Display for Stopped {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Startup(error) => error.fmt(formatter),
            Self::ServicePort => formatter.write_str("service port refused"),
            Self::Executor => formatter.write_str("executor refused"),
            Self::ServicePortClosed => formatter.write_str("service port closed"),
        }
    }
}

impl input_source::Service<Delivery> for Source {
    async fn attach(
        &self,
        _frame: &Delivery,
        inject: ReceivedSession<input_inject::Protocol>,
    ) -> Result<(), AttachError> {
        let task = {
            let executor = self.executor.upgrade().ok_or(AttachError::Refused)?;
            let source = self.owner.upgrade().ok_or(AttachError::Refused)?;
            executor.spawn(async move {
                let mut attached = source.attached.lock().await;
                if *attached {
                    return Err(AttachError::Busy);
                }

                *attached = true;

                let inject =
                    PortChannel::client(Session::from_session(inject)).with_wait(CALL_TIMEOUT);

                let result = Box::pin(source.attach_inputs(&Rc::new(inject))).await;
                source.refused.set(result.is_err());
                result
            })
        };

        task.await.ok_or(AttachError::Refused)?
    }
}

impl Source {
    async fn attach_inputs(&self, inject: &Rc<Inject>) -> Result<(), AttachError> {
        // Неудачный интерфейс освобождается после перебора, иначе хост выдал бы его снова.
        let mut interfaces = Vec::new();
        loop {
            match self.host.open_class(HID_CLASS).await {
                Ok(session) => interfaces.push(
                    PortChannel::client(Session::from_session(session)).with_wait(CALL_TIMEOUT),
                ),
                Err(CallError::Remote(UsbHostError::NoDevice | UsbHostError::Busy)) => break,
                Err(error) => {
                    log_fmt(format_args!("hid interface refused: {error:?}"));
                    break;
                }
            }
        }

        let mut configured = Vec::new();
        for interface in interfaces {
            match Box::pin(Hid::configure(interface)).await {
                Ok(hid) => configured.push(hid),
                Err(failure) => log_fmt(format_args!("hid interface not configured: {failure:?}")),
            }
        }

        let mut attached = false;
        for hid in configured {
            let Some(id) = declare(inject, &hid.device).await else {
                return Err(AttachError::Refused);
            };

            log_fmt(format_args!(
                "input device {id} attached: {}",
                hid.device.name()
            ));

            let executor = self.executor.upgrade().ok_or(AttachError::Refused)?;
            let inject = inject.clone();
            let task = executor.spawn(async move {
                if let Err(failure) = hid.serve(id, &inject).await {
                    log_fmt(format_args!("input device {id}: {failure:?}"));
                    exit(FAILED_EXIT_CODE);
                }
            });

            self.workers.borrow_mut().push(task);
            attached = true;
        }

        if attached {
            Ok(())
        } else {
            Err(AttachError::Refused)
        }
    }

    async fn stop(&self) {
        let _attached = self.attached.lock().await;

        let workers = core::mem::take(&mut *self.workers.borrow_mut());

        for worker in workers {
            worker.abort();
        }
    }
}

impl Hid {
    async fn configure(interface: Interface) -> Result<Self, Failure> {
        let info = interface.interface().await.map_err(Failure::Interface)?;
        let region = interface.acquire_buffer().await.map_err(Failure::Buffer)?;
        let buffer = Mapping::full(MemoryRegion::from(region), UserMemFlags::ReadOnly)
            .map_err(|refused| Failure::Mapping(refused.error))?;

        let number = u16::from(info.number);
        let read = Setup {
            request_type: INTERFACE_IN,
            request: GET_DESCRIPTOR,
            value: REPORT_DESCRIPTOR,
            index: number,
        };
        let length = u16::try_from(HALF_BUFFER_BYTES).unwrap_or(u16::MAX);
        let read = interface
            .control_in(read, length)
            .await
            .map_err(Failure::Control)?;
        let mut descriptor = alloc::vec![0; usize::from(read)];
        buffer
            .copy_out_at(DESCRIPTOR_OFFSET, &mut descriptor)
            .map_err(Failure::Mapping)?;

        if info.subclass == BOOT_SUBCLASS {
            let protocol = Setup {
                request_type: CLASS_INTERFACE_OUT,
                request: SET_PROTOCOL,
                value: REPORT_PROTOCOL,
                index: number,
            };
            match interface.control_out(protocol, 0).await {
                Ok(()) | Err(CallError::Remote(ControlError::Stalled)) => {}
                Err(error) => return Err(Failure::Control(error)),
            }
        }

        let device = Device::describe(info, &descriptor).map_err(Failure::Describe)?;
        let report_bytes = device.report_bytes();
        if report_bytes > HALF_BUFFER_BYTES {
            return Err(Failure::ReportTooLong(report_bytes));
        }

        Ok(Self {
            interface: usb_interface::Client::new(interface.into_channel())
                .with_wait(Timeout::INFINITE),
            buffer,
            device,
        })
    }

    async fn serve(mut self, id: DeviceNumber, inject: &Inject) -> Result<(), Failure> {
        let offset = u16::try_from(REPORT_OFFSET).unwrap_or(u16::MAX);
        let length = u16::try_from(self.device.report_bytes()).unwrap_or(u16::MAX);
        let mut report = alloc::vec![0; usize::from(length)];
        loop {
            let read = self
                .interface
                .interrupt_in(offset, length)
                .await
                .map_err(Failure::Report)?;
            let received = report.get_mut(..usize::from(read)).unwrap_or_default();
            self.buffer
                .copy_out_at(REPORT_OFFSET, received)
                .map_err(Failure::Mapping)?;

            if let Some(command) = self.device.translate(received).map_err(Failure::Records)? {
                inject
                    .update(id, None, command.as_bytes())
                    .await
                    .map_err(Failure::Update)?;
            }
        }
    }
}

async fn declare(inject: &Inject, device: &Device) -> Option<DeviceNumber> {
    let declared = inject.declare(device.descriptor()?).await;

    declared
        .inspect_err(|error| log_fmt(format_args!("hid device not declared: {error:?}")))
        .ok()
}

#[program_entry::component]
fn run(parent: Handle<kind::Port>) -> Result<(), Stopped> {
    let requirements = UsbHidStartup::from_parent(parent);
    let host = requirements.usb.open().map_err(Stopped::Startup)?;

    let executor = Rc::new(Executor::new().map_err(|_| Stopped::Executor)?);

    let export = Rc::new(SessionPort::create().map_err(|_| Stopped::ServicePort)?);

    let source = Rc::new_cyclic(|owner| Source {
        owner: owner.clone(),
        host: PortChannel::client(host).with_wait(CALL_TIMEOUT),
        attached: Mutex::new(false),
        refused: Cell::new(false),
        executor: Rc::downgrade(&executor),
        workers: RefCell::new(Vec::new()),
    });

    let dispatch = source.clone();
    let opened = export.clone();

    let served = serve_component::<input_source::Protocol, _>(
        &executor,
        AsyncStartup::new(PortChannel::new(parent)),
        export,
        move |frame| {
            let call = input_source::serve(&dispatch, frame)?;
            let source = dispatch.clone();
            Ok(call.map(|call| async move {
                let outcome = call.await;
                if source.refused.get() {
                    source.stop().await;
                    exit(FAILED_EXIT_CODE);
                }
                outcome
            }))
        },
        whole_export(opened),
        |_| {},
    );

    executor.block_on(async {
        let _ = served.await;
        source.stop().await;
    });
    Err(Stopped::ServicePortClosed)
}
