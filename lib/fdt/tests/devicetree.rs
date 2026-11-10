#![recursion_limit = "256"]
#![allow(clippy::unwrap_used)]
#![allow(clippy::cast_possible_truncation)]

use core::num::NonZeroUsize;

use fdt::{
    devicetree::{DeviceTree, DtError, Node},
    devicetreeext::{
        BUS_PATH_MAX_NODES, NodeExt, PropExt, available_path, device_windows, find_ram_regions,
        gives_windows, interrupt_map, is_window_admissible, node_path, ranges,
        reserved_memory_ranges, translate_window,
    },
};
use fdt_test::Token;
use io::MemoryRange;

fn span(range: &MemoryRange<usize>) -> (usize, usize) {
    (range.start(), range.size().get())
}

fn build_dtb_two_banks() -> Vec<u8> {
    let mut buf = Vec::new();

    let strings = b"#address-cells\0#size-cells\0device_type\0reg\0";
    let str_addr_cells: u32 = 0;
    let str_size_cells: u32 = 15;
    let str_device_type: u32 = 27;
    let str_reg: u32 = 39;

    let mut st = Vec::new();

    push_u32(&mut st, 0x1);
    push_u32(&mut st, 0x0);

    push_prop_u32(&mut st, str_addr_cells, 2);
    push_prop_u32(&mut st, str_size_cells, 2);

    push_u32(&mut st, 0x1);
    st.extend_from_slice(b"memory@80000000\0");
    align4(&mut st);

    push_prop_bytes(&mut st, str_device_type, b"memory\0");

    let mut reg = Vec::new();
    push_u32(&mut reg, 0x00);
    push_u32(&mut reg, 0x8000_0000);
    push_u32(&mut reg, 0x00);
    push_u32(&mut reg, 0x8000_0000);
    push_u32(&mut reg, 0x01);
    push_u32(&mut reg, 0x0000_0000);
    push_u32(&mut reg, 0x00);
    push_u32(&mut reg, 0x8000_0000);
    push_prop_bytes(&mut st, str_reg, &reg);

    push_u32(&mut st, 0x2);
    push_u32(&mut st, 0x2);
    push_u32(&mut st, 0x9);

    write_header(&mut buf, &st, strings);
    buf
}

fn build_dtb_with_children() -> Vec<u8> {
    let mut buf = Vec::new();

    let strings = b"#address-cells\0#size-cells\0device_type\0reg\0ranges\0";
    let str_addr_cells: u32 = 0;
    let str_size_cells: u32 = 15;
    let str_device_type: u32 = 27;
    let str_reg: u32 = 39;
    let str_ranges: u32 = 43;

    let mut st = Vec::new();

    push_u32(&mut st, 0x1);
    push_u32(&mut st, 0x0);

    push_prop_u32(&mut st, str_addr_cells, 2);
    push_prop_u32(&mut st, str_size_cells, 1);

    push_u32(&mut st, 0x1);
    st.extend_from_slice(b"memory@0\0");
    align4(&mut st);

    push_prop_bytes(&mut st, str_device_type, b"memory\0");

    let mut reg = Vec::new();
    push_u32(&mut reg, 0x00);
    push_u32(&mut reg, 0x0000_0000);
    push_u32(&mut reg, 0x4000_0000);
    push_prop_bytes(&mut st, str_reg, &reg);

    push_u32(&mut st, 0x2);

    push_u32(&mut st, 0x1);
    st.extend_from_slice(b"reserved-memory\0");
    align4(&mut st);

    push_prop_u32(&mut st, str_addr_cells, 2);
    push_prop_u32(&mut st, str_size_cells, 1);
    push_u32(&mut st, 0x3);
    push_u32(&mut st, 0);
    push_u32(&mut st, str_ranges);

    push_u32(&mut st, 0x1);
    st.extend_from_slice(b"rsv@10000000\0");
    align4(&mut st);

    let mut rsv_reg = Vec::new();
    push_u32(&mut rsv_reg, 0x00);
    push_u32(&mut rsv_reg, 0x1000_0000);
    push_u32(&mut rsv_reg, 0x1000);
    push_prop_bytes(&mut st, str_reg, &rsv_reg);

    push_u32(&mut st, 0x2);
    push_u32(&mut st, 0x2);

    push_u32(&mut st, 0x1);
    st.extend_from_slice(b"chosen\0");
    align4(&mut st);
    push_u32(&mut st, 0x2);

    push_u32(&mut st, 0x2);
    push_u32(&mut st, 0x9);

    write_header(&mut buf, &st, strings);
    buf
}

fn write_header(buf: &mut Vec<u8>, structure: &[u8], strings: &[u8]) {
    write_header_rsv(buf, structure, strings, &[]);
}

fn write_header_rsv(
    buf: &mut Vec<u8>,
    structure: &[u8],
    strings: &[u8],
    reservations: &[(u64, u64)],
) {
    let hdr: u32 = 40;
    let rsvmap = ((reservations.len() + 1) * 16) as u32;
    let off_rsvmap = hdr;
    let off_struct = off_rsvmap + rsvmap;
    let off_strings = off_struct + structure.len() as u32;
    let total = off_strings + strings.len() as u32;

    push_u32(buf, 0xD00D_FEED);
    push_u32(buf, total);
    push_u32(buf, off_struct);
    push_u32(buf, off_strings);
    push_u32(buf, off_rsvmap);
    push_u32(buf, 17);
    push_u32(buf, 16);
    push_u32(buf, 0);
    push_u32(buf, strings.len() as u32);
    push_u32(buf, structure.len() as u32);

    for &(address, size) in reservations {
        push_u64(buf, address);
        push_u64(buf, size);
    }

    buf.extend_from_slice(&[0u8; 16]);
    buf.extend_from_slice(structure);
    buf.extend_from_slice(strings);
}

fn push_u32(buf: &mut Vec<u8>, val: u32) {
    buf.extend_from_slice(&val.to_be_bytes());
}

fn push_u64(buf: &mut Vec<u8>, val: u64) {
    buf.extend_from_slice(&val.to_be_bytes());
}

fn push_prop_u32(buf: &mut Vec<u8>, name_off: u32, val: u32) {
    push_u32(buf, 0x3);
    push_u32(buf, 4);
    push_u32(buf, name_off);
    push_u32(buf, val);
}

fn push_prop_bytes(buf: &mut Vec<u8>, name_off: u32, val: &[u8]) {
    push_u32(buf, 0x3);
    push_u32(buf, val.len() as u32);
    push_u32(buf, name_off);
    buf.extend_from_slice(val);
    align4(buf);
}

fn align4(buf: &mut Vec<u8>) {
    while !buf.len().is_multiple_of(4) {
        buf.push(0);
    }
}

#[test]
fn root_and_children() {
    let dtb = build_dtb_with_children();
    let dt = DeviceTree::from_bytes(&dtb).unwrap();
    let root = dt.root().unwrap();

    let names: Vec<&str> = root.children().map(|n| n.name()).collect();

    assert_eq!(names, ["memory@0", "reserved-memory", "chosen"]);
}

#[test]
fn cells_size() {
    let dtb = build_dtb_with_children();
    let dt = DeviceTree::from_bytes(&dtb).unwrap();
    let root = dt.root().unwrap();

    let stride = root.cells_size().unwrap().stride();

    assert_eq!(stride, 3);
}

#[test]
fn memory_node_by_device_type() {
    let dtb = build_dtb_with_children();
    let dt = DeviceTree::from_bytes(&dtb).unwrap();
    let root = dt.root().unwrap();

    let mem: Vec<_> = root
        .children()
        .filter(|n| {
            n.prop("device_type")
                .and_then(|p| p.as_cstr().map(|s| s == "memory"))
                .unwrap_or(false)
        })
        .map(|n| n.name())
        .collect();

    assert_eq!(mem, ["memory@0"]);
}

#[test]
fn reg_single_entry() {
    let dtb = build_dtb_with_children();
    let dt = DeviceTree::from_bytes(&dtb).unwrap();
    let root = dt.root().unwrap();
    let cells = root.cells_size().unwrap();
    let mem = root.children().find(|n| n.name() == "memory@0").unwrap();
    let reg = mem.prop("reg").unwrap();

    let list: Vec<_> = reg
        .try_as_reg_list::<8>(cells)
        .unwrap()
        .into_iter()
        .map(|entry| span(&entry))
        .collect();

    assert_eq!(list, [(0x00, 0x4000_0000)]);
}

#[test]
fn first_reg_base_of_direct_child() {
    let dtb = build_dtb_with_children();
    let dt = DeviceTree::from_bytes(&dtb).unwrap();
    let root = dt.root().unwrap();
    let mem = root.children().find(|n| n.name() == "memory@0").unwrap();
    let rsv = dt.find("/reserved-memory").unwrap();
    let child = rsv.children().next().unwrap();
    let chosen = dt.find("/chosen").unwrap();

    let bases = (
        mem.first_reg_base(&root),
        child.first_reg_base(&rsv),
        chosen.first_reg_base(&root),
    );

    assert_eq!(bases, (Some(0x00), Some(0x1000_0000), None));
}

#[test]
fn find_path() {
    let dtb = build_dtb_with_children();
    let dt = DeviceTree::from_bytes(&dtb).unwrap();

    let names = [
        "/",
        "/memory@0",
        "/reserved-memory",
        "/chosen",
        "/nonexistent",
    ]
    .map(|path| dt.find(path).map(|node| node.name()));

    assert_eq!(
        names,
        [
            Some(""),
            Some("memory@0"),
            Some("reserved-memory"),
            Some("chosen"),
            None,
        ]
    );
}

#[test]
fn nested_children() {
    let dtb = build_dtb_with_children();
    let dt = DeviceTree::from_bytes(&dtb).unwrap();
    let rsv = dt.find("/reserved-memory").unwrap();
    let cells = rsv.cells_size().unwrap();

    let children: Vec<_> = rsv
        .children()
        .map(|child| {
            let reg = child
                .prop("reg")
                .unwrap()
                .try_as_reg_list::<4>(cells)
                .unwrap();
            let entries: Vec<_> = reg.into_iter().map(|entry| span(&entry)).collect();
            (child.name(), entries)
        })
        .collect();

    assert_eq!(children, [("rsv@10000000", vec![(0x1000_0000, 0x1000)])]);
}

#[test]
fn properties_iteration() {
    let dtb = build_dtb_with_children();
    let dt = DeviceTree::from_bytes(&dtb).unwrap();
    let root = dt.root().unwrap();
    let mem = root.children().find(|n| n.name() == "memory@0").unwrap();

    let props: Vec<&str> = mem.properties().map(|p| p.name()).collect();

    assert_eq!(props, ["device_type", "reg"]);
}

#[test]
fn reg_two_banks_stride4() {
    let dtb = build_dtb_two_banks();
    let dt = DeviceTree::from_bytes(&dtb).unwrap();
    let root = dt.root().unwrap();
    let mem = root.children().next().unwrap();
    let reg = mem.prop("reg").unwrap();

    let cells = root.cells_size().unwrap();
    let stride = cells.stride();
    let value_len = reg.value().len();
    let list: Vec<_> = reg
        .try_as_reg_list::<8>(cells)
        .unwrap()
        .into_iter()
        .map(|entry| span(&entry))
        .collect();

    assert_eq!(stride, 4);
    assert_eq!(value_len, 32);
    assert_eq!(
        list,
        [(0x8000_0000, 0x8000_0000), (0x1_0000_0000, 0x8000_0000)]
    );
}

#[test]
fn reg_list_n_limits_result() {
    let dtb = build_dtb_two_banks();
    let dt = DeviceTree::from_bytes(&dtb).unwrap();
    let root = dt.root().unwrap();
    let cells = root.cells_size().unwrap();
    let mem = root.children().next().unwrap();
    let reg = mem.prop("reg").unwrap();

    let full: Vec<_> = reg
        .try_as_reg_list::<8>(cells)
        .unwrap()
        .into_iter()
        .map(|entry| span(&entry))
        .collect();
    let limited: Vec<_> = reg
        .try_as_reg_list::<1>(cells)
        .unwrap()
        .into_iter()
        .map(|entry| span(&entry))
        .collect();

    assert_eq!(full.len(), 2);
    assert_eq!(limited, &full[..1]);
}

const EMPTY_REG_TREE: &[Token<'static>] = &fdt_test::tree! {
    #address-cells = <1>;
    #size-cells = <1>;
    memory@1000 {
        device_type = "memory";
        reg = <0x1000 0x1000 0x3000 0x0 0x5000 0x1000>;
    };
};

fn empty_reg_entry_tree() -> Vec<u8> {
    fdt_test::build(EMPTY_REG_TREE)
}

#[test]
fn an_empty_reg_entry_is_skipped_by_the_list() {
    let dtb = empty_reg_entry_tree();
    let dt = DeviceTree::from_bytes(&dtb).unwrap();
    let root = dt.root().unwrap();
    let reg = root.children().next().unwrap().prop("reg").unwrap();

    let list: Vec<_> = reg
        .try_as_reg_list::<8>(root.cells_size().unwrap())
        .unwrap()
        .into_iter()
        .map(|entry| span(&entry))
        .collect();

    assert_eq!(list, [(0x1000, 0x1000), (0x5000, 0x1000)]);
}

#[test]
fn an_empty_reg_entry_keeps_the_index_of_the_next_one() {
    let dtb = empty_reg_entry_tree();
    let dt = DeviceTree::from_bytes(&dtb).unwrap();
    let root = dt.root().unwrap();
    let cells = root.cells_size().unwrap();
    let reg = root.children().next().unwrap().prop("reg").unwrap();

    let entries = [1, 2].map(|index| reg.try_as_reg(cells, index).map(|entry| span(&entry)));

    assert_eq!(entries, [None, Some((0x5000, 0x1000))]);
}

fn build_dtb_with_reservations(reservations: &[(u64, u64)]) -> Vec<u8> {
    let mut buf = Vec::new();
    let strings = b"\0";

    let mut st = Vec::new();
    push_u32(&mut st, 0x1);
    push_u32(&mut st, 0x0);
    push_u32(&mut st, 0x2);
    push_u32(&mut st, 0x9);

    write_header_rsv(&mut buf, &st, strings, reservations);
    buf
}

fn build_dtb_reserved_mixed() -> Vec<u8> {
    let mut buf = Vec::new();

    let strings = b"#address-cells\0#size-cells\0reg\0size\0";
    let str_addr_cells: u32 = 0;
    let str_size_cells: u32 = 15;
    let str_reg: u32 = 27;
    let str_size: u32 = 31;

    let mut st = Vec::new();

    push_u32(&mut st, 0x1);
    push_u32(&mut st, 0x0);
    push_prop_u32(&mut st, str_addr_cells, 2);
    push_prop_u32(&mut st, str_size_cells, 1);

    push_u32(&mut st, 0x1);
    st.extend_from_slice(b"reserved-memory\0");
    align4(&mut st);
    push_prop_u32(&mut st, str_addr_cells, 2);
    push_prop_u32(&mut st, str_size_cells, 1);

    push_u32(&mut st, 0x1);
    st.extend_from_slice(b"static@20000000\0");
    align4(&mut st);
    let mut reg = Vec::new();
    push_u32(&mut reg, 0x00);
    push_u32(&mut reg, 0x2000_0000);
    push_u32(&mut reg, 0x1000);
    push_prop_bytes(&mut st, str_reg, &reg);
    push_u32(&mut st, 0x2);

    push_u32(&mut st, 0x1);
    st.extend_from_slice(b"dynamic\0");
    align4(&mut st);
    push_prop_u32(&mut st, str_size, 0x4000);
    push_u32(&mut st, 0x2);

    push_u32(&mut st, 0x2);
    push_u32(&mut st, 0x2);
    push_u32(&mut st, 0x9);

    write_header(&mut buf, &st, strings);
    buf
}

#[test]
fn mem_reservations_yields_entries_until_terminator() {
    let dtb = build_dtb_with_reservations(&[(0x1000_0000, 0x2000), (0xA000_0000, 0x4000)]);
    let dt = DeviceTree::from_bytes(&dtb).unwrap();

    let list: Vec<_> = dt
        .memory_reservations()
        .map(|reservation| span(&reservation.range))
        .collect();

    assert_eq!(list, [(0x1000_0000, 0x2000), (0xA000_0000, 0x4000)]);
}

#[test]
fn an_empty_reservation_is_skipped() {
    let dtb = build_dtb_with_reservations(&[
        (0x1000_0000, 0x2000),
        (0x3000_0000, 0),
        (0xA000_0000, 0x4000),
    ]);
    let dt = DeviceTree::from_bytes(&dtb).unwrap();

    let list: Vec<_> = dt
        .memory_reservations()
        .map(|reservation| span(&reservation.range))
        .collect();

    assert_eq!(list, [(0x1000_0000, 0x2000), (0xA000_0000, 0x4000)]);
}

#[test]
fn mem_reservations_empty_when_block_has_only_terminator() {
    let dtb = build_dtb_with_reservations(&[]);
    let dt = DeviceTree::from_bytes(&dtb).unwrap();

    let count = dt.memory_reservations().count();

    assert_eq!(count, 0);
}

#[test]
fn mem_reservations_stops_at_buffer_end() {
    let mut dtb = fdt_test::build(&[]);
    let reservations_at = dtb.len() as u32;
    push_u64(&mut dtb, 0x1000_0000);
    push_u64(&mut dtb, 0x2000);
    let total = (dtb.len() as u32).to_be_bytes();
    dtb[4..8].copy_from_slice(&total);
    dtb[16..20].copy_from_slice(&reservations_at.to_be_bytes());
    let dt = DeviceTree::from_bytes(&dtb).unwrap();

    let list: Vec<_> = dt
        .memory_reservations()
        .map(|reservation| span(&reservation.range))
        .collect();

    assert_eq!(list, [(0x1000_0000, 0x2000)]);
}

#[test]
fn reserved_memory_dynamic_child_has_size_but_no_reg() {
    let dtb = build_dtb_reserved_mixed();
    let dt = DeviceTree::from_bytes(&dtb).unwrap();
    let reserved = dt.find("/reserved-memory").unwrap();
    let dynamic = reserved
        .children()
        .find(|node| node.name() == "dynamic")
        .unwrap();

    let present = ["reg", "size"].map(|name| dynamic.prop(name).is_some());

    assert_eq!(present, [false, true]);
}

#[test]
fn reserved_memory_ranges_yields_static_only() {
    let dtb = build_dtb_reserved_mixed();
    let dt = DeviceTree::from_bytes(&dtb).unwrap();

    let ranges: Vec<_> = reserved_memory_ranges(&dt)
        .unwrap()
        .map(|reserved| (span(&reserved.range), reserved.no_map))
        .collect();

    assert_eq!(ranges, [((0x2000_0000, 0x1000), false)]);
}

#[test]
fn find_ram_regions_yields_both_banks() {
    let dtb = build_dtb_two_banks();
    let dt = DeviceTree::from_bytes(&dtb).unwrap();

    let banks: Vec<_> = find_ram_regions(&dt)
        .unwrap()
        .map(|bank| span(&bank))
        .collect();

    assert_eq!(
        banks,
        [(0x8000_0000, 0x8000_0000), (0x1_0000_0000, 0x8000_0000)]
    );
}

#[test]
fn reserved_memory_ranges_none_without_node() {
    let dtb = build_dtb_two_banks();
    let dt = DeviceTree::from_bytes(&dtb).unwrap();

    let found = reserved_memory_ranges(&dt).is_some();

    assert!(!found);
}

#[test]
fn from_bytes_rejects_invalid_magic() {
    let mut dtb = build_dtb_with_children();
    dtb[0] ^= 0xFF;

    let parsed = DeviceTree::from_bytes(&dtb);

    assert!(matches!(parsed, Err(DtError::InvalidMagic(_))));
}

#[test]
fn from_bytes_rejects_truncated_header() {
    let dtb = build_dtb_with_children();
    let short = &dtb[..10];

    let parsed = DeviceTree::from_bytes(short);

    assert!(matches!(
        parsed,
        Err(DtError::Incomplete {
            total_size: 40,
            actual: 10,
        })
    ));
}

#[test]
fn from_bytes_rejects_inflated_total_size() {
    let mut dtb = build_dtb_with_children();
    let actual_size = dtb.len();
    let inflated = (actual_size as u32 + 4096).to_be_bytes();
    dtb[4..8].copy_from_slice(&inflated);

    let parsed = DeviceTree::from_bytes(&dtb);

    assert!(matches!(
        parsed,
        Err(DtError::Incomplete { total_size, actual })
            if total_size == actual_size + 4096 && actual == actual_size
    ));
}

#[test]
fn a_header_before_version_17_bounds_the_structure_by_the_blob() {
    let mut dtb = fdt_test::build(PATH_TREE);
    dtb[20..24].copy_from_slice(&16u32.to_be_bytes());
    dtb[36..40].copy_from_slice(&0u32.to_be_bytes());

    let walked = DeviceTree::from_bytes(&dtb).map(|tree| tree.walk().count());

    assert!(matches!(walked, Ok(6)));
}

#[test]
fn a_version_outside_2_to_17_is_unsupported() {
    let mut older = fdt_test::build(&[]);
    older[20..24].copy_from_slice(&1u32.to_be_bytes());
    let mut newer = fdt_test::build(&[]);
    newer[24..28].copy_from_slice(&18u32.to_be_bytes());

    let older_parsed = DeviceTree::from_bytes(&older).map(drop);
    let newer_parsed = DeviceTree::from_bytes(&newer).map(drop);

    assert!(matches!(
        older_parsed,
        Err(DtError::UnsupportedVersion { version: 1, .. })
    ));
    assert!(matches!(
        newer_parsed,
        Err(DtError::UnsupportedVersion {
            last_compatible: 18,
            ..
        })
    ));
}

#[test]
fn a_property_length_past_the_structure_block_is_rejected() {
    let mut st = Vec::new();
    push_u32(&mut st, 0x1);
    push_u32(&mut st, 0x0);
    push_u32(&mut st, 0x3);
    push_u32(&mut st, 16);
    push_u32(&mut st, 0);
    push_u32(&mut st, 0xDEAD_BEEF);
    push_u32(&mut st, 0x2);
    push_u32(&mut st, 0x9);
    let mut dtb = Vec::new();
    write_header(&mut dtb, &st, b"reg\0");

    let parsed = DeviceTree::from_bytes(&dtb);

    assert!(matches!(parsed, Err(DtError::Malformed { .. })));
}

#[test]
fn a_property_name_without_terminator_in_the_strings_block_is_rejected() {
    let mut st = Vec::new();
    push_u32(&mut st, 0x1);
    push_u32(&mut st, 0x0);
    push_prop_u32(&mut st, 0, 7);
    push_u32(&mut st, 0x2);
    push_u32(&mut st, 0x9);
    let mut dtb = Vec::new();
    write_header(&mut dtb, &st, b"reg");

    let parsed = DeviceTree::from_bytes(&dtb);

    assert!(matches!(parsed, Err(DtError::Malformed { .. })));
}

#[test]
fn a_structure_block_cut_before_its_end_token_is_rejected() {
    let mut st = Vec::new();
    push_u32(&mut st, 0x1);
    push_u32(&mut st, 0x0);
    push_prop_u32(&mut st, 0, 7);
    let mut dtb = Vec::new();
    write_header(&mut dtb, &st, b"reg\0");

    let parsed = DeviceTree::from_bytes(&dtb);

    assert!(matches!(parsed, Err(DtError::Malformed { .. })));
}

#[test]
fn an_unknown_token_between_nodes_is_rejected() {
    let mut st = Vec::new();
    push_u32(&mut st, 0x1);
    push_u32(&mut st, 0x0);
    push_u32(&mut st, 0x1);
    st.extend_from_slice(b"a\0\0\0");
    push_u32(&mut st, 0x2);
    push_u32(&mut st, 0x7);
    push_u32(&mut st, 0x1);
    st.extend_from_slice(b"b\0\0\0");
    push_u32(&mut st, 0x2);
    push_u32(&mut st, 0x2);
    push_u32(&mut st, 0x9);
    let mut dtb = Vec::new();
    write_header(&mut dtb, &st, b"");

    let parsed = DeviceTree::from_bytes(&dtb);

    assert!(matches!(parsed, Err(DtError::Malformed { .. })));
}

fn build_dtb_with_aliases_and_bus() -> Vec<u8> {
    let mut strings: Vec<u8> = Vec::new();
    let mut intern = |name: &str| -> u32 {
        let off = strings.len() as u32;
        strings.extend_from_slice(name.as_bytes());
        strings.push(0);
        off
    };
    let s_serial0 = intern("serial0");
    let s_addr = intern("#address-cells");
    let s_size = intern("#size-cells");
    let s_ranges = intern("ranges");
    let s_reg = intern("reg");

    let mut st = Vec::new();
    push_u32(&mut st, 0x1);
    push_u32(&mut st, 0x0);

    push_u32(&mut st, 0x1);
    st.extend_from_slice(b"aliases\0");
    align4(&mut st);
    push_prop_bytes(&mut st, s_serial0, b"/soc/serial@1000\0");
    push_u32(&mut st, 0x2);

    push_u32(&mut st, 0x1);
    st.extend_from_slice(b"soc\0");
    align4(&mut st);
    push_prop_u32(&mut st, s_addr, 1);
    push_prop_u32(&mut st, s_size, 1);
    let mut ranges = Vec::new();
    push_u32(&mut ranges, 0x0);
    push_u32(&mut ranges, 0x0);
    push_u32(&mut ranges, 0x1000_0000);
    push_u32(&mut ranges, 0x0010_0000);
    push_prop_bytes(&mut st, s_ranges, &ranges);

    push_u32(&mut st, 0x1);
    st.extend_from_slice(b"serial@1000\0");
    align4(&mut st);
    let mut reg = Vec::new();
    push_u32(&mut reg, 0x1000);
    push_u32(&mut reg, 0x100);
    push_prop_bytes(&mut st, s_reg, &reg);
    push_u32(&mut st, 0x2);

    push_u32(&mut st, 0x2);
    push_u32(&mut st, 0x2);
    push_u32(&mut st, 0x9);

    let mut buf = Vec::new();
    write_header(&mut buf, &st, &strings);
    buf
}

#[test]
fn find_by_alias_resolves_to_node() {
    let dtb = build_dtb_with_aliases_and_bus();
    let dt = DeviceTree::from_bytes(&dtb).unwrap();
    let serial = dt.find("/soc/serial@1000").unwrap().key();

    let found = ["serial0", "nonexistent_alias"]
        .map(|alias| dt.find(alias).map(|node| (node.name(), node.key())));

    assert_eq!(found, [Some(("serial@1000", serial)), None]);
}

fn build_dtb_with_scalar_props() -> Vec<u8> {
    let mut strings: Vec<u8> = Vec::new();
    let mut intern = |name: &str| -> u32 {
        let off = strings.len() as u32;
        strings.extend_from_slice(name.as_bytes());
        strings.push(0);
        off
    };
    let s4 = intern("val4");
    let s8 = intern("val8");
    let s3 = intern("val3");

    let mut st = Vec::new();
    push_u32(&mut st, 0x1);
    push_u32(&mut st, 0x0);
    push_prop_bytes(&mut st, s4, &0x1234_5678u32.to_be_bytes());
    push_prop_bytes(&mut st, s8, &0x1122_3344_5566_7788u64.to_be_bytes());
    push_prop_bytes(&mut st, s3, &[0xAA, 0xBB, 0xCC]);
    push_u32(&mut st, 0x2);
    push_u32(&mut st, 0x9);

    let mut buf = Vec::new();
    write_header(&mut buf, &st, &strings);
    buf
}

#[test]
fn property_scalar_conversions() {
    let dtb = build_dtb_with_scalar_props();
    let dt = DeviceTree::from_bytes(&dtb).unwrap();
    let root = dt.root().unwrap();
    let v4 = root.prop("val4").unwrap();
    let v8 = root.prop("val8").unwrap();
    let v3 = root.prop("val3").unwrap();

    let four = (v4.as_usize(), v4.try_as_u32(0), v4.try_as_u64(0));
    let eight = (v8.try_as_u64(0), v8.as_usize());
    let three = (v3.as_usize(), v3.try_as_u32(0), v3.try_as_u64(0));

    assert_eq!(four, (0x1234_5678, Some(0x1234_5678), None));
    assert_eq!(eight, (Some(0x1122_3344_5566_7788), 0x1122_3344_5566_7788));
    assert_eq!(three, (0, None, None));
}

fn build_dtb_deeply_nested() -> Vec<u8> {
    let strings = b"\0";
    let mut st = Vec::new();
    push_u32(&mut st, 0x1);
    push_u32(&mut st, 0x0);
    for name in [b"a\0".as_slice(), b"b\0", b"c\0", b"leaf\0"] {
        push_u32(&mut st, 0x1);
        st.extend_from_slice(name);
        align4(&mut st);
    }
    for _ in 0..5 {
        push_u32(&mut st, 0x2);
    }
    push_u32(&mut st, 0x9);

    let mut buf = Vec::new();
    write_header(&mut buf, &st, strings);
    buf
}

#[test]
fn find_traverses_more_than_two_levels() {
    let dtb = build_dtb_deeply_nested();
    let dt = DeviceTree::from_bytes(&dtb).unwrap();
    let a = dt.find("/a").unwrap();

    let found =
        ["/a/b/c/leaf", "/a/b/c", "/a/b/x"].map(|path| dt.find(path).map(|node| node.name()));
    let descended = a
        .children()
        .next()
        .and_then(|b| b.children().next())
        .and_then(|c| c.children().next())
        .map(|leaf| (leaf.name(), leaf.children().count()));

    assert_eq!(found, [Some("leaf"), Some("c"), None]);
    assert_eq!(descended, Some(("leaf", 0)));
}

#[test]
fn the_walk_lists_every_node_with_its_depth_in_description_order() {
    let dtb = fdt_test::build(PATH_TREE);
    let dt = DeviceTree::from_bytes(&dtb).unwrap();

    let walked: Vec<_> = dt
        .walk()
        .map(|(depth, node)| (depth, node.name()))
        .collect();

    assert_eq!(
        walked,
        [
            (0, ""),
            (1, "aliases"),
            (1, "soc"),
            (2, "serial@1000"),
            (2, "off"),
            (3, "leaf"),
        ]
    );
}

#[test]
fn only_a_node_without_status_or_with_okay_is_available() {
    let dtb = fdt_test::build(&[
        Token::Node("absent"),
        Token::End,
        Token::Node("okay"),
        Token::Strings("status", &["okay"]),
        Token::End,
        Token::Node("ok"),
        Token::Strings("status", &["ok"]),
        Token::End,
        Token::Node("padded"),
        Token::Bytes("status", b"okay\0\0"),
        Token::End,
        Token::Node("disabled"),
        Token::Strings("status", &["disabled"]),
        Token::End,
        Token::Node("fail"),
        Token::Strings("status", &["fail"]),
        Token::End,
    ]);
    let dt = DeviceTree::from_bytes(&dtb).unwrap();

    let available: Vec<_> = dt
        .root()
        .unwrap()
        .children()
        .filter(NodeExt::is_available)
        .map(|node| node.name())
        .collect();

    assert_eq!(available, ["absent", "okay", "ok", "padded"]);
}

#[test]
fn a_string_value_ends_at_its_first_nul() {
    let dtb = fdt_test::build(&[
        Token::Bytes("terminated", b"serial\0"),
        Token::Bytes("two", b"serial\0uart\0"),
        Token::Bytes("unterminated", b"serial"),
        Token::Bytes("empty", b""),
        Token::Bytes("binary", b"\xff\0"),
    ]);
    let dt = DeviceTree::from_bytes(&dtb).unwrap();
    let root = dt.root().unwrap();

    let texts = ["terminated", "two", "unterminated", "empty", "binary"]
        .map(|name| root.prop(name).unwrap().as_cstr());

    assert_eq!(texts, [Some("serial"), Some("serial"), None, None, None]);
}

#[test]
fn a_string_list_skips_empty_strings_and_is_checked_as_a_whole() {
    let dtb = fdt_test::build(&[
        Token::Strings("list", &["arm,pl031", "arm,primecell"]),
        Token::Bytes("padded", b"arm,pl031\0\0"),
        Token::Bytes("unterminated", b"arm,pl031\0arm"),
        Token::Bytes("binary", b"arm,pl031\0\xff\0"),
    ]);
    let dt = DeviceTree::from_bytes(&dtb).unwrap();
    let root = dt.root().unwrap();

    let lists = ["list", "padded", "unterminated", "binary"].map(|name| {
        root.prop(name)
            .unwrap()
            .into_string_list_iter()
            .map(Iterator::collect::<Vec<_>>)
    });

    assert_eq!(
        lists,
        [
            Some(vec!["arm,pl031", "arm,primecell"]),
            Some(vec!["arm,pl031"]),
            None,
            None,
        ]
    );
}

const PATH_TREE: &[Token<'static>] = &fdt_test::tree! {
    aliases {
        serial0 = "/soc/serial@1000";
    };
    soc {
        serial@1000 {};
        off {
            status = "disabled";
            leaf {};
        };
    };
};

#[test]
fn the_available_path_holds_the_node_and_its_ancestors_from_the_root() {
    let dtb = fdt_test::build(PATH_TREE);
    let dt = DeviceTree::from_bytes(&dtb).unwrap();

    let names = ["/soc/serial@1000", "/"].map(|path| {
        available_path(&dt, path).map(|found| {
            (
                found.node().name(),
                found.ancestors().iter().map(Node::name).collect::<Vec<_>>(),
            )
        })
    });

    assert_eq!(
        names,
        [Some(("serial@1000", vec!["", "soc"])), Some(("", vec![]))]
    );
}

#[test]
fn a_node_under_a_disabled_node_has_a_path_but_no_available_path() {
    let dtb = fdt_test::build(PATH_TREE);
    let dt = DeviceTree::from_bytes(&dtb).unwrap();

    let found = ["/soc/off", "/soc/off/leaf"].map(|path| {
        (
            node_path(&dt, path).is_some(),
            available_path(&dt, path).is_some(),
        )
    });

    assert_eq!(found, [(true, false), (true, false)]);
}

#[test]
fn an_alias_an_empty_component_or_a_missing_name_finds_no_node() {
    let dtb = fdt_test::build(PATH_TREE);
    let dt = DeviceTree::from_bytes(&dtb).unwrap();

    let found = ["serial0", "/soc//serial@1000", "/soc/serial@2000"]
        .map(|path| node_path(&dt, path).is_some());

    assert_eq!(found, [false; 3]);
}

#[test]
fn a_node_past_the_longest_path_has_no_path() {
    let path = |buses| format!("{}/device", "/bus".repeat(buses));
    let longest = build_dtb_with_bus_chain(BUS_PATH_MAX_NODES - 2);
    let past = build_dtb_with_bus_chain(BUS_PATH_MAX_NODES - 1);
    let longest = DeviceTree::from_bytes(&longest).unwrap();
    let past = DeviceTree::from_bytes(&past).unwrap();

    let longest_found = node_path(&longest, &path(BUS_PATH_MAX_NODES - 2)).is_some();
    let past_found = node_path(&past, &path(BUS_PATH_MAX_NODES - 1)).is_some();

    assert!(longest_found);
    assert!(!past_found);
}

fn build_dtb_with_buses() -> Vec<u8> {
    fdt_test::build(&fdt_test::tree! {
        #address-cells = <2>;
        #size-cells = <2>;
        identity {
            #address-cells = <1>;
            #size-cells = <1>;
            ranges;
            dev {
                reg = <0x1000 0x100>;
            };
        };
        shifted {
            #address-cells = <1>;
            #size-cells = <1>;
            ranges = <0x0 0x0 0x1000_0000 0x10_0000>;
            dev {
                reg = <0x2000 0x1000>;
            };
            tail {
                reg = <0xf_f800 0x1000>;
            };
        };
        split {
            #address-cells = <1>;
            #size-cells = <1>;
            ranges = <0x0 0x0 0x1000_0000 0x1000 0x10_0000 0x0 0x2000_0000 0x1000>;
            dev {
                reg = <0x10_0800 0x100>;
            };
        };
        closed {
            #address-cells = <1>;
            #size-cells = <1>;
            dev {
                reg = <0x40 0x10>;
            };
        };
        outer {
            #address-cells = <1>;
            #size-cells = <1>;
            ranges = <0x0 0x0 0x4000_0000 0x100_0000>;
            inner {
                #address-cells = <1>;
                #size-cells = <1>;
                ranges = <0x0 0x10_0000 0x1_0000>;
                dev {
                    reg = <0x20 0x10>;
                };
            };
        };
        top {
            #address-cells = <1>;
            #size-cells = <1>;
            ranges = <0x0 0xffff_ffff 0xffff_f000 0x10_0000>;
            dev {
                reg = <0x2000 0x1000>;
            };
        };
        pci {
            #address-cells = <3>;
            #size-cells = <2>;
            ranges = <0x0200_0000 0x0 0x0 0x0 0x3000_0000 0x0 0x10_0000>;
            dev {
                reg = <0x0 0x0 0x1000 0x0 0x100>;
            };
        };
    })
}

fn bus_path<'a>(dt: &'a DeviceTree<'a>, device: &str) -> Vec<Node<'a>> {
    let (buses, _) = device.rsplit_once('/').unwrap();
    let mut path = vec![dt.root().unwrap()];
    for name in buses.split('/').filter(|name| !name.is_empty()) {
        let bus = path
            .last()
            .unwrap()
            .children()
            .find(|child| child.name() == name);
        path.push(bus.unwrap());
    }
    path
}

fn first_window(bus: &Node<'_>, device: &Node<'_>) -> MemoryRange<usize> {
    let cells = bus.cells_size().unwrap();
    let reg = device
        .prop("reg")
        .unwrap()
        .try_as_reg_list::<4>(cells)
        .unwrap();
    *reg.get(0).unwrap()
}

fn translated_first_window(dt: &DeviceTree<'_>, device: &str) -> Option<(usize, usize)> {
    let path = bus_path(dt, device);
    let window = first_window(path.last()?, &dt.find(device)?);
    translate_window(&path, window).map(|window| span(&window))
}

#[test]
fn an_empty_ranges_keeps_the_window() {
    let dtb = build_dtb_with_buses();
    let dt = DeviceTree::from_bytes(&dtb).unwrap();

    let window = translated_first_window(&dt, "/identity/dev");

    assert_eq!(window, Some((0x1000, 0x100)));
}

#[test]
fn a_ranges_entry_shifts_the_window_into_the_parent_space() {
    let dtb = build_dtb_with_buses();
    let dt = DeviceTree::from_bytes(&dtb).unwrap();

    let window = translated_first_window(&dt, "/shifted/dev");

    assert_eq!(window, Some((0x1000_2000, 0x1000)));
}

#[test]
fn the_window_is_translated_by_the_entry_that_contains_it() {
    let dtb = build_dtb_with_buses();
    let dt = DeviceTree::from_bytes(&dtb).unwrap();

    let window = translated_first_window(&dt, "/split/dev");

    assert_eq!(window, Some((0x2000_0800, 0x100)));
}

#[test]
fn a_window_past_the_end_of_the_entry_is_untranslatable() {
    let dtb = build_dtb_with_buses();
    let dt = DeviceTree::from_bytes(&dtb).unwrap();

    let window = translated_first_window(&dt, "/shifted/tail");

    assert_eq!(window, None);
}

#[test]
fn a_window_behind_a_bus_without_ranges_is_untranslatable() {
    let dtb = build_dtb_with_buses();
    let dt = DeviceTree::from_bytes(&dtb).unwrap();

    let window = translated_first_window(&dt, "/closed/dev");

    assert_eq!(window, None);
}

#[test]
fn nested_buses_compose_their_ranges() {
    let dtb = build_dtb_with_buses();
    let dt = DeviceTree::from_bytes(&dtb).unwrap();

    let window = translated_first_window(&dt, "/outer/inner/dev");

    assert_eq!(window, Some((0x4010_0020, 0x10)));
}

#[test]
fn a_translated_window_past_the_address_width_is_untranslatable() {
    let dtb = build_dtb_with_buses();
    let dt = DeviceTree::from_bytes(&dtb).unwrap();

    let window = translated_first_window(&dt, "/top/dev");

    assert_eq!(window, None);
}

#[test]
fn a_bus_with_three_address_cells_is_untranslatable() {
    let dtb = build_dtb_with_buses();
    let dt = DeviceTree::from_bytes(&dtb).unwrap();

    let window = translated_first_window(&dt, "/pci/dev");

    assert_eq!(window, None);
}

fn build_dtb_with_carveouts() -> Vec<u8> {
    fdt_test::build(&fdt_test::tree! {
        #address-cells = <1>;
        #size-cells = <1>;
        memory@80000000 {
            reg = <0x8000_0000 0x1000_0000>;
        };
        reserved-memory {
            #address-cells = <1>;
            #size-cells = <1>;
            ranges;
            carveout@84000000 {
                reg = <0x8400_0000 0x10_0000>;
                no-map;
            };
            ramoops@88000000 {
                reg = <0x8800_0000 0x10_0000>;
            };
        };
    })
}

fn is_admissible(offset: usize, size: usize) -> bool {
    let dtb = build_dtb_with_carveouts();
    let dt = DeviceTree::from_bytes(&dtb).unwrap();

    let window = MemoryRange::new(offset, NonZeroUsize::new(size).unwrap()).unwrap();

    is_window_admissible(&dt, window)
}

#[test]
fn reserved_memory_ranges_report_no_map() {
    let dtb = build_dtb_with_carveouts();
    let dt = DeviceTree::from_bytes(&dtb).unwrap();

    let ranges: Vec<_> = reserved_memory_ranges(&dt)
        .unwrap()
        .map(|reserved| (reserved.range.start(), reserved.no_map))
        .collect();

    assert_eq!(ranges, [(0x8400_0000, true), (0x8800_0000, false)]);
}

#[test]
fn a_window_outside_ram_is_admissible() {
    let admissible = is_admissible(0x0900_0000, 0x1000);

    assert!(admissible);
}

#[test]
fn a_window_inside_a_no_map_region_is_admissible() {
    let admissible = is_admissible(0x8400_0000, 0x10_0000);

    assert!(admissible);
}

#[test]
fn a_window_over_plain_ram_is_rejected() {
    let admissible = is_admissible(0x8200_0000, 0x1000);

    assert!(!admissible);
}

#[test]
fn a_window_across_a_no_map_edge_is_rejected() {
    let admissible = is_admissible(0x840f_f000, 0x2000);

    assert!(!admissible);
}

#[test]
fn a_window_inside_a_mapped_reservation_is_rejected() {
    let admissible = is_admissible(0x8800_0000, 0x1000);

    assert!(!admissible);
}

const DEVICES_TREE: &[Token<'static>] = &fdt_test::tree! {
    #address-cells = <1>;
    #size-cells = <1>;
    uart@1000 {
        compatible;
        reg = <0x1000 0x100>;
    };
    claimed@2000 {
        compatible;
        #address-cells = <1>;
        #size-cells = <1>;
        ranges;
        reg = <0x2000 0x1000>;
        child@3000 {
            compatible;
            reg = <0x3000 0x1000>;
        };
    };
    soc {
        compatible;
        #address-cells = <1>;
        #size-cells = <1>;
        ranges = <0x0 0x1000_0000 0x10_0000>;
        timer@4000 {
            compatible;
            reg = <0x4000 0x100 0x5000 0x0>;
        };
        serial-bus@6000 {
            compatible;
            #address-cells = <1>;
            #size-cells = <1>;
            reg = <0x6000 0x100>;
            device@0 {
                compatible;
                reg = <0x0 0x10>;
            };
        };
    };
    reserved-memory {
        #address-cells = <1>;
        #size-cells = <1>;
        ranges;
        pool@8000000 {
            compatible;
            reg = <0x800_0000 0x10_0000>;
        };
    };
    chosen {
        #address-cells = <1>;
        #size-cells = <1>;
        ranges;
        framebuffer@9000 {
            compatible;
            reg = <0x9000 0x2000>;
        };
    };
};

fn windows_excluding(dtb: &[u8], excluded: &str) -> Vec<(usize, usize, bool)> {
    let dt = DeviceTree::from_bytes(dtb).unwrap();

    device_windows(dt.root().unwrap(), |node| node.name() == excluded)
        .map(|window| {
            let (offset, size) = span(&window.window);
            (offset, size, window.excluded)
        })
        .collect()
}

#[test]
fn device_windows_are_translated_into_the_root_space() {
    let dtb = fdt_test::build(DEVICES_TREE);

    let windows = windows_excluding(&dtb, "");

    assert_eq!(
        windows,
        [
            (0x1000, 0x100, false),
            (0x2000, 0x1000, false),
            (0x3000, 0x1000, false),
            (0x1000_4000, 0x100, false),
            (0x1000_6000, 0x100, false),
            (0x9000, 0x2000, false),
        ]
    );
}

#[test]
fn an_excluded_node_and_its_subtree_give_marked_windows() {
    let dtb = fdt_test::build(DEVICES_TREE);

    let windows = windows_excluding(&dtb, "claimed@2000");

    assert_eq!(
        windows,
        [
            (0x1000, 0x100, false),
            (0x2000, 0x1000, true),
            (0x3000, 0x1000, true),
            (0x1000_4000, 0x100, false),
            (0x1000_6000, 0x100, false),
            (0x9000, 0x2000, false)
        ]
    );
}

fn build_dtb_with_bus_chain(buses: usize) -> Vec<u8> {
    let bus = [
        Token::Node("bus"),
        Token::Cells("#address-cells", &[1]),
        Token::Cells("#size-cells", &[1]),
        Token::Cells("ranges", &[]),
    ];
    let device = [
        Token::Node("device"),
        Token::Cells("compatible", &[]),
        Token::Cells("reg", &[0x1000, 0x100]),
        Token::End,
    ];

    let mut tokens = vec![
        Token::Cells("#address-cells", &[1]),
        Token::Cells("#size-cells", &[1]),
    ];
    for _ in 0..buses {
        tokens.extend_from_slice(&bus);
    }
    tokens.extend_from_slice(&device);
    tokens.extend((0..buses).map(|_| Token::End));
    fdt_test::build(&tokens)
}

#[test]
fn a_device_under_the_longest_bus_path_has_windows() {
    let dtb = build_dtb_with_bus_chain(BUS_PATH_MAX_NODES - 1);

    let windows = windows_excluding(&dtb, "");

    assert_eq!(windows, [(0x1000, 0x100, false)]);
}

#[test]
fn a_device_past_the_longest_bus_path_has_no_windows() {
    let dtb = build_dtb_with_bus_chain(BUS_PATH_MAX_NODES);

    let windows = windows_excluding(&dtb, "");

    assert!(windows.is_empty());
}

#[test]
fn reserved_memory_children_have_no_windows() {
    let dtb = fdt_test::build(DEVICES_TREE);

    let pool_listed = windows_excluding(&dtb, "")
        .iter()
        .any(|(offset, _, _)| *offset == 0x800_0000);

    assert!(!pool_listed);
}

const REFERENCE_TREE: &[Token<'static>] = &fdt_test::tree! {
    soc {
        pinctrl@1000 {
            phandle = <1>;
            uart-state {
                phandle = <2>;
                tx-pins {
                    phandle = <3>;
                };
            };
        };
        serial@2000 {
            "pinctrl-0" = <3 1 4>;
        };
    };
};

#[test]
fn references_resolve_to_nested_nodes_with_their_ancestors() {
    let dtb = fdt_test::build(REFERENCE_TREE);
    let dt = DeviceTree::from_bytes(&dtb).unwrap();
    let serial = node_path(&dt, "/soc/serial@2000").unwrap().node();

    let found: Vec<_> = serial
        .references("pinctrl-0")
        .unwrap()
        .map(|found| {
            found.map(|found| {
                (
                    found.node().name(),
                    found.ancestors().iter().map(Node::name).collect::<Vec<_>>(),
                )
            })
        })
        .collect();

    assert_eq!(
        found,
        [
            Some(("tx-pins", vec!["", "soc", "pinctrl@1000", "uart-state"])),
            Some(("pinctrl@1000", vec!["", "soc"])),
            None,
        ]
    );
    assert!(serial.references("pinctrl-1").is_none());
}

#[test]
fn a_referenced_node_keeps_its_phandle_out_of_its_properties() {
    let dtb = fdt_test::build(REFERENCE_TREE);
    let dt = DeviceTree::from_bytes(&dtb).unwrap();
    let state = node_path(&dt, "/soc/pinctrl@1000/uart-state")
        .unwrap()
        .node();

    assert_eq!(state.properties().count(), 0);
    assert!(state.prop("phandle").is_none());
}

const SPECIFIER_TREE: &[Token<'static>] = &fdt_test::tree! {
    soc {
        gpio@1000 {
            #gpio-cells = <2>;
            phandle = <1>;
        };
        gpio@2000 {
            #gpio-cells = <1>;
            phandle = <2>;
        };
        plain@3000 {
            phandle = <3>;
        };
        keys {
            gpios = <1 7 1 2 3 1 9 0>;
            short-gpios = <2 4 1 5>;
            plain-gpios = <2 4 3 1>;
            dangling-gpios = <2 4 9 1>;
        };
    };
};

fn specifiers(property: &str) -> Vec<Option<(String, Vec<u8>)>> {
    let dtb = fdt_test::build(SPECIFIER_TREE);
    let dt = DeviceTree::from_bytes(&dtb).unwrap();
    let keys = node_path(&dt, "/soc/keys").unwrap().node();

    keys.specifiers(property, "#gpio-cells")
        .unwrap()
        .map(|found| found.map(|found| (found.path.node().name().into(), found.arguments.to_vec())))
        .collect()
}

#[test]
fn specifiers_take_the_argument_count_of_each_referenced_node() {
    assert_eq!(
        specifiers("gpios"),
        [
            Some(("gpio@1000".into(), vec![0, 0, 0, 7, 0, 0, 0, 1])),
            Some(("gpio@2000".into(), vec![0, 0, 0, 3])),
            Some(("gpio@1000".into(), vec![0, 0, 0, 9, 0, 0, 0, 0])),
        ]
    );
}

#[test]
fn a_short_record_a_node_without_the_count_and_a_dangling_reference_end_the_specifiers() {
    assert_eq!(
        specifiers("short-gpios"),
        [Some(("gpio@2000".into(), vec![0, 0, 0, 4])), None]
    );
    assert_eq!(
        specifiers("plain-gpios"),
        [Some(("gpio@2000".into(), vec![0, 0, 0, 4])), None]
    );
    assert_eq!(
        specifiers("dangling-gpios"),
        [Some(("gpio@2000".into(), vec![0, 0, 0, 4])), None]
    );
}

const REGION_TREE: &[Token<'static>] = &fdt_test::tree! {
    #address-cells = <1>;
    #size-cells = <1>;
    reserved-memory {
        #address-cells = <1>;
        #size-cells = <1>;
        ranges;
        smem@1000 {
            phandle = <1>;
            no-map;
            reg = <0x1000 0x1000>;
        };
        zap@2000 {
            phandle = <2>;
            no-map;
            reg = <0x2000 0x1000>;
        };
        pool@3000 {
            phandle = <3>;
            compatible = "shared-dma-pool";
            no-map;
            reg = <0x3000 0x1000>;
        };
        dynamic {
            phandle = <4>;
            no-map;
            size = <0x1000>;
            alloc-ranges = <0x0 0x10_0000>;
        };
        mapped@5000 {
            phandle = <5>;
            reg = <0x5000 0x1000>;
        };
        reusable@6000 {
            phandle = <6>;
            no-map;
            reusable;
            reg = <0x6000 0x1000>;
        };
        disabled@7000 {
            phandle = <7>;
            status = "disabled";
            no-map;
            reg = <0x7000 0x1000>;
        };
        orphan@8000 {
            phandle = <8>;
            no-map;
            reg = <0x8000 0x1000>;
        };
        sibling@9000 {
            no-map;
            reg = <0x9000 0x1000>;
            memory-region = <10>;
        };
        inner@a000 {
            phandle = <10>;
            no-map;
            reg = <0xa000 0x1000>;
        };
        nested@b000 {
            #address-cells = <1>;
            #size-cells = <1>;
            ranges;
            deep@b000 {
                phandle = <11>;
                no-map;
                reg = <0xb000 0x1000>;
            };
        };
        after@c000 {
            phandle = <12>;
            no-map;
            reg = <0xc000 0x1000>;
        };
        claimed@d000 {
            phandle = <13>;
            no-map;
            reg = <0xd000 0x1000>;
        };
        shared@e000 {
            phandle = <14>;
            no-map;
            reg = <0xe000 0x1000>;
        };
        nested-source@f000 {
            phandle = <15>;
            no-map;
            reg = <0xf000 0x1000>;
        };
    };
    smem {
        memory-region = <1 14>;
    };
    gpu {
        zap-shader {
            memory-region = <2>;
        };
    };
    dma {
        memory-region = <3 4 5 6 7>;
    };
    off {
        status = "disabled";
        memory-region = <8>;
        child {
            memory-region = <8>;
        };
    };
    broken {
        memory-region = <99 11 12>;
    };
    user {
        memory-region = <13>;
    };
    kernel {
        memory-region = <14>;
        child {
            memory-region = <15>;
        };
    };
};

const DISABLED_RESERVATIONS_TREE: &[Token<'static>] = &fdt_test::tree! {
    #address-cells = <1>;
    #size-cells = <1>;
    reserved-memory {
        #address-cells = <1>;
        #size-cells = <1>;
        ranges;
        status = "disabled";
        smem@1000 {
            phandle = <1>;
            no-map;
            reg = <0x1000 0x1000>;
        };
    };
    smem {
        memory-region = <1>;
    };
};

fn node_gives_windows(tree: &[Token<'_>], path: &str) -> bool {
    let dtb = fdt_test::build(tree);
    let dt = DeviceTree::from_bytes(&dtb).unwrap();
    let found = node_path(&dt, path).unwrap();

    gives_windows(found.ancestors(), &found.node())
}

#[test]
fn a_referenced_static_region_without_compatible_gives_windows() {
    assert!(node_gives_windows(
        REGION_TREE,
        "/reserved-memory/smem@1000"
    ));
}

#[test]
fn a_reference_from_a_child_behind_a_node_without_ranges_gives_windows() {
    assert!(node_gives_windows(REGION_TREE, "/reserved-memory/zap@2000"));
}

#[test]
fn a_referenced_static_shared_dma_pool_gives_windows() {
    assert!(node_gives_windows(
        REGION_TREE,
        "/reserved-memory/pool@3000"
    ));
}

#[test]
fn a_dynamic_mapped_reusable_or_disabled_region_gives_no_windows() {
    for region in ["dynamic", "mapped@5000", "reusable@6000", "disabled@7000"] {
        let path = format!("/reserved-memory/{region}");

        assert!(!node_gives_windows(REGION_TREE, &path), "{path}");
    }
}

#[test]
fn a_region_referenced_only_from_a_disabled_subtree_gives_no_windows() {
    assert!(!node_gives_windows(
        REGION_TREE,
        "/reserved-memory/orphan@8000"
    ));
}

#[test]
fn a_region_under_a_disabled_reserved_memory_gives_no_windows() {
    assert!(!node_gives_windows(
        DISABLED_RESERVATIONS_TREE,
        "/reserved-memory/smem@1000"
    ));
}

#[test]
fn references_from_reserved_memory_give_no_windows() {
    assert!(!node_gives_windows(
        REGION_TREE,
        "/reserved-memory/sibling@9000"
    ));
    assert!(!node_gives_windows(
        REGION_TREE,
        "/reserved-memory/inner@a000"
    ));
}

#[test]
fn a_broken_record_leaves_the_next_reference_in_force() {
    assert!(!node_gives_windows(
        REGION_TREE,
        "/reserved-memory/nested@b000/deep@b000"
    ));
    assert!(node_gives_windows(
        REGION_TREE,
        "/reserved-memory/after@c000"
    ));
}

#[test]
fn a_referenced_region_takes_the_exclusion_of_the_source_its_ancestor_and_itself() {
    let dtb = fdt_test::build(REGION_TREE);
    let dt = DeviceTree::from_bytes(&dtb).unwrap();

    let windows: Vec<_> = device_windows(dt.root().unwrap(), |node| {
        matches!(node.name(), "kernel" | "claimed@d000")
    })
    .map(|window| (window.window.start(), window.excluded))
    .collect();

    assert_eq!(
        windows,
        [
            (0x1000, false),
            (0x2000, false),
            (0x3000, false),
            (0xc000, false),
            (0xd000, true),
            (0xe000, true),
            (0xf000, true),
        ]
    );
}

const ENTRIES: &[Token<'static>] = &fdt_test::tree! {
    #address-cells = <2>;
    #size-cells = <2>;
    intc@8000000 {
        compatible = "arm,gic-v3";
        #address-cells = <2>;
        #interrupt-cells = <3>;
        phandle = <1>;
    };
    intc@9000000 {
        compatible = "arm,cortex-a15-gic";
        #interrupt-cells = <3>;
        phandle = <2>;
    };
    mux {
        phandle = <3>;
    };
    pcie@10000000 {
        #address-cells = <3>;
        #size-cells = <2>;
        #interrupt-cells = <1>;
        ranges = <0x0100_0000 0x0 0x0 0x0 0x3eff_0000 0x0 0x1_0000
                  0x0200_0000 0x0 0x1000_0000 0x0 0x1000_0000 0x0 0x2eff_0000>;
        interrupt-map = <0x0 0x0 0x0 0x1 0x1 0x0 0x0 0x0 0x3 0x4
                         0x800 0x0 0x0 0x1 0x1 0x0 0x0 0x0 0x4 0x4>;
    };
    legacy {
        #address-cells = <3>;
        #interrupt-cells = <1>;
        interrupt-map = <0x0 0x0 0x0 0x1 0x2 0x0 0x5 0x4
                         0x800 0x0 0x0 0x1 0x2 0x0 0x6 0x4>;
    };
    plain {
        #address-cells = <3>;
        #interrupt-cells = <1>;
        interrupt-map = <0x0 0x0 0x0 0x1 0x3 0x7>;
    };
    cut {
        #address-cells = <1>;
        #size-cells = <1>;
        #interrupt-cells = <1>;
        ranges = <0x0 0x0 0x1000 0x1000 0x2000 0x0>;
        interrupt-map = <0x0 0x1 0x2 0x0 0x5 0x4 0x0 0x2 0x2 0x0 0x6>;
    };
    empty {
        #address-cells = <0>;
        #size-cells = <0>;
        inner {
            #address-cells = <0>;
            #size-cells = <0>;
            ranges = <0x1>;
        };
    };
};

type RangeRecord = (Vec<u32>, Vec<u32>, Vec<u32>);

fn ranges_of(dt: &DeviceTree<'_>, bus: &str) -> Vec<Option<RangeRecord>> {
    let bus = dt.find(bus).unwrap();
    ranges(&bus, &dt.root().unwrap())
        .unwrap()
        .map(|entry| {
            entry.map(|entry| {
                (
                    entry.child.iter().collect(),
                    entry.parent.iter().collect(),
                    entry.size.iter().collect(),
                )
            })
        })
        .collect()
}

type MapRecord = (Vec<u32>, Vec<u32>, String, Vec<u32>, Vec<u32>);

fn interrupt_map_of(dt: &DeviceTree<'_>, node: &str) -> Vec<Option<MapRecord>> {
    interrupt_map(&dt.find(node).unwrap())
        .unwrap()
        .map(|entry| {
            entry.map(|entry| {
                (
                    entry.child_address.iter().collect(),
                    entry.child_specifier.iter().collect(),
                    entry.parent.node().name().into(),
                    entry.parent_address.iter().collect(),
                    entry.parent_specifier.iter().collect(),
                )
            })
        })
        .collect()
}

#[test]
fn ranges_entries_carry_every_cell_of_each_side_and_a_cut_one_ends_them() {
    let dtb = fdt_test::build(ENTRIES);
    let dt = DeviceTree::from_bytes(&dtb).unwrap();

    let entries = ranges_of(&dt, "/pcie@10000000");
    let cut = ranges_of(&dt, "/cut");

    assert_eq!(cut, [Some((vec![0], vec![0, 0x1000], vec![0x1000])), None]);
    assert_eq!(
        entries,
        [
            Some((
                vec![0x0100_0000, 0, 0],
                vec![0, 0x3eff_0000],
                vec![0, 0x1_0000]
            )),
            Some((
                vec![0x0200_0000, 0, 0x1000_0000],
                vec![0, 0x1000_0000],
                vec![0, 0x2eff_0000]
            )),
        ]
    );
}

#[test]
fn an_interrupt_map_entry_takes_the_address_cells_of_its_parent() {
    let dtb = fdt_test::build(ENTRIES);
    let dt = DeviceTree::from_bytes(&dtb).unwrap();

    let entries = interrupt_map_of(&dt, "/pcie@10000000");
    let legacy = interrupt_map_of(&dt, "/legacy");

    assert_eq!(
        legacy.first(),
        Some(&Some((
            vec![0, 0, 0],
            vec![1],
            "intc@9000000".into(),
            vec![],
            vec![0, 5, 4]
        )))
    );
    assert_eq!(
        entries,
        [
            Some((
                vec![0, 0, 0],
                vec![1],
                "intc@8000000".into(),
                vec![0, 0],
                vec![0, 3, 4]
            )),
            Some((
                vec![0x800, 0, 0],
                vec![1],
                "intc@8000000".into(),
                vec![0, 0],
                vec![0, 4, 4]
            )),
        ]
    );
}

#[test]
fn a_parent_without_interrupt_cells_or_a_cut_entry_ends_the_interrupt_map() {
    let dtb = fdt_test::build(ENTRIES);
    let dt = DeviceTree::from_bytes(&dtb).unwrap();

    let plain = interrupt_map_of(&dt, "/plain");
    let cut = interrupt_map_of(&dt, "/cut");

    assert_eq!(plain, [None]);
    assert_eq!(
        cut,
        [
            Some((
                vec![0],
                vec![1],
                "intc@9000000".into(),
                vec![],
                vec![0, 5, 4]
            )),
            None
        ]
    );
}

const INTERRUPT_CELLS_TREE: &[Token<'static>] = &fdt_test::tree! {
    gic {
        #interrupt-cells = <3>;
    };
    plain {
    };
};

#[test]
fn interrupt_cells_come_from_the_own_property_of_the_node() {
    let dtb = fdt_test::build(INTERRUPT_CELLS_TREE);
    let dt = DeviceTree::from_bytes(&dtb).unwrap();
    let cells = |path| node_path(&dt, path).unwrap().node().interrupt_cells();

    assert_eq!(cells("/gic"), Some(3));
    assert_eq!(cells("/plain"), None);
}

// Запись без ячеек не продвигает перечисление, и без отказа оно не заканчивается.
#[test]
fn a_ranges_entry_without_cells_ends_the_entries() {
    let dtb = fdt_test::build(ENTRIES);
    let dt = DeviceTree::from_bytes(&dtb).unwrap();
    let bus = dt.find("/empty/inner").unwrap();
    let parent = dt.find("/empty").unwrap();

    let entries: Vec<_> = ranges(&bus, &parent)
        .unwrap()
        .map(|entry| entry.is_some())
        .collect();

    assert_eq!(entries, [false]);
}
