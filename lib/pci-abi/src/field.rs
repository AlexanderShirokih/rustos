use ipc::{
    IntoWireValue, ReceivedResources, WireTyped, WireValue,
    schema::WireType,
    wire::{IpcError, MessageBuf},
};
use platform_abi::AccessWidth;

const CONFIG_BYTES: u16 = 0x1000;

ipc::wire_value! {
    struct FieldRecord {
        offset: u16,
        width: AccessWidth,
    }
}

/// Поле пространства конфигурации функции. Смещение кратно ширине, поле лежит в первых 4 КиБ.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConfigField {
    offset: u16,
    width: AccessWidth,
}

ipc::wire_enum! {
    /// Номер BAR заголовка типа 0. Номер 64-битного BAR - номер его младшего слова.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum BarIndex: u8 {
        /// BAR 0.
        Bar0 = 0,
        /// BAR 1.
        Bar1 = 1,
        /// BAR 2.
        Bar2 = 2,
        /// BAR 3.
        Bar3 = 3,
        /// BAR 4.
        Bar4 = 4,
        /// BAR 5.
        Bar5 = 5,
    }
}

impl ConfigField {
    /// Поле ширины `width` по смещению `offset` либо `None`, если смещение не кратно ширине или
    /// поле выходит за 4 КиБ.
    #[must_use]
    pub fn new(offset: u16, width: AccessWidth) -> Option<Self> {
        let bytes = u16::from(u8::from(width));
        let inside = offset
            .checked_add(bytes)
            .is_some_and(|end| end <= CONFIG_BYTES);

        (inside && offset.is_multiple_of(bytes)).then_some(Self { offset, width })
    }

    #[must_use]
    pub const fn offset(self) -> u16 {
        self.offset
    }

    #[must_use]
    pub const fn width(self) -> AccessWidth {
        self.width
    }
}

impl<'a, R: ReceivedResources> WireValue<'a, R> for ConfigField {
    type Owned = Self;

    fn from_field(data: &'a [u8], frame: &mut R) -> Result<Self, IpcError> {
        let record = FieldRecord::from_field(data, frame)?;

        Self::new(record.offset, record.width).ok_or(IpcError::InvalidValue)
    }
}

impl<R: ReceivedResources> IntoWireValue<R> for ConfigField {
    type Read = Self;

    fn write_into(self, frame: &mut MessageBuf<R>, field_id: u8) -> Result<(), IpcError> {
        let record = FieldRecord {
            offset: self.offset,
            width: self.width,
        };

        record.write_into(frame, field_id)
    }
}

impl WireTyped for ConfigField {
    const WIRE_TYPE: WireType = FieldRecord::WIRE_TYPE;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_field_is_aligned_to_its_width_and_inside_the_space() {
        assert!(ConfigField::new(0xffc, AccessWidth::Word).is_some());
        assert!(ConfigField::new(0x1000, AccessWidth::Byte).is_none());
        assert!(ConfigField::new(0x2, AccessWidth::Word).is_none());
    }
}
