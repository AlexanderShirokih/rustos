use alloc::rc::Rc;
use core::fmt;

use component_startup::{
    Attributes, Found, Providers, Requirements as _, Session, StartupError, StartupFailure,
    component_manifest,
};
use entropy_source_abi::{Sample, entropy_source};
use executor::{Executor, PortChannel};
use runtime::{entropy_mix, log_fmt};
use syscall::{Handle, Timeout, kind};

const SOURCE_RESEED_PERIOD: Timeout = Timeout::from_secs(300);

const READ_TIMEOUT: Timeout = Timeout::from_secs(2);

const NO_SPACE_PAUSE: Timeout = Timeout::from_secs(1);

component_manifest! {
    struct EntropyStartup {
        requirements: { sources: all(entropy_source::Protocol) },
    }
}

#[derive(Debug)]
enum Stopped {
    Kernel(kernel_objects::Error),
    Watch(StartupError),
}

impl fmt::Display for Stopped {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Kernel(error) => error.fmt(formatter),
            Self::Watch(error) => error.fmt(formatter),
        }
    }
}

async fn watch_sources(
    executor: &Executor,
    providers: &Providers<entropy_source::Protocol>,
) -> StartupError {
    let watch = match providers.watch(Attributes::empty()).await {
        Ok(watch) => watch,
        Err(error) => return error,
    };

    loop {
        match watch.next(Timeout::INFINITE).await {
            Ok(found) => {
                if let Some(source) = open(providers, &found).await {
                    // Сброшенный handle не отменяет задачу, и она читает источник до его ухода.
                    drop(executor.spawn(reseed(source)));
                }
            }
            Err(error) if error.failure == StartupFailure::NoSpace => {
                executor::sleep(NO_SPACE_PAUSE).await;
            }
            Err(error) => return error,
        }
    }
}

async fn open(
    providers: &Providers<entropy_source::Protocol>,
    found: &Found,
) -> Option<Session<entropy_source::Protocol>> {
    providers
        .open(found)
        .await
        .inspect_err(|error| log_fmt(format_args!("entropy source not opened: {error}")))
        .ok()
}

async fn reseed(source: Session<entropy_source::Protocol>) {
    let client =
        entropy_source::Client::new(PortChannel::new(source.handle())).with_wait(READ_TIMEOUT);
    let mut first = true;

    loop {
        let sample = match client.read().await {
            Ok(sample) => sample,
            Err(error) => {
                log_fmt(format_args!("entropy source gone: {error:?}"));
                return;
            }
        };

        let Sample { w0, w1, w2, w3 } = sample;
        let mixed = entropy_mix([w0, w1, w2, w3]);
        if mixed < 0 {
            log_fmt(format_args!("entropy mix refused: {mixed}"));
            return;
        }

        if first {
            log_fmt(format_args!("entropy source mixed into the pool"));
            first = false;
        }

        executor::sleep(SOURCE_RESEED_PERIOD).await;
    }
}

#[program_entry::component]
fn run(parent: Handle<kind::Port>) -> Result<(), Stopped> {
    let requirements = EntropyStartup::from_parent(parent);
    let executor = Rc::new(Executor::new().map_err(Stopped::Kernel)?);

    let stopped = executor.block_on(watch_sources(&executor, &requirements.sources));
    Err(Stopped::Watch(stopped))
}
