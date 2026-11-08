//! Экспорты загрузочной записи, которые обслуживает сам rootkeeper: сессии ядра `Hardware` и
//! `SystemInfo`, регион образа, подписка на журнал и публикация признаков.

use alloc::vec::Vec;

use bootstrap_abi::{ImageError, bootstrap, features, hardware, image, system_info};
use ipc::Protocol as _;
use kernel_objects::{MemoryRegion, Port, Session, Signal, kind};
use log_abi::{JournalError, LogRing, journal};
use managed_component::GrantError;
use runtime::PortTransport;
use syscall::{Handle, Rights};

use crate::{BudgetFailure, SystemImage, system::Records};

const IMAGE_REGION_GRANT: &str = "image region";
const JOURNAL_REGION_GRANT: &str = "journal region";
const JOURNAL_SIGNAL_GRANT: &str = "journal signal";

const KERNEL_SESSION_RIGHTS: Rights = Rights::WRITE.union(Rights::TRANSFER);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BootExport {
    Kernel(KernelSession),
    Served(BuiltIn),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KernelSession {
    Hardware,
    SystemInfo,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BuiltIn {
    Image,
    Features,
    Journal,
}

struct JournalReader {
    incarnation: u64,
    _ring: LogRing<MemoryRegion, Signal>,
}

pub(crate) struct BuiltIns<'a> {
    hardware: Session<hardware::Protocol>,
    system_info: Session<system_info::Protocol>,
    image: &'a SystemImage,
    kernel: Handle<kind::Port>,
    journal_readers: Vec<JournalReader>,
}

impl BootExport {
    pub(crate) fn of(protocol: &str, planned: bool) -> Option<Self> {
        let export = match protocol {
            hardware::Protocol::ID => Self::Kernel(KernelSession::Hardware),
            system_info::Protocol::ID => Self::Kernel(KernelSession::SystemInfo),
            image::Protocol::ID => Self::Served(BuiltIn::Image),
            journal::Protocol::ID => Self::Served(BuiltIn::Journal),
            features::Protocol::ID if planned => Self::Served(BuiltIn::Features),
            _ => return None,
        };
        Some(export)
    }
}

impl<'a> BuiltIns<'a> {
    pub(crate) fn acquire(
        image: &'a SystemImage,
        kernel: Handle<kind::Port>,
    ) -> Result<Self, BudgetFailure> {
        let bootstrap = bootstrap::Client::new(PortTransport::new(kernel));
        let hardware = bootstrap
            .acquire_hardware()
            .wait()
            .ok()
            .map(Session::from_session)
            .ok_or(BudgetFailure::Hardware)?;

        let system_info = bootstrap
            .acquire_system_info()
            .wait()
            .ok()
            .map(Session::from_session)
            .ok_or(BudgetFailure::SystemInfo)?;

        Ok(Self {
            hardware,
            system_info,
            image,
            kernel,
            journal_readers: Vec::new(),
        })
    }

    pub(crate) fn grant(
        &self,
        children: &mut Records<'a>,
        badge: u64,
        requirement: &str,
        session: KernelSession,
    ) -> Result<Port, GrantError> {
        let handle = match session {
            KernelSession::Hardware => self.hardware.handle().borrow(),
            KernelSession::SystemInfo => self.system_info.handle().borrow(),
        };
        children.grant(badge, requirement, handle, KERNEL_SESSION_RIGHTS)
    }

    pub(crate) fn region(
        &self,
        children: &mut Records<'a>,
        incarnation: u64,
    ) -> Result<MemoryRegion, ImageError> {
        // Ключ выдачи содержит пробел, которого нет в имени требования.
        children
            .grant(
                incarnation,
                IMAGE_REGION_GRANT,
                self.image.mapping.region().borrow(),
                Rights::READ | Rights::DUPLICATE | Rights::TRANSFER,
            )
            .map_err(|error| match error {
                GrantError::NotRunning => ImageError::Refused,
                GrantError::Kernel(_) => ImageError::NoSpace,
            })
    }

    pub(crate) fn subscribe(
        &mut self,
        children: &mut Records<'a>,
        incarnation: u64,
    ) -> Result<LogRing<MemoryRegion, Signal>, JournalError> {
        if self
            .journal_readers
            .iter()
            .any(|reader| reader.incarnation == incarnation)
        {
            return Err(JournalError::Refused);
        }
        self.journal_readers
            .try_reserve(1)
            .map_err(|_| JournalError::Refused)?;

        let ring = bootstrap::Client::new(PortTransport::new(self.kernel))
            .acquire_log()
            .wait()
            .map_err(|_| JournalError::Refused)?;

        let ring = LogRing {
            region: MemoryRegion::from(ring.region),
            signal: Signal::from(ring.signal),
        };
        let granted = grant_ring(children, incarnation, &ring);
        // Закрытие исходного handle отзывает выданные копии, поэтому учёт держит его до конца
        // incarnation. Повторная выдача по тем же ключам отдала бы прежние копии, и incarnation,
        // дошедшая до выдачи, подписку израсходовала.
        self.journal_readers.push(JournalReader {
            incarnation,
            _ring: ring,
        });
        granted.map_err(|_| JournalError::Refused)
    }

    pub(crate) fn forget(&mut self, badge: u64) {
        // Конец incarnation закрывает исходные handle её подписки.
        self.journal_readers
            .retain(|reader| reader.incarnation != badge);
    }
}

fn grant_ring(
    children: &mut Records<'_>,
    incarnation: u64,
    ring: &LogRing<MemoryRegion, Signal>,
) -> Result<LogRing<MemoryRegion, Signal>, GrantError> {
    Ok(LogRing {
        region: children.grant(
            incarnation,
            JOURNAL_REGION_GRANT,
            ring.region.borrow(),
            Rights::READ | Rights::TRANSFER,
        )?,
        // Подписчику `WRITE` нужен для сброса сигнала перед ожиданием.
        signal: children.grant(
            incarnation,
            JOURNAL_SIGNAL_GRANT,
            ring.signal.borrow(),
            Rights::READ | Rights::WRITE | Rights::TRANSFER,
        )?,
    })
}
