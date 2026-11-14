//! Драйвер `driver-usb-hid`: дескриптор и команды на синтетических дескрипторах отчётов и
//! отчётах и клавиатура `usb-kbd` QEMU в хабе ввода.

use alloc::vec::Vec;

use component_abi::RequirementDeclaration;
use driver_usb_hid::{DescribeError, Device};
use input_abi::{
    AxisDecl, AxisList, Binding, DeviceDescriptor, DeviceLayout, KeyList, Kind, Usage, input,
};
use ipc::Protocol;
use runtime::Timeout;
use usb_abi::InterfaceInfo;

use crate::{
    composition::Import,
    input_hub::{command, consumer},
    pci_bus::{BUS_IMPORT, HOST, bus_session, xhci_or_skip},
    rootkeeper_system::{finish, platform_has_compatible, with_drivers},
};

const INPUT: &str = "input";
const QEMU_KEYBOARD_NAME: &str = "USB HID 0627:0001";
const DEVICE_WAIT: Timeout = Timeout::from_secs(15);

const KEY_A: Usage = Usage::new(0x07, 0x04);
const LEFT_CONTROL: Usage = Usage::new(0x07, 0xE0);
const ERROR_ROLL_OVER: Usage = Usage::new(0x07, 0x01);

const POINTER_MAX: i32 = 32767;

const INTERFACE: InterfaceInfo = InterfaceInfo {
    number: 0,
    class: 3,
    subclass: 0,
    protocol: 0,
    vendor_id: 0x1234,
    product_id: 0xabcd,
};

const EMPTY_KEYBOARD: [u8; 8] = [0; 8];
const KEY_A_PRESSED: [u8; 8] = [0, 0, 0x04, 0, 0, 0, 0, 0];
const ROLL_OVER: [u8; 8] = [0, 0, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01];

#[rustfmt::skip]
const KEYBOARD: &[u8] = &[
    0x05, 0x01,       // Usage Page (Generic Desktop)
    0x09, 0x06,       // Usage (Keyboard)
    0xA1, 0x01,       // Collection (Application)
    0x05, 0x07,       //   Usage Page (Keyboard)
    0x19, 0xE0,       //   Usage Minimum (0xE0)
    0x29, 0xE7,       //   Usage Maximum (0xE7)
    0x15, 0x00,       //   Logical Minimum (0)
    0x25, 0x01,       //   Logical Maximum (1)
    0x75, 0x01,       //   Report Size (1)
    0x95, 0x08,       //   Report Count (8)
    0x81, 0x02,       //   Input (Data, Variable, Absolute)
    0x95, 0x01,       //   Report Count (1)
    0x75, 0x08,       //   Report Size (8)
    0x81, 0x01,       //   Input (Constant)
    0x95, 0x06,       //   Report Count (6)
    0x75, 0x08,       //   Report Size (8)
    0x15, 0x00,       //   Logical Minimum (0)
    0x25, 0x65,       //   Logical Maximum (101)
    0x19, 0x00,       //   Usage Minimum (0)
    0x29, 0x65,       //   Usage Maximum (0x65)
    0x81, 0x00,       //   Input (Data, Array, Absolute)
    0xC0,             // End Collection
];

#[rustfmt::skip]
const MOUSE: &[u8] = &[
    0x05, 0x01, // Usage Page (Generic Desktop)
    0x09, 0x02, // Usage (Mouse)
    0xA1, 0x01, // Collection (Application)
    0x09, 0x01, //   Usage (Pointer)
    0xA1, 0x00, //   Collection (Physical)
    0x05, 0x09, //     Usage Page (Button)
    0x19, 0x01, //     Usage Minimum (1)
    0x29, 0x03, //     Usage Maximum (3)
    0x15, 0x00, //     Logical Minimum (0)
    0x25, 0x01, //     Logical Maximum (1)
    0x95, 0x03, //     Report Count (3)
    0x75, 0x01, //     Report Size (1)
    0x81, 0x02, //     Input (Data, Variable, Absolute)
    0x95, 0x01, //     Report Count (1)
    0x75, 0x05, //     Report Size (5)
    0x81, 0x01, //     Input (Constant)
    0x05, 0x01, //     Usage Page (Generic Desktop)
    0x09, 0x30, //     Usage (X)
    0x09, 0x31, //     Usage (Y)
    0x15, 0x81, //     Logical Minimum (-127)
    0x25, 0x7F, //     Logical Maximum (127)
    0x75, 0x08, //     Report Size (8)
    0x95, 0x02, //     Report Count (2)
    0x81, 0x06, //     Input (Data, Variable, Relative)
    0xC0,       //   End Collection
    0xC0,       // End Collection
];

#[rustfmt::skip]
const ABSOLUTE_POINTER: &[u8] = &[
    0x05, 0x01,       // Usage Page (Generic Desktop)
    0x09, 0x02,       // Usage (Mouse)
    0xA1, 0x01,       // Collection (Application)
    0x05, 0x09,       //   Usage Page (Button)
    0x09, 0x01,       //   Usage (1)
    0x15, 0x00,       //   Logical Minimum (0)
    0x25, 0x01,       //   Logical Maximum (1)
    0x95, 0x01,       //   Report Count (1)
    0x75, 0x01,       //   Report Size (1)
    0x81, 0x02,       //   Input (Data, Variable, Absolute)
    0x75, 0x07,       //   Report Size (7)
    0x81, 0x01,       //   Input (Constant)
    0x05, 0x01,       //   Usage Page (Generic Desktop)
    0x09, 0x30,       //   Usage (X)
    0x09, 0x31,       //   Usage (Y)
    0x16, 0x00, 0x00, //   Logical Minimum (0)
    0x26, 0xFF, 0x7F, //   Logical Maximum (32767)
    0x75, 0x10,       //   Report Size (16)
    0x95, 0x02,       //   Report Count (2)
    0x81, 0x02,       //   Input (Data, Variable, Absolute)
    0xC0,             // End Collection
];

#[rustfmt::skip]
const KEYBOARD_WITH_POINTER: &[u8] = &[
    0x05, 0x01,       // Usage Page (Generic Desktop)
    0x09, 0x06,       // Usage (Keyboard)
    0xA1, 0x01,       // Collection (Application)
    0x05, 0x07,       //   Usage Page (Keyboard)
    0x19, 0x00,       //   Usage Minimum (0)
    0x29, 0x65,       //   Usage Maximum (0x65)
    0x15, 0x00,       //   Logical Minimum (0)
    0x25, 0x65,       //   Logical Maximum (101)
    0x75, 0x08,       //   Report Size (8)
    0x95, 0x02,       //   Report Count (2)
    0x81, 0x00,       //   Input (Data, Array, Absolute)
    0x05, 0x01,       //   Usage Page (Generic Desktop)
    0x09, 0x30,       //   Usage (X)
    0x15, 0x81,       //   Logical Minimum (-127)
    0x25, 0x7F,       //   Logical Maximum (127)
    0x95, 0x01,       //   Report Count (1)
    0x81, 0x06,       //   Input (Data, Variable, Relative)
    0xC0,             // End Collection
];

#[rustfmt::skip]
const CONSUMER: &[u8] = &[
    0x05, 0x0C,       // Usage Page (Consumer)
    0x09, 0x01,       // Usage (Consumer Control)
    0xA1, 0x01,       // Collection (Application)
    0x09, 0xE9,       //   Usage (Volume Increment)
    0x09, 0xEA,       //   Usage (Volume Decrement)
    0x15, 0x00,       //   Logical Minimum (0)
    0x25, 0x01,       //   Logical Maximum (1)
    0x75, 0x01,       //   Report Size (1)
    0x95, 0x02,       //   Report Count (2)
    0x81, 0x02,       //   Input (Data, Variable, Absolute)
    0x95, 0x06,       //   Report Count (6)
    0x81, 0x01,       //   Input (Constant)
    0xC0,             // End Collection
];

fn device(descriptor: &[u8]) -> Device {
    Device::describe(INTERFACE, descriptor).expect("descriptor describes a device")
}

fn layout(device: &Device) -> DeviceLayout {
    device
        .descriptor()
        .and_then(|descriptor| descriptor.layout().ok())
        .expect("valid descriptor")
}

fn keys(layout: &DeviceLayout) -> Vec<Usage> {
    (0..).map_while(|index| layout.key(index)).collect()
}

fn axes(layout: &DeviceLayout) -> Vec<AxisDecl> {
    (0..).map_while(|index| layout.device_axis(index)).collect()
}

fn commands(device: &mut Device, reports: &[&[u8]]) -> Vec<Vec<u8>> {
    reports
        .iter()
        .filter_map(|report| device.translate(report).expect("command fits"))
        .map(|command| command.as_bytes().to_vec())
        .collect()
}

fn renamed(layout: &DeviceLayout, name: &str) -> Option<DeviceLayout> {
    let mut keys_list = KeyList::new();
    for usage in keys(layout) {
        keys_list.push(usage).ok()?;
    }
    let mut axes_list = AxisList::new();
    for decl in axes(layout) {
        axes_list.push(decl).ok()?;
    }
    let contact_axes = AxisList::new();
    let descriptor = DeviceDescriptor::new(
        name,
        layout.binding(),
        &keys_list,
        &axes_list,
        0,
        &contact_axes,
    )?;

    descriptor.layout().ok()
}

#[test_harness::test]
fn a_descriptor_without_supported_usages_declares_no_device() {
    let described = Device::describe(INTERFACE, CONSUMER).map(drop);

    test_harness::check_eq!(described, Err(DescribeError::Unsupported));
}

#[test_harness::test]
fn the_hid_example_mouse_has_relative_axes_and_three_buttons() {
    let mouse = layout(&device(MOUSE));

    test_harness::check_eq!(mouse.binding(), Binding::None);
    test_harness::check_eq!(
        axes(&mouse),
        [AxisDecl::relative(Usage::X), AxisDecl::relative(Usage::Y)]
    );
    test_harness::check_eq!(
        keys(&mouse),
        [Usage::PRIMARY, Usage::SECONDARY, Usage::MIDDLE]
    );
}

#[test_harness::test]
fn an_absolute_pointer_is_bound_to_the_screen() {
    let pointer = layout(&device(ABSOLUTE_POINTER));

    test_harness::check_eq!(pointer.binding(), Binding::Screen);
    test_harness::check_eq!(
        axes(&pointer),
        [
            AxisDecl::absolute(Usage::X, 0, POINTER_MAX),
            AxisDecl::absolute(Usage::Y, 0, POINTER_MAX)
        ]
    );
    test_harness::check_eq!(keys(&pointer), [Usage::PRIMARY]);
}

#[test_harness::test]
fn a_key_of_the_array_is_pressed_and_released() {
    let mut keyboard = device(KEYBOARD);
    let key_a = keys(&layout(&keyboard))
        .iter()
        .position(|key| *key == KEY_A);

    let reports: [&[u8]; 3] = [&EMPTY_KEYBOARD, &KEY_A_PRESSED, &EMPTY_KEYBOARD];

    test_harness::check_eq!(key_a, Some(0));
    test_harness::check_eq!(
        commands(&mut keyboard, &reports),
        [
            command(|c| c.press(0)).as_bytes().to_vec(),
            command(|c| c.release(0)).as_bytes().to_vec()
        ]
    );
}

#[test_harness::test]
fn a_keyboard_roll_over_sends_nothing_and_keeps_the_key_pressed() {
    let mut keyboard = device(KEYBOARD);

    let reports: [&[u8]; 3] = [&KEY_A_PRESSED, &ROLL_OVER, &EMPTY_KEYBOARD];

    test_harness::check_eq!(
        commands(&mut keyboard, &reports),
        [
            command(|c| c.press(0)).as_bytes().to_vec(),
            command(|c| c.release(0)).as_bytes().to_vec()
        ]
    );
}

#[test_harness::test]
fn a_keyboard_roll_over_keeps_the_motion_of_its_report() {
    let mut device = device(KEYBOARD_WITH_POINTER);

    let reports: [&[u8]; 3] = [&[0x04, 0, 0], &[0x01, 0x01, 5], &[0, 0, 0]];

    test_harness::check_eq!(
        commands(&mut device, &reports),
        [
            command(|c| c.press(0)).as_bytes().to_vec(),
            command(|c| c.axis(0, 5)).as_bytes().to_vec(),
            command(|c| c.release(0)).as_bytes().to_vec()
        ]
    );
}

#[test_harness::test]
fn a_mouse_report_moves_and_presses_in_one_command() {
    let mut mouse = device(MOUSE);

    test_harness::check_eq!(
        commands(&mut mouse, &[&[0x01, 5, 0]]),
        [command(|c| c.axis(0, 5)?.press(0)).as_bytes().to_vec()]
    );
}

#[test_harness::test]
fn a_short_keyboard_report_sends_nothing() {
    let mut keyboard = device(KEYBOARD);

    test_harness::check!(commands(&mut keyboard, &[&KEY_A_PRESSED[..4]]).is_empty());
}

#[test_harness::test]
fn the_qemu_keyboard_is_added_to_the_hub_with_its_keys() {
    if !platform_has_compatible(HOST) {
        test_harness::skip!("{} is not described", HOST);
    }

    let composition = with_drivers();
    let input = Import {
        declaration: RequirementDeclaration::session(INPUT, input::Protocol::ID),
        namespace_root: None,
    };
    let importer = composition.importer(&[BUS_IMPORT, input]);
    drop(xhci_or_skip!(bus_session(&importer)));

    let session = importer.session::<input::Protocol>(INPUT);
    let consumer = consumer(&session).with_wait(DEVICE_WAIT);
    let mut keyboard = None;
    while keyboard.is_none()
        && let Ok(records) = consumer.next().wait()
    {
        let added = records
            .records()
            .filter(|record| record.kind == Kind::DeviceAdded);

        keyboard = added
            .filter_map(|record| consumer.describe(record.device?).wait().ok())
            .find(|layout| renamed(layout, QEMU_KEYBOARD_NAME).as_ref() == Some(layout));
    }

    let keys = keyboard.as_ref().map(keys).unwrap_or_default();

    test_harness::check_eq!(
        keyboard.as_ref().map(DeviceLayout::binding),
        Some(Binding::None)
    );
    test_harness::check!(keys.contains(&Usage::ENTER));
    test_harness::check!(keys.contains(&LEFT_CONTROL));
    test_harness::check!(!keys.contains(&ERROR_ROLL_OVER));
    drop((consumer, session, importer));
    finish(composition);
}
