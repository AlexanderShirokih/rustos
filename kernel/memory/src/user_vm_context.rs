use alloc::{
    sync::{Arc, Weak},
    vec::Vec,
};

use io::MemoryRange;
use kbase::{LockCell, MutexCell};

use crate::{
    memory_mapper::{MemoryMapper, MemoryUnmappingError},
    range_allocator::{AllocatedRange, RangeError},
    user_vm_allocator::{MappingTag, UserVmAllocator, UserVmEntry},
    virtual_address::PageAlignedVirtualAddress,
};

/// Ошибки снятия диапазона [`UserVmContext::unmap_to_reserve`] и замены
/// [`UserVmContext::replace_locked`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnmapRangeError {
    /// Страница диапазона лежит вне записей или в IPC-буфере потока либо остаткам записей
    /// нет места в таблице.
    Range(RangeError),
    /// Граница диапазона делит действующее отображение региона, листья которого могут быть
    /// блоками.
    SplitsBlockMapping,
}

impl From<RangeError> for UnmapRangeError {
    fn from(error: RangeError) -> Self {
        Self::Range(error)
    }
}

/// Хэндл на per-process user-память, передаваемый syscall-handler-ам. Mapper и
/// аллокатор диапазонов общие через `Arc` с другими держателями контекста.
pub struct UserVmContext {
    mapper: Arc<dyn MemoryMapper + Send + Sync>,
    allocator: Arc<MutexCell<UserVmAllocator>>,
}

impl UserVmContext {
    pub fn new(
        mapper: Arc<dyn MemoryMapper + Send + Sync>,
        allocator: Arc<MutexCell<UserVmAllocator>>,
    ) -> Self {
        Self { mapper, allocator }
    }

    pub fn mapper(&self) -> &dyn MemoryMapper {
        &*self.mapper
    }

    /// Клонирует `Arc` на mapper. Вызывающий получает сильную ссылку, не привязанную к
    /// времени жизни `&self`. Единственный держатель такой ссылки - слой port-IPC: он
    /// хранит её в транспорте заблокированного потока (кросс-AS rendezvous).
    pub fn mapper_arc(&self) -> Arc<dyn MemoryMapper + Send + Sync> {
        self.mapper.clone()
    }

    pub fn allocator(&self) -> &Arc<MutexCell<UserVmAllocator>> {
        &self.allocator
    }

    /// Снимает страницы каждого отображения внутри `range`, для которого `belongs` истинен,
    /// и освобождает его VA. Отображение из резерва возвращает диапазон резерву, прочее -
    /// арене. Прочие записи остаются.
    pub fn unmap_range(
        &self,
        range: MemoryRange<PageAlignedVirtualAddress>,
        belongs: impl Fn(&MappingTag) -> bool,
    ) {
        self.for_owned_parts(range, belongs, |allocator, part| {
            let _ = self.release(allocator, part);
        });
    }

    /// Снимает отображения и их части в диапазоне и делает весь диапазон резервом, слитым с
    /// соседними записями резерва. Остаток отображения на границе остаётся отображением с
    /// тем же тегом. Отказ записи не меняет.
    pub fn unmap_to_reserve(
        &self,
        range: MemoryRange<PageAlignedVirtualAddress>,
    ) -> Result<(), UnmapRangeError> {
        self.allocator.with_lock(|allocator| {
            self.clear(
                allocator,
                range,
                UserVmEntry::Reserve,
                UserVmEntry::is_reserve,
            )
            .map(drop)
        })
    }

    /// Снимает отображения диапазона, как [`unmap_to_reserve`](Self::unmap_to_reserve), и
    /// ставит на их место запись `entry` без слияния. `allocator` - аллокатор этого
    /// контекста под локом, который держит [`install_range`](Self::install_range).
    pub fn replace_locked(
        &self,
        allocator: &mut UserVmAllocator,
        range: MemoryRange<PageAlignedVirtualAddress>,
        entry: UserVmEntry,
    ) -> Result<AllocatedRange<UserVmEntry>, UnmapRangeError> {
        self.clear(allocator, range, entry, |_| false)
    }

    /// Отказывает так же, как [`replace_locked`](Self::replace_locked) того же диапазона, не
    /// меняя записей.
    pub fn check_replace(
        allocator: &UserVmAllocator,
        range: MemoryRange<PageAlignedVirtualAddress>,
    ) -> Result<(), UnmapRangeError> {
        allocator.ensure_replace_room(range, |_| false)?;

        check_covering(allocator.covering(range)?, range)
    }

    fn clear(
        &self,
        allocator: &mut UserVmAllocator,
        range: MemoryRange<PageAlignedVirtualAddress>,
        entry: UserVmEntry,
        mergeable: impl Fn(&UserVmEntry) -> bool,
    ) -> Result<AllocatedRange<UserVmEntry>, UnmapRangeError> {
        allocator.replace(range, entry, mergeable, |covering| {
            check_covering(covering, range)?;

            // Замена отпускает регионы снятых отображений, поэтому их листья снимаются раньше.
            for allocated in covering {
                if allocated.tag().as_mapping().is_none() {
                    continue;
                }

                let part = allocated.range();
                let common = MemoryRange::from_bounds(
                    part.start().max(range.start()),
                    part.end().min(range.end()),
                );
                if let Some(common) = common {
                    self.unmap_pages(common);
                }
            }

            Ok(())
        })
    }

    /// Занимает диапазон через `place` и ставит его страницы через `install` под одним локом
    /// аллокатора. Ошибка `install` освобождает диапазон, как
    /// [`unmap_range`](Self::unmap_range).
    pub fn install_range<E>(
        &self,
        place: impl FnOnce(&mut UserVmAllocator) -> Result<MemoryRange<PageAlignedVirtualAddress>, E>,
        install: impl FnOnce(&dyn MemoryMapper, MemoryRange<PageAlignedVirtualAddress>) -> Result<(), E>,
    ) -> Result<MemoryRange<PageAlignedVirtualAddress>, E> {
        self.allocator.with_lock(|allocator| {
            let range = place(allocator)?;
            if let Err(error) = install(&*self.mapper, range) {
                let _ = self.release(allocator, range);
                return Err(error);
            }

            Ok(range)
        })
    }

    /// Освобождает запись, равную `range`, по правилу
    /// [`unmap_range`](Self::unmap_range) либо поддиапазон одной записи резерва в арену.
    /// IPC-буфер и иной диапазон дают [`RangeError::NotFound`], нехватка места под остатки
    /// резерва - [`RangeError::OutOfSlots`].
    pub fn free_range(
        &self,
        range: MemoryRange<PageAlignedVirtualAddress>,
    ) -> Result<(), RangeError> {
        self.allocator.with_lock(|allocator| {
            if allocator
                .lookup(range)
                .is_ok_and(|allocated| allocated.tag().is_ipc_buffer())
            {
                return Err(RangeError::NotFound);
            }

            match self.release(allocator, range) {
                Err(RangeError::NotFound) => {
                    if !allocator.lookup_containing(range)?.tag().is_reserve() {
                        return Err(RangeError::NotFound);
                    }

                    allocator.free_subrange(range)
                }
                result => result,
            }
        })
    }

    /// Снимает страницы IPC-буфера, равного `range`, и освобождает его VA в арену. Иная
    /// запись либо её отсутствие проходит без последствий.
    pub fn unmap_ipc_buffer(&self, range: MemoryRange<PageAlignedVirtualAddress>) {
        self.allocator.with_lock(|allocator| {
            if allocator
                .lookup(range)
                .is_ok_and(|allocated| allocated.tag().is_ipc_buffer())
            {
                let _ = self.release(allocator, range);
            }
        });
    }

    fn release(
        &self,
        allocator: &mut UserVmAllocator,
        range: MemoryRange<PageAlignedVirtualAddress>,
    ) -> Result<(), RangeError> {
        let to_reserve = match allocator.lookup(range)?.tag() {
            UserVmEntry::Reserve => false,
            UserVmEntry::IpcBuffer(_) => {
                self.unmap_pages(range);
                false
            }
            UserVmEntry::Mapping { in_reserve, .. } => {
                self.unmap_pages(range);
                *in_reserve
            }
        };
        if !to_reserve {
            allocator.free(range)?;
            return Ok(());
        }

        *allocator.tag_mut(range)? = UserVmEntry::Reserve;
        allocator.merge_neighbors(range, UserVmEntry::is_reserve)?;

        Ok(())
    }

    /// Отзывает доступ к страницам каждого отображения внутри `range`, для которого
    /// `belongs` истинен, сохраняя VA до явного освобождения. Проверка владельца и снятие
    /// страниц атомарны относительно освобождения и повторного выделения того же VA другим
    /// потоком процесса.
    pub fn revoke_range(
        &self,
        range: MemoryRange<PageAlignedVirtualAddress>,
        belongs: impl Fn(&MappingTag) -> bool,
    ) {
        self.for_owned_parts(range, belongs, |allocator, part| {
            self.unmap_pages(part);

            let tag = allocator.tag_mut(part).ok();
            if let Some(tag) = tag.and_then(UserVmEntry::as_mapping_mut) {
                tag.backing = None;
            }
        });
    }

    fn for_owned_parts(
        &self,
        range: MemoryRange<PageAlignedVirtualAddress>,
        belongs: impl Fn(&MappingTag) -> bool,
        mut action: impl FnMut(&mut UserVmAllocator, MemoryRange<PageAlignedVirtualAddress>),
    ) {
        self.allocator.with_lock(|allocator| {
            let parts: Vec<_> = allocator
                .within(range)
                .iter()
                .filter(|allocated| allocated.tag().as_mapping().is_some_and(&belongs))
                .map(AllocatedRange::range)
                .collect();

            for part in parts {
                action(allocator, part);
            }
        });
    }

    fn unmap_pages(&self, range: MemoryRange<PageAlignedVirtualAddress>) {
        match self.mapper.unmap(range) {
            Ok(()) | Err(MemoryUnmappingError::NotMapped) => {}
            Err(error) => {
                debug_assert!(false, "unexpected unmap error: {error:?}");
            }
        }
    }

    /// Снимает все маппинги и освобождает все записи в арену без возврата в резерв.
    pub fn drain(&self) {
        let ranges: Vec<_> = self.allocator.with_lock(|allocator| {
            allocator
                .allocated()
                .iter()
                .map(AllocatedRange::range)
                .collect()
        });
        for range in ranges {
            self.allocator.with_lock(|allocator| {
                if allocator.lookup(range).is_ok() {
                    self.unmap_pages(range);
                    let _ = allocator.free(range);
                }
            });
        }
    }

    /// Слабый хэндл, не удерживающий AS живым. Отзыв капы (revocation) использует именно
    /// такой хэндл, а сам отзыв хранится в аллокаторе через `MappingTag.revocation` -
    /// weak предотвращает цикл: аллокатор -> тег -> отзыв -> аллокатор.
    pub fn downgrade(&self) -> WeakUserVmContext {
        WeakUserVmContext {
            mapper: Arc::downgrade(&self.mapper),
            allocator: Arc::downgrade(&self.allocator),
        }
    }
}

fn check_covering(
    covering: &[AllocatedRange<UserVmEntry>],
    range: MemoryRange<PageAlignedVirtualAddress>,
) -> Result<(), UnmapRangeError> {
    if covering.iter().any(|range| range.tag().is_ipc_buffer()) {
        return Err(RangeError::NotFound.into());
    }

    let splits_blocks = |range: &AllocatedRange<UserVmEntry>| {
        range
            .tag()
            .as_mapping()
            .and_then(|tag| tag.backing.as_ref())
            .is_some_and(|backing| !backing.region.page_granular())
    };

    let first_cut = covering.first().is_some_and(|allocated| {
        allocated.range().start() < range.start() && splits_blocks(allocated)
    });
    let last_cut = covering
        .last()
        .is_some_and(|allocated| allocated.range().end() > range.end() && splits_blocks(allocated));

    if first_cut || last_cut {
        return Err(UnmapRangeError::SplitsBlockMapping);
    }

    Ok(())
}

/// Слабая версия [`UserVmContext`]: `upgrade` даёт `None`, когда AS уже
/// разрушено (процесс завершился) - тогда срывать нечего.
#[derive(Clone)]
pub struct WeakUserVmContext {
    mapper: Weak<dyn MemoryMapper + Send + Sync>,
    allocator: Weak<MutexCell<UserVmAllocator>>,
}

impl WeakUserVmContext {
    pub fn upgrade(&self) -> Option<UserVmContext> {
        Some(UserVmContext::new(
            self.mapper.upgrade()?,
            self.allocator.upgrade()?,
        ))
    }
}
