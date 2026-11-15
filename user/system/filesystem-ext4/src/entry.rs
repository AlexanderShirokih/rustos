//! Экспорт `FileSystem` томов ext4 и построение тома по атрибутам заявки.

use core::fmt;

use block_abi::block_device;
use component_startup::{Attributes, Import, Requirements as _, SessionError, component_manifest};
use ext4::Volume;
use filesystem::Ext4FileSystem;
use filesystem_abi::file_system;
use filesystem_server::serve_volumes;
use runtime::log_fmt;
use syscall::{Handle, kind};

use crate::source::{DeviceSource, Refusal};

component_manifest! {
    struct Ext4Startup {
        requirements: { block: session(block_device::Protocol) },
        exports: [file_system::Protocol => [{ fs = "ext4" }]],
    }
}

struct Pairs<'a>(Attributes<'a>);

impl fmt::Display for Pairs<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, pair) in self.0.iter().enumerate() {
            if index > 0 {
                formatter.write_str(",")?;
            }
            let text = |bytes| core::str::from_utf8(bytes).unwrap_or("?");
            write!(formatter, "{}={}", text(pair.key), text(pair.value))?;
        }

        Ok(())
    }
}

async fn volume(
    block: &Import<block_device::Protocol>,
    attributes: Attributes<'_>,
) -> Result<Ext4FileSystem<DeviceSource>, Refusal> {
    let session = block
        .open_async_with(attributes)
        .await
        .map_err(|error| Refusal::Disk(error.failure))?;
    let source = DeviceSource::open(session).await?;
    let volume = Volume::open(source).await.map_err(Refusal::Volume)?;

    Ok(Ext4FileSystem::new(volume))
}

#[program_entry::component]
fn run(parent: Handle<kind::Port>) -> filesystem_server::Result<()> {
    let requirements = Ext4Startup::from_parent(parent);
    let Err(error) = serve_volumes(parent, async move |attributes| {
        volume(&requirements.block, attributes)
            .await
            .map_err(|refusal| {
                log_fmt(format_args!(
                    "volume {} refused: {refusal}",
                    Pairs(attributes)
                ));
                SessionError::Refused
            })
    });
    Err(error)
}
