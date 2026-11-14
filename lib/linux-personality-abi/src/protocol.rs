use syscall::kind;

ipc::wire_enum! {
    /// Отказ запуска Linux-программы. Процесс при отказе не создаётся.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum SpawnError {
        /// Файла по пути нет.
        NotFound = 1,
        /// Файл не разбирается как Linux-программа, которую размещает сервер.
        NotExecutable = 2,
        /// Блок запуска нарушает формат [`crate::LaunchBlock`].
        Malformed = 3,
        /// Серверу не хватило памяти, бюджета или места под handle.
        NoSpace = 4,
    }
}

ipc::wire_enum! {
    /// Отказ ожидания процесса.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum WaitError {
        /// Процесса с таким pid у сессии нет либо его код выхода уже получен.
        NotFound = 1,
    }
}

ipc::wire_enum! {
    /// Отказ выдачи блока запуска обработчику.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum StartError {
        /// Регион запуска уже выдан.
        Taken = 1,
    }
}

ipc::protocol! {
    /// Запуск Linux-программ и ожидание их кода выхода.
    pub mod linux {
        name = "Linux";

        /// Запускает программу по блоку запуска из `launch` и возвращает pid процесса. Блок
        /// собирает [`crate::encode_request`].
        call fn spawn(own launch: ipc::wire::Cap<kind::MemoryRegion>) -> Result<i32, SpawnError>;

        /// Ждёт завершения процесса, запущенного этой сессией, и возвращает его код выхода.
        call async fn wait(pid: i32) -> Result<i32, WaitError>;
    }
}

ipc::protocol! {
    /// Сессия обработчика Linux-процесса с сервером персональности.
    pub mod linux_process {
        name = "LinuxProcess";

        /// Регион только для чтения с блоком запуска и байтами программы.
        call fn start() -> own Result<ipc::wire::Cap<kind::MemoryRegion>, StartError>;

        /// Гость сделал вызов с номером `number`, которого обработчик не реализует.
        cast fn unknown_call(number: u64);

        /// Синхронное исключение гостя по адресу инструкции `pc` с адресом обращения
        /// `address` завершает процесс сигналом `signal`.
        cast fn fault(signal: u8, pc: u64, address: u64);
    }
}
