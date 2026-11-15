use filesystem_abi::{AccessMode, OpenFlags};

/// Что открытие делает с отсутствующим и существующим именем.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Creation {
    /// Открыть существующий файл, отсутствующее имя - отказ.
    Existing,
    /// Создать файл под отсутствующим именем либо открыть существующий (`O_CREAT`).
    Create,
    /// Создать файл под отсутствующим именем, существующее имя - отказ
    /// (`O_CREAT | O_EXCL`).
    CreateNew,
}

impl Creation {
    /// Действие с именем по признакам `O_CREAT` и `O_EXCL`. `O_EXCL` без `O_CREAT` действия не
    /// имеет.
    pub const fn of(create: bool, exclusive: bool) -> Self {
        match (create, exclusive) {
            (false, _) => Self::Existing,
            (true, false) => Self::Create,
            (true, true) => Self::CreateNew,
        }
    }
}

/// Способ открытия файла задаёт режим доступа, действие с именем и признаки `O_TRUNC` и
/// `O_APPEND`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpenOptions {
    /// Режим доступа дескриптора.
    pub access: AccessMode,
    /// Действие с именем.
    pub creation: Creation,
    /// Усечь существующий файл до нуля.
    pub truncate: bool,
    /// Писать в конец файла. Признак действует в описании открытого файла.
    pub append: bool,
}

impl OpenOptions {
    /// Запрос открытия файловой системы. Дозапись в него не входит.
    pub fn flags(&self) -> OpenFlags {
        let mut flags = match self.creation {
            Creation::Existing => OpenFlags::NONE,
            Creation::Create => OpenFlags::CREATE,
            Creation::CreateNew => OpenFlags::CREATE | OpenFlags::EXCLUSIVE,
        };
        if self.truncate {
            flags = flags | OpenFlags::TRUNCATE;
        }

        flags
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exclusive_acts_only_together_with_create() {
        assert_eq!(Creation::of(false, true), Creation::Existing);
        assert_eq!(Creation::of(true, false), Creation::Create);
        assert_eq!(Creation::of(true, true), Creation::CreateNew);
    }
}
