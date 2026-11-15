//! Сведения о диске.

use ipc::{
    IntoWireValue, ReceivedResources, WireTyped, WireValue,
    schema::WireType,
    wire::{IpcError, MessageBuf},
};

/// Верхняя граница предела передачи в байтах.
pub const TRANSFER_MAX_BYTES: u32 = 64 * 1024;

const BLOCK_SIZE_MIN: u32 = 512;

ipc::wire_value! {
    struct InfoRecord {
        block_size: u32,
        blocks: u64,
        transfer_max: u32,
        read_only: bool,
    }
}

/// Геометрия диска сессии. Размер блока - степень двойки не меньше 512 байт. Предел передачи
/// кратен размеру блока, не меньше одного блока и не больше [`TRANSFER_MAX_BYTES`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockInfo {
    block_size: u32,
    blocks: u64,
    transfer_max: u32,
    read_only: bool,
}

impl BlockInfo {
    /// Геометрия из `blocks` блоков по `block_size` байт с пределом передачи `transfer_max` байт
    /// либо `None`, если размер блока или предел передачи нарушает правило из описания типа.
    #[must_use]
    pub fn new(block_size: u32, blocks: u64, transfer_max: u32, read_only: bool) -> Option<Self> {
        let consistent = block_size.is_power_of_two()
            && block_size >= BLOCK_SIZE_MIN
            && transfer_max >= block_size
            && transfer_max.is_multiple_of(block_size)
            && transfer_max <= TRANSFER_MAX_BYTES;

        consistent.then_some(Self {
            block_size,
            blocks,
            transfer_max,
            read_only,
        })
    }

    /// Размер блока в байтах.
    #[must_use]
    pub const fn block_size(self) -> u32 {
        self.block_size
    }

    /// Число блоков диска.
    #[must_use]
    pub const fn blocks(self) -> u64 {
        self.blocks
    }

    /// Наибольшая длина одного запроса и буфера сессии в байтах.
    #[must_use]
    pub const fn transfer_max(self) -> u32 {
        self.transfer_max
    }

    /// Диск только для чтения.
    #[must_use]
    pub const fn read_only(self) -> bool {
        self.read_only
    }
}

impl<'a, R: ReceivedResources> WireValue<'a, R> for BlockInfo {
    type Owned = Self;

    fn from_field(data: &'a [u8], frame: &mut R) -> Result<Self, IpcError> {
        let record = InfoRecord::from_field(data, frame)?;

        Self::new(
            record.block_size,
            record.blocks,
            record.transfer_max,
            record.read_only,
        )
        .ok_or(IpcError::InvalidValue)
    }
}

impl<R: ReceivedResources> IntoWireValue<R> for BlockInfo {
    type Read = Self;

    fn write_into(self, frame: &mut MessageBuf<R>, field_id: u8) -> Result<(), IpcError> {
        let record = InfoRecord {
            block_size: self.block_size,
            blocks: self.blocks,
            transfer_max: self.transfer_max,
            read_only: self.read_only,
        };

        record.write_into(frame, field_id)
    }
}

impl WireTyped for BlockInfo {
    const WIRE_TYPE: WireType = InfoRecord::WIRE_TYPE;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(block_size: u32, transfer_max: u32) -> Option<BlockInfo> {
        BlockInfo::new(block_size, 1, transfer_max, false)
    }

    #[test]
    fn geometry_within_the_field_rules_is_built() {
        assert!(info(BLOCK_SIZE_MIN, BLOCK_SIZE_MIN).is_some());
        assert!(info(4096, TRANSFER_MAX_BYTES).is_some());
    }

    #[test]
    fn each_broken_field_rule_refuses_the_geometry() {
        for (block_size, transfer_max) in [
            (0, 512),
            (256, 512),
            (768, 1536),
            (4096, 2048),
            (512, 1000),
            (512, TRANSFER_MAX_BYTES + 512),
        ] {
            assert!(
                info(block_size, transfer_max).is_none(),
                "{block_size} {transfer_max}"
            );
        }
    }
}
