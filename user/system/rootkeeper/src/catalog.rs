//! Каталог экспортов композиции: сопоставление требований с экспортами записей и программ
//! индекса образа.

use alloc::collections::VecDeque;
use core::ops::ControlFlow;

use component_abi::{
    Attributes, ComponentManifest, ManifestExport, SessionError, decode_manifest, match_filters,
};
use kernel_objects::kind;
use managed_component::Status;
use syscall::Handle;
use userland::{DecodedProgram, ProgramView};
use userland_image::{ExportIndex, IndexedExport};

use crate::{
    SystemImage,
    features::Features,
    records::{BOOT_RECORD, Origin, Record, RecordTable},
    system::{Holder, Records, log_line},
};

#[derive(Clone, Copy)]
pub(crate) struct Export<'a> {
    pub(crate) provider: Provider<'a>,
    pub(crate) protocol: &'a str,
    pub(crate) filter: Attributes<'a>,
}

#[derive(Clone, Copy)]
pub(crate) enum Provider<'a> {
    Record(u16),
    Program {
        name: &'a str,
        executable: &'a str,
        program: DecodedProgram<'a>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExportKey<'a> {
    Record { record: u16, incarnation: u32 },
    Program(&'a str),
}

pub(crate) struct Catalog<'s, 'a> {
    pub(crate) records: &'s RecordTable<'a>,
    pub(crate) children: &'s Records<'a>,
    pub(crate) features: &'s Features,
    pub(crate) index: &'s ExportIndex<'a>,
    pub(crate) image: &'a SystemImage,
    pub(crate) kernel: Handle<kind::Port>,
}

impl<'a> Catalog<'_, 'a> {
    pub(crate) fn matches(
        &self,
        protocol: &str,
        attributes: Attributes<'_>,
        found: &mut dyn FnMut(Export<'a>) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        for (number, record) in self.records.iter() {
            if let Some(export) = record.export(protocol)
                && self.available(number)
                && self.features.cover(&record.manifest)
            {
                candidate(Provider::Record(number), export, attributes, found)?;
            }
        }

        for indexed in self.index.providers(protocol) {
            if let Some((provider, manifest, export)) = self.indexed(indexed, protocol)
                && self.features.cover(&manifest)
            {
                candidate(provider, export, attributes, found)?;
            }
        }

        ControlFlow::Continue(())
    }

    pub(crate) fn count(&self, protocol: &str, attributes: Attributes<'_>) -> usize {
        let mut count = 0usize;
        let _ = self.matches(protocol, attributes, &mut |_| {
            count += 1;
            ControlFlow::Continue(())
        });
        count
    }

    pub(crate) fn snapshot(
        &self,
        protocol: &str,
        attributes: Attributes<'_>,
        count: usize,
    ) -> Option<VecDeque<Export<'a>>> {
        let mut snapshot = VecDeque::new();
        snapshot.try_reserve_exact(count).ok()?;
        let _ = self.matches(protocol, attributes, &mut |export| {
            if snapshot.len() == count {
                return ControlFlow::Break(());
            }

            snapshot.push_back(export);
            ControlFlow::Continue(())
        });
        Some(snapshot)
    }

    pub(crate) fn only(
        &self,
        protocol: &str,
        attributes: Attributes<'_>,
    ) -> Result<Export<'a>, SessionError> {
        let mut only = None;
        let ambiguous = self.matches(
            protocol,
            attributes,
            &mut |export| match only.replace(export) {
                Some(_) => ControlFlow::Break(()),
                None => ControlFlow::Continue(()),
            },
        );

        if ambiguous.is_break() {
            return Err(SessionError::Refused);
        }
        only.ok_or(SessionError::Unbound)
    }

    pub(crate) fn undelivered(
        &self,
        protocol: &str,
        attributes: Attributes<'_>,
        delivered: &[ExportKey<'a>],
    ) -> Option<Export<'a>> {
        let mut first = None;
        let _ = self.matches(protocol, attributes, &mut |export| {
            if delivered.contains(&self.key(&export)) {
                return ControlFlow::Continue(());
            }
            first = Some(export);
            ControlFlow::Break(())
        });
        first
    }

    pub(crate) fn available(&self, record: u16) -> bool {
        record == BOOT_RECORD
            || !matches!(
                self.children.status(Holder::Record(record)),
                None | Some(Status::Removed)
            )
    }

    pub(crate) fn reachable(&self, export: &Export<'a>) -> bool {
        match export.provider {
            Provider::Record(record) => self.available(record),
            Provider::Program { executable, .. } => self
                .records
                .of_executable(executable)
                .is_none_or(|record| self.available(record)),
        }
    }

    pub(crate) fn key(&self, export: &Export<'a>) -> ExportKey<'a> {
        match export.provider {
            Provider::Record(number) => match self.records.get(number) {
                Some(record) if record.origin == Origin::Index => {
                    ExportKey::Program(record.executable)
                }
                // Перезапущенный провайдер - новый экспорт: сессия к прежнему экземпляру мертва.
                record => ExportKey::Record {
                    record: number,
                    incarnation: record.map_or(0, Record::incarnation),
                },
            },
            Provider::Program { executable, .. } => ExportKey::Program(executable),
        }
    }

    fn indexed(
        &self,
        indexed: IndexedExport<'a>,
        protocol: &str,
    ) -> Option<(Provider<'a>, ComponentManifest<'a>, ManifestExport<'a>)> {
        let name = indexed.name();
        let Some(executable) = indexed.program() else {
            log_line(
                self.kernel,
                format_args!("export index entry {name} not decoded"),
            );
            return None;
        };

        if self.records.of_executable(executable).is_some() {
            return None;
        }
        let decoded = self
            .image
            .program(executable)
            .and_then(|program| Some((program, decode_manifest(program.manifest()).ok()?)));
        let Some((program, manifest)) = decoded else {
            log_line(
                self.kernel,
                format_args!("export index entry {name} not decoded"),
            );
            return None;
        };

        let export = manifest
            .exports()
            .find(|export| export.protocol() == protocol)?;
        let provider = Provider::Program {
            name,
            executable,
            program,
        };
        Some((provider, manifest, export))
    }
}

fn candidate<'a>(
    provider: Provider<'a>,
    export: ManifestExport<'a>,
    attributes: Attributes<'_>,
    found: &mut dyn FnMut(Export<'a>) -> ControlFlow<()>,
) -> ControlFlow<()> {
    let Some(filter) = match_filters(export.filters(), attributes) else {
        return ControlFlow::Continue(());
    };

    found(Export {
        provider,
        protocol: export.protocol(),
        filter,
    })
}
