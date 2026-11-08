use crate::DeviceError;

/// Источник блоков тома.
#[allow(async_fn_in_trait)]
pub trait BlockSource {
    /// Размер блока источника в байтах, степень двойки не меньше 512.
    fn block_size(&self) -> u32;

    /// Читает в `out` блоки источника подряд с номера `lba`. Длина `out` кратна размеру блока.
    async fn read(&self, lba: u64, out: &mut [u8]) -> Result<(), DeviceError>;
}
