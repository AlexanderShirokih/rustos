#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use hid::{Change, Field, PUSH_DEPTH_MAX, ParseError, ReportDescriptor, ReportKind};
use input_abi::Usage;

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
    0x95, 0x05,       //   Report Count (5)
    0x75, 0x01,       //   Report Size (1)
    0x05, 0x08,       //   Usage Page (LED)
    0x19, 0x01,       //   Usage Minimum (1)
    0x29, 0x05,       //   Usage Maximum (5)
    0x91, 0x02,       //   Output (Data, Variable, Absolute)
    0x95, 0x01,       //   Report Count (1)
    0x75, 0x03,       //   Report Size (3)
    0x91, 0x01,       //   Output (Constant)
    0x95, 0x06,       //   Report Count (6)
    0x75, 0x08,       //   Report Size (8)
    0x15, 0x00,       //   Logical Minimum (0)
    0x25, 0x65,       //   Logical Maximum (101)
    0x05, 0x07,       //   Usage Page (Keyboard)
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

fn inputs(descriptor: &ReportDescriptor) -> Vec<&Field> {
    descriptor
        .fields()
        .iter()
        .filter(|field| field.kind == ReportKind::Input)
        .collect()
}

fn keyboard_keys(descriptor: &ReportDescriptor) -> &Field {
    inputs(descriptor)[2]
}

fn keyboard_report(keys: [u8; 6]) -> [u8; 8] {
    let mut report = [0; 8];
    report[2..].copy_from_slice(&keys);

    report
}

fn assert_layout(field: &Field, offset: u32, size: u8, count: u16) {
    assert_eq!(field.offset, offset);
    assert_eq!(field.size, size);
    assert_eq!(field.count, count);
}

fn usages(field: &Field) -> Vec<Option<Usage>> {
    (0..field.count).map(|index| field.usage(index)).collect()
}

#[test]
fn keyboard_fields() {
    let descriptor = ReportDescriptor::parse(KEYBOARD).unwrap();
    let inputs = inputs(&descriptor);

    assert_eq!(descriptor.report_bytes(ReportKind::Input, None), 8);
    assert_eq!(inputs.len(), 3);

    let modifiers = inputs[0];
    assert_layout(modifiers, 0, 1, 8);
    assert!(modifiers.flags.variable && !modifiers.flags.constant && !modifiers.flags.relative);
    let expected: Vec<_> = (0xE0..=0xE7).map(|id| Some(Usage::new(0x07, id))).collect();
    assert_eq!(usages(modifiers), expected);
    assert_eq!(modifiers.usage(8), None);

    let reserved = inputs[1];
    assert_layout(reserved, 8, 8, 1);
    assert!(reserved.flags.constant);

    let keys = inputs[2];
    assert_layout(keys, 16, 8, 6);
    assert!(!keys.flags.variable);
    assert_eq!(keys.usage_of(0x01), Some(Usage::new(0x07, 0x01)));
    assert_eq!(keys.usage_of(0x65), Some(Usage::new(0x07, 0x65)));
    assert_eq!(keys.usage_of(0x66), None);
    assert_eq!(keys.value(&keyboard_report([0xFF; 6]), 5), Some(0xFF));
    assert_eq!(keys.value(&keyboard_report([0xFF; 6]), 6), None);

    let outputs: Vec<_> = descriptor
        .fields()
        .iter()
        .filter(|field| field.kind == ReportKind::Output)
        .collect();
    let leds = outputs[0];
    assert_layout(leds, 0, 1, 5);
    assert!(leds.flags.variable);
    let expected: Vec<_> = (0x01..=0x05).map(|id| Some(Usage::new(0x08, id))).collect();
    assert_eq!(usages(leds), expected);
    assert_eq!(descriptor.report_bytes(ReportKind::Output, None), 1);

    for field in descriptor.fields() {
        assert_eq!(field.application, Some(Usage::new(0x01, 0x06)));
        assert_eq!(field.report, None);
    }
}

#[test]
fn empty_field_takes_no_place() {
    #[rustfmt::skip]
    let bytes = [
        0x05, 0x01, // Usage Page (Generic Desktop)
        0x75, 0x08, // Report Size (8)
        0x95, 0x00, // Report Count (0)
        0x81, 0x02, // Input (Data, Variable, Absolute)
        0x95, 0x01, // Report Count (1)
        0x81, 0x02, // Input (Data, Variable, Absolute)
    ];
    let descriptor = ReportDescriptor::parse(&bytes).unwrap();

    assert_eq!(descriptor.fields().len(), 1);
    assert_eq!(descriptor.fields()[0].offset, 0);
    assert_eq!(descriptor.report_bytes(ReportKind::Input, None), 1);
}

#[test]
fn pop_restores_pushed_state() {
    #[rustfmt::skip]
    let bytes = [
        0x05, 0x01, // Usage Page (Generic Desktop)
        0x75, 0x08, // Report Size (8)
        0xA4,       // Push
        0x05, 0x09, // Usage Page (Button)
        0x75, 0x01, // Report Size (1)
        0xB4,       // Pop
        0x09, 0x30, // Usage (X)
        0x95, 0x01, // Report Count (1)
        0x81, 0x02, // Input (Data, Variable, Absolute)
    ];
    let descriptor = ReportDescriptor::parse(&bytes).unwrap();
    let field = &descriptor.fields()[0];

    assert_eq!(field.usage(0), Some(Usage::X));
    assert_eq!(field.size, 8);
}

#[test]
fn usage_page_applies_at_main_item() {
    #[rustfmt::skip]
    let bytes = [
        0x09, 0x30, // Usage (X)
        0x05, 0x01, // Usage Page (Generic Desktop)
        0x75, 0x08, // Report Size (8)
        0x95, 0x01, // Report Count (1)
        0x81, 0x02, // Input (Data, Variable, Absolute)
    ];
    let descriptor = ReportDescriptor::parse(&bytes).unwrap();

    assert_eq!(descriptor.fields()[0].usage(0), Some(Usage::X));
}

#[test]
fn physical_items_leave_field_unchanged() {
    #[rustfmt::skip]
    let bytes = [
        0x05, 0x01, // Usage Page (Generic Desktop)
        0x09, 0x30, // Usage (X)
        0x15, 0x81, // Logical Minimum (-127)
        0x25, 0x7F, // Logical Maximum (127)
        0x35, 0x00, // Physical Minimum (0)
        0x45, 0x10, // Physical Maximum (16)
        0x55, 0x0E, // Unit Exponent (-2)
        0x65, 0x11, // Unit (Centimeter)
        0x75, 0x08, // Report Size (8)
        0x95, 0x01, // Report Count (1)
        0x81, 0x02, // Input (Data, Variable, Absolute)
    ];
    let descriptor = ReportDescriptor::parse(&bytes).unwrap();
    let field = &descriptor.fields()[0];

    assert_eq!(field.usage(0), Some(Usage::X));
    assert_eq!(field.size, 8);
    assert_eq!(field.logical, -127..=127);
}

#[test]
fn extra_elements_take_last_usage() {
    #[rustfmt::skip]
    let bytes = [
        0x05, 0x09, // Usage Page (Button)
        0x19, 0x01, // Usage Minimum (1)
        0x29, 0x02, // Usage Maximum (2)
        0x75, 0x01, // Report Size (1)
        0x95, 0x04, // Report Count (4)
        0x81, 0x02, // Input (Data, Variable, Absolute)
    ];
    let descriptor = ReportDescriptor::parse(&bytes).unwrap();

    assert_eq!(
        usages(&descriptor.fields()[0]),
        [1, 2, 2, 2].map(|id| Some(Usage::new(0x09, id)))
    );
}

#[test]
fn delimiter_set_takes_first_usage() {
    #[rustfmt::skip]
    let bytes = [
        0x05, 0x01, // Usage Page (Generic Desktop)
        0xA9, 0x01, // Delimiter (Open)
        0x09, 0x30, //   Usage (X)
        0x09, 0x32, //   Usage (Z)
        0xA9, 0x00, // Delimiter (Close)
        0x09, 0x31, // Usage (Y)
        0x75, 0x08, // Report Size (8)
        0x95, 0x02, // Report Count (2)
        0x81, 0x02, // Input (Data, Variable, Absolute)
    ];
    let descriptor = ReportDescriptor::parse(&bytes).unwrap();

    assert_eq!(
        usages(&descriptor.fields()[0]),
        [Some(Usage::X), Some(Usage::Y)]
    );
}

#[test]
fn long_item_is_skipped() {
    #[rustfmt::skip]
    let bytes = [
        0xFE, 0x02, 0xF0, 0xAA, 0xBB, // Long Item (2 байта данных)
        0x75, 0x08,                   // Report Size (8)
        0x95, 0x01,                   // Report Count (1)
        0x81, 0x02,                   // Input (Data, Variable, Absolute)
    ];
    let descriptor = ReportDescriptor::parse(&bytes).unwrap();

    assert_eq!(descriptor.fields().len(), 1);
}

#[test]
fn array_index_counts_from_logical_minimum() {
    #[rustfmt::skip]
    let bytes = [
        0x05, 0x07, // Usage Page (Keyboard)
        0x19, 0x04, // Usage Minimum (0x04)
        0x29, 0x06, // Usage Maximum (0x06)
        0x15, 0x01, // Logical Minimum (1)
        0x25, 0x03, // Logical Maximum (3)
        0x75, 0x08, // Report Size (8)
        0x95, 0x01, // Report Count (1)
        0x81, 0x00, // Input (Data, Array, Absolute)
    ];
    let descriptor = ReportDescriptor::parse(&bytes).unwrap();
    let field = &descriptor.fields()[0];

    assert_eq!(field.usage_of(1), Some(Usage::new(0x07, 0x04)));
    assert_eq!(field.usage_of(3), Some(Usage::new(0x07, 0x06)));
    assert_eq!(field.usage_of(0), None);
}

#[test]
fn unsigned_logical_maximum_after_non_negative_minimum() {
    #[rustfmt::skip]
    let bytes = [
        0x05, 0x07, // Usage Page (Keyboard)
        0x19, 0x00, // Usage Minimum (0)
        0x29, 0xFF, // Usage Maximum (0xFF)
        0x15, 0x00, // Logical Minimum (0)
        0x25, 0xFF, // Logical Maximum (0xFF)
        0x75, 0x08, // Report Size (8)
        0x95, 0x06, // Report Count (6)
        0x81, 0x00, // Input (Data, Array, Absolute)
    ];
    let descriptor = ReportDescriptor::parse(&bytes).unwrap();
    let field = &descriptor.fields()[0];

    assert_eq!(field.logical, 0..=255);
    assert_eq!(field.usage_of(0x28), Some(Usage::ENTER));
}

#[test]
fn element_of_32_bits() {
    #[rustfmt::skip]
    let bytes = [
        0x17, 0x00, 0x00, 0x00, 0x80, // Logical Minimum (i32::MIN)
        0x27, 0xFF, 0xFF, 0xFF, 0x7F, // Logical Maximum (i32::MAX)
        0x75, 0x20,                   // Report Size (32)
        0x95, 0x01,                   // Report Count (1)
        0x81, 0x02,                   // Input (Data, Variable, Absolute)
    ];
    let descriptor = ReportDescriptor::parse(&bytes).unwrap();

    assert_eq!(
        descriptor.fields()[0].value(&[0xFE, 0xFF, 0xFF, 0xFF], 0),
        Some(-2)
    );
}

#[test]
fn extended_usage_carries_page() {
    #[rustfmt::skip]
    let bytes = [
        0x05, 0x01,                   // Usage Page (Generic Desktop)
        0x0B, 0xE9, 0x00, 0x0C, 0x00, // Usage (Consumer: Volume Increment)
        0x75, 0x01,                   // Report Size (1)
        0x95, 0x01,                   // Report Count (1)
        0x81, 0x02,                   // Input (Data, Variable, Absolute)
    ];
    let descriptor = ReportDescriptor::parse(&bytes).unwrap();

    assert_eq!(
        descriptor.fields()[0].usage(0),
        Some(Usage::new(0x0C, 0xE9))
    );
}

#[test]
fn array_value_names_usage() {
    let descriptor = ReportDescriptor::parse(KEYBOARD).unwrap();
    let keys = keyboard_keys(&descriptor);
    let report = keyboard_report([0x04, 0, 0, 0, 0, 0]);

    let value = keys.value(&report, 0).unwrap();
    assert_eq!(keys.usage_of(value), Some(Usage::new(0x07, 0x04)));
}

#[test]
fn empty_array_element_names_no_usage() {
    let descriptor = ReportDescriptor::parse(KEYBOARD).unwrap();
    let keys = keyboard_keys(&descriptor);
    let report = keyboard_report([0; 6]);

    let value = keys.value(&report, 0).unwrap();
    assert_eq!(keys.usage_of(value), None);
}

#[test]
fn report_ids_split_reports() {
    #[rustfmt::skip]
    let bytes = [
        0x05, 0x01, // Usage Page (Generic Desktop)
        0x85, 0x01, // Report ID (1)
        0x09, 0x30, // Usage (X)
        0x75, 0x08, // Report Size (8)
        0x95, 0x01, // Report Count (1)
        0x81, 0x02, // Input (Data, Variable, Absolute)
        0x85, 0x02, // Report ID (2)
        0x09, 0x31, // Usage (Y)
        0x75, 0x10, // Report Size (16)
        0x81, 0x02, // Input (Data, Variable, Absolute)
    ];
    let descriptor = ReportDescriptor::parse(&bytes).unwrap();

    assert_eq!(descriptor.report_bytes(ReportKind::Input, Some(1)), 2);
    assert_eq!(descriptor.report_bytes(ReportKind::Input, Some(2)), 3);
    let second = &descriptor.fields()[1];
    assert_eq!(second.report, Some(2));
    assert_eq!(second.offset, 8);
    assert_eq!(descriptor.report_bytes(ReportKind::Output, Some(1)), 0);
}

#[test]
fn negative_mouse_motion() {
    let descriptor = ReportDescriptor::parse(MOUSE).unwrap();
    let axes = inputs(&descriptor)[2];

    assert_eq!(axes.usage(1), Some(Usage::Y));
    assert!(axes.flags.relative);
    assert_eq!(axes.value(&[0, 0x01, 0xFF], 0), Some(1));
    assert_eq!(axes.value(&[0, 0x01, 0xFF], 1), Some(-1));
    assert_eq!(descriptor.report_bytes(ReportKind::Input, None), 3);
}

#[test]
fn short_report_gives_no_value() {
    let descriptor = ReportDescriptor::parse(MOUSE).unwrap();
    let axes = inputs(&descriptor)[2];

    assert_eq!(axes.value(&[0, 0x01], 1), None);
}

#[test]
fn key_change_presses_and_releases() {
    let descriptor = ReportDescriptor::parse(KEYBOARD).unwrap();
    let keys = keyboard_keys(&descriptor);
    let previous = keyboard_report([0x04, 0, 0, 0, 0, 0]);
    let current = keyboard_report([0x05, 0, 0, 0, 0, 0]);

    let changes: Vec<_> = keys.changes(&previous, &current).collect();
    assert_eq!(
        changes,
        [
            Change::Pressed(Usage::new(0x07, 0x05)),
            Change::Released(Usage::new(0x07, 0x04))
        ]
    );
}

#[test]
fn rollover_keeps_state() {
    let descriptor = ReportDescriptor::parse(KEYBOARD).unwrap();
    let keys = keyboard_keys(&descriptor);
    let previous = keyboard_report([0x04, 0, 0, 0, 0, 0]);
    let current = keyboard_report([0x01; 6]);

    assert_eq!(keys.changes(&previous, &current).count(), 0);
}

#[test]
fn short_report_gives_no_changes() {
    let descriptor = ReportDescriptor::parse(KEYBOARD).unwrap();
    let keys = keyboard_keys(&descriptor);
    let full = keyboard_report([0x04, 0, 0, 0, 0, 0]);
    let short = &full[..4];

    assert_eq!(keys.changes(&full, short).count(), 0);
    assert_eq!(keys.changes(short, &full).count(), 0);
}

#[test]
fn pop_without_push_is_malformed() {
    let bytes = [0xB4]; // Pop

    assert!(matches!(
        ReportDescriptor::parse(&bytes),
        Err(ParseError::Malformed)
    ));
}

#[test]
fn structure_violations_are_malformed() {
    #[rustfmt::skip]
    let cases: [&[u8]; 6] = [
        &[0xC0],       // End Collection без Collection
        &[0xA1, 0x01], // незакрытая Collection (Application)
        // Usage Maximum меньше Usage Minimum
        &[0x19, 0x05, 0x29, 0x04, 0x75, 0x01, 0x95, 0x01, 0x81, 0x02],
        &[0x85, 0x00], // Report ID (0)
        // поля с идентификатором и без него
        &[0x75, 0x08, 0x95, 0x01, 0x81, 0x02, 0x85, 0x01, 0x81, 0x02],
        &[0x75, 0x21], // Report Size (33)
    ];

    for bytes in cases {
        assert!(
            matches!(ReportDescriptor::parse(bytes), Err(ParseError::Malformed)),
            "{bytes:02X?}"
        );
    }
}

#[test]
fn truncated_item_data() {
    let bytes = [0x26, 0xFF]; // Logical Maximum с двумя байтами данных

    assert!(matches!(
        ReportDescriptor::parse(&bytes),
        Err(ParseError::Truncated)
    ));
}

#[test]
fn limits_are_too_large() {
    let nested = [0xA1, 0x00].repeat(64); // Collection (Physical)
    let mut fields = vec![0x75, 0x01, 0x95, 0x01]; // Report Size (1), Report Count (1)
    fields.extend([0x81, 0x02].repeat(1024)); // Input (Data, Variable, Absolute)
    #[rustfmt::skip]
    let long_report = [
        0x75, 0x20,       // Report Size (32)
        0x96, 0x00, 0x10, // Report Count (4096)
        0x81, 0x02,       // Input (Data, Variable, Absolute)
    ];

    #[rustfmt::skip]
    let many_elements = [
        0x75, 0x01,                   // Report Size (1)
        0x97, 0x00, 0x00, 0x01, 0x00, // Report Count (65536)
        0x81, 0x02,                   // Input (Data, Variable, Absolute)
    ];

    for bytes in [&nested[..], &fields, &long_report, &many_elements] {
        assert!(matches!(
            ReportDescriptor::parse(bytes),
            Err(ParseError::TooLarge)
        ));
    }
}

#[test]
fn push_depth_limit() {
    let within = [0xA4; PUSH_DEPTH_MAX]; // Push
    let beyond = [0xA4; PUSH_DEPTH_MAX + 1];

    assert!(ReportDescriptor::parse(&within).is_ok());
    assert!(matches!(
        ReportDescriptor::parse(&beyond),
        Err(ParseError::TooLarge)
    ));
}
