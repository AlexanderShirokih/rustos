//! Шина `pcie-ecam` на хосте QEMU `virt` с функцией `qemu-xhci`.

use component_abi::RequirementDeclaration;
use ipc::{CallError, Protocol};
use kernel_objects::{Error, MemoryRegion, MmioMapping, MmioWindow, Session, SessionTransport};
use pci_abi::{
    BarError, BarIndex, ConfigField, ConfigWriteError, PciBusError, pci_bus, pci_function,
};
use platform_abi::AccessWidth;
use runtime::Timeout;
use syscall::{Rights, SyscallError};

use crate::{
    composition::{Import, Importer, request},
    fixture::{JOIN_TIMEOUT, spawn_entry},
    rootkeeper_system::{finish, platform_has_compatible, with_drivers},
};

const BUS: &str = "pcie-ecam";

pub(crate) const HOST: &str = "pci-host-ecam-generic";

const FUNCTION_FIXTURE: &str = "/pci-function-fixture/exec";

const BUS_REPLY_TIMEOUT: Timeout = Timeout::from_secs(5);

pub(crate) const XHCI: u32 = 0x0c_0330;
const ABSENT_CLASS: u32 = 0xff_ff00;

const QEMU_XHCI_ID: u32 = 0x000d_1b36;

const VENDOR_ID: u16 = 0x00;
const COMMAND: u16 = 0x04;
const BAR0: u16 = 0x10;

const MEMORY_SPACE_AND_BUS_MASTER: u32 = 0b110;

const COPY_RIGHTS: Rights = Rights::READ.union(Rights::DUPLICATE);

pub(crate) const BUS_IMPORT: Import = Import {
    declaration: RequirementDeclaration::all(BUS, pci_bus::Protocol::ID),
    namespace_root: None,
};

pub(crate) fn bus_session(importer: &Importer) -> pci_bus::Client<SessionTransport> {
    request::<pci_bus::Protocol>(importer.handle(), BUS, BUS_REPLY_TIMEOUT)
        .expect("bus session")
        .client()
        .with_wait(BUS_REPLY_TIMEOUT)
}

pub(crate) fn open(
    bus: &pci_bus::Client<SessionTransport>,
    class: u32,
) -> Result<Session<pci_function::Protocol>, CallError<PciBusError>> {
    bus.open(class).wait().map(Session::from_session)
}

fn field(offset: u16, width: AccessWidth) -> ConfigField {
    ConfigField::new(offset, width).expect("config field")
}

fn client(function: Session<pci_function::Protocol>) -> pci_function::Client<SessionTransport> {
    function.client().with_wait(BUS_REPLY_TIMEOUT)
}

macro_rules! xhci_or_skip {
    ($bus:expr) => {
        match $crate::pci_bus::open(&$bus, $crate::pci_bus::XHCI) {
            Ok(function) => function,
            Err(ipc::CallError::Remote(pci_abi::PciBusError::NoDevice)) => {
                test_harness::skip!("no function of class {:#08x}", $crate::pci_bus::XHCI)
            }
            Err(error) => panic!("xhci function refused: {error:?}"),
        }
    };
}

pub(crate) use xhci_or_skip;

pub(crate) fn xhci_described() -> bool {
    if skip_without_host() {
        return false;
    }

    let composition = with_drivers();
    let importer = composition.importer(&[BUS_IMPORT]);
    let opened = open(&bus_session(&importer), XHCI).map(drop);
    drop(importer);
    finish(composition);

    !matches!(opened, Err(CallError::Remote(PciBusError::NoDevice)))
}

fn skip_without_host() -> bool {
    !platform_has_compatible(HOST)
}

#[test_harness::test]
fn the_xhci_function_is_issued_once_with_memory_and_bus_master_enabled() {
    if skip_without_host() {
        test_harness::skip!("{} is not described", HOST);
    }

    let composition = with_drivers();
    let importer = composition.importer(&[BUS_IMPORT]);
    let bus = bus_session(&importer);
    let xhci = client(xhci_or_skip!(bus));

    let id = xhci.config_read(field(VENDOR_ID, AccessWidth::Word)).wait();
    let command = xhci.config_read(field(COMMAND, AccessWidth::Half)).wait();
    let second = bus_session(&importer);
    let busy = open(&second, XHCI).map(drop);
    let absent = open(&second, ABSENT_CLASS).map(drop);

    test_harness::check_eq!(id, Ok(QEMU_XHCI_ID));
    test_harness::check_eq!(
        command.map(|command| command & MEMORY_SPACE_AND_BUS_MASTER),
        Ok(MEMORY_SPACE_AND_BUS_MASTER)
    );
    test_harness::check_eq!(busy, Err(CallError::Remote(PciBusError::Busy)));
    test_harness::check_eq!(absent, Err(CallError::Remote(PciBusError::NoDevice)));
    drop((xhci, bus, second));
    finish(composition);
}

#[test_harness::test]
fn a_write_to_a_bar_is_denied_and_the_first_bar_window_holds_the_xhci_registers() {
    if skip_without_host() {
        test_harness::skip!("{} is not described", HOST);
    }

    let composition = with_drivers();
    let importer = composition.importer(&[BUS_IMPORT]);
    let bus = bus_session(&importer);
    let xhci = client(xhci_or_skip!(bus));

    let before = xhci.config_read(field(BAR0, AccessWidth::Word)).wait();
    let denied = xhci.config_write(field(BAR0, AccessWidth::Word), 0).wait();
    let after = xhci.config_read(field(BAR0, AccessWidth::Word)).wait();
    let registers = xhci
        .bar(BarIndex::Bar0)
        .wait()
        .map(|window| MmioMapping::new(MmioWindow::from(window)).expect("bar 0 maps"));
    let caplength = registers
        .as_ref()
        .map(|registers| registers.mmio().read::<u8>(0));
    let upper = xhci.bar(BarIndex::Bar1).wait().map(drop);

    test_harness::check_eq!(denied, Err(CallError::Remote(ConfigWriteError::Denied)));
    test_harness::check!(before.is_ok_and(|bar| bar != 0));
    test_harness::check_eq!(after, before);
    test_harness::check!(caplength.is_ok_and(|caplength| caplength != 0));
    test_harness::check_eq!(upper, Err(CallError::Remote(BarError::Unavailable)));
    drop((registers, xhci, bus));
    finish(composition);
}

#[test_harness::test]
fn the_function_of_a_terminated_client_is_issued_again_with_its_bar() {
    if skip_without_host() {
        test_harness::skip!("{} is not described", HOST);
    }

    let composition = with_drivers();
    let importer = composition.importer(&[BUS_IMPORT]);
    let bus = bus_session(&importer);
    let xhci = client(xhci_or_skip!(bus));
    let bar = xhci.config_read(field(BAR0, AccessWidth::Word)).wait();
    drop(xhci);
    let function = open(&bus, XHCI).expect("xhci function");

    let fixture = spawn_entry(FUNCTION_FIXTURE, function.into_handle());
    fixture
        .join(JOIN_TIMEOUT)
        .expect("function client terminates");
    let reopened = open(&bus, XHCI)
        .map(client)
        .map(|xhci| xhci.config_read(field(BAR0, AccessWidth::Word)).wait());

    test_harness::check_eq!(fixture.exit_code().expect("exit code"), 0);
    test_harness::check_eq!(reopened, Ok(bar));
    drop(bus);
    finish(composition);
}

#[test_harness::test]
fn a_copy_of_a_bar_window_is_revoked_with_the_function_session() {
    if skip_without_host() {
        test_harness::skip!("{} is not described", HOST);
    }

    let composition = with_drivers();
    let importer = composition.importer(&[BUS_IMPORT]);
    let bus = bus_session(&importer);
    let xhci = client(xhci_or_skip!(bus));
    let window = xhci.bar(BarIndex::Bar0).wait().expect("bar 0 window");
    let region = MemoryRegion::from(window.region);
    let copy = region.duplicate(COPY_RIGHTS, None).expect("window copy");

    let held = copy.inspect().err();
    drop(xhci);
    let reopened = open(&bus, XHCI).map(client);
    let released = copy.inspect().err();

    test_harness::check_eq!(held, None);
    test_harness::check!(reopened.is_ok());
    test_harness::check_eq!(released, Some(Error::Syscall(SyscallError::Revoked)));
    drop((reopened, region, bus));
    finish(composition);
}
