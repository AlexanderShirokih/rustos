//! Запрос SETUP и сведения об интерфейсе.

const DEVICE_TO_HOST: u8 = 0x80;

const RECIPIENT_MASK: u8 = 0x1f;
const RECIPIENT_INTERFACE: u8 = 1;

ipc::wire_value! {
    /// Запрос стадии SETUP control-передачи без длины данных. Поля и их значения задаёт
    /// спецификация USB 2.0, раздел 9.3.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Setup {
        /// Поле `bmRequestType`: направление, тип и получатель запроса.
        pub request_type: u8,
        /// Поле `bRequest`.
        pub request: u8,
        /// Поле `wValue`.
        pub value: u16,
        /// Поле `wIndex`.
        pub index: u16,
    }
}

ipc::wire_value! {
    /// Интерфейс сессии и устройство, которому он принадлежит.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct InterfaceInfo {
        /// Поле `bInterfaceNumber`.
        pub number: u8,
        /// Поле `bInterfaceClass`.
        pub class: u8,
        /// Поле `bInterfaceSubClass`.
        pub subclass: u8,
        /// Поле `bInterfaceProtocol`.
        pub protocol: u8,
        /// Поле `idVendor` дескриптора устройства.
        pub vendor_id: u16,
        /// Поле `idProduct` дескриптора устройства.
        pub product_id: u16,
    }
}

impl Setup {
    /// Возвращает `true`, если данные запроса идут от устройства к хосту.
    #[must_use]
    pub const fn is_device_to_host(&self) -> bool {
        self.request_type & DEVICE_TO_HOST != 0
    }

    /// Номер интерфейса, которому адресован запрос, либо `None` для запроса к другому
    /// получателю.
    #[must_use]
    pub const fn interface(&self) -> Option<u8> {
        if self.request_type & RECIPIENT_MASK == RECIPIENT_INTERFACE {
            Some(self.index.to_le_bytes()[0])
        } else {
            None
        }
    }
}
