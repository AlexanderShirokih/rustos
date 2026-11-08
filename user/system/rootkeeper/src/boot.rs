use alloc::{boxed::Box, format, rc::Rc, sync::Arc};

use bootstrap_abi::bootstrap;
use component_abi::{ComponentManifest, PROTOCOL_ID_MAX, decode_manifest};
use executor::Executor;
use kernel_objects::{MemoryRegion, ReadOnlyMapping, kind};
use log_relay::{KernelLogSink, LogRelayThread};
use managed_component::ImagePages;
use runtime::{Mutex, PortTransport};
use syscall::{Handle, ProcessName};
use userland::{DecodedProgram, ProgramView};
use userland_image::{
    BOOT_PLAN_PATH, BootPlan, COMPONENT_PROGRAM_NAME, DecodedImage, ExportIndex, PlanComponent,
    PlanDecodeError, decode, decode_plan,
};

use crate::{
    AddFailure, BudgetFailure, Component, RootSystem, SEARCH_LIMITS, SearchLimits, Stopped,
    SystemImage,
    relay::{ComponentNames, LogSources},
    serve,
    system::log_line,
};

/// Типы отказов при получении userland-образа и подготовке компонентов из плана загрузки.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootFailure {
    /// Userland-образ недоступен либо не разобран.
    BadImage,
    /// В образе нет записи плана загрузочной композиции.
    PlanMissing,
    /// Запись плана не разобрана.
    Plan(PlanDecodeError),
    /// В образе отсутствует программа, указанная в плане загрузки.
    ProgramMissing,
    /// Ресурса композиции не хватило.
    Budget(BudgetFailure),
}

impl BootFailure {
    /// Код выхода rootkeeper, соответствующий отказу.
    #[must_use]
    pub const fn stopped(self) -> Stopped {
        match self {
            Self::BadImage | Self::PlanMissing | Self::Plan(_) | Self::ProgramMissing => {
                Stopped::BadImage
            }
            Self::Budget(_) => Stopped::Startup,
        }
    }

    pub(crate) const fn message(self) -> &'static str {
        match self {
            Self::BadImage => "userland image unavailable",
            Self::PlanMissing => "boot plan record missing",
            Self::Plan(_) => "boot plan not decoded",
            Self::ProgramMissing => "component program missing",
            Self::Budget(BudgetFailure::LogSession) => "log session not minted",
            Self::Budget(BudgetFailure::Root) => "root resource unavailable",
            Self::Budget(BudgetFailure::Reserve) => "component reserve not granted",
            Self::Budget(BudgetFailure::StartupPort) => "startup port not created",
            Self::Budget(BudgetFailure::WakeSignal) => "composition signal not created",
            Self::Budget(BudgetFailure::Hardware) => "hardware session not granted",
            Self::Budget(BudgetFailure::SystemInfo) => "system info session not granted",
        }
    }
}

impl SystemImage {
    /// Забирает у ядра capability образа и отображает его read-only.
    pub fn acquire(kernel: Handle<kind::Port>) -> Result<Self, BootFailure> {
        let client = bootstrap::Client::new(PortTransport::new(kernel));
        let region = client
            .acquire_userland_image()
            .wait()
            .map(MemoryRegion::from)
            .map_err(|_| BootFailure::BadImage)?;

        let mapping = ReadOnlyMapping::new(region).map_err(|_| BootFailure::BadImage)?;
        Ok(Self { mapping })
    }

    /// Страницы образа, из которых запуск отображает код программ образа.
    #[must_use]
    pub const fn pages(&self) -> ImagePages<'_> {
        ImagePages::new(&self.mapping)
    }

    /// Таблица записей образа.
    pub fn entries(&self) -> Result<DecodedImage<'_>, BootFailure> {
        decode(self.mapping.as_bytes()).map_err(|_| BootFailure::BadImage)
    }

    /// Разбирает план загрузочной композиции из записи `entry`.
    pub fn plan(&self, entry: &str) -> Result<BootPlan<'_>, BootFailure> {
        let record = self
            .entries()?
            .entry(entry)
            .ok_or(BootFailure::PlanMissing)?;
        decode_plan(record.data()).map_err(BootFailure::Plan)
    }

    pub(crate) fn program(&self, executable: &str) -> Option<DecodedProgram<'_>> {
        let path = format!("{executable}/{COMPONENT_PROGRAM_NAME}");
        let entry = self.entries().ok()?.entry(&path)?;
        userland::decode_program(entry.data()).ok()
    }
}

impl<'a> RootSystem<'a> {
    /// Добавляет начальные компоненты через API родителя. План нужен только этому адаптеру.
    /// Программы индекса `index` становятся провайдерами по заявке, журналы записей выдаёт
    /// `sources`, пределы состояния запросов задают `limits`.
    pub fn bring_up(
        image: &'a SystemImage,
        plan: BootPlan<'a>,
        index: ExportIndex<'a>,
        kernel: Handle<kind::Port>,
        sources: LogSources,
        limits: SearchLimits,
    ) -> Result<Self, BootFailure> {
        let boot = plan.component(0).ok_or(BootFailure::PlanMissing)?;
        let manifest = boot_manifest(image, boot.executable())?;
        let mut system = Self::new(image, kernel, boot, manifest, index, sources, limits)
            .map_err(BootFailure::Budget)?;

        for (record, component) in plan.components().enumerate().skip(1) {
            let record = u16::try_from(record).map_err(|_| BootFailure::ProgramMissing)?;
            system.add_planned(image, kernel, record, component)?;
        }
        Ok(system)
    }

    fn add_planned(
        &mut self,
        image: &'a SystemImage,
        kernel: Handle<kind::Port>,
        record: u16,
        component: PlanComponent<'a>,
    ) -> Result<(), BootFailure> {
        let program = image
            .program(component.executable())
            .ok_or(BootFailure::ProgramMissing)?;
        let log = self
            .log_sources
            .session(record)
            .ok_or(BootFailure::Budget(BudgetFailure::LogSession))?;
        let declared = Component {
            name: ProcessName::new(component.name()).ok_or(BootFailure::BadImage)?,
            executable: component.executable(),
            program,
            memory_limit: component.memory_limit(),
            restarts: component.restarts(),
        };

        self.add(declared, log).map(drop).map_err(|failure| {
            log_line(
                kernel,
                format_args!("{} not added: {failure:?}", component.name()),
            );
            match failure {
                AddFailure::Resource(_) => BootFailure::Budget(BudgetFailure::Reserve),
                AddFailure::Name | AddFailure::Capacity | AddFailure::Declaration => {
                    BootFailure::ProgramMissing
                }
            }
        })
    }
}

/// Поднимает композицию загрузочного плана и служит её родителем. Возвращается только при
/// отказе подъёма либо выходе из оборота.
pub fn run(kernel: Handle<kind::Port>) -> Stopped {
    let system = match compose(kernel) {
        Ok(system) => Arc::new(Mutex::new(system)),
        Err(stopped) => return stopped,
    };
    log_line(kernel, format_args!("composition started"));

    let executor = match Executor::new() {
        Ok(executor) => Rc::new(executor),
        Err(error) => {
            log_line(kernel, format_args!("executor not started: {error:?}"));
            return Stopped::Startup;
        }
    };

    executor.block_on(serve(&executor, system));
    Stopped::Subsystem
}

fn compose(kernel: Handle<kind::Port>) -> Result<RootSystem<'static>, Stopped> {
    let image: &'static SystemImage = Box::leak(Box::new(
        SystemImage::acquire(kernel).map_err(|failure| refuse_boot(kernel, failure))?,
    ));
    let (plan, index) = image
        .plan(BOOT_PLAN_PATH)
        .and_then(|plan| Ok((plan, ExportIndex::new(image.entries()?, BOOT_PLAN_PATH))))
        .map_err(|failure| refuse_boot(kernel, failure))?;

    let names = ComponentNames::of(&plan);
    let Ok(relay) = LogRelayThread::start(names.clone(), KernelLogSink::new(kernel)) else {
        log_line(kernel, format_args!("log relay not started"));
        return Err(Stopped::Startup);
    };

    let sources = LogSources::new(names, relay);
    RootSystem::bring_up(image, plan, index, kernel, sources, SEARCH_LIMITS)
        .map_err(|failure| refuse_boot(kernel, failure))
}

fn boot_manifest<'a>(
    image: &'a SystemImage,
    executable: &str,
) -> Result<ComponentManifest<'a>, BootFailure> {
    let program = image
        .program(executable)
        .ok_or(BootFailure::ProgramMissing)?;
    let manifest = decode_manifest(program.manifest()).map_err(|_| BootFailure::BadImage)?;
    if manifest.requirements().next().is_some()
        || manifest
            .exports()
            .any(|export| export.protocol().len() > PROTOCOL_ID_MAX)
    {
        return Err(BootFailure::BadImage);
    }
    Ok(manifest)
}

fn refuse_boot(kernel: Handle<kind::Port>, failure: BootFailure) -> Stopped {
    log_line(kernel, format_args!("{}", failure.message()));
    failure.stopped()
}
