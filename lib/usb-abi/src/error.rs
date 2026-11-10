ipc::wire_enum! {
    /// Отказ `UsbHost::open`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum UsbHostError {
        /// Интерфейса с запрошенными классом, подклассом и протоколом нет либо контроллер
        /// недоступен.
        NoDevice = 1,
        /// Все подходящие интерфейсы заняты.
        Busy = 2,
        /// Хосту не хватает ресурса на сессию интерфейса.
        NoSpace = 3,
    }
}

ipc::wire_enum! {
    /// Отказ `UsbInterface::acquire_buffer`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum BufferError {
        /// Сессия уже получила буфер.
        AlreadyExists = 1,
        /// Хосту не хватает памяти на буфер.
        NoSpace = 2,
    }
}

ipc::wire_enum! {
    /// Отказ control-передачи.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum TransferError {
        /// Направление запроса не совпадает с операцией либо длина больше буфера сессии.
        InvalidRequest = 1,
        /// Передача с данными, а у сессии нет буфера.
        NoBuffer = 2,
        /// Запрос принадлежит хосту либо адресован чужому интерфейсу.
        Denied = 3,
        /// Устройство ответило STALL.
        Stalled = 4,
        /// Передача не завершилась за срок хоста.
        Timeout = 5,
        /// Контроллер завершил передачу ошибкой.
        Failed = 6,
    }
}
