#![allow(clippy::unwrap_used, clippy::unwrap_in_result)]

use std::collections::BTreeSet;

use drivers_common::DeviceNode;
use drivers_common_aarch64::{adapt_to_fdt_tree, device_memory::DescribedDeviceMemory};
use fdt::devicetree::DeviceTree;
use fdt_test::Token;
use io::MemoryRange;
use kernelspace::device_memory::{DeviceMemoryRule, RangeRefusal};
use memory::physical_address::PageAlignedAddress;

const ADDRESS_BITS: u32 = 40;

const ADDRESS_END: usize = 1 << ADDRESS_BITS;

const MACHINE_TREE: &[Token<'static>] = &fdt_test::tree! {
    #address-cells = <2>;
    #size-cells = <1>;
    memory@80000000 {
        device_type = "memory";
        reg = <0x0 0x8000_0000 0xfff_f800>;
    };
    rtc@9010200 {
        compatible;
        reg = <0x0 0x901_0200 0x100>;
    };
    claimed@9030000 {
        compatible;
        reg = <0x0 0x903_0000 0x100>;
    };
    claimed-bus@d000000 {
        compatible;
        #address-cells = <1>;
        #size-cells = <1>;
        ranges = <0x0 0x0 0xd00_0000 0x10_0000>;
        reg = <0x0 0xd00_0000 0x100>;
        child@1000 {
            compatible;
            reg = <0x1000 0x100>;
        };
    };
    reserved-memory {
        #address-cells = <2>;
        #size-cells = <1>;
        ranges;
        shared@e000000 {
            phandle = <1>;
            no-map;
            reg = <0x0 0xe00_0000 0x1000>;
        };
    };
    claimed-modem {
        memory-region = <1>;
    };
    modem {
        memory-region = <1>;
    };
};

fn admit(start: usize, end: usize) -> Result<(), RangeRefusal> {
    let dtb = fdt_test::build(MACHINE_TREE);
    let dt = DeviceTree::from_bytes(&dtb).unwrap();
    let root = adapt_to_fdt_tree(&dt).root().unwrap();
    let claimed: BTreeSet<usize> = root
        .children()
        .filter(|node| node.name().starts_with("claimed"))
        .map(|node| node.id())
        .collect();
    let rule = DescribedDeviceMemory::new(&dt, &root, &claimed, ADDRESS_BITS);
    let pages = MemoryRange::from_bounds(
        PageAlignedAddress::from_usize(start).unwrap(),
        PageAlignedAddress::from_usize(end).unwrap(),
    )
    .unwrap();

    rule.admit(&pages)
}

#[test]
fn the_page_of_a_free_device_is_admitted() {
    assert_eq!(admit(0x901_0000, 0x901_1000), Ok(()));
}

#[test]
fn a_page_shared_with_a_claimed_node_window_is_closed() {
    assert_eq!(admit(0x903_0000, 0x903_1000), Err(RangeRefusal::Closed));
}

#[test]
fn the_pages_next_to_a_claimed_node_page_are_admitted() {
    assert_eq!(admit(0x902_f000, 0x903_0000), Ok(()));
    assert_eq!(admit(0x903_1000, 0x903_2000), Ok(()));
}

#[test]
fn the_page_of_a_claimed_node_descendant_is_closed() {
    assert_eq!(admit(0xd00_1000, 0xd00_2000), Err(RangeRefusal::Closed));
}

#[test]
fn a_region_referenced_by_a_claimed_node_and_a_free_node_is_closed() {
    assert_eq!(admit(0xe00_0000, 0xe00_1000), Err(RangeRefusal::Closed));
}

#[test]
fn a_range_overlapping_ram_is_closed() {
    assert_eq!(admit(0x8fff_f000, 0x9000_0000), Err(RangeRefusal::Closed));
}

#[test]
fn a_range_ending_at_the_address_width_is_admitted() {
    assert_eq!(admit(ADDRESS_END - 0x1000, ADDRESS_END), Ok(()));
}

#[test]
fn a_range_past_the_address_width_is_invalid() {
    assert_eq!(
        admit(ADDRESS_END, ADDRESS_END + 0x1000),
        Err(RangeRefusal::Invalid)
    );
}
