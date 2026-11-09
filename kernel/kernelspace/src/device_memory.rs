//! Правило допуска физического диапазона под регион устройства, который ядро выдаёт держателю
//! `Hardware`.

use io::MemoryRange;
use memory::physical_address::PageAlignedAddress;

/// Причина, по которой правило не допускает диапазон.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeRefusal {
    /// Конец диапазона выходит за разрядность физического адреса машины.
    Invalid,
    /// Диапазон затрагивает память либо устройства, которыми владеет ядро.
    Closed,
}

/// Правило допуска, которое платформа создаёт при загрузке.
pub trait DeviceMemoryRule: Send + Sync {
    /// Решает, выдаётся ли регион над физическими страницами `pages`.
    fn admit(&self, pages: &MemoryRange<PageAlignedAddress>) -> Result<(), RangeRefusal>;
}
