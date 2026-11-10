use io::MemoryRange;
use platform_abi::DeviceId;
use syscall::IrqTrigger;

/// Контроллер прерываний, в пространстве которого нумеруется линия. Платформа с
/// единственным контроллером пользуется [`ControllerId::PLATFORM`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ControllerId(u16);

/// Линия прерывания сочетает номер и контроллер, которому он принадлежит.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InterruptLine {
    controller: ControllerId,
    number: u16,
}

/// Линия прерывания устройства вместе с триггером из описания платформы.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceInterrupt {
    /// Линия, которую минтит держатель полномочия.
    pub line: InterruptLine,
    /// Триггер, которым контроллер настраивает линию.
    pub trigger: IrqTrigger,
}

/// Отказ разбора описания платформы.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolveError {
    /// Описание не содержит доступного устройства по пути из [`DeviceId`].
    DeviceNotFound,
    /// Устройство описано без линий прерываний.
    NoInterrupts,
    /// Устройство описано без MMIO-окон либо не даёт окон по
    /// [`gives_windows`](fdt::devicetreeext::gives_windows).
    NoMmio,
    /// Устройство описано без `ranges` либо с пустым `ranges`.
    NoRanges,
    /// Устройство описано без `interrupt-map`.
    NoInterruptMap,
    /// Запись `interrupt-map` ведёт к узлу с собственным `interrupt-map`.
    NestedInterruptMap,
    /// У устройства нет ресурса с таким номером.
    ResourceOutOfRange,
    /// Контроллер прерываний устройства реестру биндингов неизвестен.
    UnknownController,
    /// Окно устройства лежит за шиной без `ranges` либо вне записей её `ranges` и не
    /// имеет физического адреса.
    Untranslatable,
    /// Описание устройства не разбирается: битые ячейки либо отсутствующие
    /// свойства контроллера.
    Malformed,
}

/// Описание платформы, отвечающее по идентичности устройства. Формат описания -
/// деталь реализации.
pub trait PlatformDescription {
    /// Линия прерывания `resource` устройства `device` вместе с её триггером.
    fn interrupt(&self, device: &DeviceId, resource: u16) -> Result<DeviceInterrupt, ResolveError>;

    /// MMIO-окно `resource` устройства `device` в физическом адресном пространстве.
    fn mmio(&self, device: &DeviceId, resource: u16) -> Result<MemoryRange<u64>, ResolveError>;

    /// Окно адресов `resource`, которое шина `device` передаёт потомкам, в физическом адресном
    /// пространстве.
    fn range(&self, device: &DeviceId, resource: u16) -> Result<MemoryRange<u64>, ResolveError>;

    /// Линия прерывания `resource`, которую `device` назначает потомку, вместе с её триггером.
    fn mapped_interrupt(
        &self,
        device: &DeviceId,
        resource: u16,
    ) -> Result<DeviceInterrupt, ResolveError>;
}

impl ControllerId {
    /// Корневой контроллер прерываний платформы.
    pub const PLATFORM: Self = Self(0);

    /// Порядковый номер контроллера.
    #[must_use]
    pub const fn index(self) -> u16 {
        self.0
    }
}

impl InterruptLine {
    /// Собирает линию `number` в пространстве контроллера `controller`.
    #[must_use]
    pub const fn new(controller: ControllerId, number: u16) -> Self {
        Self { controller, number }
    }

    /// Контроллер, которому принадлежит номер линии.
    #[must_use]
    pub const fn controller(self) -> ControllerId {
        self.controller
    }

    /// Номер линии в пространстве её контроллера.
    #[must_use]
    pub const fn number(self) -> u16 {
        self.number
    }
}
