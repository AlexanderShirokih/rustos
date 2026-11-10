//! Драйвер `driver-xhci` на хосте QEMU `virt` с `qemu-xhci` и клавиатурой `usb-kbd`.

use component_abi::RequirementDeclaration;
use ipc::{CallError, Protocol};
use kernel_objects::{Mapping, MemoryRegion, Session, SessionTransport};
use runtime::{Timeout, UserMemFlags};
use syscall::PAGE_SIZE;
use usb_abi::{
    BufferError, InterfaceInfo, Setup, TransferError, UsbHostError, usb_host, usb_interface,
};

use crate::{
    composition::{Composition, Import, Importer, request},
    pci_bus::{BUS_IMPORT, HOST, XHCI, bus_session, open, xhci_or_skip},
    rootkeeper_system::{await_revoked, finish, platform_has_compatible, with_drivers},
};

const USB: &str = "usb";

const USB_REPLY_TIMEOUT: Timeout = Timeout::from_secs(5);

const KEYBOARD: (u8, u8, u8) = (3, 1, 1);
const MASS_STORAGE: (u8, u8, u8) = (8, 6, 0x50);

const QEMU_KEYBOARD: InterfaceInfo = InterfaceInfo {
    number: 0,
    class: 3,
    subclass: 1,
    protocol: 1,
    vendor_id: 0x0627,
    product_id: 0x0001,
};

const DEVICE_BYTES: u16 = 18;
const DEVICE_DESCRIPTOR: Setup = Setup {
    request_type: 0x80,
    request: 6,
    value: 0x0100,
    index: 0,
};
const DEBUG_DESCRIPTOR: Setup = Setup {
    value: 0x0a00,
    ..DEVICE_DESCRIPTOR
};
const GET_CONFIGURATION: Setup = Setup {
    request_type: 0x80,
    request: 8,
    value: 0,
    index: 0,
};
const SET_CONFIGURATION: Setup = Setup {
    request_type: 0x00,
    request: 9,
    value: 0,
    index: 0,
};
const FOREIGN_STATUS: Setup = Setup {
    request_type: 0x81,
    request: 0,
    value: 0,
    index: 1,
};

const FIRST_CONFIGURATION: u8 = 1;

const RING_LAPS_TRANSFERS: usize = 300;

const USB_IMPORT: Import = Import {
    declaration: RequirementDeclaration::session(USB, usb_host::Protocol::ID),
    namespace_root: None,
};

type Host = usb_host::Client<SessionTransport>;
type Interface = usb_interface::Client<SessionTransport>;

fn host(importer: &Importer) -> Host {
    request::<usb_host::Protocol>(importer.handle(), USB, USB_REPLY_TIMEOUT)
        .expect("usb host session")
        .client()
        .with_wait(USB_REPLY_TIMEOUT)
}

fn interface(
    host: &Host,
    (class, subclass, protocol): (u8, u8, u8),
) -> Result<Interface, CallError<UsbHostError>> {
    host.open(class, subclass, protocol).wait().map(|session| {
        Session::from_session(session)
            .client()
            .with_wait(USB_REPLY_TIMEOUT)
    })
}

fn buffer(interface: &Interface) -> Result<MemoryRegion, CallError<BufferError>> {
    interface.acquire_buffer().wait().map(MemoryRegion::from)
}

fn read(interface: &Interface, setup: Setup, length: u16) -> Result<u16, CallError<TransferError>> {
    interface.control_in(setup, length).wait()
}

fn head<const N: usize>(mapping: &Mapping) -> [u8; N] {
    let mut bytes = [0; N];
    mapping.copy_out(&mut bytes).expect("buffer reads");
    bytes
}

fn on_keyboard(test: impl FnOnce(&Composition, &Importer)) {
    if !platform_has_compatible(HOST) {
        test_harness::skip!("{} is not described", HOST);
    }

    let composition = with_drivers();
    let importer = composition.importer(&[BUS_IMPORT, USB_IMPORT]);
    drop(xhci_or_skip!(bus_session(&importer)));
    test(&composition, &importer);
    drop(importer);
    finish(composition);
}

#[test_harness::test]
fn the_keyboard_interface_is_issued_once_by_a_driver_holding_the_xhci_function() {
    on_keyboard(|_, importer| {
        let first = host(importer);
        let keyboard = interface(&first, KEYBOARD);
        let info = keyboard
            .as_ref()
            .map(|keyboard| keyboard.interface().wait());
        let second = interface(&host(importer), KEYBOARD).map(drop);
        let absent = interface(&first, MASS_STORAGE).map(drop);
        let function = open(&bus_session(importer), XHCI).map(drop);

        test_harness::check_eq!(info.ok(), Some(Ok(QEMU_KEYBOARD)));
        test_harness::check_eq!(second, Err(CallError::Remote(UsbHostError::Busy)));
        test_harness::check_eq!(absent, Err(CallError::Remote(UsbHostError::NoDevice)));
        test_harness::check_eq!(function, Err(CallError::Remote(pci_abi::PciBusError::Busy)));
    });
}

#[test_harness::test]
fn a_departed_client_frees_the_interface_and_loses_its_buffer() {
    on_keyboard(|_, importer| {
        let host = host(importer);
        let keyboard = interface(&host, KEYBOARD).expect("keyboard interface");
        let region = buffer(&keyboard).expect("buffer granted");

        drop(keyboard);
        let revoked = await_revoked(|| region.inspect());
        let reopened = interface(&host, KEYBOARD).map(drop);

        test_harness::check!(revoked);
        test_harness::check_eq!(reopened, Ok(()));
    });
}

#[test_harness::test]
fn control_transfers_read_descriptors_and_recover_after_a_stall() {
    on_keyboard(|_, importer| {
        let host = host(importer);
        let keyboard = interface(&host, KEYBOARD).expect("keyboard interface");
        let region = buffer(&keyboard).expect("buffer granted");
        let repeated = buffer(&keyboard).map(drop);
        let size = region.inspect().map(|info| u64::from(info.range.size()));
        let region =
            Mapping::new(region, PAGE_SIZE as u64, UserMemFlags::ReadOnly).expect("buffer maps");

        let device = read(&keyboard, DEVICE_DESCRIPTOR, DEVICE_BYTES);
        let descriptor: [u8; 10] = head(&region);
        let configuration = read(&keyboard, GET_CONFIGURATION, 1).map(|_| head::<1>(&region));
        let reconfigured = keyboard.control_out(SET_CONFIGURATION, 0).wait();
        let unchanged = read(&keyboard, GET_CONFIGURATION, 1).map(|_| head::<1>(&region));
        let debug = read(&keyboard, DEBUG_DESCRIPTOR, 5);
        let after = read(&keyboard, DEVICE_DESCRIPTOR, DEVICE_BYTES);
        let lapped = (0..RING_LAPS_TRANSFERS)
            .map(|number| (number, read(&keyboard, DEVICE_DESCRIPTOR, DEVICE_BYTES)))
            .find(|(_, read)| *read != Ok(DEVICE_BYTES));

        test_harness::check_eq!(repeated, Err(CallError::Remote(BufferError::AlreadyExists)));
        test_harness::check_eq!(size.ok(), Some(PAGE_SIZE as u64));
        test_harness::check_eq!(device, Ok(DEVICE_BYTES));
        test_harness::check_eq!(descriptor[1], 1);
        test_harness::check_eq!([descriptor[8], descriptor[9]], [0x27, 0x06]);
        test_harness::check_eq!(configuration, Ok([FIRST_CONFIGURATION]));
        test_harness::check_eq!(reconfigured, Err(CallError::Remote(TransferError::Denied)));
        test_harness::check_eq!(unchanged, Ok([FIRST_CONFIGURATION]));
        test_harness::check_eq!(debug, Err(CallError::Remote(TransferError::Stalled)));
        test_harness::check_eq!(after, Ok(DEVICE_BYTES));
        test_harness::check_eq!(lapped, None);
    });
}

#[test_harness::test]
fn malformed_and_foreign_requests_are_refused_without_a_transfer() {
    on_keyboard(|_, importer| {
        let host = host(importer);
        let keyboard = interface(&host, KEYBOARD).expect("keyboard interface");

        let unbuffered = read(&keyboard, DEVICE_DESCRIPTOR, DEVICE_BYTES);
        let reversed = keyboard.control_out(DEVICE_DESCRIPTOR, 0).wait();
        let foreign = read(&keyboard, FOREIGN_STATUS, 2);
        buffer(&keyboard).expect("buffer granted");
        let oversized = read(&keyboard, DEVICE_DESCRIPTOR, PAGE_SIZE as u16 + 1);

        test_harness::check_eq!(unbuffered, Err(CallError::Remote(TransferError::NoBuffer)));
        test_harness::check_eq!(
            reversed,
            Err(CallError::Remote(TransferError::InvalidRequest))
        );
        test_harness::check_eq!(foreign, Err(CallError::Remote(TransferError::Denied)));
        test_harness::check_eq!(
            oversized,
            Err(CallError::Remote(TransferError::InvalidRequest))
        );
    });
}
