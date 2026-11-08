//! Per-process аллокатор виртуального адресного пространства user-процесса.
//!
//! Запись аллокатора - резерв, отображение либо IPC-буфер потока. Резерв занимает диапазон
//! VA без страниц, отображение может стоять внутри резерва и при снятии возвращает ему свой
//! диапазон. Снятие диапазона делит отображение на части. Каждая часть - отдельная запись с
//! копией тега, общими регионом и отзывом.
//!
//! `MappingTag` действующего отображения хранит регион, которому принадлежат физические
//! страницы, и `grant` - предел прав, снятый с handle при `MemoryMap` либо с региона при
//! `MemoryAllocate`. `MemoryRemap` handle не проверяет и не даёт страницам прав сверх
//! `grant`. Текущие права страниц хранят только PTE.
//!
//! Освобождённый регион возвращается в free-list и сливается с соседними.
//! `Arc` дропается, и когда счётчик ссылок доходит до нуля, регион возвращает свои
//! фреймы аллокатору. Отзыв снимает страницы и освобождает регион, сохраняя
//! запись VA до явного освобождения клиентом или завершения процесса.

use alloc::sync::Arc;
use core::any::Any;

use crate::{
    range_allocator::RangeAllocator,
    region::{AccessMask, MemoryRegion},
};

#[derive(Clone)]
pub struct MappingTag {
    /// Страницы отображения до явного освобождения либо отзыва. После отзыва `None`
    /// сохраняет занятый VA до `MemoryFree`, не удерживая физические страницы.
    pub backing: Option<MappingBacking>,
    pub grant: AccessMask,
}

/// Регион действующего отображения и его объект отзыва.
#[derive(Clone)]
pub struct MappingBacking {
    pub region: Arc<MemoryRegion>,
    /// Сильная ссылка на объект отзыва маппинга (`RevocationHook`,
    /// определённый выше по слою - в syscall). `memory` не проверяет его тип
    /// и держит как `Any`: единственная роль здесь - keep-alive.
    /// Отзыв, `memory_free` и завершение AS снимают эту ссылку. Слабая ссылка
    /// узла деривации после этого не позволяет повторно вызвать отзыв.
    /// `None` для маппингов без публичной капы (анонимный `memory_allocate`).
    pub revocation: Option<Arc<dyn Any + Send + Sync>>,
}

/// Вид записи [`UserVmAllocator`].
#[derive(Clone)]
pub enum UserVmEntry {
    /// Диапазон VA, занятый без страниц, регионов и бюджета.
    Reserve,
    /// Отображение. `in_reserve` отмечает размещение внутри резерва.
    Mapping { tag: MappingTag, in_reserve: bool },
    /// IPC-буфер потока и его регион. Запись снимает только завершение потока либо
    /// адресного пространства.
    IpcBuffer(Arc<MemoryRegion>),
}

impl UserVmEntry {
    /// Отображение на свободном VA вне резерва.
    pub const fn mapping(tag: MappingTag) -> Self {
        Self::Mapping {
            tag,
            in_reserve: false,
        }
    }

    pub const fn is_reserve(&self) -> bool {
        matches!(self, Self::Reserve)
    }

    pub const fn is_ipc_buffer(&self) -> bool {
        matches!(self, Self::IpcBuffer(_))
    }

    pub const fn as_mapping(&self) -> Option<&MappingTag> {
        match self {
            Self::Mapping { tag, .. } => Some(tag),
            Self::Reserve | Self::IpcBuffer(_) => None,
        }
    }

    pub const fn as_mapping_mut(&mut self) -> Option<&mut MappingTag> {
        match self {
            Self::Mapping { tag, .. } => Some(tag),
            Self::Reserve | Self::IpcBuffer(_) => None,
        }
    }
}

pub type UserVmAllocator = RangeAllocator<UserVmEntry>;
