//! Непрозрачное для модели хранилище байт файлов.

use alloc::vec::Vec;
use core::cell::RefCell;

use filesystem_abi::FileSystemError;

use crate::target::ReadTarget;

/// Ссылка на хранилище байт, действительная внутри одного файлового сервера.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StoreId(u32);

impl StoreId {
    /// Слот региона точки монтирования. Занят, только если сервер запущен с таким регионом.
    pub const MOUNT: Self = Self(0);

    /// Строит идентификатор из номера слота серверной таблицы.
    pub const fn from_raw(raw: u32) -> Self {
        Self(raw)
    }

    /// Возвращает номер слота серверной таблицы.
    pub const fn raw(self) -> u32 {
        self.0
    }
}

/// Хранилище байт, чьё владение и способ доступа определяет файловый сервер.
pub trait ByteStore {
    /// Выделяет занулённое хранилище ровно на `size` байт. Нехватка ресурса либо
    /// неподдерживаемый объём дают `NoSpace`.
    fn allocate(&self, size: usize) -> Result<StoreId, FileSystemError>;

    /// Копирует байты хранилища со смещения `offset` в `out`. Незнакомое хранилище - `NotFound`,
    /// диапазон за его границей - `NoSpace`.
    fn read(&self, store: StoreId, offset: usize, out: &mut [u8]) -> Result<(), FileSystemError>;

    /// Копирует `len` байт хранилища со смещения `offset` в `target` со смещения `at` одной
    /// копией. Незнакомое хранилище - `NotFound`, диапазон за его границей - `NoSpace`.
    fn read_to(
        &self,
        store: StoreId,
        offset: usize,
        len: usize,
        target: &dyn ReadTarget,
        at: usize,
    ) -> Result<(), FileSystemError>;

    /// Копирует `data` в хранилище со смещения `offset`. Незнакомое хранилище - `NotFound`,
    /// диапазон за его границей - `NoSpace`.
    fn write(&self, store: StoreId, offset: usize, data: &[u8]) -> Result<(), FileSystemError>;

    /// Копирует диапазон между различными хранилищами без промежуточного буфера.
    /// Совпавшие хранилища либо диапазон вне границ дают `NoSpace`.
    fn copy(
        &self,
        source: StoreId,
        source_offset: usize,
        target: StoreId,
        target_offset: usize,
        len: usize,
    ) -> Result<(), FileSystemError>;

    /// Заполняет нулями диапазон хранилища. Незнакомое хранилище - `NotFound`, диапазон за его
    /// границей - `NoSpace`.
    fn zero(&self, store: StoreId, offset: usize, len: usize) -> Result<(), FileSystemError>;

    /// Освобождает хранилище. Неизвестный идентификатор игнорируется.
    fn release(&self, store: StoreId);
}

/// Кладёт значение в первый свободный слот таблицы хранилищ и возвращает идентификатор этого
/// слота. Нехватка памяти под новый слот - `NoSpace`.
pub fn insert_store<T>(slots: &mut Vec<Option<T>>, value: T) -> Result<StoreId, FileSystemError> {
    if let Some(index) = slots.iter().position(Option::is_none) {
        let id = StoreId::from_raw(u32::try_from(index).map_err(|_| FileSystemError::NoSpace)?);
        let slot = slots.get_mut(index).ok_or(FileSystemError::NoSpace)?;
        *slot = Some(value);
        return Ok(id);
    }
    slots.try_reserve(1).map_err(|_| FileSystemError::NoSpace)?;
    let id = StoreId::from_raw(u32::try_from(slots.len()).map_err(|_| FileSystemError::NoSpace)?);
    slots.push(Some(value));
    Ok(id)
}

/// Host-хранилище для тестов модели файловой системы.
#[derive(Default)]
pub struct HeapByteStore {
    stores: RefCell<Vec<Option<Vec<u8>>>>,
}

impl HeapByteStore {
    /// Пустая таблица хранилищ.
    pub const fn new() -> Self {
        Self {
            stores: RefCell::new(Vec::new()),
        }
    }

    fn with_bytes<T>(
        &self,
        store: StoreId,
        access: impl FnOnce(&mut [u8]) -> Result<T, FileSystemError>,
    ) -> Result<T, FileSystemError> {
        let mut stores = self.stores.borrow_mut();
        let bytes = stores
            .get_mut(store.raw() as usize)
            .and_then(Option::as_deref_mut)
            .ok_or(FileSystemError::NotFound)?;
        access(bytes)
    }
}

impl ByteStore for HeapByteStore {
    fn allocate(&self, size: usize) -> Result<StoreId, FileSystemError> {
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(size)
            .map_err(|_| FileSystemError::NoSpace)?;
        bytes.resize(size, 0);
        insert_store(&mut self.stores.borrow_mut(), bytes)
    }

    fn read(&self, store: StoreId, offset: usize, out: &mut [u8]) -> Result<(), FileSystemError> {
        let end = offset
            .checked_add(out.len())
            .ok_or(FileSystemError::NoSpace)?;
        self.with_bytes(store, |bytes| {
            out.copy_from_slice(bytes.get(offset..end).ok_or(FileSystemError::NoSpace)?);
            Ok(())
        })
    }

    fn read_to(
        &self,
        store: StoreId,
        offset: usize,
        len: usize,
        target: &dyn ReadTarget,
        at: usize,
    ) -> Result<(), FileSystemError> {
        let end = offset.checked_add(len).ok_or(FileSystemError::NoSpace)?;
        self.with_bytes(store, |bytes| {
            target.put(at, bytes.get(offset..end).ok_or(FileSystemError::NoSpace)?)
        })
    }

    fn write(&self, store: StoreId, offset: usize, data: &[u8]) -> Result<(), FileSystemError> {
        let end = offset
            .checked_add(data.len())
            .ok_or(FileSystemError::NoSpace)?;
        self.with_bytes(store, |bytes| {
            bytes
                .get_mut(offset..end)
                .ok_or(FileSystemError::NoSpace)?
                .copy_from_slice(data);
            Ok(())
        })
    }

    fn copy(
        &self,
        source: StoreId,
        source_offset: usize,
        target: StoreId,
        target_offset: usize,
        len: usize,
    ) -> Result<(), FileSystemError> {
        let mut stores = self.stores.borrow_mut();
        let [source, target] = stores
            .get_disjoint_mut([source.raw() as usize, target.raw() as usize])
            .map_err(|_| FileSystemError::NoSpace)?;
        let source = source.as_deref().ok_or(FileSystemError::NotFound)?;
        let target = target.as_deref_mut().ok_or(FileSystemError::NotFound)?;
        let source_end = source_offset
            .checked_add(len)
            .ok_or(FileSystemError::NoSpace)?;
        let target_end = target_offset
            .checked_add(len)
            .ok_or(FileSystemError::NoSpace)?;
        let bytes = source
            .get(source_offset..source_end)
            .ok_or(FileSystemError::NoSpace)?;
        target
            .get_mut(target_offset..target_end)
            .ok_or(FileSystemError::NoSpace)?
            .copy_from_slice(bytes);
        Ok(())
    }

    fn zero(&self, store: StoreId, offset: usize, len: usize) -> Result<(), FileSystemError> {
        let end = offset.checked_add(len).ok_or(FileSystemError::NoSpace)?;
        self.with_bytes(store, |bytes| {
            bytes
                .get_mut(offset..end)
                .ok_or(FileSystemError::NoSpace)?
                .fill(0);
            Ok(())
        })
    }

    fn release(&self, store: StoreId) {
        if let Some(slot) = self.stores.borrow_mut().get_mut(store.raw() as usize) {
            *slot = None;
        }
    }
}

#[cfg(test)]
pub(crate) mod host {
    use core::ops::Deref;

    use filesystem_abi::{DirCursor, FileSystemError, NodeKind, Path};
    use ipc_test::complete;

    use super::{HeapByteStore, StoreId};
    use crate::{
        backend::{DirBatch, FileSystemBackend, NodeMetadata},
        node::{NodeId, Window},
        target::SliceTarget,
    };

    pub(crate) struct WithStore<B> {
        pub(crate) backend: B,
        pub(crate) stores: HeapByteStore,
    }

    impl<B: FileSystemBackend> WithStore<B> {
        pub(crate) fn lookup(&self, path: Path<'_>) -> Result<NodeId, FileSystemError> {
            complete(self.backend.lookup(path))
        }

        pub(crate) fn create(
            &self,
            path: Path<'_>,
            kind: NodeKind,
        ) -> Result<NodeId, FileSystemError> {
            complete(self.backend.create(path, kind))
        }

        pub(crate) fn create_backed(
            &self,
            path: Path<'_>,
            store: StoreId,
            size: u64,
            capacity: u64,
        ) -> Result<NodeId, FileSystemError> {
            complete(self.backend.create_backed(path, store, size, capacity))
        }

        pub(crate) fn metadata(&self, node: NodeId) -> Result<NodeMetadata, FileSystemError> {
            complete(self.backend.metadata(node))
        }

        pub(crate) fn read_window(&self, node: NodeId) -> Result<Window, FileSystemError> {
            complete(self.backend.read_window(node))
        }

        pub(crate) fn list(
            &self,
            node: NodeId,
            from: DirCursor,
            out: &mut [u8],
        ) -> Result<DirBatch, FileSystemError> {
            complete(self.backend.list(node, from, out))
        }

        pub(crate) fn retain(&self, node: NodeId) -> Result<(), FileSystemError> {
            complete(self.backend.retain(node))
        }

        pub(crate) fn pin(&self, node: NodeId) -> Result<(), FileSystemError> {
            complete(self.backend.pin(node))
        }

        pub(crate) fn is_pinned(&self, node: NodeId) -> Result<bool, FileSystemError> {
            complete(self.backend.is_pinned(node))
        }

        pub(crate) fn read_at(
            &self,
            node: NodeId,
            offset: u64,
            out: &mut [u8],
        ) -> Result<usize, FileSystemError> {
            let len = out.len();
            complete(
                self.backend
                    .read_at(&self.stores, node, offset, len, &SliceTarget::new(out)),
            )
        }

        pub(crate) fn write_at(
            &self,
            node: NodeId,
            offset: u64,
            data: &[u8],
        ) -> Result<usize, FileSystemError> {
            complete(self.backend.write_at(&self.stores, node, offset, data))
        }

        pub(crate) fn append(&self, node: NodeId, data: &[u8]) -> Result<u64, FileSystemError> {
            complete(self.backend.append(&self.stores, node, data))
        }

        pub(crate) fn set_size(&self, node: NodeId, size: u64) -> Result<(), FileSystemError> {
            complete(self.backend.set_size(&self.stores, node, size))
        }

        pub(crate) fn backing(&self, node: NodeId) -> Result<Window, FileSystemError> {
            let window = self.read_window(node)?;
            if self.metadata(node)?.size == 0 {
                return Err(FileSystemError::NotSupported);
            }

            Ok(window)
        }

        pub(crate) fn unlink(
            &self,
            path: Path<'_>,
            expected: NodeKind,
        ) -> Result<(), FileSystemError> {
            complete(self.backend.unlink(&self.stores, path, expected))
        }

        pub(crate) fn rename(&self, from: Path<'_>, to: Path<'_>) -> Result<(), FileSystemError> {
            complete(self.backend.rename(&self.stores, from, to))
        }

        pub(crate) fn release(&self, node: NodeId) {
            complete(self.backend.release(&self.stores, node));
        }
    }

    impl<B> Deref for WithStore<B> {
        type Target = B;

        fn deref(&self) -> &Self::Target {
            &self.backend
        }
    }
}
