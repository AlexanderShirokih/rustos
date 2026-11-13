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
use executor::{Executor, PortChannel};
use ipc::{Incoming, IntoWireValue, ServiceOwner, wire::IpcError};
use kernel_objects::{Delivery, DmaBuffer, IrqLine, MemoryRegion, MmioMapping, Port};
use runtime::log_fmt;
use syscall::{Handle, PAGE_SIZE, Rights, kind};
use usb_abi::{
    BufferError, ControlError, InterfaceInfo, ReportError, Setup, UsbHostError, usb_host,
    usb_interface,
};

use crate::{
    controller::{Controller, page},
    device::{Device, Endpoint, REQUEST_TYPE_MASK, SET_ADDRESS, SET_CONFIGURATION, enumerate},
};

type Call = Pin<Box<dyn Future<Output = Result<(), IpcError>>>>;

/// Запущенный контроллер с перечисленными устройствами корневых портов.
pub struct Hardware {
    controller: Controller,
    devices: Vec<Device>,
    _binding: Box<dyn Any>,
}

struct Host {
    hardware: Option<Hardware>,
    interfaces: Vec<Interface>,
    sessions: Rc<SessionPort>,
    executor: Weak<Executor>,
}

struct Interface {
    device: usize,
    index_in_device: usize,
    info: InterfaceInfo,
    seat: RefCell<Seat>,
}

enum Seat {
    Free,
    Held(Holder),
    Stopping,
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
    /// перечисленными устройствами корневых портов. Задачу чтения событий контроллера
    /// выполняет `executor`. `binding` держит ресурсы, без которых контроллер не работает, и
    /// освобождается после его остановки.
    ///
    /// Отказ записывает причину в журнал и возвращает `None`.
    pub async fn start(
        executor: &Executor,
        registers: MmioMapping,
        line: IrqLine,
        binding: impl Any,
    ) -> Option<Self> {
        let scratch = page()
            .inspect_err(|error| log_fmt(format_args!("enumeration buffer refused: {error}")))
            .ok()?;
        let controller = Controller::start(executor, registers, line)
            .await
            .inspect_err(|failure| log_fmt(format_args!("controller not started: {failure:?}")))
            .ok()?;
        let devices = enumerate(&controller, &scratch).await;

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
        let interfaces =
            hardware
                .iter()
                .flat_map(|hardware| hardware.devices.iter().enumerate())
                .flat_map(|(device, attached)| {
                    attached.interfaces.iter().enumerate().map(
                        move |(index_in_device, interface)| Interface {
                            device,
                            index_in_device,
                            info: interface.info,
                            seat: RefCell::new(Seat::Free),
                        },
                    )
                })
                .collect();

        Self {
            hardware,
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

    fn gone(self: &Rc<Self>, badge: u64) {
        let Some(index) = self.held(badge) else {
            return;
        };
        let Some(interface) = self.interfaces.get(index) else {
            return;
        };

        let pending = self
            .endpoint(interface)
            .is_some_and(|(_, _, endpoint)| endpoint.is_pending());
        let executor = self.executor.upgrade().filter(|_| pending);
        let Some(executor) = executor else {
            *interface.seat.borrow_mut() = Seat::Free;
            return;
        };

        *interface.seat.borrow_mut() = Seat::Stopping;
        let host = self.clone();
        drop(executor.spawn(async move {
            let Some(interface) = host.interfaces.get(index) else {
                return;
            };
            if let Some((controller, device, endpoint)) = host.endpoint(interface) {
                device.stop(controller, endpoint).await;
            }
            *interface.seat.borrow_mut() = Seat::Free;
        }));
    }

    fn device(&self, interface: &Interface) -> Option<(&Controller, &Device)> {
        let hardware = self.hardware.as_ref()?;
        let device = hardware.devices.get(interface.device)?;
        Some((&hardware.controller, device))
    }

    fn endpoint(&self, interface: &Interface) -> Option<(&Controller, &Device, &Endpoint)> {
        let (controller, device) = self.device(interface)?;
        let endpoint = device
            .interfaces
            .get(interface.index_in_device)?
            .endpoint
            .as_ref()?;
        Some((controller, device, endpoint))
    }

    async fn perform(&self, request: Request, setup: Setup) -> Result<u16, ControlError> {
        let interface = self
            .interfaces
            .get(request.index)
            .ok_or(ControlError::Failed)?;
        let (controller, device) = self.device(interface).ok_or(ControlError::Failed)?;
        // Передача, которую ушедший держатель не успел начать, не достаётся новому.
        let admitted = || self.held(request.badge) == Some(request.index);
        device
            .control(controller, setup, request.length, request.data, admitted)
            .await
    }

    async fn receive(&self, request: Request) -> Result<u16, ReportError> {
        let interface = self
            .interfaces
            .get(request.index)
            .ok_or(ReportError::Failed)?;
        let (controller, device, endpoint) = self.endpoint(interface).ok_or(ReportError::Failed)?;
        let admitted = || self.held(request.badge) == Some(request.index);
        device
            .interrupt_in(controller, endpoint, request.length, request.data, admitted)
            .await
    }

    fn held(&self, badge: u64) -> Option<usize> {
        self.interfaces.iter().position(|interface| {
            matches!(&*interface.seat.borrow(), Seat::Held(holder) if holder.badge == badge)
        })
    }

    fn open(&self, matches: impl Fn(InterfaceInfo) -> bool) -> Result<Port, UsbHostError> {
        let mut matching = self
            .interfaces
            .iter()
            .filter(|interface| matches(interface.info))
            .peekable();
        if matching.peek().is_none() {
            return Err(UsbHostError::NoDevice);
        }

        let interface = matching
            .find(|interface| matches!(*interface.seat.borrow(), Seat::Free))
            .ok_or(UsbHostError::Busy)?;
        let minted = self
            .sessions
            .create_session()
            .map_err(|_| UsbHostError::NoSpace)?;
        *interface.seat.borrow_mut() = Seat::Held(Holder {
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
        let mut seat = interface.seat.borrow_mut();
        let Seat::Held(holder) = &mut *seat else {
            return Err(BufferError::NoSpace);
        };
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

    async fn transfer(&self, setup: Setup, length: u16, input: bool) -> Result<u16, ControlError> {
        let interface = self.interface().ok_or(ControlError::Failed)?;
        check(interface.info, setup, length, input)?;

        let (badge, buffer) = holding(interface).ok_or(ControlError::Failed)?;
        if length != 0 && buffer.is_none() {
            return Err(ControlError::NoBuffer);
        }

        let request = Request {
            badge,
            index: self.index,
            length,
            data: buffer
                .as_ref()
                .map_or(0, |buffer| buffer.physical_address()),
        };
        let host = self.host.clone();
        self.detach(
            buffer,
            async move { host.perform(request, setup).await },
            ControlError::Failed,
        )
        .await
    }

    async fn receive(&self, offset: u16, length: u16) -> Result<u16, ReportError> {
        let interface = self.interface().ok_or(ReportError::Failed)?;
        let end = usize::from(offset) + usize::from(length);
        let endpoint = self.host.endpoint(interface).is_some();
        if length == 0 || end > PAGE_SIZE || !endpoint {
            return Err(ReportError::InvalidRequest);
        }

        let (badge, buffer) = holding(interface).ok_or(ReportError::Failed)?;
        let buffer = buffer.ok_or(ReportError::NoBuffer)?;
        let request = Request {
            badge,
            index: self.index,
            length,
            data: buffer.physical_address() + u64::from(offset),
        };
        let host = self.host.clone();
        self.detach(
            Some(buffer),
            async move { host.receive(request).await },
            ReportError::Failed,
        )
        .await
    }

    async fn detach<E: 'static>(
        &self,
        buffer: Option<Rc<DmaBuffer>>,
        transfer: impl Future<Output = Result<u16, E>> + 'static,
        failed: E,
    ) -> Result<u16, E> {
        let Some(executor) = self.host.executor.upgrade() else {
            return Err(failed);
        };
        let task = executor.spawn(async move {
            let _buffer = buffer;
            transfer.await
        });

        task.await.unwrap_or(Err(failed))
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
        let wanted = (class, subclass, protocol);
        Host::open(self, |info| {
            (info.class, info.subclass, info.protocol) == wanted
        })
        .map(kernel_objects::Session::from_handle)
    }

    fn open_class(
        &self,
        _frame: &Delivery,
        class: u8,
    ) -> impl IntoWireValue<
        Delivery,
        Read = Result<ipc::wire::Session<usb_interface::Protocol>, UsbHostError>,
    > {
        Host::open(self, |info| info.class == class).map(kernel_objects::Session::from_handle)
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
    ) -> Result<u16, ControlError> {
        self.transfer(setup, length, true).await
    }

    async fn control_out(
        &self,
        _frame: &Delivery,
        setup: Setup,
        length: u16,
    ) -> Result<(), ControlError> {
        self.transfer(setup, length, false).await.map(drop)
    }

    async fn interrupt_in(
        &self,
        _frame: &Delivery,
        offset: u16,
        length: u16,
    ) -> Result<u16, ReportError> {
        self.receive(offset, length).await
    }
}

/// Возвращает задачу, которая экспортирует `UsbHost` родителю `parent` и обслуживает сессии
/// `UsbHost` и `UsbInterface` на исполнителе `executor`. Контроллер запускает `start` на том же
/// исполнителе при открытии первой сессии. Без контроллера каждый `open` отвечает `NoDevice`.
///
/// Отказы:
/// - ядро не создало порт сессий.
pub fn serve(
    executor: &Rc<Executor>,
    parent: Handle<kind::Port>,
    start: impl AsyncFnOnce(&Executor) -> Option<Hardware> + 'static,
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
                let hardware = match weak.upgrade() {
                    Some(executor) => start(&executor).await,
                    None => None,
                };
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
    match &*interface.seat.borrow() {
        Seat::Held(holder) => {
            let buffer = holder.buffer.as_ref().map(|granted| granted.buffer.clone());
            Some((holder.badge, buffer))
        }
        Seat::Free | Seat::Stopping => None,
    }
}

fn check(info: InterfaceInfo, setup: Setup, length: u16, input: bool) -> Result<(), ControlError> {
    if setup.is_device_to_host() != input || usize::from(length) > PAGE_SIZE {
        return Err(ControlError::InvalidRequest);
    }

    let host_request = setup.request_type & REQUEST_TYPE_MASK == 0
        && matches!(setup.request, SET_ADDRESS | SET_CONFIGURATION);
    let foreign = setup
        .interface()
        .is_some_and(|number| number != info.number);
    if host_request || foreign {
        return Err(ControlError::Denied);
    }

    Ok(())
}
