//! Выдача интерфейсов устройств через `UsbHost` и их обслуживание через `UsbInterface`. Сессии
//! обоих протоколов делят один порт, кадр со значком держателя интерфейса обслуживает
//! `UsbInterface`.

use alloc::{
    boxed::Box,
    rc::{Rc, Weak},
    vec::Vec,
};
use core::{any::Any, cell::RefCell, future::Future, pin::Pin};

use component_startup::{AsyncStartup, ServeStopped, SessionPort, serve_component};
use executor::{Executor, Mutex, PortChannel};
use ipc::{Incoming, IntoWireValue, ServiceOwner, wire::IpcError};
use kernel_objects::{Delivery, DmaBuffer, IrqLine, MemoryRegion, MmioMapping, Port};
use runtime::log_fmt;
use syscall::{Handle, PAGE_SIZE, Rights, kind};
use usb_abi::{
    BufferError, InterfaceInfo, Setup, TransferError, UsbHostError, usb_host, usb_interface,
};

use crate::{
    controller::{Controller, page},
    device::{Device, REQUEST_TYPE_MASK, SET_ADDRESS, SET_CONFIGURATION, enumerate},
};

type Call = Pin<Box<dyn Future<Output = Result<(), IpcError>>>>;

/// Запущенный контроллер с перечисленными устройствами корневых портов.
pub struct Hardware {
    controller: Controller,
    devices: Vec<Device>,
    _binding: Box<dyn Any>,
}

struct Host {
    hardware: Mutex<Option<Hardware>>,
    interfaces: Vec<Interface>,
    sessions: Rc<SessionPort>,
    executor: Weak<Executor>,
}

struct Interface {
    device: usize,
    info: InterfaceInfo,
    holder: RefCell<Option<Holder>>,
}

struct Holder {
    badge: u64,
    buffer: Option<Granted>,
}

struct Granted {
    buffer: Rc<DmaBuffer>,
    _bridge: MemoryRegion,
}

struct Request {
    badge: u64,
    index: usize,
    device: usize,
    setup: Setup,
    length: u16,
    data: u64,
}

#[derive(Clone)]
struct Served {
    host: Rc<Host>,
    index: usize,
}

impl ServiceOwner for Served {
    type Service = Self;

    fn service(&self) -> &Self {
        self
    }
}

impl Hardware {
    /// Возвращает контроллер, запущенный по окну регистров `registers` и линии `line`, с
    /// перечисленными устройствами корневых портов. `binding` держит ресурсы, без которых
    /// контроллер не работает, и освобождается после его остановки.
    ///
    /// Отказ записывает причину в журнал и возвращает `None`.
    pub async fn start(registers: MmioMapping, line: IrqLine, binding: impl Any) -> Option<Self> {
        let scratch = page()
            .inspect_err(|error| log_fmt(format_args!("enumeration buffer refused: {error}")))
            .ok()?;
        let mut controller = Controller::start(registers, line)
            .await
            .inspect_err(|failure| log_fmt(format_args!("controller not started: {failure:?}")))
            .ok()?;
        let devices = enumerate(&mut controller, &scratch).await;

        Some(Self {
            controller,
            devices,
            _binding: Box::new(binding),
        })
    }
}

impl Host {
    fn new(
        hardware: Option<Hardware>,
        sessions: Rc<SessionPort>,
        executor: Weak<Executor>,
    ) -> Self {
        let interfaces = hardware
            .iter()
            .flat_map(|hardware| hardware.devices.iter().enumerate())
            .flat_map(|(device, found)| {
                found.interfaces.iter().map(move |info| Interface {
                    device,
                    info: *info,
                    holder: RefCell::new(None),
                })
            })
            .collect();

        Self {
            hardware: Mutex::new(hardware),
            interfaces,
            sessions,
            executor,
        }
    }

    fn dispatch(self: &Rc<Self>, frame: Incoming<'_, Delivery>) -> Result<Option<Call>, IpcError> {
        match self.held(frame.resources.badge) {
            Some(index) => {
                let served = Served {
                    host: self.clone(),
                    index,
                };
                let call = usb_interface::serve(&served, frame)?;
                Ok(call.map(|call| Box::pin(call) as Call))
            }
            None => usb_host::dispatch(&**self, frame).map(|()| None),
        }
    }

    fn gone(&self, badge: u64) {
        if let Some(interface) = self
            .held(badge)
            .and_then(|index| self.interfaces.get(index))
        {
            interface.holder.borrow_mut().take();
        }
    }

    async fn perform(&self, request: Request) -> Result<u16, TransferError> {
        let mut hardware = self.hardware.lock().await;
        // Передача, которую ушедший держатель не успел начать, не достаётся новому.
        if self.held(request.badge) != Some(request.index) {
            return Err(TransferError::Failed);
        }

        let Hardware {
            controller,
            devices,
            ..
        } = hardware.as_mut().ok_or(TransferError::Failed)?;
        let device = devices
            .get_mut(request.device)
            .ok_or(TransferError::Failed)?;
        device
            .control(controller, request.setup, request.length, request.data)
            .await
    }

    fn held(&self, badge: u64) -> Option<usize> {
        self.interfaces.iter().position(|interface| {
            interface
                .holder
                .borrow()
                .as_ref()
                .is_some_and(|holder| holder.badge == badge)
        })
    }

    fn open(&self, class: u8, subclass: u8, protocol: u8) -> Result<Port, UsbHostError> {
        let mut matching = self
            .interfaces
            .iter()
            .filter(|interface| {
                let info = interface.info;
                (info.class, info.subclass, info.protocol) == (class, subclass, protocol)
            })
            .peekable();
        if matching.peek().is_none() {
            return Err(UsbHostError::NoDevice);
        }

        let interface = matching
            .find(|interface| interface.holder.borrow().is_none())
            .ok_or(UsbHostError::Busy)?;
        let minted = self
            .sessions
            .create_session()
            .map_err(|_| UsbHostError::NoSpace)?;
        *interface.holder.borrow_mut() = Some(Holder {
            badge: minted.badge.get(),
            buffer: None,
        });

        Ok(minted.port)
    }
}

impl Served {
    fn interface(&self) -> Option<&Interface> {
        self.host.interfaces.get(self.index)
    }

    fn acquire(&self) -> Result<MemoryRegion, BufferError> {
        let interface = self.interface().ok_or(BufferError::NoSpace)?;
        let mut holder = interface.holder.borrow_mut();
        let holder = holder.as_mut().ok_or(BufferError::NoSpace)?;
        if holder.buffer.is_some() {
            return Err(BufferError::AlreadyExists);
        }

        let buffer = page().map_err(|_| BufferError::NoSpace)?;
        let rights = Rights::READ | Rights::WRITE | Rights::TRANSFER;
        let bridge = buffer
            .share(rights | Rights::DUPLICATE)
            .map_err(|_| BufferError::NoSpace)?;
        let granted = bridge
            .duplicate(rights, None)
            .map_err(|_| BufferError::NoSpace)?;
        holder.buffer = Some(Granted {
            buffer: Rc::new(buffer),
            _bridge: bridge,
        });
        Ok(granted)
    }

    async fn transfer(&self, setup: Setup, length: u16, input: bool) -> Result<u16, TransferError> {
        let interface = self.interface().ok_or(TransferError::Failed)?;
        check(interface.info, setup, length, input)?;

        let (badge, buffer) = holding(interface).ok_or(TransferError::Failed)?;
        if length != 0 && buffer.is_none() {
            return Err(TransferError::NoBuffer);
        }

        let executor = self.host.executor.upgrade().ok_or(TransferError::Failed)?;
        let request = Request {
            badge,
            index: self.index,
            device: interface.device,
            setup,
            length,
            data: buffer
                .as_ref()
                .map_or(0, |buffer| buffer.physical_address()),
        };
        let host = self.host.clone();
        let task = executor.spawn(async move {
            let result = host.perform(request).await;
            drop(buffer);
            result
        });

        task.await.ok_or(TransferError::Failed)?
    }
}

#[allow(clippy::unused_async_trait_impl)]
impl usb_host::Service<Delivery> for Host {
    fn open(
        &self,
        _frame: &Delivery,
        class: u8,
        subclass: u8,
        protocol: u8,
    ) -> impl IntoWireValue<
        Delivery,
        Read = Result<ipc::wire::Session<usb_interface::Protocol>, UsbHostError>,
    > {
        Host::open(self, class, subclass, protocol).map(kernel_objects::Session::from_handle)
    }
}

#[allow(clippy::unused_async_trait_impl)]
impl usb_interface::Service<Delivery> for Served {
    fn interface(&self, _frame: &Delivery) -> InterfaceInfo {
        Served::interface(self).map_or(
            InterfaceInfo {
                number: 0,
                class: 0,
                subclass: 0,
                protocol: 0,
                vendor_id: 0,
                product_id: 0,
            },
            |interface| interface.info,
        )
    }

    fn acquire_buffer(
        &self,
        _frame: &Delivery,
    ) -> impl IntoWireValue<
        Delivery,
        Read = Result<ipc::wire::Cap<syscall::kind::MemoryRegion>, BufferError>,
    > {
        self.acquire()
    }

    async fn control_in(
        &self,
        _frame: &Delivery,
        setup: Setup,
        length: u16,
    ) -> Result<u16, TransferError> {
        self.transfer(setup, length, true).await
    }

    async fn control_out(
        &self,
        _frame: &Delivery,
        setup: Setup,
        length: u16,
    ) -> Result<(), TransferError> {
        self.transfer(setup, length, false).await.map(drop)
    }
}

/// Возвращает задачу, которая экспортирует `UsbHost` родителю `parent` и обслуживает сессии
/// `UsbHost` и `UsbInterface` на исполнителе `executor`. Контроллер запускает `start` при
/// открытии первой сессии. Без контроллера каждый `open` отвечает `NoDevice`.
///
/// Отказы:
/// - ядро не создало порт сессий.
pub fn serve(
    executor: &Rc<Executor>,
    parent: Handle<kind::Port>,
    start: impl AsyncFnOnce() -> Option<Hardware> + 'static,
) -> kernel_objects::Result<impl Future<Output = ServeStopped> + 'static> {
    let sessions = Rc::new(SessionPort::create()?);
    let host = Rc::new(RefCell::new(None::<Rc<Host>>));
    let start = RefCell::new(Some(start));

    let dispatch = host.clone();
    let opened = host.clone();
    let closed = host;
    let port = sessions.clone();
    let weak = Rc::downgrade(executor);

    Ok(serve_component::<usb_host::Protocol, Call>(
        executor,
        AsyncStartup::new(PortChannel::new(parent)),
        sessions,
        move |frame| {
            let host = dispatch.borrow().clone();
            let host = host.ok_or(IpcError::PeerClosed)?;
            host.dispatch(frame)
        },
        async move |_| {
            let pending = start.borrow_mut().take();
            if let Some(start) = pending {
                let hardware = start().await;
                *opened.borrow_mut() =
                    Some(Rc::new(Host::new(hardware, port.clone(), weak.clone())));
            }

            port.open_session()
        },
        move |badge| {
            if let Some(host) = closed.borrow().as_ref() {
                host.gone(badge);
            }
        },
    ))
}

fn holding(interface: &Interface) -> Option<(u64, Option<Rc<DmaBuffer>>)> {
    interface.holder.borrow().as_ref().map(|holder| {
        let buffer = holder.buffer.as_ref().map(|granted| granted.buffer.clone());
        (holder.badge, buffer)
    })
}

fn check(info: InterfaceInfo, setup: Setup, length: u16, input: bool) -> Result<(), TransferError> {
    if setup.is_device_to_host() != input || usize::from(length) > PAGE_SIZE {
        return Err(TransferError::InvalidRequest);
    }

    let host_request = setup.request_type & REQUEST_TYPE_MASK == 0
        && matches!(setup.request, SET_ADDRESS | SET_CONFIGURATION);
    let foreign = setup
        .interface()
        .is_some_and(|number| number != info.number);
    if host_request || foreign {
        return Err(TransferError::Denied);
    }

    Ok(())
}
