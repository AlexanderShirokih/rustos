use crate::DeviceError;

/// Источник блоков тома.
#[allow(async_fn_in_trait)]
pub trait BlockSource {
    /// Память, в которой источник держит прочитанные блоки до передачи приёмнику.
    type Buffer: ?Sized;

    /// Размер блока источника в байтах, степень двойки не меньше 512.
    fn block_size(&self) -> u32;

    /// Читает в `out` блоки источника подряд с номера `lba`. Длина `out` кратна размеру блока.
    async fn read(&self, lba: u64, out: &mut [u8]) -> Result<(), DeviceError>;

    /// Копирует `len` байт источника, которые начинаются через `skip` байт от начала блока
    /// `lba`, в `target` со смещения `at` одной копией из буфера источника.
    async fn read_to<T: Target<Self::Buffer> + ?Sized>(
        &self,
        lba: u64,
        skip: usize,
        len: usize,
        target: &T,
        at: usize,
    ) -> Result<(), DeviceError>;
}

/// Приёмник данных файла, в который источник с буфером `B` копирует блоки.
pub trait Target<B: ?Sized> {
    /// Копирует `len` байт `from` со смещения `skip` в приёмник со смещения `at`.
    fn put(&self, at: usize, from: &B, skip: usize, len: usize) -> Result<(), DeviceError>;

    /// Заполняет нулями `len` байт приёмника со смещения `at`.
    fn zero(&self, at: usize, len: usize) -> Result<(), DeviceError>;
}
