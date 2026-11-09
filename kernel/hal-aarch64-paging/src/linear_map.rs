//! Неизменяемый снимок линейной карты физической памяти ядра.

use io::MemoryRange;
use memory::{
    physical_address::PhysicalAddress,
    virtual_address::{PageAlignedVirtualAddress, VirtualAddress},
};

use crate::{
    mapper::{PageMapper, extract_table_pa},
    mem_flags::{Aarch64MemFlags, Access},
    memory_attribute::MemoryAttribute,
    table_alloc::TableAlloc,
    user_copy::UserAccess,
};

/// Предельное число диапазонов физической памяти в [`LinearMap`].
pub const LINEAR_RANGES_MAX: usize = 128;

#[derive(Clone, Copy)]
struct LinearRange {
    range: MemoryRange<PhysicalAddress>,
    writable: bool,
}

/// Снимок кэшируемых диапазонов физической памяти, доступных только EL1 через линейную карту
/// ядра. Ядро обращается к физическому адресу `pa` по виртуальному адресу `pa + base`.
pub struct LinearMap {
    base: PageAlignedVirtualAddress,
    ranges: [Option<LinearRange>; LINEAR_RANGES_MAX],
    len: usize,
}

/// Отказ [`LinearMap::capture`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LinearMapError {
    /// Снимок требует больше [`LINEAR_RANGES_MAX`] диапазонов после объединения соседних
    /// диапазонов с одинаковыми правами.
    TooManyRanges,
}

impl LinearMap {
    /// Создаёт снимок отображений `kernel` в окне `window`.
    /// Снимок включает кэшируемые leaf-записи, которые доступны только EL1 и отображают
    /// физический адрес `pa` на виртуальный адрес `pa + window.start`.
    pub fn capture<A: TableAlloc>(
        kernel: &PageMapper<A>,
        window: MemoryRange<PageAlignedVirtualAddress>,
    ) -> Result<Self, LinearMapError> {
        let base = window.start();
        let start = base.as_usize();
        let window_bytes = MemoryRange::from_bounds(start, window.end().as_usize());
        let mut map = Self {
            base,
            ranges: [None; LINEAR_RANGES_MAX],
            len: 0,
        };

        let mut error = None;
        kernel.visit_leaves(base.as_virtual(), &mut |va, shift, raw| {
            if error.is_some() {
                return;
            }
            let va = va.as_usize();
            let span = 1usize << shift;
            // Окно ниже конца адресного пространства, поэтому срезанный конец листа на
            // пересечение не влияет.
            let Some(part) = MemoryRange::from_bounds(va, va.saturating_add(span))
                .zip(window_bytes)
                .and_then(|(leaf, window)| leaf.intersection(&window))
            else {
                return;
            };
            let Some(range) = MemoryRange::from_bounds(
                PhysicalAddress::new(part.start() - start),
                PhysicalAddress::new(part.end() - start),
            ) else {
                return;
            };
            let pa = extract_table_pa(raw).as_usize() & !(span - 1);
            if pa + (part.start() - va) == part.start() - start
                && let Some(writable) = kernel_access(Aarch64MemFlags::from_bits(raw))
            {
                error = map.push(LinearRange { range, writable }).err();
            }
        });
        error.map_or(Ok(map), Err)
    }

    /// Возвращает адрес линейной карты для `pa`, если снимок разрешает EL1 доступ `access`.
    /// Если границы окна снимка выровнены по странице, разрешение действует на всю
    /// 4К-страницу, содержащую `pa`.
    pub fn alias(&self, pa: PhysicalAddress, access: UserAccess) -> Option<VirtualAddress> {
        let ranges = self.ranges.get(..self.len)?;
        let index = ranges.partition_point(|slot| slot.is_some_and(|it| it.range.end() <= pa));
        let found = ranges.get(index).copied().flatten()?;
        let permitted = found.range.contains(pa) && (found.writable || access == UserAccess::Read);
        permitted
            .then(|| pa.as_usize().checked_add(self.base.as_usize()))
            .flatten()
            .map(VirtualAddress::new)
    }

    fn push(&mut self, next: LinearRange) -> Result<(), LinearMapError> {
        if let Some(Some(last)) = self
            .len
            .checked_sub(1)
            .and_then(|index| self.ranges.get_mut(index))
            && last.writable == next.writable
            && let Some(merged) = last.range.merge(&next.range)
        {
            last.range = merged;
            return Ok(());
        }
        let slot = self
            .ranges
            .get_mut(self.len)
            .ok_or(LinearMapError::TooManyRanges)?;
        *slot = Some(next);
        self.len += 1;
        Ok(())
    }
}

fn kernel_access(flags: Aarch64MemFlags) -> Option<bool> {
    if flags.get_attr_index() != MemoryAttribute::Cached.index() {
        return None;
    }
    match flags.get_ap() {
        Access::KernelRW => Some(true),
        Access::KernelRO => Some(false),
        Access::UserRW | Access::UserRO => None,
    }
}
