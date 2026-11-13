//! Пул энтропии системы: выдача вызовом ядра, описание платформы без засева загрузчика и
//! подмешивание от источника virtio-rng.

use alloc::vec::Vec;

use crate::{
    log_relay::await_component_lines,
    rootkeeper_system::{ENTROPY, PLATFORM, finish, indexed, with_description},
};

const MIXED_LINE: &str = "entropy source mixed into the pool";

#[test_harness::test]
fn two_draws_of_the_pool_differ() {
    let first = runtime::entropy_draw();
    let second = runtime::entropy_draw();

    test_harness::check!(first.is_ok());
    test_harness::check!(first != second);
}

#[test_harness::test]
fn the_platform_description_holds_a_zeroed_rng_seed() {
    let seed = with_description(|description| {
        description
            .find("/chosen")
            .and_then(|chosen| chosen.bytes("rng-seed"))
            .map(<[u8]>::to_vec)
    });
    let Some(seed) = seed else {
        test_harness::skip!("the loader passed no rng-seed");
    };

    test_harness::check!(!seed.is_empty());
    test_harness::check!(seed.iter().all(|byte| *byte == 0));
}

#[test_harness::test]
fn the_entropy_component_mixes_the_virtio_rng_source() {
    let (composition, _) = indexed(&[PLATFORM, ENTROPY]);

    let lines: Vec<_> = await_component_lines("entropy", 1);

    test_harness::check!(lines.iter().any(|line| line == MIXED_LINE));
    finish(composition);
}
