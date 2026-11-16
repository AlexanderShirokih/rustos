use filesystem_abi::namespace;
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

ipc::wire_enum! {
    /// Отказ выдачи сессии пространства имён обработчику.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum FilesystemError {
        /// Сервер не получил сессию у маршрутизатора имён.
        Unavailable = 1,
    }
}

ipc::wire_enum! {
    /// Стандартный поток, в который пишет гость.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum OutputStream {
        /// Поток вывода, дескриптор 1.
        Stdout = 1,
        /// Поток ошибок, дескриптор 2.
        Stderr = 2,
    }
}

/// Предел байтов одного кадра [`linux_process::Client::output`].
pub const OUTPUT_FRAME_MAX: usize = 1024;

const _: () = assert!(
    OUTPUT_FRAME_MAX + ipc::wire::FIELD_OVERHEAD + size_of::<u64>() <= ipc::wire::FIELD_DATA_MAX,
    "an output frame with its stream exceeds the message budget"
);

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

        /// Сессия корня пространства имён для открытия файлов гостем.
        call fn filesystem()
            -> own Result<ipc::wire::Session<namespace::Protocol>, crate::FilesystemError>;

        /// Гость сделал вызов с номером `number`, которого обработчик не реализует.
        cast fn unknown_call(number: u64);

        /// Синхронное исключение гостя по адресу инструкции `pc` с адресом обращения
        /// `address`, не перехваченное обработчиком сигнала гостя, завершает процесс сигналом
        /// `signal`.
        cast fn fault(signal: u8, pc: u64, address: u64);

        /// Байты, которые гость записал в поток `stream`, не длиннее
        /// [`crate::OUTPUT_FRAME_MAX`].
        cast fn output(stream: crate::OutputStream, bytes: &[u8]);

        /// Секунды эпохи Unix по часам машины. `None` - службы часов нет.
        call async fn realtime() -> Option<u64>;

        /// Идентификатор нового потока из пространства pid. `None` - значки исчерпаны.
        call fn thread_id() -> Option<i32>;
    }
}
