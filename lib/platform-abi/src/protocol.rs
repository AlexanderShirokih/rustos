use syscall::kind;

use crate::{description::DescriptionRegion, error::PlatformError, window::MmioWindow};

ipc::protocol! {
    /// Описание платформы и ресурсы её устройств.
    pub mod platform {
        name = "Platform";

        /// Выдаёт копию линии прерывания `resource` устройства `device`. `resource` - номер
        /// спецификатора в `interrupts` устройства.
        call fn irq(
            device: crate::DeviceId,
            resource: u16,
        ) -> own Result<ipc::wire::Cap<kind::IrqLine>, PlatformError>;

        /// Выдаёт окно регистров `resource` устройства `device`: копию региона на запись,
        /// смещение и размер окна. `resource` - номер записи в `reg` устройства. Окна устройств
        /// сессии в одном регионе приходят этим регионом, каждое со своим смещением.
        call fn mmio(
            device: crate::DeviceId,
            resource: u16,
        ) -> own Result<MmioWindow, PlatformError>;

        /// Выдаёт окно записи `resource` в `ranges` устройства `device` в физическом адресном
        /// пространстве. Регион и закрепление страниц те же, что у `mmio`.
        ///
        /// Отказы:
        /// - `NotDescribed` - нет устройства, непустого `ranges` либо записи `resource`;
        /// - `Taken` - страницы окна держит другая сессия;
        /// - `Unavailable` - запись не разобрать, окно не транслируется либо ядро не выдало
        ///   регион.
        call fn range(
            device: crate::DeviceId,
            resource: u16,
        ) -> own Result<MmioWindow, PlatformError>;

        /// Выдаёт копию линии записи `resource` в `interrupt-map` устройства `device`. Линия
        /// закрепляется за сессией, как у `irq`.
        ///
        /// Отказы:
        /// - `NotDescribed` - нет устройства, `interrupt-map` либо записи `resource`, либо
        ///   запись ведёт к узлу с собственным `interrupt-map`;
        /// - `Taken` - линию держит другая сессия;
        /// - `Unavailable` - запись не разобрать, контроллер неизвестен либо линия не выдана.
        call fn mapped_irq(
            device: crate::DeviceId,
            resource: u16,
        ) -> own Result<ipc::wire::Cap<kind::IrqLine>, PlatformError>;

        /// Выдаёт описание платформы: копию региона только для чтения и смещение начала
        /// описания в нём. Повтор в той же сессии выдаёт копию того же региона.
        call fn description() -> own Result<DescriptionRegion, PlatformError>;
    }
}
