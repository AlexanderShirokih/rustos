#![allow(clippy::unwrap_used)]

use core::num::{NonZeroU64, NonZeroUsize};

use io::memory_range::{Address, MemoryRange, PageAddress};

const PAGE: u64 = 0x1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Page(u64);

impl Address for Page {
    type Size = NonZeroU64;

    fn checked_add(self, size: NonZeroU64) -> Option<Self> {
        if !size.get().is_multiple_of(PAGE) {
            return None;
        }

        self.0.checked_add(size.get()).map(Page)
    }

    fn size_to(self, end: Self) -> Option<NonZeroU64> {
        self.0.size_to(end.0)
    }
}

impl From<u64> for Page {
    fn from(address: u64) -> Self {
        Page(address)
    }
}

impl PageAddress for Page {
    type Unaligned = u64;

    const PAGE: NonZeroU64 = NonZeroU64::new(PAGE).unwrap();

    fn page_down(address: u64) -> Self {
        Page(address - address % PAGE)
    }

    fn page_up(address: u64) -> Option<Self> {
        address.checked_next_multiple_of(PAGE).map(Page)
    }

    fn page_count(size: NonZeroU64) -> usize {
        usize::try_from(size.get() / PAGE).unwrap()
    }
}

fn size(value: u64) -> NonZeroU64 {
    NonZeroU64::new(value).unwrap()
}

fn bytes(start: u64, end: u64) -> MemoryRange<u64> {
    MemoryRange::from_bounds(start, end).unwrap()
}

#[test]
fn end_past_address_limit_is_rejected() {
    assert!(MemoryRange::new(u64::MAX - 0xfff, size(0x1000)).is_none());
    assert!(MemoryRange::new(u64::MAX - 0xfff, size(0xfff)).is_some());
}

#[test]
fn inverted_or_empty_bounds_are_rejected() {
    assert!(MemoryRange::from_bounds(0x2000_u64, 0x1000).is_none());
    assert!(MemoryRange::from_bounds(0x2000_u64, 0x2000).is_none());
}

#[test]
fn range_keeps_start_end_and_size() {
    let range = MemoryRange::new(0x1000_usize, NonZeroUsize::new(0x234).unwrap()).unwrap();

    assert_eq!(range.start(), 0x1000);
    assert_eq!(range.end(), 0x1234);
    assert_eq!(range.size().get(), 0x234);
    assert_eq!(MemoryRange::from_bounds(0x1000_usize, 0x1234), Some(range));
}

#[test]
fn page_range_rejects_partial_page_size() {
    assert!(MemoryRange::new(Page(0x1000), size(0x800)).is_none());
}

#[test]
fn two_pages_end_and_enumerate() {
    let range = MemoryRange::new(Page(0x1000), size(0x2000)).unwrap();

    assert_eq!(range.end(), Page(0x3000));
    assert_eq!(range.page_count(), 2);
    assert_eq!(
        range.pages().collect::<Vec<_>>(),
        [Page(0x1000), Page(0x2000)]
    );
}

#[test]
fn last_page_of_address_space_enumerates_without_overflow() {
    let range = MemoryRange::from_bounds(Page(u64::MAX - 0x1fff), Page(u64::MAX - 0xfff)).unwrap();

    assert_eq!(range.pages().collect::<Vec<_>>(), [Page(u64::MAX - 0x1fff)]);
}

#[test]
fn contains_follows_half_open_bounds() {
    let range = bytes(100, 200);

    assert!(!range.contains(99));
    assert!(range.contains(100));
    assert!(range.contains(199));
    assert!(!range.contains(200));
}

#[test]
fn adjacent_ranges_do_not_overlap() {
    let first = bytes(0x1000, 0x2000);
    let second = bytes(0x2000, 0x3000);

    assert!(!first.overlaps(&second));
    assert!(!second.overlaps(&first));
    assert!(!first.contains(0x2000));
    assert!(second.contains(0x2000));
}

#[test]
fn nested_range_is_contained_and_overlaps() {
    let outer = bytes(0x1000, 0x4000);
    let inner = bytes(0x2000, 0x3000);

    assert!(outer.contains_range(&inner));
    assert!(!inner.contains_range(&outer));
    assert!(outer.overlaps(&inner));
    assert!(inner.overlaps(&outer));
    assert!(outer.contains_range(&outer));
}

#[test]
fn touching_or_overlapping_ranges_merge_into_their_hull() {
    let first = bytes(0x1000, 0x2000);

    assert_eq!(
        first.merge(&bytes(0x2000, 0x3000)),
        Some(bytes(0x1000, 0x3000))
    );
    assert_eq!(
        bytes(0x1800, 0x4000).merge(&first),
        Some(bytes(0x1000, 0x4000))
    );
    assert_eq!(first.merge(&bytes(0x1200, 0x1300)), Some(first));
}

#[test]
fn intersection_is_the_common_part() {
    let first = bytes(0x1000, 0x3000);

    assert_eq!(
        first.intersection(&bytes(0x2000, 0x4000)),
        Some(bytes(0x2000, 0x3000))
    );
    assert_eq!(
        first.intersection(&bytes(0x1800, 0x1900)),
        Some(bytes(0x1800, 0x1900))
    );
    assert_eq!(first.intersection(&bytes(0x3000, 0x4000)), None);
}

#[test]
fn ranges_with_a_gap_do_not_merge() {
    assert_eq!(bytes(0x1000, 0x2000).merge(&bytes(0x2001, 0x3000)), None);
    assert_eq!(bytes(0x2001, 0x3000).merge(&bytes(0x1000, 0x2000)), None);
}

#[test]
fn range_sticking_out_is_not_contained() {
    let outer = bytes(0x1000, 0x4000);

    assert!(!outer.contains_range(&bytes(0x3000, 0x5000)));
    assert!(!outer.contains_range(&bytes(0x0800, 0x2000)));
}

#[test]
fn window_inside_page_is_enclosed_by_that_page() {
    let pages = MemoryRange::<Page>::enclosing(&bytes(0x901_0200, 0x901_0300)).unwrap();

    assert_eq!(
        (pages.start(), pages.end()),
        (Page(0x901_0000), Page(0x901_1000))
    );
}

#[test]
fn window_across_page_boundary_is_enclosed_by_both_pages() {
    let pages = MemoryRange::<Page>::enclosing(&bytes(0x901_0f00, 0x901_1100)).unwrap();

    assert_eq!(
        (pages.start(), pages.end()),
        (Page(0x901_0000), Page(0x901_2000))
    );
}

#[test]
fn aligned_window_is_enclosed_by_its_own_pages() {
    let pages = MemoryRange::<Page>::enclosing(&bytes(0x1000_0000, 0x1000_1000)).unwrap();

    assert_eq!(
        (pages.start(), pages.end()),
        (Page(0x1000_0000), Page(0x1000_1000))
    );
}

#[test]
fn window_in_last_page_of_address_space_is_not_enclosed() {
    let window = bytes(u64::MAX - 0x100, u64::MAX);

    assert!(MemoryRange::<Page>::enclosing(&window).is_none());
}

#[test]
fn cast_keeps_bounds_in_the_other_address_type() {
    let range = MemoryRange::from_bounds(0x1000_u64, 0x3000).unwrap();

    assert_eq!(
        range.cast::<Page>(),
        MemoryRange::from_bounds(Page(0x1000), Page(0x3000)).unwrap()
    );
}

#[test]
fn usize_range_converts_to_u64_range() {
    let range = MemoryRange::new(0xa00_0000_usize, NonZeroUsize::new(0x1000).unwrap()).unwrap();

    assert_eq!(
        MemoryRange::<u64>::from(range),
        bytes(0xa00_0000, 0xa00_1000)
    );
}
