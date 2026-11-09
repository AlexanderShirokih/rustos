use alloc::{sync::Arc, vec::Vec};

use io::MemoryRange;
use kbase::MutexCell;
use memory::{
    MemFlags, MemoryRegion,
    memory_mapper::MemoryMappingError,
    virtual_address::{PageAlignedVirtualAddress, VirtualAddress},
};

use super::{
    HandleTable,
    errors::{IpcError, SpawnError},
    handle::HandleId,
    process::MeteringGrant,
    runtime::UserThreadEntry,
};

/// Сегмент образа, готовый к установке в child AS.
pub struct UserSegmentInstall {
    /// VA-диапазон сегмента в child AS. Его размер равен `region.size_bytes()`.
    pub range: MemoryRange<PageAlignedVirtualAddress>,
    /// Регион, чьи фреймы будут установлены в child AS.
    pub region: Arc<MemoryRegion>,
    /// Флаги маппинга в child AS.
    pub flags: MemFlags,
}

/// Описание образа, которое планировщик установит в child AS.
pub struct UserImageInstall {
    /// Сегменты образа. Порядок произволен, пересечения запрещены.
    pub segments: Vec<UserSegmentInstall>,
    /// Адрес первой user-инструкции.
    pub entry: VirtualAddress,
    /// Арена user_vm-аллокатора.
    pub user_vm: MemoryRange<PageAlignedVirtualAddress>,
}

impl UserImageInstall {
    /// Проверяет до установки образа в адресное пространство, что его сегменты не
    /// пересекаются между собой и с окном `user_vm`.
    ///
    /// Содержимое регионов и права маппинга здесь не проверяются.
    pub fn validate_geometry(&self) -> Result<(), LoadImageError> {
        for (i, seg) in self.segments.iter().enumerate() {
            let overlaps_earlier = self
                .segments
                .iter()
                .take(i)
                .any(|other| other.range.overlaps(&seg.range));
            if seg.range.overlaps(&self.user_vm) || overlaps_earlier {
                return Err(LoadImageError::InvalidGeometry);
            }
        }

        Ok(())
    }
}

/// Параметры старта первого user-потока.
pub struct UserStartSpec {
    /// Точка входа и приоритет. Поле `arg` заполняется идентификатором, под которым
    /// перенесённый handle оказался в таблице нового процесса.
    pub entry: UserThreadEntry,
    /// Таблица загрузчика, из которой handle забирается.
    pub loader_handle_table: Arc<MutexCell<HandleTable>>,
    /// Стартовый handle в таблице загрузчика. Требует `Rights::TRANSFER` и переносится в
    /// таблицу нового процесса. Отказ проверки прав оставляет handle загрузчику.
    pub handle_id: HandleId,
    /// Метеринг-грант нового процесса. `None` оставляет процесс без учёта физпамяти.
    pub metering_grant: Option<MeteringGrant>,
}

/// Ошибки `KernelRuntime::load_user_image_into`.
#[derive(Debug)]
pub enum LoadImageError {
    ProcessNotFound,
    /// Образ уже загружен или у процесса есть потоки либо handle.
    WrongState,
    /// Процесс создан в kernel-AS (без mapper-а user-страниц).
    NoUserAddressSpace,
    /// Сегменты образа пересекаются между собой или с окном user_vm.
    InvalidGeometry,
    /// Ошибка установки PTE для сегмента.
    MappingFailed(MemoryMappingError),
}

#[cfg(test)]
mod tests {
    use core::num::NonZeroUsize;

    use memory::{PAGE_SIZE, physical_address::PageAlignedAddress};

    use super::*;

    const SEG_VA: usize = 0x4000_0000;
    const UVM_VA: usize = 0x1000_0000;

    fn span(va: usize, size: usize) -> MemoryRange<PageAlignedVirtualAddress> {
        PageAlignedVirtualAddress::from_usize(va)
            .zip(NonZeroUsize::new(size))
            .and_then(|(start, size)| MemoryRange::new(start, size))
            .expect("range")
    }

    fn segmentless() -> UserImageInstall {
        UserImageInstall {
            segments: Vec::new(),
            entry: VirtualAddress::new(0x4000_0000),
            user_vm: span(UVM_VA, 0x100_0000),
        }
    }

    fn segment(va_base: usize, mapped_size: usize) -> UserSegmentInstall {
        let pa = PageAlignedAddress::from_usize(0x8000_0000)
            .and_then(|start| MemoryRange::new(start, PAGE_SIZE))
            .expect("region range");

        UserSegmentInstall {
            range: span(va_base, mapped_size),
            // Геометрию считают поля выше. Сам регион в ней не участвует.
            region: Arc::new(MemoryRegion::create_physical_normal(
                pa,
                memory::AccessMask::RW,
            )),
            flags: MemFlags::user_rw(),
        }
    }

    fn with_segments(segments: Vec<UserSegmentInstall>) -> UserImageInstall {
        UserImageInstall {
            segments,
            ..segmentless()
        }
    }

    #[test]
    fn accepts_aligned_segmentless_image() {
        assert!(segmentless().validate_geometry().is_ok());
    }

    #[test]
    fn accepts_disjoint_segments() {
        let image = with_segments(vec![
            segment(SEG_VA, PAGE_SIZE.get()),
            segment(SEG_VA + PAGE_SIZE.get(), PAGE_SIZE.get()),
        ]);
        assert!(image.validate_geometry().is_ok());
    }

    #[test]
    fn rejects_overlapping_segments() {
        let image = with_segments(vec![
            segment(SEG_VA, 2 * PAGE_SIZE.get()),
            segment(SEG_VA + PAGE_SIZE.get(), PAGE_SIZE.get()),
        ]);
        assert!(matches!(
            image.validate_geometry(),
            Err(LoadImageError::InvalidGeometry)
        ));
    }

    #[test]
    fn rejects_segment_overlapping_user_vm_window() {
        assert!(matches!(
            with_segments(vec![segment(UVM_VA, PAGE_SIZE.get())]).validate_geometry(),
            Err(LoadImageError::InvalidGeometry)
        ));
    }
}

/// Ошибки `KernelRuntime::start_user_process`.
#[derive(Debug)]
pub enum StartProcessError {
    ProcessNotFound,
    /// Процесс ещё не загружен или уже стартовал.
    WrongState,
    /// `handle_id` не найден или не имеет `Rights::TRANSFER`.
    HandleValidationFailed(IpcError),
    /// Не удалось создать первый user-поток.
    SpawnFailed(SpawnError),
}
