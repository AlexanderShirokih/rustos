#![allow(clippy::unwrap_used)]

mod common;

use core::{
    future::Future,
    ops::ControlFlow,
    pin::pin,
    task::{Context, Poll, Waker},
};
use std::fs;

use common::{MemorySource, ROOT, complete, image, lookup, open, read_all, source_tree};
use ext4::Volume;

#[test]
fn a_repeated_lookup_reads_nothing_from_the_source() {
    let source = MemorySource::new(image("default.img"), 512);
    let reads = source.reads();
    let volume = complete(Volume::open(source)).unwrap();

    let (cold, _) = lookup(&volume, "large/file123");
    let before = reads.get();
    let (hot, _) = lookup(&volume, "large/file123");

    assert_eq!(hot, cold);
    assert_eq!(reads.get(), before);
}

#[test]
fn file_content_is_read_from_the_source_every_time() {
    let source = MemorySource::new(image("default.img"), 512);
    let reads = source.reads();
    let volume = complete(Volume::open(source)).unwrap();

    let (_, hello) = lookup(&volume, "hello.txt");
    let first = read_all(&volume, &hello);

    let before = reads.get();
    assert_eq!(read_all(&volume, &hello), first);
    assert!(reads.get() > before);
}

#[test]
fn operations_waiting_for_the_source_interleave() {
    let plain = open(image("default.img"));
    let (hello, _) = lookup(&plain, "hello.txt");
    let (_, large) = lookup(&plain, "large");
    let root = complete(plain.inode(ROOT)).unwrap();
    let names = fs::read_dir(source_tree().join("large")).unwrap().count();

    let volume = drive(Volume::open(
        MemorySource::new(image("default.img"), 512).yielding(),
    ))
    .unwrap();

    let mut listed = 0;
    let (found, walked, both_waited) = {
        let mut find = pin!(volume.find(&root, b"hello.txt"));
        let mut entries = pin!(volume.entries(&large, 0, |_| {
            listed += 1;

            ControlFlow::Continue(())
        }));

        let mut context = Context::from_waker(Waker::noop());
        let (mut found, mut walked, mut both_waited) = (None, None, false);

        while found.is_none() || walked.is_none() {
            let mut waiting = 0;

            if found.is_none() {
                match find.as_mut().poll(&mut context) {
                    Poll::Ready(result) => found = Some(result),
                    Poll::Pending => waiting += 1,
                }
            }
            if walked.is_none() {
                match entries.as_mut().poll(&mut context) {
                    Poll::Ready(result) => walked = Some(result),
                    Poll::Pending => waiting += 1,
                }
            }

            both_waited |= waiting == 2;
        }

        (found.unwrap(), walked.unwrap(), both_waited)
    };

    assert!(both_waited);
    assert_eq!(found.unwrap(), Some(hello));
    walked.unwrap();
    assert_eq!(listed, names + 2);
}

fn drive<F: Future>(future: F) -> F::Output {
    let mut future = pin!(future);
    let mut context = Context::from_waker(Waker::noop());

    loop {
        if let Poll::Ready(output) = future.as_mut().poll(&mut context) {
            return output;
        }
    }
}
