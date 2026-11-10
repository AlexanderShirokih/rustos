ipc::wire_enum! {
    /// Отказ `PciBus::open`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum PciBusError {
        /// Функции с запрошенным кодом класса нет.
        NoDevice = 1,
        /// Все функции с запрошенным кодом класса заняты.
        Busy = 2,
        /// Шине не хватает ресурса на сессию функции.
        NoSpace = 3,
    }
}

ipc::wire_enum! {
    /// Отказ `PciFunction::config_write`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum ConfigWriteError {
        /// Поле затрагивает Command, BAR либо Expansion ROM BAR, которыми владеет шина.
        Denied = 1,
    }
}

ipc::wire_enum! {
    /// Отказ `PciFunction::bar`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum BarError {
        /// BAR без адреса, старшее слово 64-битного BAR либо регион не выдан.
        Unavailable = 1,
    }
}

ipc::wire_enum! {
    /// Отказ `PciFunction::irq`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum LineError {
        /// Interrupt Pin функции равен 0, линия не описана либо не выдана.
        Unavailable = 1,
        /// Копию линии держит клиент другой функции.
        Busy = 2,
    }
}
