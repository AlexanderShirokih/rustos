//! Обслуживание дисков и их сессий задачами одного executor.
//!
//! Первая заявка подключает каждый транспорт virtio-blk, который выдаёт шина. Атрибут заявки
//! `serial` выбирает диск по серийному номеру, заявка без него получает единственный диск.
//! Заявка ждёт ухода прежней сессии своего диска до [`SESSION_WAIT`]. Уход сессии отзывает её
//! буфер, а активная DMA-операция завершает очистку.

use alloc::{
    rc::{Rc, Weak},
    vec::Vec,
};
use core::{
    cell::{OnceCell, RefCell},
    fmt,
};

use block_abi::{BlockError, BlockInfo, SESSION_WAIT, block_device};
use component_startup::{
    AsyncStartup, Attributes, MintedSession, Requirements as _, SessionError, SessionPort,
    StartupError, component_manifest, serve_component,
};
use driver_virtio_blk::{Disk, SessionBuffer};
use executor::{Executor, JoinHandle, Mutex, PortChannel};
use ipc::{IntoWireValue, ServiceOwner, wire::Cap};
use kernel_objects::{Delivery, MemoryRegion, Port, SessionTransport};
use runtime::{Instant, Timeout, log_fmt};
use syscall::{Handle, Rights, kind};
use virtio::{
    DeviceType,
    block::{RequestKind, Serial},
};
use virtio_driver::{DmaRegion, open_slot};
use virtio_mmio_abi::virtio_mmio;

use crate::device::{Connected, Device};

const BUS_CALL_TIMEOUT: Timeout = Timeout::from_secs(2);
const BUSY_PAUSE: Timeout = Timeout::from_millis(5);

const SERIAL_ATTRIBUTE: &[u8] = b"serial";

component_manifest! {
    struct VirtioBlockStartup {
        requirements: { virtio: session(virtio_mmio::Protocol) },
        features: ["virtio,mmio"],
        exports: [block_device::Protocol => [{ layout = "disk", disk = "virtio" }]],
    }
}

#[derive(Debug)]
enum Stopped {
    Startup(StartupError),
    Kernel(kernel_objects::Error),
    ServicePortClosed,
}

struct Shared {
    service: Rc<SessionPort>,
    attaching: Mutex<()>,
    disks: OnceCell<Vec<Rc<Bound>>>,
    executor: Weak<Executor>,
    cleanups: RefCell<Vec<JoinHandle<()>>>,
    bus: virtio_mmio::Client<PortChannel<SessionTransport>>,
}

struct Bound {
    disk: Mutex<Disk<Device>>,
    info: BlockInfo,
    serial: Option<Serial>,
    session: RefCell<Option<Rc<Session>>>,
}

struct Session {
    badge: u64,
    buffer: RefCell<Option<Granted>>,
}

struct Granted {
    buffer: Rc<SessionBuffer<DmaRegion>>,
    _bridge: MemoryRegion,
}

#[derive(Clone)]
struct Served {
    bound: Rc<Bound>,
    session: Rc<Session>,
    executor: Weak<Executor>,
}

impl ServiceOwner for Served {
    type Service = Self;

    fn service(&self) -> &Self {
        self
    }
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

impl Shared {
    async fn open(self: &Rc<Self>, serial: Option<&[u8]>) -> Result<Port, SessionError> {
        let disks = self.attached().await?;
        let bound = select(disks, serial).ok_or(SessionError::Refused)?.clone();

        let start = Instant::now();
        while bound.session.borrow().is_some() {
            if Instant::now().since(start) >= SESSION_WAIT {
                return Err(SessionError::Refused);
            }

            executor::sleep(BUSY_PAUSE).await;
        }

        let MintedSession { badge, port } = self
            .service
            .create_session()
            .map_err(|_| SessionError::NoSpace)?;
        *bound.session.borrow_mut() = Some(Rc::new(Session {
            badge: badge.get(),
            buffer: RefCell::new(None),
        }));
        Ok(port)
    }

    async fn attached(self: &Rc<Self>) -> Result<&[Rc<Bound>], SessionError> {
        let task = {
            let executor = self.executor.upgrade().ok_or(SessionError::Unavailable)?;
            let shared = self.clone();
            executor.spawn(async move {
                let _attaching = shared.attaching.lock().await;
                if shared.disks.get().is_none() {
                    let disks = shared.connect().await;
                    if disks.is_empty() {
                        return Err(SessionError::Refused);
                    }

                    shared.disks.get_or_init(|| disks);
                }

                Ok(())
            })
        };

        task.await.ok_or(SessionError::Unavailable)??;
        self.disks
            .get()
            .map(Vec::as_slice)
            .ok_or(SessionError::Unavailable)
    }

    async fn connect(&self) -> Vec<Rc<Bound>> {
        let mut slots = Vec::new();
        while let Ok(slot) = open_slot(&self.bus, DeviceType::Block).await {
            slots.push(slot);
        }

        let mut disks = Vec::new();
        for slot in slots {
            let Connected {
                device,
                info,
                serial,
            } = match Device::connect(slot).await {
                Ok(connected) => connected,
                Err(refusal) => {
                    log_fmt(format_args!("block device refused: {refusal:?}"));
                    continue;
                }
            };

            let BlockInfo {
                block_size, blocks, ..
            } = info;
            let name = serial
                .as_ref()
                .map(Serial::as_bytes)
                .unwrap_or_default()
                .escape_ascii();
            log_fmt(format_args!(
                "block device '{name}' attached: {blocks} blocks of {block_size} bytes"
            ));
            disks.push(Rc::new(Bound {
                disk: Mutex::new(Disk::new(device, info)),
                info,
                serial,
                session: RefCell::new(None),
            }));
        }

        disks
    }

    fn served(&self, badge: u64) -> Option<Served> {
        self.disks.get()?.iter().find_map(|bound| {
            let session = bound
                .session
                .borrow()
                .as_ref()
                .filter(|session| session.badge == badge)
                .cloned()?;

            Some(Served {
                bound: bound.clone(),
                session,
                executor: self.executor.clone(),
            })
        })
    }

    fn gone(&self, badge: u64) {
        for bound in self.disks.get().map(Vec::as_slice).unwrap_or_default() {
            let session = bound
                .session
                .borrow_mut()
                .take_if(|session| session.badge == badge);
            if let Some(session) = session {
                self.release(bound, &session);
            }
        }
    }

    fn release(&self, bound: &Rc<Bound>, session: &Session) {
        let buffer = session
            .buffer
            .borrow_mut()
            .take()
            .map(|granted| granted.buffer);
        if let Some(buffer) = buffer
            && let Some(executor) = self.executor.upgrade()
        {
            let bound = bound.clone();
            let task = executor.spawn(async move {
                bound.disk.lock().await.release(buffer);
            });
            let mut cleanups = self.cleanups.borrow_mut();
            cleanups.retain(|task| !task.is_finished());
            cleanups.push(task);
        }
    }

    async fn stop(&self) {
        // Задача подключения держит замок до конца, поэтому остановка сбрасывает и диски,
        // подключённые после её начала.
        let _attaching = self.attaching.lock().await;
        let disks = self.disks.get().map(Vec::as_slice).unwrap_or_default();
        for bound in disks {
            let session = bound.session.borrow_mut().take();
            if let Some(session) = session {
                self.release(bound, &session);
            }
        }

        let cleanups = core::mem::take(&mut *self.cleanups.borrow_mut());
        for cleanup in cleanups {
            let _ = cleanup.await;
        }

        for bound in disks {
            bound.disk.lock().await.stop().await;
        }
    }
}

impl Served {
    fn acquire(&self, size: u32) -> Result<MemoryRegion, BlockError> {
        let mut buffer = self.session.buffer.borrow_mut();
        if buffer.is_some() {
            return Err(BlockError::AlreadyExists);
        }

        if size == 0 || size > self.bound.info.transfer_max {
            return Err(BlockError::NoSpace);
        }

        let region = DmaRegion::new(u64::from(size)).map_err(|_| BlockError::NoSpace)?;
        let rights = Rights::READ | Rights::WRITE | Rights::TRANSFER;
        let bridge = region
            .share(rights | Rights::DUPLICATE)
            .map_err(|_| BlockError::NoSpace)?;
        let granted = bridge
            .duplicate(rights, None)
            .map_err(|_| BlockError::NoSpace)?;
        *buffer = Some(Granted {
            buffer: Rc::new(SessionBuffer { region, size }),
            _bridge: bridge,
        });
        Ok(granted)
    }

    async fn transfer(&self, kind: RequestKind, lba: u64, count: u32) -> Result<(), BlockError> {
        let task = {
            let executor = self.executor.upgrade().ok_or(BlockError::Device)?;
            let session = Rc::downgrade(&self.session);
            let bound = self.bound.clone();
            let buffer = self
                .session
                .buffer
                .borrow()
                .as_ref()
                .map(|granted| granted.buffer.clone())
                .ok_or(BlockError::NoBuffer)?;

            executor.spawn(async move {
                let mut disk = bound.disk.lock().await;
                if session.upgrade().is_none() {
                    return Err(BlockError::Device);
                }

                disk.serve(kind, lba, count, Some(&buffer)).await
            })
        };

        task.await.ok_or(BlockError::Device)?
    }
}

#[allow(clippy::unused_async_trait_impl)]
impl block_device::Service<Delivery> for Served {
    fn info(&self, _frame: &Delivery) -> BlockInfo {
        self.bound.info
    }

    fn acquire_buffer(
        &self,
        _frame: &Delivery,
        size: u32,
    ) -> impl IntoWireValue<Delivery, Read = Result<Cap<kind::MemoryRegion>, BlockError>> {
        self.acquire(size)
    }

    async fn read(&self, _frame: &Delivery, lba: u64, count: u32) -> Result<(), BlockError> {
        self.transfer(RequestKind::Read, lba, count).await
    }

    async fn write(&self, _frame: &Delivery, lba: u64, count: u32) -> Result<(), BlockError> {
        self.transfer(RequestKind::Write, lba, count).await
    }
}

fn select<'a>(disks: &'a [Rc<Bound>], serial: Option<&[u8]>) -> Option<&'a Rc<Bound>> {
    let mut matching = disks.iter().filter(|disk| {
        serial.is_none_or(|serial| disk.serial.as_ref().map(Serial::as_bytes) == Some(serial))
    });

    match (matching.next(), matching.next()) {
        (Some(disk), None) => Some(disk),
        _ => None,
    }
}

#[program_entry::component]
fn run(parent: Handle<kind::Port>) -> Result<(), Stopped> {
    let requirements = VirtioBlockStartup::from_parent(parent);
    let bus = requirements.virtio.open().map_err(Stopped::Startup)?;

    let executor = Rc::new(Executor::new().map_err(Stopped::Kernel)?);
    let service = Rc::new(SessionPort::create().map_err(Stopped::Kernel)?);
    let shared = Rc::new(Shared {
        service: service.clone(),
        attaching: Mutex::new(()),
        disks: OnceCell::new(),
        executor: Rc::downgrade(&executor),
        cleanups: RefCell::new(Vec::new()),
        bus: PortChannel::client(bus).with_wait(BUS_CALL_TIMEOUT),
    });

    let dispatch = shared.clone();
    let opener = shared.clone();
    let closer = shared.clone();

    let served = serve_component::<block_device::Protocol, _>(
        &executor,
        AsyncStartup::new(PortChannel::new(parent)),
        service,
        move |frame| {
            let served = dispatch
                .served(frame.resources.badge)
                .ok_or(ipc::wire::IpcError::PeerClosed)?;
            block_device::serve(&served, frame)
        },
        async move |attributes: Attributes<'_>| {
            opener.open(attributes.value(SERIAL_ATTRIBUTE)).await
        },
        move |badge| closer.gone(badge),
    );

    executor.block_on(async {
        let _ = served.await;
        shared.stop().await;
    });
    Err(Stopped::ServicePortClosed)
}
