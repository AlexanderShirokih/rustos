//! Таблица записей композиции: объявления компонентов и состояние их жизненного цикла.

use alloc::{string::String, vec::Vec};

use bootstrap_abi::features;
use component_abi::{
    ComponentManifest, ManifestExport, ManifestRequirement, PROTOCOL_ID_MAX, REQUIREMENT_NAME_MAX,
    decode_manifest,
};
use ipc::Protocol as _;
use kernel_objects::{Error, Session};
use log_abi::log;
use managed_component::{Outcome, Status};
use syscall::SyscallError;
use userland::ProgramView;

use crate::{AddFailure, Component};

const NO_MEMORY: Error = Error::Syscall(SyscallError::OutOfMemory);

pub(crate) const BOOT_RECORD: u16 = 0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Origin {
    Plan,
    Index,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verdict {
    Restart,
    LimitReached,
    Remove,
    Idle,
}

pub(crate) struct Record<'a> {
    pub(crate) name: String,
    pub(crate) executable: &'a str,
    pub(crate) origin: Origin,
    pub(crate) manifest: ComponentManifest<'a>,
    restarts: u32,
    log: Option<Session<log::Protocol>>,
    restarts_spent: u32,
    incarnation: u32,
    publication_closed: bool,
}

pub(crate) struct RecordTable<'a> {
    records: Vec<Record<'a>>,
}

impl<'a> Record<'a> {
    pub(crate) fn boot(name: &str, executable: &'a str, manifest: ComponentManifest<'a>) -> Self {
        Self::new(
            String::from(name),
            executable,
            Origin::Plan,
            manifest,
            0,
            None,
        )
    }

    pub(crate) fn declared(
        component: &Component<'a>,
        origin: Origin,
        log: Session<log::Protocol>,
    ) -> Result<Self, AddFailure> {
        let name = owned(component.name.as_str()).ok_or(AddFailure::Resource(NO_MEMORY))?;
        let manifest =
            decode_manifest(component.program.manifest()).map_err(|_| AddFailure::Declaration)?;

        if component.memory_limit == 0 || !admissible(&manifest, origin) {
            return Err(AddFailure::Declaration);
        }
        Ok(Self::new(
            name,
            component.executable,
            origin,
            manifest,
            component.restarts,
            Some(log),
        ))
    }

    const fn new(
        name: String,
        executable: &'a str,
        origin: Origin,
        manifest: ComponentManifest<'a>,
        restarts: u32,
        log: Option<Session<log::Protocol>>,
    ) -> Self {
        Self {
            name,
            executable,
            origin,
            manifest,
            restarts,
            log,
            restarts_spent: 0,
            incarnation: 0,
            publication_closed: false,
        }
    }

    pub(crate) fn requirement(&self, name: &str) -> Option<ManifestRequirement<'a>> {
        self.manifest
            .requirements()
            .find(|requirement| requirement.name() == name)
    }

    pub(crate) fn export(&self, protocol: &str) -> Option<ManifestExport<'a>> {
        self.manifest
            .exports()
            .find(|export| export.protocol() == protocol)
    }

    pub(crate) fn publisher(&self) -> bool {
        self.origin == Origin::Plan
            && self
                .manifest
                .requirements()
                .any(|requirement| requirement.protocol() == features::Protocol::ID)
    }

    pub(crate) const fn log(&self) -> Option<&Session<log::Protocol>> {
        self.log.as_ref()
    }

    pub(crate) const fn restarts_spent(&self) -> u32 {
        self.restarts_spent
    }

    pub(crate) const fn incarnation(&self) -> u32 {
        self.incarnation
    }

    pub(crate) fn depart(&mut self, outcome: Outcome) -> Verdict {
        self.publication_closed = false;
        let verdict = verdict(outcome, self.restarts_spent, self.restarts);
        if verdict == Verdict::Restart {
            self.restarts_spent += 1;
        }
        verdict
    }

    pub(crate) const fn relaunch(&mut self) {
        self.incarnation = self.incarnation.wrapping_add(1);
    }

    pub(crate) const fn close_publication(&mut self) {
        self.publication_closed = true;
    }

    fn publishing(&self, status: Option<Status>) -> bool {
        self.publisher()
            && !self.publication_closed
            && matches!(status, Some(Status::Waiting | Status::Running))
    }
}

impl<'a> RecordTable<'a> {
    pub(crate) fn new(boot: Record<'a>) -> Self {
        Self {
            records: alloc::vec![boot],
        }
    }

    pub(crate) fn vacancy(&mut self) -> Result<u16, AddFailure> {
        let record = u16::try_from(self.records.len()).map_err(|_| AddFailure::Capacity)?;
        self.records
            .try_reserve(1)
            .map_err(|_| AddFailure::Resource(NO_MEMORY))?;
        Ok(record)
    }

    pub(crate) fn push(&mut self, record: Record<'a>) {
        self.records.push(record);
    }

    pub(crate) fn next(&self) -> Option<u16> {
        u16::try_from(self.records.len()).ok()
    }

    pub(crate) fn get(&self, record: u16) -> Option<&Record<'a>> {
        self.records.get(usize::from(record))
    }

    pub(crate) fn get_mut(&mut self, record: u16) -> Option<&mut Record<'a>> {
        self.records.get_mut(usize::from(record))
    }

    pub(crate) fn named(&self, name: &str) -> Option<u16> {
        self.position(|record| record.name == name)
    }

    pub(crate) fn of_executable(&self, executable: &str) -> Option<u16> {
        self.position(|record| record.executable == executable)
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (u16, &Record<'a>)> {
        (0..=u16::MAX).zip(&self.records)
    }

    pub(crate) fn publication_pending(&self, status: impl Fn(u16) -> Option<Status>) -> bool {
        self.iter()
            .any(|(number, record)| record.publishing(status(number)))
    }

    pub(crate) fn launchable(&self, publication_pending: bool, record: u16) -> bool {
        !publication_pending || self.get(record).is_some_and(Record::publisher)
    }

    fn position(&self, matches: impl FnMut(&Record<'a>) -> bool) -> Option<u16> {
        let position = self.records.iter().position(matches)?;
        u16::try_from(position).ok()
    }
}

fn admissible(manifest: &ComponentManifest<'_>, origin: Origin) -> bool {
    let requirements_fit = manifest.requirements().all(|requirement| {
        requirement.name().len() <= REQUIREMENT_NAME_MAX
            && requirement.protocol().len() <= PROTOCOL_ID_MAX
    });
    let exports_fit = manifest
        .exports()
        .all(|export| export.protocol().len() <= PROTOCOL_ID_MAX);
    let features_allowed = origin == Origin::Index || manifest.features().next().is_none();

    requirements_fit && exports_fit && features_allowed
}

const fn verdict(outcome: Outcome, spent: u32, limit: u32) -> Verdict {
    match outcome {
        Outcome::LaunchFailed | Outcome::BudgetNotReturned => Verdict::Remove,
        Outcome::Exit(0) => Verdict::Idle,
        Outcome::Exit(_) | Outcome::TakenDown if spent < limit => Verdict::Restart,
        Outcome::Exit(_) | Outcome::TakenDown => Verdict::LimitReached,
    }
}

pub(crate) fn owned(text: &str) -> Option<String> {
    let mut owned = String::new();
    owned.try_reserve_exact(text.len()).ok()?;
    owned.push_str(text);
    Some(owned)
}
