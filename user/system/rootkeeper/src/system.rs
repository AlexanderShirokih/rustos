//! Записи компонентов и обслуживание их требований родителем.

use alloc::sync::Arc;
use core::{
    fmt::{Arguments, Write as _},
    task::{Context, Poll},
};

use bootstrap_abi::{FeaturesError, ImageError, bootstrap, log_message_max};
use component_abi::{
    AcceptError, AttributeSet, Attributes, ComponentManifest, Found, LOG_REQUIREMENT, ProtocolName,
    QueryAttributes, RequirementMode, SessionError, SessionRequirement, component_startup,
};
use ipc::{IntoWireValue, Protocol as _, wire::Cap};
use kernel_objects::{
    Delivery, Error, IssuedHandle, Port, ReadOnlyMapping, Resource, Session, Signal, kind,
};
use log_abi::{JournalError, LogBuffer, LogRing, log};
use managed_component::{Accept, Children, Departure, Outcome, Purpose, Status};
use runtime::{PortTransport, Termination, Timeout};
use syscall::{Handle, ProcessName, Rights, SIGNALED, WaitItem, WakeCount};
use userland::DecodedProgram;
use userland_image::{ExportIndex, PlanComponent};

use crate::{
    builtin::{BootExport, BuiltIn, BuiltIns},
    catalog::{Catalog, Export, Provider},
    component::{Component, ImporterRequirement},
    features::Features,
    importers::{Bindings, Importers},
    records::{BOOT_RECORD, Origin, Record, RecordTable, Verdict, owned},
    relay::LogSources,
    searches::{
        NextReceipt, Search, SearchLimits, SearchState, Searches, Watch, enumeration_bytes,
        watch_bytes, watch_found_bytes,
    },
};

const LOG_TAG: &str = "rootkeeper";

const IMPLICIT_MEMORY_LIMIT: u64 = 16 * 1024 * 1024;

const IMPLICIT_RESTARTS: u32 = 0;

/// Срок возврата бюджета перед перезапуском записи.
pub const BUDGET_RETURN_TIMEOUT: Timeout = Timeout::from_secs(1);

type Debt = IssuedHandle<kind::Reply>;
pub(crate) type Records<'a> = Children<'a, Holder, DecodedProgram<'a>>;
type NextAnswer<'a> = (
    Result<Option<Found<Port>>, SessionError>,
    Option<NextReceipt<'a>>,
);

/// Код, с которым завершается процесс rootkeeper. Паника завершает его кодом
/// `runtime::FAILED_EXIT_CODE`, равным коду [`Stopped::Startup`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stopped {
    /// Relay журнала не поднялся либо ресурса композиции не хватило.
    Startup = 1,
    /// Userland-образ, план загрузки либо программа записи недоступны.
    BadImage = 2,
    /// Главный поток вышел из оборота.
    Subsystem = 3,
}

/// Ресурс композиции, которого не хватило.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetFailure {
    /// Сессия журнала записи не выдана.
    LogSession,
    /// Корневой metering resource недоступен.
    Root,
    /// Резерв бюджета компонента не выдан.
    Reserve,
    /// Порт `ComponentStartup` не создан.
    StartupPort,
    /// Сигнал изменений композиции не создан.
    WakeSignal,
    /// Ядро не выдало сессию `Hardware`.
    Hardware,
    /// Ядро не выдало сессию `SystemInfo`.
    SystemInfo,
}

/// Отказ [`RootSystem::importer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImporterRefusal {
    /// Имя или протокол требования недопустимы.
    Requirement(usize),
    /// Порт импортёра не создан.
    Importer(Error),
}

/// Состояние записи компонента.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordState {
    /// Состояние текущей incarnation. Запись в [`Status::Removed`] больше не запускается.
    pub status: Status,
    /// Перезапуски, списанные с лимита записи.
    pub restarts_spent: u32,
}

/// Отказ [`RootSystem::add`].
#[derive(Debug)]
pub enum AddFailure {
    /// Имя записи уже зарегистрировано.
    Name,
    /// Число записей превышает диапазон номера компонента.
    Capacity,
    /// Описание требований, экспортов или бюджета недопустимо либо программа требует признак.
    Declaration,
    /// Резерв бюджета либо память записи не выделены.
    Resource(Error),
}

/// Userland-образ, отображённый в адресное пространство rootkeeper.
pub struct SystemImage {
    pub(crate) mapping: ReadOnlyMapping,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Holder {
    Record(u16),
    Importer(usize),
    Search(u64),
    Served(BuiltIn, u64),
}

/// Родитель зарегистрированных компонентов. [`crate::serve`] обслуживает сессии и сроки записей.
pub struct RootSystem<'a> {
    children: Records<'a>,
    changed: Signal,
    records: RecordTable<'a>,
    pub(crate) log_sources: LogSources,
    index: ExportIndex<'a>,
    image: &'a SystemImage,
    kernel: Handle<kind::Port>,
    importers: Importers,
    features: Features,
    searches: Searches<'a>,
    limits: SearchLimits,
    built_ins: BuiltIns<'a>,
    resource: Resource,
}

impl Termination for Stopped {
    fn report(self) -> i32 {
        self as i32
    }
}

impl<'a> RootSystem<'a> {
    pub(crate) fn new(
        image: &'a SystemImage,
        kernel: Handle<kind::Port>,
        boot: PlanComponent<'a>,
        manifest: ComponentManifest<'a>,
        index: ExportIndex<'a>,
        log_sources: LogSources,
        limits: SearchLimits,
    ) -> Result<Self, BudgetFailure> {
        let resource = Resource::self_resource().map_err(|_| BudgetFailure::Root)?;
        let children = Children::new(image.pages()).map_err(|_| BudgetFailure::StartupPort)?;
        let built_ins = BuiltIns::acquire(image, kernel)?;

        Ok(Self {
            children,
            changed: Signal::create().map_err(|_| BudgetFailure::WakeSignal)?,
            records: RecordTable::new(Record::boot(boot.name(), boot.executable(), manifest)),
            log_sources,
            index,
            image,
            kernel,
            importers: Importers::default(),
            features: Features::default(),
            searches: Searches::default(),
            limits,
            built_ins,
            resource,
        })
    }

    /// Добавляет запись и возвращает её номер. Программа с признаками отвергается с
    /// [`AddFailure::Declaration`].
    pub fn add(
        &mut self,
        component: Component<'a>,
        log: Session<log::Protocol>,
    ) -> Result<u16, AddFailure> {
        self.insert(component, Origin::Plan, log)
    }

    /// Память состояния перечисления из `matches` совпадений по требованию `requirement`
    /// вместе с его выдачей. Перечисление без совпадений и результат поиска занимают
    /// `enumeration_bytes(requirement, 0)`.
    #[must_use]
    pub const fn enumeration_bytes(requirement: &str, matches: usize) -> usize {
        enumeration_bytes(requirement, matches)
    }

    /// Создаёт клиентскую capability импортёра с требованиями `requirements`. Родитель отвечает
    /// по ней на `session` и `all` требования из `requirements`. Поток обслуживания
    /// [`crate::serve`] не вызывает по ней.
    pub fn importer(
        &mut self,
        requirements: &[ImporterRequirement],
    ) -> Result<Port, ImporterRefusal> {
        let bindings = Bindings::of(requirements).map_err(ImporterRefusal::Requirement)?;
        let port = self
            .children
            .importer(Holder::Importer(self.importers.next()))
            .map_err(ImporterRefusal::Importer)?;
        self.importers.push(bindings);
        Ok(port)
    }

    /// Завершает процесс работающей записи `name` кодом `code`. Обслуживание
    /// [`crate::serve`] решает, что делать с записью, по событию ухода процесса.
    pub fn terminate(&mut self, name: &str, code: u32) {
        if let Some(record) = self.records.named(name) {
            self.children.terminate(Holder::Record(record), code);
        }
    }

    /// Возвращает состояние записи `name` либо `None`, если такая запись не зарегистрирована.
    #[must_use]
    pub fn record(&self, name: &str) -> Option<RecordState> {
        let record = self.records.named(name)?;
        Some(RecordState {
            status: self.children.status(Holder::Record(record))?,
            restarts_spent: self.records.get(record)?.restarts_spent(),
        })
    }

    fn insert(
        &mut self,
        component: Component<'a>,
        origin: Origin,
        log: Session<log::Protocol>,
    ) -> Result<u16, AddFailure> {
        if self.records.named(component.name.as_str()).is_some() {
            return Err(AddFailure::Name);
        }
        let record = Record::declared(&component, origin, log)?;
        let number = self.records.vacancy()?;

        self.children
            .add(
                Holder::Record(number),
                component.program,
                component.name,
                &self.resource,
                component.memory_limit,
                BUDGET_RETURN_TIMEOUT,
            )
            .map_err(AddFailure::Resource)?;

        self.records.push(record);
        self.notify();
        Ok(number)
    }

    fn add_implicit(
        &mut self,
        name: &'a str,
        executable: &'a str,
        program: DecodedProgram<'a>,
    ) -> Result<u16, SessionError> {
        let record = self.records.next().ok_or(SessionError::NoSpace)?;
        let process = ProcessName::new(name).ok_or(SessionError::Refused)?;
        let log = self
            .log_sources
            .register(record, name)
            .ok_or(SessionError::NoSpace)?;
        let component = Component {
            name: process,
            executable,
            program,
            memory_limit: IMPLICIT_MEMORY_LIMIT,
            restarts: IMPLICIT_RESTARTS,
        };

        self.insert(component, Origin::Index, log)
            .map_err(|failure| {
                self.log_sources.retract(record);
                self.log(format_args!("{name} not added: {failure:?}"));
                match failure {
                    AddFailure::Resource(_) | AddFailure::Capacity => SessionError::NoSpace,
                    AddFailure::Name | AddFailure::Declaration => SessionError::Refused,
                }
            })
    }

    fn launch_due(&mut self) {
        loop {
            let pending = self.publication_pending();
            let records = &self.records;
            let Some(departure) = self
                .children
                .launch_due(|child| launchable(records, pending, child))
            else {
                return;
            };
            self.decide(departure);
        }
    }

    fn next_launch(&self) -> Timeout {
        let pending = self.publication_pending();
        self.children
            .next_launch(|child| launchable(&self.records, pending, child))
    }

    fn publication_pending(&self) -> bool {
        self.records
            .publication_pending(|record| self.children.status(Holder::Record(record)))
    }

    fn decide(&mut self, departure: Departure<Holder>) {
        let Holder::Record(number) = departure.child else {
            return;
        };
        let Some(record) = self.records.get_mut(number) else {
            return;
        };

        let verdict = record.depart(departure.outcome);
        log_departure(self.kernel, &record.name, departure.outcome);
        if verdict == Verdict::LimitReached {
            log_line(
                self.kernel,
                format_args!("{} restart limit reached", record.name),
            );
        }

        let child = Holder::Record(number);
        match verdict {
            Verdict::Restart => self.relaunch(number),
            Verdict::LimitReached => self.children.refuse_pending(child),
            Verdict::Remove => self.children.remove(child),
            Verdict::Idle if self.children.has_pending(child) => self.relaunch(number),
            Verdict::Idle => {}
        }
    }

    fn relaunch(&mut self, number: u16) {
        let child = Holder::Record(number);
        if self.children.status(child) != Some(Status::Departed) {
            return;
        }
        if let Some(record) = self.records.get_mut(number) {
            record.relaunch();
        }
        self.children.restart(child);
    }

    const fn catalog(&self) -> Catalog<'_, 'a> {
        Catalog {
            records: &self.records,
            children: &self.children,
            features: &self.features,
            index: &self.index,
            image: self.image,
            kernel: self.kernel,
        }
    }

    fn declared(
        &self,
        holder: Option<Holder>,
        name: &str,
        protocol: &str,
    ) -> Result<RequirementMode, SessionError> {
        match holder {
            Some(Holder::Record(record)) => self
                .records
                .get(record)
                .and_then(|record| record.requirement(name))
                .filter(|requirement| requirement.protocol() == protocol)
                .map(|requirement| requirement.mode()),
            Some(Holder::Importer(importer)) => self.importers.mode(importer, name, protocol),
            _ => None,
        }
        .ok_or(SessionError::Refused)
    }

    fn open_export(
        &mut self,
        owner: u64,
        requirement: &str,
        export: Export<'a>,
        attributes: Attributes<'_>,
        reply: component_startup::session::Reply<Debt>,
    ) {
        match self.provider(owner, requirement, export) {
            Err(error) => {
                let _ = reply.send(Err::<Port, _>(error));
            }
            Ok(BOOT_RECORD) => {
                let answer = self.boot_export(owner, requirement, export.protocol);
                let _ = reply.send(answer);
            }
            Ok(provider) => {
                self.relaunch(provider);
                self.children.request(
                    Holder::Record(provider),
                    owner,
                    requirement,
                    export.protocol,
                    AttributeSet::new(attributes),
                    reply,
                );
            }
        }
    }

    fn provider(
        &mut self,
        owner: u64,
        requirement: &str,
        export: Export<'a>,
    ) -> Result<u16, SessionError> {
        if !matches!(export.provider, Provider::Record(BOOT_RECORD)) {
            self.admit(owner, Records::request_bytes(requirement, export.protocol))?;
        }

        let provider = match export.provider {
            Provider::Record(record) => record,
            Provider::Program {
                name,
                executable,
                program,
            } => match self.records.of_executable(executable) {
                Some(record) => record,
                None => self.add_implicit(name, executable, program)?,
            },
        };

        if !self.catalog().available(provider) {
            return Err(SessionError::Unavailable);
        }
        Ok(provider)
    }

    fn all_query<'q>(
        &self,
        badge: u64,
        requirement: SessionRequirement<'_>,
        attributes: QueryAttributes<'q>,
    ) -> Result<Attributes<'q>, SessionError> {
        let attributes = Attributes::decode(attributes).ok_or(SessionError::Refused)?;
        let mode = self.declared(
            self.children.caller(badge),
            requirement.name,
            requirement.protocol,
        )?;
        if mode != RequirementMode::All {
            return Err(SessionError::Refused);
        }
        Ok(attributes)
    }

    fn found(&mut self, id: u64, export: Export<'a>) -> Result<Found<Port>, SessionError> {
        let search = self.searches.get(id).ok_or(SessionError::Refused)?;
        self.admit(search.owner, enumeration_bytes(&search.requirement, 0))?;

        let owner = search.owner;
        let requirement = owned(&search.requirement).ok_or(SessionError::NoSpace)?;
        let attributes = search.attributes.clone();
        let session =
            self.issue_search(owner, requirement, attributes, SearchState::Found(export))?;

        Ok(Found {
            session,
            protocol: ProtocolName::new(export.protocol).ok_or(SessionError::Refused)?,
            filter: AttributeSet::new(export.filter),
        })
    }

    fn search_of(&self, badge: u64) -> Option<u64> {
        match self.children.caller(badge) {
            Some(Holder::Search(id)) => Some(id),
            _ => None,
        }
    }

    fn admit(&self, owner: u64, bytes: usize) -> Result<(), SessionError> {
        let held = self.searches.held(self.children.held(owner), Some(owner));
        let total = self.searches.held(self.children.held_total(), None);
        self.limits.admit(held, total, bytes)
    }

    fn issue_search(
        &mut self,
        owner: u64,
        requirement: alloc::string::String,
        attributes: AttributeSet,
        state: SearchState<'a>,
    ) -> Result<Port, SessionError> {
        let id = self.searches.reserve()?;
        let issued =
            self.children
                .issue(owner, &requirement, Purpose::Search, Holder::Search(id))?;
        self.searches
            .push(id, Search::new(owner, requirement, attributes, state));
        Ok(issued)
    }

    fn forget(&mut self, badge: u64, holder: Option<Holder>) {
        let search = match holder {
            Some(Holder::Search(id)) => Some(id),
            _ => None,
        };
        self.searches.forget(badge, search);
        self.features.forget(badge);

        if let Some(Holder::Served(BuiltIn::Features, owner)) = holder
            && let Some(Holder::Record(record)) = self.children.caller(owner)
            && let Some(record) = self.records.get_mut(record)
        {
            record.close_publication();
        }

        self.built_ins.forget(badge);
    }

    fn log_session(
        &mut self,
        record: u16,
        badge: u64,
        protocol: &str,
    ) -> Result<Port, SessionError> {
        if protocol != log::Protocol::ID {
            return Err(SessionError::Refused);
        }
        let source = self
            .records
            .get(record)
            .and_then(Record::log)
            .ok_or(SessionError::Refused)?;
        self.children
            .grant(
                badge,
                LOG_REQUIREMENT,
                source.handle().borrow(),
                Rights::WRITE | Rights::TRANSFER,
            )
            .map_err(SessionError::from)
    }

    fn boot_export(
        &mut self,
        badge: u64,
        requirement: &str,
        protocol: &str,
    ) -> Result<Port, SessionError> {
        let Some(Holder::Record(record)) = self.children.caller(badge) else {
            return Err(SessionError::Refused);
        };
        let planned = self
            .records
            .get(record)
            .is_some_and(|record| record.origin == Origin::Plan);

        let session = match BootExport::of(protocol, planned).ok_or(SessionError::Refused)? {
            BootExport::Kernel(session) => {
                self.built_ins
                    .grant(&mut self.children, badge, requirement, session)
            }
            BootExport::Served(service) => {
                self.admit(badge, Records::ISSUE_BYTES)?;
                self.children.issue(
                    badge,
                    requirement,
                    Purpose::Requirement,
                    Holder::Served(service, badge),
                )
            }
        };
        session.map_err(SessionError::from)
    }

    pub(crate) fn log(&self, line: Arguments<'_>) {
        log_line(self.kernel, line);
    }
}

impl RootSystem<'_> {
    pub(crate) fn request_session(
        &mut self,
        frame: &Delivery,
        requirement: SessionRequirement<'_>,
        attributes: QueryAttributes<'_>,
        reply: component_startup::session::Reply<Debt>,
    ) {
        let badge = frame.badge;
        let name = requirement.name;
        let protocol = requirement.protocol;
        let Some(attributes) = Attributes::decode(attributes) else {
            let _ = reply.send(Err::<Port, _>(SessionError::Refused));
            return;
        };

        let holder = self.children.caller(badge);
        if let Some(Holder::Record(record)) = holder
            && name == LOG_REQUIREMENT
        {
            let answer = if attributes.is_empty() {
                self.log_session(record, badge, protocol)
            } else {
                Err(SessionError::Refused)
            };
            let _ = reply.send(answer);
            return;
        }

        let export = self
            .declared(holder, name, protocol)
            .and_then(|_| self.catalog().only(protocol, attributes));
        match export {
            Ok(export) => self.open_export(badge, name, export, attributes, reply),
            Err(error) => {
                let _ = reply.send(Err::<Port, _>(error));
            }
        }
    }

    pub(crate) fn all_exports(
        &mut self,
        frame: &Delivery,
        requirement: SessionRequirement<'_>,
        attributes: QueryAttributes<'_>,
    ) -> Result<Port, SessionError> {
        let attributes = self.all_query(frame.badge, requirement, attributes)?;
        let count = self.catalog().count(requirement.protocol, attributes);
        self.admit(frame.badge, enumeration_bytes(requirement.name, count))?;

        let name = owned(requirement.name).ok_or(SessionError::NoSpace)?;
        let snapshot = self
            .catalog()
            .snapshot(requirement.protocol, attributes, count)
            .ok_or(SessionError::NoSpace)?;
        self.issue_search(
            frame.badge,
            name,
            AttributeSet::new(attributes),
            SearchState::Enumeration(snapshot),
        )
    }

    pub(crate) fn watch_exports(
        &mut self,
        frame: &Delivery,
        requirement: SessionRequirement<'_>,
        attributes: QueryAttributes<'_>,
    ) -> Result<Port, SessionError> {
        let attributes = self.all_query(frame.badge, requirement, attributes)?;
        self.admit(
            frame.badge,
            watch_bytes(requirement.name, requirement.protocol),
        )?;

        let protocol = owned(requirement.protocol).ok_or(SessionError::NoSpace)?;
        self.issue_search(
            frame.badge,
            owned(requirement.name).ok_or(SessionError::NoSpace)?,
            AttributeSet::new(attributes),
            SearchState::Watch(Watch::new(protocol)),
        )
    }

    pub(crate) fn open_found(
        &mut self,
        frame: &Delivery,
        reply: component_startup::open::Reply<Debt>,
    ) {
        let found = self
            .search_of(frame.badge)
            .and_then(|id| self.searches.found(id));
        let Some((search, export)) = found else {
            let _ = reply.send(Err::<Port, _>(SessionError::Refused));
            return;
        };

        let (owner, attributes) = (search.owner, search.attributes.clone());
        let Some(requirement) = owned(&search.requirement) else {
            let _ = reply.send(Err::<Port, _>(SessionError::NoSpace));
            return;
        };
        self.open_export(
            owner,
            &requirement,
            export,
            attributes.as_attributes(),
            reply,
        );
    }
}

impl<'a> RootSystem<'a> {
    pub(crate) fn sessions(&self) -> Arc<::component_startup::SessionPort> {
        self.children.sessions()
    }

    pub(crate) fn notify(&self) {
        let _ = self.changed.notify_all();
    }

    pub(crate) fn maintenance(&mut self) -> Result<(WaitItem, Timeout), Error> {
        self.launch_due();
        self.searches.wake_watches();

        self.changed.set(0, SIGNALED, WakeCount::None)?;
        Ok((
            WaitItem::new(self.changed.as_raw(), SIGNALED),
            self.next_launch(),
        ))
    }

    pub(crate) fn caller(&self, badge: u64) -> Option<Holder> {
        self.children.caller(badge)
    }

    pub(crate) fn gone(&mut self, badge: u64) {
        let holder = self.children.caller(badge);
        if let Some(departure) = self.children.depart(badge) {
            self.decide(departure);
        }

        self.forget(badge, holder);
        self.searches.wake_watches();
        self.notify();
    }

    pub(crate) fn has_owner(&self, badge: u64) -> bool {
        self.children.caller(badge).is_some()
    }

    pub(crate) fn begin_accept(
        &mut self,
        badge: u64,
        export: &str,
    ) -> Result<Accept<Holder>, AcceptError> {
        let provider = match self.children.caller(badge) {
            Some(Holder::Record(record))
                if self
                    .records
                    .get(record)
                    .is_some_and(|component| component.export(export).is_some()) =>
            {
                Holder::Record(record)
            }
            _ => return Err(AcceptError::Refused),
        };

        self.children.accept(provider, badge, export)
    }

    pub(crate) fn begin_next(&mut self, badge: u64, key: Arc<()>) -> Result<(), SessionError> {
        let id = self.search_of(badge).ok_or(SessionError::Refused)?;
        self.searches.begin_next(id, key)
    }

    pub(crate) fn cancel_next(&mut self, badge: u64, key: &Arc<()>) {
        if let Some(id) = self.search_of(badge) {
            self.searches.cancel_next(id, key);
        }
    }

    pub(crate) fn poll_next(
        &mut self,
        badge: u64,
        key: &Arc<()>,
        cx: &Context<'_>,
    ) -> Poll<NextAnswer<'a>> {
        let Some(id) = self.search_of(badge) else {
            return Poll::Ready((Err(SessionError::Refused), None));
        };

        let watched = self.searches.watching(id);
        let next = if watched {
            self.poll_watch(id, key, cx)
        } else {
            Poll::Ready(self.next_enumerated(id))
        };
        let export = match next {
            Poll::Pending => return Poll::Pending,
            Poll::Ready(Ok(Some(export))) => export,
            Poll::Ready(Ok(None)) => return Poll::Ready((Ok(None), None)),
            Poll::Ready(Err(error)) => return Poll::Ready((Err(error), None)),
        };

        let receipt = if watched {
            NextReceipt::Watch {
                search: id,
                key: self.catalog().key(&export),
            }
        } else {
            NextReceipt::Enumeration { search: id, export }
        };

        let value = self.found(id, export).map(Some);
        if value.is_err() {
            self.searches.finish_next(&receipt, false);
            return Poll::Ready((value, None));
        }
        Poll::Ready((value, Some(receipt)))
    }

    pub(crate) fn finish_next(&mut self, receipt: &NextReceipt<'a>, delivered: bool) {
        self.searches.finish_next(receipt, delivered);
    }

    fn poll_watch(
        &mut self,
        id: u64,
        key: &Arc<()>,
        cx: &Context<'_>,
    ) -> Poll<Result<Option<Export<'a>>, SessionError>> {
        let (search, protocol, delivered) = match self.searches.watched(id, key) {
            Ok(watched) => watched,
            Err(error) => return Poll::Ready(Err(error)),
        };
        let attributes = search.attributes.as_attributes();
        let Some(export) = self.catalog().undelivered(protocol, attributes, delivered) else {
            self.searches.park(id, cx.waker());
            return Poll::Pending;
        };

        let admitted = self.admit(search.owner, watch_found_bytes(&search.requirement));
        Poll::Ready(self.searches.claim(id, admitted).map(|()| Some(export)))
    }

    fn next_enumerated(&mut self, id: u64) -> Result<Option<Export<'a>>, SessionError> {
        loop {
            match self.searches.pop_enumerated(id)? {
                Some(export) if !self.catalog().reachable(&export) => {}
                export => return Ok(export),
            }
        }
    }
}

impl RootSystem<'_> {
    pub(crate) fn publish(&mut self, frame: &Delivery, feature: &str) -> Result<(), FeaturesError> {
        let Some(Holder::Served(BuiltIn::Features, publisher)) = self.children.caller(frame.badge)
        else {
            return Err(FeaturesError::Invalid);
        };
        self.features.publish(publisher, feature)
    }

    pub(crate) fn region(
        &mut self,
        frame: &Delivery,
    ) -> impl IntoWireValue<Delivery, Read = Result<Cap<kind::MemoryRegion>, ImageError>> + use<>
    {
        let Some(Holder::Served(BuiltIn::Image, incarnation)) = self.children.caller(frame.badge)
        else {
            return Err(ImageError::Refused);
        };
        self.built_ins.region(&mut self.children, incarnation)
    }

    pub(crate) fn subscribe(
        &mut self,
        frame: &Delivery,
    ) -> impl IntoWireValue<Delivery, Read = Result<LogRing, JournalError>> + use<> {
        let Some(Holder::Served(BuiltIn::Journal, incarnation)) = self.children.caller(frame.badge)
        else {
            return Err(JournalError::Refused);
        };
        self.built_ins.subscribe(&mut self.children, incarnation)
    }
}

fn launchable(records: &RecordTable<'_>, publication_pending: bool, child: Holder) -> bool {
    match child {
        Holder::Record(record) => records.launchable(publication_pending, record),
        _ => !publication_pending,
    }
}

fn log_departure(kernel: Handle<kind::Port>, name: &str, outcome: Outcome) {
    match outcome {
        Outcome::Exit(code) => {
            log_line(kernel, format_args!("{name} stopped with exit code {code}"));
        }
        Outcome::TakenDown => log_line(
            kernel,
            format_args!("{name} taken down: startup session closed"),
        ),
        Outcome::LaunchFailed => log_line(kernel, format_args!("{name} launch failed")),
        Outcome::BudgetNotReturned => log_line(kernel, format_args!("{name} budget not returned")),
    }
}

pub(crate) fn log_line(kernel: Handle<kind::Port>, line: Arguments<'_>) {
    let mut message = LogBuffer::<{ log_message_max(LOG_TAG) }>::new();
    let _ = message.write_fmt(line);
    let _ = bootstrap::Client::new(PortTransport::new(kernel)).log_str(LOG_TAG, message.as_str());
}
