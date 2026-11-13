ipc::wire_enum! {
    /// Отказ выдачи интерфейса.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum UsbHostError {
        /// Подходящего интерфейса нет либо контроллер недоступен.
        NoDevice = 1,
        /// Все подходящие интерфейсы заняты.
        Busy = 2,
        /// Хосту не хватает ресурса на сессию интерфейса.
        NoSpace = 3,
    }
}

ipc::wire_enum! {
    /// Отказ выдачи буфера сессии.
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
    pub enum ControlError {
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

ipc::wire_enum! {
    /// Отказ чтения отчёта конечной точки прерываний IN.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum ReportError {
        /// Длина нулевая, отчёт выходит за буфер сессии либо у интерфейса нет конечной точки
        /// прерываний IN.
        InvalidRequest = 1,
        /// У сессии нет буфера.
        NoBuffer = 2,
        /// Передача по конечной точке уже ожидает.
        Busy = 3,
        /// Устройство ответило STALL.
        Stalled = 4,
        /// Контроллер завершил передачу ошибкой.
        Failed = 5,
    }
}
