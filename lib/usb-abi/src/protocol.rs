use syscall::kind;

use crate::{
    error::{BufferError, ControlError, ReportError, UsbHostError},
    request::{InterfaceInfo, Setup},
};

ipc::protocol! {
    /// Интерфейсы устройств на портах хоста USB.
    pub mod usb_host {
        name = "UsbHost";

        /// Выдаёт сессию первого свободного интерфейса с классом `class`, подклассом
        /// `subclass` и протоколом `protocol`.
        ///
        /// Отказы:
        /// - `NoDevice` - подходящего интерфейса нет либо контроллер недоступен;
        /// - `Busy` - все подходящие интерфейсы заняты;
        /// - `NoSpace` - хосту не хватает ресурса на сессию.
        call fn open(
            class: u8,
            subclass: u8,
            protocol: u8,
        ) -> own Result<ipc::wire::Session<crate::usb_interface::Protocol>, UsbHostError>;

        /// Выдаёт сессию первого свободного интерфейса с классом `class` при любых подклассе и
        /// протоколе.
        call fn open_class(
            class: u8,
        ) -> own Result<ipc::wire::Session<crate::usb_interface::Protocol>, UsbHostError>;
    }
}

ipc::protocol! {
    /// Интерфейс устройства USB, выданный сессии.
    pub mod usb_interface {
        name = "UsbInterface";

        /// Возвращает сведения об интерфейсе.
        call fn interface() -> InterfaceInfo;

        /// Выдаёт сессии RW-capability без права дублирования на буфер данных передач в одну
        /// страницу. Регион принадлежит хосту, и закрытие сессии отзывает выданную capability.
        ///
        /// Отказы:
        /// - `AlreadyExists` - сессия уже получила буфер, прежний буфер остаётся у неё;
        /// - `NoSpace` - хосту не хватает памяти.
        call fn acquire_buffer() -> own Result<ipc::wire::Cap<kind::MemoryRegion>, BufferError>;

        /// Выполняет control-передачу `setup` с чтением не больше `length` байт в начало буфера
        /// сессии и возвращает число прочитанных байт.
        ///
        /// Отказы:
        /// - `InvalidRequest` - направление `setup` к устройству либо `length` больше буфера;
        /// - `NoBuffer` - `length` ненулевая, а у сессии нет буфера;
        /// - `Denied` - запрос SET_ADDRESS, SET_CONFIGURATION либо запрос к чужому интерфейсу;
        /// - `Stalled` - устройство ответило STALL;
        /// - `Timeout` - передача не завершилась за срок хоста;
        /// - `Failed` - контроллер завершил передачу ошибкой.
        call async fn control_in(setup: Setup, length: u16) -> Result<u16, ControlError>;

        /// Выполняет control-передачу `setup` с записью `length` байт из начала буфера сессии.
        ///
        /// Отказы:
        /// - `InvalidRequest` - направление `setup` к хосту либо `length` больше буфера;
        /// - `NoBuffer` - `length` ненулевая, а у сессии нет буфера;
        /// - `Denied` - запрос SET_ADDRESS, SET_CONFIGURATION либо запрос к чужому интерфейсу;
        /// - `Stalled` - устройство ответило STALL;
        /// - `Timeout` - передача не завершилась за срок хоста;
        /// - `Failed` - контроллер завершил передачу ошибкой.
        call async fn control_out(setup: Setup, length: u16) -> Result<(), ControlError>;

        /// Ждёт без срока хоста отчёт первой конечной точки прерываний IN интерфейса, читает не
        /// больше `length` байт в буфер сессии со смещения `offset` и возвращает число
        /// прочитанных байт. Уход держателя останавливает ожидающую передачу.
        call async fn interrupt_in(offset: u16, length: u16) -> Result<u16, ReportError>;
    }
}
