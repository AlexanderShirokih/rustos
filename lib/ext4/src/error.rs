/// Отказ источника блоков, который не прочитал запрошенные блоки.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceError;

/// Отказ операции над томом ext4.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ext4Error {
    /// Источник блоков отказал в чтении.
    Device,
    /// Магия суперблока не равна `0xEF53`.
    NotExt4,
    /// Журнал тома не воспроизведён.
    NeedsRecovery,
    /// Признак тома, размер блока или содержимое inode вне поддержанного набора.
    Unsupported,
    /// Длина, смещение, номер блока или номер inode, прочитанные с тома, нарушают формат.
    Corrupted,
    /// Операция каталога над inode другого вида.
    NotADirectory,
    /// Чтение содержимого файла по inode каталога.
    IsADirectory,
}

impl From<DeviceError> for Ext4Error {
    fn from(_: DeviceError) -> Self {
        Self::Device
    }
}
