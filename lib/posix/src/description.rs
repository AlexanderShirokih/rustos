use filesystem_abi::NodeInfo;
use filesystem_client::{Environment, OpenNode};

use crate::Errno;

/// Начало отсчёта перемотки.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Whence {
    /// Начало файла (`SEEK_SET`).
    Start,
    /// Текущая позиция (`SEEK_CUR`).
    Current,
    /// Конец файла (`SEEK_END`).
    End,
}

/// Описание открытого файла держит узел с позицией чтения-записи и признак `O_APPEND`.
pub struct Description<E: Environment> {
    node: OpenNode<E>,
    append: bool,
}

impl<E: Environment> Description<E> {
    /// Описание открытого узла. При `append` запись идёт в конец узла.
    pub fn new(node: OpenNode<E>, append: bool) -> Self {
        Self { node, append }
    }

    /// Возвращает признак дописывания в конец файла.
    pub fn appends(&self) -> bool {
        self.append
    }

    /// Читает с позиции и продвигает её на число прочитанных байт.
    pub fn read(&mut self, dst: &mut [u8]) -> Result<usize, Errno> {
        Ok(self.node.read(dst)?)
    }

    /// Пишет с позиции и продвигает её на число записанных байт. Описание с `O_APPEND` пишет
    /// в конец узла.
    pub fn write(&mut self, src: &[u8]) -> Result<usize, Errno> {
        if self.append {
            return self.append(src);
        }

        Ok(self.node.write(src)?)
    }

    fn append(&mut self, src: &[u8]) -> Result<usize, Errno> {
        if src.is_empty() {
            return Ok(0);
        }

        // Вызов делает одну дозапись, поэтому чужая дозапись не встаёт внутрь его данных. Остаток
        // длиннее буфера сессии вызывающий пишет следующей `write`.
        let written = self.node.append(src)?;
        // Дозапись ставит позицию за записанные байты, как `O_APPEND` на Unix.
        self.node
            .seek(written.offset.saturating_add(u64::from(written.count)));

        Ok(usize::try_from(written.count)
            .unwrap_or(src.len())
            .min(src.len()))
    }

    /// Ставит позицию на `offset` от `whence` и возвращает её.
    pub fn seek(&mut self, offset: i64, whence: Whence) -> Result<i64, Errno> {
        let base = match whence {
            Whence::Start => 0,
            Whence::Current => self.node.position(),
            Whence::End => self.node.size()?,
        };

        let position = position(base, offset)?;
        self.node.seek(position.cast_unsigned());

        Ok(position)
    }

    /// Метаданные узла с текущим размером.
    pub fn metadata(&self) -> Result<NodeInfo, Errno> {
        Ok(self.node.metadata()?)
    }

    /// Задаёт длину узла, позиция остаётся прежней.
    pub fn set_size(&self, size: u64) -> Result<(), Errno> {
        Ok(self.node.set_size(size)?)
    }
}

fn position(base: u64, offset: i64) -> Result<i64, Errno> {
    base.checked_add_signed(offset)
        .and_then(|position| i64::try_from(position).ok())
        .ok_or(Errno::InvalidArgument)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_position_before_the_start_is_refused() {
        assert_eq!(position(4, -5), Err(Errno::InvalidArgument));
        assert_eq!(position(4, -4), Ok(0));
    }

    #[test]
    fn a_position_beyond_a_signed_offset_is_refused() {
        assert_eq!(position(1, i64::MAX), Err(Errno::InvalidArgument));
        assert_eq!(position(0, i64::MAX), Ok(i64::MAX));
    }
}
