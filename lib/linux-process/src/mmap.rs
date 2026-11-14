use crate::Access;

/// Номер `errno` прав, которые память не может получить.
pub const EACCES: u64 = 13;

/// Номер `errno` отображения объекта, который отображения не поддерживает.
pub const ENODEV: u64 = 19;

const PROT_READ: u64 = 0x1;
const PROT_WRITE: u64 = 0x2;
const PROT_EXEC: u64 = 0x4;

const MAP_SHARED: u64 = 0x01;
const MAP_PRIVATE: u64 = 0x02;
const MAP_FIXED: u64 = 0x10;
const MAP_ANONYMOUS: u64 = 0x20;

const MAP_TYPE: u64 = 0x0f;

/// Отказ разбора прав `mmap` и `mprotect`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtectionError {
    /// Бит вне `PROT_READ`, `PROT_WRITE` и `PROT_EXEC`.
    Unknown,
    /// Запись вместе с исполнением.
    WriteExecute,
}

/// Флаги `mmap`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MapFlags {
    pub shared: bool,
    pub anonymous: bool,
    pub fixed: bool,
}

impl MapFlags {
    /// Флаги из аргумента `mmap`. `None` означает флаги, которые обработчик не разбирает.
    pub const fn from_bits(bits: u64) -> Option<Self> {
        if bits & !(MAP_TYPE | MAP_FIXED | MAP_ANONYMOUS) != 0 {
            return None;
        }
        let shared = match bits & MAP_TYPE {
            MAP_SHARED => true,
            MAP_PRIVATE => false,
            _ => return None,
        };

        Some(Self {
            shared,
            anonymous: bits & MAP_ANONYMOUS != 0,
            fixed: bits & MAP_FIXED != 0,
        })
    }
}

impl Access {
    /// Права из аргумента `prot`. Запись либо исполнение включают чтение, как в Linux на
    /// AArch64.
    pub const fn from_prot(bits: u64) -> Result<Self, ProtectionError> {
        if bits & !(PROT_READ | PROT_WRITE | PROT_EXEC) != 0 {
            return Err(ProtectionError::Unknown);
        }

        match (bits & PROT_WRITE != 0, bits & PROT_EXEC != 0) {
            (true, true) => Err(ProtectionError::WriteExecute),
            (true, false) => Ok(Self::ReadWrite),
            (false, true) => Ok(Self::ReadExecute),
            (false, false) if bits & PROT_READ != 0 => Ok(Self::Read),
            (false, false) => Ok(Self::None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protection_refuses_write_with_execute_and_unknown_bits() {
        assert_eq!(Access::from_prot(0), Ok(Access::None));
        assert_eq!(Access::from_prot(PROT_WRITE), Ok(Access::ReadWrite));
        assert_eq!(
            Access::from_prot(PROT_READ | PROT_EXEC),
            Ok(Access::ReadExecute)
        );
        assert_eq!(
            Access::from_prot(PROT_READ | PROT_WRITE | PROT_EXEC),
            Err(ProtectionError::WriteExecute)
        );
        assert_eq!(Access::from_prot(0x8), Err(ProtectionError::Unknown));
    }

    #[test]
    fn map_flags_refuse_unknown_bits_and_a_missing_kind() {
        assert_eq!(
            MapFlags::from_bits(MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED),
            Some(MapFlags {
                shared: false,
                anonymous: true,
                fixed: true,
            })
        );
        assert_eq!(MapFlags::from_bits(MAP_PRIVATE | 0x4000), None);
        assert_eq!(MapFlags::from_bits(MAP_ANONYMOUS), None);
    }
}
