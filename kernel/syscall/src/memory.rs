//! Обработчики memory-syscall.

use alloc::sync::Arc;
use core::num::NonZeroUsize;

use capability::{Capability, HandleTable, IpcError, ResourceBudgetRefund, RevocationHook, Rights};
use io::MemoryRange;
use kbase::{LockCell, MutexCell};
use memory::{
    AccessMask, MappingBacking, MappingTag, MemFlags, MemoryRegion, PAGE_SIZE, RegionCreateError,
    RegionSliceError, SliceProfile, UnmapRangeError, UserVmAllocator, UserVmContext, UserVmEntry,
    WeakUserVmContext,
    frame_allocator::FrameAllocator,
    memory_mapper::MemoryRemappingError,
    range_allocator::{AllocateError, AllocatedRange, RangeError},
    virtual_address::PageAlignedVirtualAddress,
};
use syscall::{
    MEMORY_ALLOCATE_GUARD_PAGE, MEMORY_MAP_AT, MEMORY_MAP_REPLACE, MEMORY_REGION_CONTIGUOUS,
    MEMORY_REGION_WRITE_COMBINING, RemapFlags, SyscallError, UserMemFlags,
};

use super::{
    bridge::{SyscallFrame, parse_handle_id},
    error::{encode_return, map_ipc_error, map_mapping_error},
    flags::{
        access_mask_for, mem_flags_for, remap_allowed, remap_mem_flags, rights_for_access,
        to_mem_flags,
    },
    runtime::runtime,
};

fn lookup_memory(
    id: capability::HandleId,
    need: Rights,
) -> Result<Arc<MemoryRegion>, SyscallError> {
    let table = capability::runtime()
        .current_handle_table()
        .ok_or(SyscallError::BadHandle)?;
    let region = table
        .with_lock(|tbl| tbl.get_object::<MemoryRegion>(id, need))
        .map_err(map_ipc_error)?;
    Ok(region)
}

fn lookup_memory_grant(
    id: capability::HandleId,
    need: Rights,
) -> Result<(Arc<MemoryRegion>, AccessMask), SyscallError> {
    let table = capability::runtime()
        .current_handle_table()
        .ok_or(SyscallError::BadHandle)?;
    let access = table
        .with_lock(|tbl| tbl.get_object_with_rights::<MemoryRegion>(id, need))
        .map_err(map_ipc_error)?;
    let mut bits: u8 = 0;
    if access.rights.contains(Rights::READ) {
        bits |= AccessMask::R.bits();
    }
    if access.rights.contains(Rights::WRITE) {
        bits |= AccessMask::W.bits();
    }
    if access.rights.contains(Rights::EXECUTE) {
        bits |= AccessMask::X.bits();
    }
    let handle_mask = AccessMask::from_bits_truncate(bits);
    let grant =
        AccessMask::from_bits_truncate(handle_mask.bits() & access.object.access_mask().bits());
    Ok((access.object, grant))
}

type VaPlacement = Placement<PageAlignedVirtualAddress>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Placement<A = MemoryRange<PageAlignedVirtualAddress>> {
    Free { guard_pages: usize },
    InReserve(A),
    Replace(A),
}

struct MemoryMapping {
    user_vm: WeakUserVmContext,
    range: MemoryRange<PageAlignedVirtualAddress>,
}

impl MemoryMapping {
    fn is_hook_of(&self, tag: &MappingTag) -> bool {
        tag.backing
            .as_ref()
            .and_then(|backing| backing.revocation.as_ref())
            .and_then(|hook| hook.downcast_ref::<Self>())
            .is_some_and(|mapping| core::ptr::eq(mapping, self))
    }
}

impl RevocationHook for MemoryMapping {
    fn revoke(&self) {
        // None -> AS уже разрушено (процесс завершился), срывать нечего.
        if let Some(user_vm) = self.user_vm.upgrade() {
            user_vm.revoke_range(self.range, |tag| self.is_hook_of(tag));
        }
    }
}

fn parse_flags(raw: u64) -> Result<UserMemFlags, SyscallError> {
    UserMemFlags::from_raw(raw).map_err(|_| SyscallError::InvalidArgument)
}

impl VaPlacement {
    fn with_size(self, size: NonZeroUsize) -> Result<Placement, SyscallError> {
        let range = |base| MemoryRange::new(base, size).ok_or(SyscallError::InvalidArgument);

        Ok(match self {
            Self::Free { guard_pages } => Placement::Free { guard_pages },
            Self::InReserve(base) => Placement::InReserve(range(base)?),
            Self::Replace(base) => Placement::Replace(range(base)?),
        })
    }
}

fn parse_map_flags(raw: u64, va_raw: u64) -> Result<(UserMemFlags, VaPlacement), SyscallError> {
    let flags = parse_flags(raw & !(MEMORY_MAP_AT | MEMORY_MAP_REPLACE))?;
    let placement = match (raw & MEMORY_MAP_AT != 0, raw & MEMORY_MAP_REPLACE != 0) {
        (false, false) => Placement::Free { guard_pages: 0 },
        (false, true) => return Err(SyscallError::InvalidArgument),
        (true, false) => Placement::InReserve(parse_va(va_raw)?),
        (true, true) => Placement::Replace(parse_va(va_raw)?),
    };

    Ok((flags, placement))
}

fn parse_allocate_flags(
    raw: u64,
    va_raw: u64,
) -> Result<(UserMemFlags, VaPlacement), SyscallError> {
    let guarded = raw & MEMORY_ALLOCATE_GUARD_PAGE != 0;
    let (flags, placement) = parse_map_flags(raw & !MEMORY_ALLOCATE_GUARD_PAGE, va_raw)?;
    match placement {
        Placement::Free { .. } => Ok((
            flags,
            Placement::Free {
                guard_pages: usize::from(guarded),
            },
        )),
        // Защитной страницей маппинга по адресу служит оставленная часть резерва.
        Placement::InReserve(_) | Placement::Replace(_) if guarded => {
            Err(SyscallError::InvalidArgument)
        }
        Placement::InReserve(_) | Placement::Replace(_) => Ok((flags, placement)),
    }
}

fn parse_contiguous(raw: u64) -> Result<bool, SyscallError> {
    match raw {
        0 => Ok(false),
        MEMORY_REGION_CONTIGUOUS => Ok(true),
        _ => Err(SyscallError::InvalidArgument),
    }
}

fn parse_slice_profile(raw: u64) -> Result<SliceProfile, SyscallError> {
    match raw {
        0 => Ok(SliceProfile::Inherited),
        MEMORY_REGION_WRITE_COMBINING => Ok(SliceProfile::WriteCombining),
        _ => Err(SyscallError::InvalidArgument),
    }
}

fn parse_size(size_bytes: u64) -> Result<NonZeroUsize, SyscallError> {
    let size = usize::try_from(size_bytes).map_err(|_| SyscallError::InvalidArgument)?;
    NonZeroUsize::new(size).ok_or(SyscallError::InvalidArgument)
}

fn parse_pages(size: NonZeroUsize) -> Result<NonZeroUsize, SyscallError> {
    let pages = NonZeroUsize::new(size.get() / PAGE_SIZE).ok_or(SyscallError::InvalidArgument)?;
    if pages.get() * PAGE_SIZE.get() != size.get() {
        return Err(SyscallError::InvalidArgument);
    }

    Ok(pages)
}

fn parse_va(va_raw: u64) -> Result<PageAlignedVirtualAddress, SyscallError> {
    usize::try_from(va_raw)
        .ok()
        .and_then(PageAlignedVirtualAddress::from_usize)
        .ok_or(SyscallError::InvalidArgument)
}

pub(super) fn parse_range(
    va_raw: u64,
    size_bytes: u64,
) -> Result<MemoryRange<PageAlignedVirtualAddress>, SyscallError> {
    MemoryRange::new(parse_va(va_raw)?, parse_size(size_bytes)?)
        .ok_or(SyscallError::InvalidArgument)
}

fn parse_access_mask(raw: u64) -> Result<AccessMask, SyscallError> {
    // Значимы только младшие три бита ABI.
    let bits = (raw & 0b111) as u8;
    let mask = AccessMask::from_bits_truncate(bits);
    if mask.bits() == 0 {
        return Err(SyscallError::InvalidArgument);
    }
    Ok(mask)
}

fn lookup_resource(
    id: capability::HandleId,
) -> Result<(Arc<MutexCell<HandleTable>>, Arc<capability::Resource>), SyscallError> {
    let table = capability::runtime()
        .current_handle_table()
        .ok_or(SyscallError::BadHandle)?;
    let resource = table
        .with_lock(|tbl| tbl.get_object::<capability::Resource>(id, Rights::WRITE))
        .map_err(map_ipc_error)?;

    Ok((table, resource))
}

fn current_user_vm_and_frames()
-> Result<(UserVmContext, &'static (dyn FrameAllocator + Send + Sync)), SyscallError> {
    let user_vm = runtime().current_user_vm().ok_or(SyscallError::WrongType)?;
    let fa = runtime()
        .frame_allocator()
        .ok_or(SyscallError::OutOfMemory)?;

    Ok((user_vm, fa))
}

fn create_charged_region(
    fa: &'static (dyn FrameAllocator + Send + Sync),
    pages: NonZeroUsize,
    access: AccessMask,
    contiguous: bool,
    resource: &Arc<capability::Resource>,
    user_vm: &UserVmContext,
) -> Result<MemoryRegion, SyscallError> {
    let region = if contiguous {
        MemoryRegion::create_contiguous(fa, pages, access)
    } else {
        MemoryRegion::create_virtual(fa, pages, access)
    }
    .map_err(|e| region_create_err_to_syscall(&e))?;

    // Нехватка бюджета отпускает регион, и его кадры возвращаются аллокатору без списания.
    // Списать до создания региона нельзя - refund существует только на регионе, а до его
    // создания утёк бы при OOM фреймов.
    let pages = pages.get() as u64;
    resource.try_consume(pages).map_err(map_ipc_error)?;

    Ok(region
        .zero(user_vm.mapper())
        .with_refund(ResourceBudgetRefund::new(resource, pages)))
}

pub(crate) fn sys_memory_create_virtual(
    resource_h: u64,
    size_bytes: u64,
    access_raw: u64,
    region_flags: u64,
) -> Result<u64, SyscallError> {
    let resource_id = parse_handle_id(resource_h)?;
    let size = parse_size(size_bytes)?;
    let access = parse_access_mask(access_raw)?;
    let contiguous = parse_contiguous(region_flags)?;
    let pages = parse_pages(size)?;

    let (table, resource) = lookup_resource(resource_id)?;
    let (user_vm, fa) = current_user_vm_and_frames()?;
    let region = create_charged_region(fa, pages, access, contiguous, &resource, &user_vm)?;
    let handle = Capability::new_with_default_rights(Arc::new(region));
    let id = table
        .with_lock(|tbl| tbl.insert(handle))
        .map_err(|rejected| map_ipc_error(rejected.release()))?;
    Ok(u64::from(id.raw().get()))
}

pub(crate) fn sys_memory_slice(
    region_h: u64,
    offset_raw: u64,
    size_bytes: u64,
    access_raw: u64,
    region_flags: u64,
) -> Result<u64, SyscallError> {
    let region_id = parse_handle_id(region_h)?;
    let offset = usize::try_from(offset_raw).map_err(|_| SyscallError::InvalidArgument)?;
    let size = parse_size(size_bytes)?;
    let access = parse_access_mask(access_raw)?;
    let profile = parse_slice_profile(region_flags)?;

    let (region, grant) = lookup_memory_grant(region_id, Rights::DUPLICATE)?;
    if !grant.allows(access) {
        return Err(SyscallError::AccessDenied);
    }

    let sub = region
        .slice(offset, size, access, profile)
        .map_err(|e| slice_err_to_syscall(&e))?;

    let table = capability::runtime()
        .current_handle_table()
        .ok_or(SyscallError::BadHandle)?;
    let id = table
        .with_lock(|tbl| tbl.derive(region_id, Arc::new(sub)))
        .map_err(|rejected| map_ipc_error(rejected.release()))?;
    Ok(u64::from(id.raw().get()))
}

pub(crate) fn sys_memory_allocate(
    resource_h: u64,
    size_bytes: u64,
    flags_raw: u64,
    va_raw: u64,
) -> Result<u64, SyscallError> {
    let resource_id = parse_handle_id(resource_h)?;
    let size = parse_size(size_bytes)?;
    let (flags, placement) = parse_allocate_flags(flags_raw, va_raw)?;
    let mem_flags = to_mem_flags(flags);
    let access = access_mask_for(flags);

    let (_, resource) = lookup_resource(resource_id)?;
    let (user_vm, fa) = current_user_vm_and_frames()?;
    let pages_count = parse_pages(size)?;
    let placement = placement.with_size(size)?;
    let region = Arc::new(create_placed_region(
        &user_vm,
        fa,
        pages_count,
        access,
        placement,
        &resource,
    )?);

    // Fastpath без handle: caller владеет полным access_mask нового региона.
    let grant = region.access_mask();

    // Другой поток процесса мог освободить резерв либо занять диапазон после проверки, и
    // отказ здесь отпускает регион вместе с бюджетом. Анонимному fastpath без публичной
    // капы отзывать нечего, маппинг снимается только при memory_free/смерти AS.
    let range = install_region(
        &user_vm,
        &region,
        grant,
        size,
        placement,
        mem_flags,
        |_, _| {},
    )?;

    Ok(range.start().as_usize() as u64)
}

fn create_placed_region(
    user_vm: &UserVmContext,
    fa: &'static (dyn FrameAllocator + Send + Sync),
    pages: NonZeroUsize,
    access: AccessMask,
    placement: Placement,
    resource: &Arc<capability::Resource>,
) -> Result<MemoryRegion, SyscallError> {
    // Заполненная таблица и диапазон вне резерва отвергают вызов до выделения кадров и
    // списания бюджета, иначе их нехватка скрыла бы `OutOfMappings` и `NotFound`.
    user_vm
        .allocator()
        .with_lock(|alloc| check_placement(alloc, placement))?;

    create_charged_region(fa, pages, access, false, resource, user_vm)
}

fn check_placement(alloc: &UserVmAllocator, placement: Placement) -> Result<(), SyscallError> {
    match placement {
        Placement::Free { .. } => alloc.ensure_free_slot().map_err(allocate_err_to_syscall),
        Placement::InReserve(range) => {
            if !alloc
                .lookup_containing(range)
                .map_err(region_err_to_syscall)?
                .tag()
                .is_reserve()
            {
                return Err(SyscallError::NotFound);
            }

            alloc
                .ensure_split_room(range)
                .map_err(region_err_to_syscall)
        }
        Placement::Replace(range) => {
            UserVmContext::check_replace(alloc, range).map_err(unmap_err_to_syscall)
        }
    }
}

fn place_mapping(
    user_vm: &UserVmContext,
    alloc: &mut UserVmAllocator,
    size: NonZeroUsize,
    placement: Placement,
    tag: MappingTag,
) -> Result<AllocatedRange<UserVmEntry>, SyscallError> {
    match placement {
        Placement::Free { guard_pages } => alloc
            .allocate_guarded(size, guard_pages, UserVmEntry::mapping(tag))
            .map_err(allocate_err_to_syscall),
        Placement::InReserve(range) => {
            check_placement(alloc, placement)?;
            let entry = UserVmEntry::Mapping {
                tag,
                in_reserve: true,
            };

            alloc.split(range, entry).map_err(region_err_to_syscall)
        }
        Placement::Replace(range) => {
            let entry = UserVmEntry::Mapping {
                tag,
                in_reserve: true,
            };

            user_vm
                .replace_locked(alloc, range, entry)
                .map_err(unmap_err_to_syscall)
        }
    }
}

pub(crate) fn sys_memory_map(
    handle_raw: u64,
    size_bytes: u64,
    flags_raw: u64,
    va_raw: u64,
) -> Result<u64, SyscallError> {
    let id = parse_handle_id(handle_raw)?;
    let size = parse_size(size_bytes)?;
    let (flags, placement) = parse_map_flags(flags_raw, va_raw)?;
    let need = rights_for_access(flags);

    let (region, grant) = lookup_memory_grant(id, need)?;
    let placement = region_placement(&region, grant, flags, size, placement)?;

    let mem_flags = mem_flags_for(region.profile(), flags);

    let user_vm = runtime().current_user_vm().ok_or(SyscallError::WrongType)?;
    let mapping = install_with_revocation(&user_vm, &region, grant, size, placement, mem_flags)?;

    // Привязываем отзыв. Маппинг действует ровно столько, сколько авторизовавшая
    // его капа. Если капа отозвана в гонке после lookup, регистрация падает -
    // тогда маппинг снимается и syscall возвращает ошибку (а не живой VA на
    // отозванную капу).
    register_mapping_revocation(&user_vm, id, &mapping)?;

    Ok(mapping.range.start().as_usize() as u64)
}

fn region_placement(
    region: &MemoryRegion,
    grant: AccessMask,
    flags: UserMemFlags,
    size: NonZeroUsize,
    placement: VaPlacement,
) -> Result<Placement, SyscallError> {
    if !grant.allows(access_mask_for(flags)) || region.size_bytes() != size {
        return Err(SyscallError::InvalidArgument);
    }

    placement.with_size(size)
}

fn install_with_revocation(
    user_vm: &UserVmContext,
    region: &Arc<MemoryRegion>,
    grant: AccessMask,
    size: NonZeroUsize,
    placement: Placement,
    mem_flags: MemFlags,
) -> Result<Arc<MemoryMapping>, SyscallError> {
    // Хук привязывается под локом размещения, потому что другой поток процесса может
    // освободить запись и поставить по тому же `va` своё отображение сразу после `install`.
    let mut mapping = None;
    install_region(
        user_vm,
        region,
        grant,
        size,
        placement,
        mem_flags,
        |alloc, range| mapping = Some(attach_revocation(alloc, user_vm, range)),
    )?;

    mapping.ok_or(SyscallError::NotFound)
}

fn install_region(
    user_vm: &UserVmContext,
    region: &Arc<MemoryRegion>,
    grant: AccessMask,
    size: NonZeroUsize,
    placement: Placement,
    mem_flags: MemFlags,
    placed: impl FnOnce(&mut UserVmAllocator, MemoryRange<PageAlignedVirtualAddress>),
) -> Result<MemoryRange<PageAlignedVirtualAddress>, SyscallError> {
    let tag = MappingTag {
        backing: Some(MappingBacking {
            region: region.clone(),
            revocation: None,
        }),
        grant,
    };

    user_vm.install_range(
        |alloc| {
            let range = place_mapping(user_vm, alloc, size, placement, tag)?.range();
            placed(alloc, range);

            Ok(range)
        },
        |mapper, range| {
            region
                .install(mapper, range.start(), mem_flags)
                .map_err(|e| map_mapping_error(&e))
        },
    )
}

fn attach_revocation(
    alloc: &mut UserVmAllocator,
    user_vm: &UserVmContext,
    range: MemoryRange<PageAlignedVirtualAddress>,
) -> Arc<MemoryMapping> {
    // Снимок AS получателя держится слабым. Сильную ссылку на сам
    // `MemoryMapping` хранит `MappingBacking::revocation`, и weak-ссылка разрывает
    // цикл `MappingTag -> MemoryMapping -> AS -> MappingTag`. Иначе AS не освобождается
    // после передачи капы, когда `HandleTable::Drop` процесса её уже не
    // отзывает.
    let mapping = Arc::new(MemoryMapping {
        user_vm: user_vm.downgrade(),
        range,
    });
    let backing = alloc
        .tag_mut(range)
        .ok()
        .and_then(UserVmEntry::as_mapping_mut)
        .and_then(|tag| tag.backing.as_mut());
    if let Some(backing) = backing {
        backing.revocation = Some(mapping.clone() as Arc<dyn core::any::Any + Send + Sync>);
    }

    mapping
}

fn register_mapping_revocation(
    user_vm: &UserVmContext,
    cap_id: capability::HandleId,
    mapping: &Arc<MemoryMapping>,
) -> Result<(), SyscallError> {
    let hook: Arc<dyn RevocationHook> = mapping.clone();
    let weak = Arc::downgrade(&hook);

    // Порядок локов: чужой UserVmContext (выше) уже отпущен, теперь HandleTable.
    let registered = capability::runtime()
        .current_handle_table()
        .map_or(Err(IpcError::BadHandle), |table| {
            table.with_lock(|tbl| tbl.register_revocation_hook(cap_id, weak))
        });

    // Отозванная в гонке до регистрации капа не оставляет за собой живой VA:
    // маппинг срывается здесь, и syscall возвращает ошибку.
    if registered.is_err() {
        user_vm.unmap_range(mapping.range, |tag| mapping.is_hook_of(tag));
        return Err(SyscallError::Revoked);
    }
    Ok(())
}

pub(crate) fn sys_memory_remap(
    va_raw: u64,
    size_bytes: u64,
    flags_raw: u64,
) -> Result<u64, SyscallError> {
    let range = parse_range(va_raw, size_bytes)?;
    let flags = RemapFlags::from_raw(flags_raw).map_err(|_| SyscallError::InvalidArgument)?;
    let user_vm = runtime().current_user_vm().ok_or(SyscallError::WrongType)?;

    user_vm.allocator().with_lock(|allocator| {
        let tag = allocator
            .lookup_containing(range)
            .map_err(region_err_to_syscall)?
            .tag()
            .as_mapping()
            .ok_or(SyscallError::NotFound)?;
        let region = &tag.backing.as_ref().ok_or(SyscallError::Revoked)?.region;
        if !remap_allowed(tag.grant, flags) {
            return Err(SyscallError::InvalidArgument);
        }

        let mem_flags = remap_mem_flags(region.profile(), flags);
        user_vm
            .mapper()
            .remap(range, mem_flags)
            .map_err(|error| remap_err_to_syscall(&error))?;

        Ok(0)
    })
}

pub(crate) fn sys_memory_free(va_raw: u64, size_bytes: u64) -> Result<u64, SyscallError> {
    let range = parse_range(va_raw, size_bytes)?;
    let user_vm = runtime().current_user_vm().ok_or(SyscallError::WrongType)?;

    // В отличие от идемпотентного отзыва, невыделенный диапазон даёт `NotFound`.
    user_vm.free_range(range).map_err(region_err_to_syscall)?;

    Ok(0)
}

pub(crate) fn sys_memory_unmap(va_raw: u64, size_bytes: u64) -> Result<u64, SyscallError> {
    let range = parse_range(va_raw, size_bytes)?;
    let user_vm = runtime().current_user_vm().ok_or(SyscallError::WrongType)?;

    user_vm
        .unmap_to_reserve(range)
        .map_err(unmap_err_to_syscall)?;

    Ok(0)
}

pub(crate) fn sys_memory_reserve(va_raw: u64, size_bytes: u64) -> Result<u64, SyscallError> {
    let (size, at) = parse_reserve(va_raw, size_bytes)?;
    let user_vm = runtime().current_user_vm().ok_or(SyscallError::WrongType)?;

    let reserved = user_vm
        .allocator()
        .with_lock(|alloc| match at {
            None => alloc.allocate(size, UserVmEntry::Reserve),
            Some(range) => alloc.allocate_at(range, UserVmEntry::Reserve),
        })
        .map_err(allocate_err_to_syscall)?;

    Ok(reserved.range().start().as_usize() as u64)
}

fn parse_reserve(
    va_raw: u64,
    size_bytes: u64,
) -> Result<(NonZeroUsize, Option<MemoryRange<PageAlignedVirtualAddress>>), SyscallError> {
    let va = parse_va(va_raw)?;
    let size = parse_size(size_bytes)?;
    if va.as_usize() == 0 {
        return Ok((size, None));
    }

    let range = MemoryRange::new(va, size).ok_or(SyscallError::InvalidArgument)?;

    Ok((size, Some(range)))
}

pub(crate) fn sys_memory_region_inspect(frame: &mut dyn SyscallFrame) {
    let result = (|| -> Result<(u64, u64), SyscallError> {
        let id = parse_handle_id(frame.arg(0))?;
        let region = lookup_memory(id, Rights::READ)?;
        let size = region.size_bytes().get() as u64;
        let base_pa = region.physical_base().map_or(0, |pa| pa.as_usize() as u64);
        let secondary = base_pa
            | (region.profile().raw() << 5)
            | (u64::from(region.kind_tag()) << 3)
            | u64::from(region.access_mask().bits());
        Ok((size, secondary))
    })();

    match result {
        Ok((size, secondary)) => {
            frame.set_secondary_return(secondary);
            frame.set_return(encode_return(Ok(size)));
        }
        Err(e) => frame.set_return(e.into()),
    }
}

fn allocate_err_to_syscall(err: AllocateError) -> SyscallError {
    match err {
        AllocateError::UnalignedSize => SyscallError::InvalidArgument,
        AllocateError::NotEnoughSpace => SyscallError::OutOfMemory,
        AllocateError::OutOfSlots => SyscallError::OutOfMappings,
        AllocateError::Occupied => SyscallError::NotFound,
    }
}

fn region_create_err_to_syscall(err: &RegionCreateError) -> SyscallError {
    match err {
        RegionCreateError::OutOfMemory => SyscallError::OutOfMemory,
    }
}

fn slice_err_to_syscall(err: &RegionSliceError) -> SyscallError {
    match err {
        RegionSliceError::OutOfBounds
        | RegionSliceError::MisalignedOffset
        | RegionSliceError::CacheableSource => SyscallError::InvalidArgument,
        RegionSliceError::AccessEscalation => SyscallError::AccessDenied,
    }
}

fn region_err_to_syscall(err: RangeError) -> SyscallError {
    match err {
        RangeError::NotFound => SyscallError::NotFound,
        RangeError::OutOfSlots => SyscallError::OutOfMappings,
    }
}

fn unmap_err_to_syscall(err: UnmapRangeError) -> SyscallError {
    match err {
        UnmapRangeError::Range(err) => region_err_to_syscall(err),
        UnmapRangeError::SplitsBlockMapping => SyscallError::InvalidArgument,
    }
}

fn remap_err_to_syscall(err: &MemoryRemappingError) -> SyscallError {
    match err {
        MemoryRemappingError::NotMapped => SyscallError::NotFound,
        MemoryRemappingError::UnsupportedBlockMapping => SyscallError::InvalidArgument,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_flags_unknown_maps_to_invalid_argument() {
        assert_eq!(parse_flags(3), Err(SyscallError::InvalidArgument));
        assert_eq!(parse_flags(u64::MAX), Err(SyscallError::InvalidArgument));
    }

    #[test]
    fn guard_page_bit_is_accepted_only_by_allocate() {
        let guarded = UserMemFlags::ReadWrite.raw() | MEMORY_ALLOCATE_GUARD_PAGE;
        assert_eq!(
            parse_allocate_flags(guarded, 0),
            Ok((UserMemFlags::ReadWrite, Placement::Free { guard_pages: 1 }))
        );
        assert_eq!(
            parse_allocate_flags(UserMemFlags::ReadOnly.raw(), 0),
            Ok((UserMemFlags::ReadOnly, Placement::Free { guard_pages: 0 }))
        );
        assert_eq!(
            parse_allocate_flags(MEMORY_ALLOCATE_GUARD_PAGE | RemapFlags::NoAccess.raw(), 0),
            Err(SyscallError::InvalidArgument)
        );
        assert_eq!(
            parse_map_flags(guarded, 0),
            Err(SyscallError::InvalidArgument)
        );
        assert_eq!(
            parse_map_flags(UserMemFlags::ReadOnly.raw(), 0),
            Ok((UserMemFlags::ReadOnly, Placement::Free { guard_pages: 0 }))
        );
        assert_eq!(parse_flags(guarded), Err(SyscallError::InvalidArgument));
    }

    #[test]
    fn map_at_bit_is_accepted_only_by_map_and_allocate() {
        let va = PageAlignedVirtualAddress::from_usize(4 * PAGE_SIZE.get()).unwrap();
        let at = UserMemFlags::ReadOnly.raw() | MEMORY_MAP_AT;
        let expected = Ok((UserMemFlags::ReadOnly, Placement::InReserve(va)));
        assert_eq!(parse_map_flags(at, va.as_usize() as u64), expected);
        assert_eq!(parse_allocate_flags(at, va.as_usize() as u64), expected);
        assert_eq!(
            parse_allocate_flags(at | MEMORY_ALLOCATE_GUARD_PAGE, va.as_usize() as u64),
            Err(SyscallError::InvalidArgument)
        );
        assert_eq!(
            parse_map_flags(at, va.as_usize() as u64 + 1),
            Err(SyscallError::InvalidArgument)
        );
        assert_eq!(parse_flags(at), Err(SyscallError::InvalidArgument));
        let replace = at | MEMORY_MAP_REPLACE;
        assert_eq!(
            parse_allocate_flags(replace, va.as_usize() as u64),
            Ok((UserMemFlags::ReadOnly, Placement::Replace(va)))
        );
        assert_eq!(
            parse_map_flags(replace & !MEMORY_MAP_AT, va.as_usize() as u64),
            Err(SyscallError::InvalidArgument)
        );
        assert_eq!(
            parse_allocate_flags(replace | MEMORY_ALLOCATE_GUARD_PAGE, va.as_usize() as u64),
            Err(SyscallError::InvalidArgument)
        );
        assert_eq!(parse_flags(replace), Err(SyscallError::InvalidArgument));
        assert_eq!(
            RemapFlags::from_raw(at).ok(),
            None,
            "MemoryRemap rejects MEMORY_MAP_AT"
        );
    }

    #[test]
    fn region_flags_accept_only_the_bit_of_each_call() {
        assert_eq!(parse_contiguous(0), Ok(false));
        assert_eq!(parse_contiguous(MEMORY_REGION_CONTIGUOUS), Ok(true));
        assert_eq!(
            parse_contiguous(MEMORY_REGION_WRITE_COMBINING),
            Err(SyscallError::InvalidArgument)
        );
        assert_eq!(
            parse_contiguous(MEMORY_REGION_CONTIGUOUS | MEMORY_ALLOCATE_GUARD_PAGE),
            Err(SyscallError::InvalidArgument)
        );

        assert_eq!(parse_slice_profile(0), Ok(SliceProfile::Inherited));
        assert_eq!(
            parse_slice_profile(MEMORY_REGION_WRITE_COMBINING),
            Ok(SliceProfile::WriteCombining)
        );
        assert_eq!(
            parse_slice_profile(MEMORY_REGION_CONTIGUOUS),
            Err(SyscallError::InvalidArgument)
        );
    }

    #[test]
    fn allocate_err_mapping() {
        assert_eq!(
            allocate_err_to_syscall(AllocateError::UnalignedSize),
            SyscallError::InvalidArgument
        );
        assert_eq!(
            allocate_err_to_syscall(AllocateError::NotEnoughSpace),
            SyscallError::OutOfMemory
        );
        assert_eq!(
            allocate_err_to_syscall(AllocateError::OutOfSlots),
            SyscallError::OutOfMappings
        );
        assert_eq!(
            allocate_err_to_syscall(AllocateError::Occupied),
            SyscallError::NotFound
        );
    }

    #[test]
    fn region_err_mapping() {
        assert_eq!(
            region_err_to_syscall(RangeError::NotFound),
            SyscallError::NotFound
        );
        assert_eq!(
            region_err_to_syscall(RangeError::OutOfSlots),
            SyscallError::OutOfMappings
        );
    }

    #[test]
    fn parse_size_zero_is_invalid() {
        assert_eq!(parse_size(0), Err(SyscallError::InvalidArgument));
    }

    #[test]
    fn parse_size_nonzero_passes() {
        assert_eq!(parse_size(4096).map(NonZeroUsize::get), Ok(4096));
    }

    #[test]
    fn remap_err_mapping() {
        assert_eq!(
            remap_err_to_syscall(&MemoryRemappingError::NotMapped),
            SyscallError::NotFound
        );
        assert_eq!(
            remap_err_to_syscall(&MemoryRemappingError::UnsupportedBlockMapping),
            SyscallError::InvalidArgument
        );
    }

    #[test]
    fn region_create_err_mapping() {
        assert_eq!(
            region_create_err_to_syscall(&RegionCreateError::OutOfMemory),
            SyscallError::OutOfMemory
        );
    }

    #[test]
    fn slice_err_mapping() {
        assert_eq!(
            slice_err_to_syscall(&RegionSliceError::OutOfBounds),
            SyscallError::InvalidArgument
        );
        assert_eq!(
            slice_err_to_syscall(&RegionSliceError::MisalignedOffset),
            SyscallError::InvalidArgument
        );
        assert_eq!(
            slice_err_to_syscall(&RegionSliceError::AccessEscalation),
            SyscallError::AccessDenied
        );
        assert_eq!(
            slice_err_to_syscall(&RegionSliceError::CacheableSource),
            SyscallError::InvalidArgument
        );
    }

    #[test]
    fn parse_access_mask_zero_is_invalid() {
        assert_eq!(parse_access_mask(0), Err(SyscallError::InvalidArgument));
    }

    #[test]
    fn parse_access_mask_truncates_high_bits() {
        let mask = parse_access_mask(0xFF).expect("non-zero low bits");
        assert_eq!(mask.bits(), AccessMask::RWX.bits());
    }

    #[test]
    fn parse_access_mask_recognizes_canonical_combinations() {
        assert_eq!(
            parse_access_mask(u64::from(AccessMask::R.bits())).map(AccessMask::bits),
            Ok(AccessMask::R.bits())
        );
        assert_eq!(
            parse_access_mask(u64::from(AccessMask::RW.bits())).map(AccessMask::bits),
            Ok(AccessMask::RW.bits())
        );
        assert_eq!(
            parse_access_mask(u64::from(AccessMask::RX.bits())).map(AccessMask::bits),
            Ok(AccessMask::RX.bits())
        );
    }

    mod revoke {
        use alloc::sync::Weak;

        use capability::{
            Capability, CapabilityTarget, DrainedHandles, HandleTable, RevocationHook,
        };
        use kbase::MutexCell;
        use memory::{
            MemFlags, MemoryRegion,
            physical_address::PageAlignedAddress,
            testing::{PageMapper, UnmapCall},
            user_vm_allocator::UserVmAllocator,
        };

        use super::*;

        const ARENA: usize = 0x4000_0000;

        fn region() -> Arc<MemoryRegion> {
            Arc::new(MemoryRegion::create_physical_device(
                MemoryRange::new(
                    PageAlignedAddress::from_usize(0x8000_0000).unwrap(),
                    PAGE_SIZE,
                )
                .unwrap(),
                AccessMask::RW,
            ))
        }

        fn recipient_with_mapping() -> (
            UserVmContext,
            Arc<PageMapper>,
            MemoryRange<PageAlignedVirtualAddress>,
        ) {
            let mapper = Arc::new(PageMapper::new());
            let region = region();
            let arena = PageAlignedVirtualAddress::from_usize(ARENA)
                .zip(NonZeroUsize::new(16 * PAGE_SIZE.get()))
                .and_then(|(start, size)| MemoryRange::new(start, size))
                .unwrap();
            let mut alloc = UserVmAllocator::new(arena);
            let allocated = alloc
                .allocate(
                    PAGE_SIZE,
                    UserVmEntry::mapping(MappingTag {
                        backing: Some(MappingBacking {
                            region: region.clone(),
                            revocation: None,
                        }),
                        grant: AccessMask::RW,
                    }),
                )
                .unwrap();
            let range = allocated.range();
            region
                .install(mapper.as_ref(), range.start(), MemFlags::user_rw())
                .unwrap();
            let ctx = UserVmContext::new(mapper.clone(), Arc::new(MutexCell::new(alloc)));
            (ctx, mapper, range)
        }

        fn attach_mapping(vm: &UserVmContext, mapping: &Arc<MemoryMapping>) {
            vm.allocator().with_lock(|allocator| {
                let tag = allocator
                    .tag_mut(mapping.range)
                    .unwrap()
                    .as_mapping_mut()
                    .unwrap();
                tag.backing.as_mut().unwrap().revocation = Some(mapping.clone());
            });
        }

        #[test]
        fn delayed_revocation_preserves_a_reused_mapping() {
            let (vm, mapper, base) = recipient_with_mapping();
            let old = Arc::new(MemoryMapping {
                user_vm: vm.downgrade(),
                range: base,
            });
            attach_mapping(&vm, &old);
            vm.unmap_range(base, |_| true);
            let replacement = region();
            let reused = vm
                .allocator()
                .with_lock(|allocator| {
                    allocator.allocate(
                        PAGE_SIZE,
                        UserVmEntry::mapping(MappingTag {
                            backing: Some(MappingBacking {
                                region: replacement.clone(),
                                revocation: None,
                            }),
                            grant: AccessMask::RW,
                        }),
                    )
                })
                .unwrap()
                .range();
            assert_eq!(reused, base);
            replacement
                .install(mapper.as_ref(), reused.start(), MemFlags::user_rw())
                .unwrap();
            let current = Arc::new(MemoryMapping {
                user_vm: vm.downgrade(),
                range: reused,
            });
            attach_mapping(&vm, &current);
            old.revoke();
            assert_eq!(mapper.unmaps().len(), 1);
            vm.allocator().with_lock(|allocator| {
                assert!(
                    allocator
                        .lookup(reused)
                        .unwrap()
                        .tag()
                        .as_mapping()
                        .unwrap()
                        .backing
                        .is_some()
                );
            });
            current.revoke();
            assert_eq!(mapper.unmaps().len(), 2);
        }

        #[test]
        fn closing_grantor_cap_unmaps_recipient_mapping() {
            let (recipient_vm, mapper, base) = recipient_with_mapping();

            let mapping = Arc::new(MemoryMapping {
                user_vm: recipient_vm.downgrade(),
                range: base,
            });
            attach_mapping(&recipient_vm, &mapping);
            let hook: Arc<dyn RevocationHook> = mapping.clone();
            let weak: Weak<dyn RevocationHook> = Arc::downgrade(&hook);

            let mut grantor = HandleTable::new();
            let mut recipient_tbl = HandleTable::new();
            let rights = Rights::DUPLICATE | Rights::READ | Rights::TRANSFER;
            let root = grantor
                .insert(Capability::new(CapabilityTarget::Memory(region()), rights))
                .unwrap();
            let derived = grantor.duplicate(root, rights, 0).unwrap();
            let res = recipient_tbl.reserve_slot().unwrap();
            let mut drained = DrainedHandles::empty();
            grantor
                .try_drain_for_transfer(&[derived], Rights::TRANSFER, &mut drained)
                .unwrap();
            let moved = drained.take_handles().into_iter().next().unwrap();
            let recv_id = recipient_tbl.commit_reserved(res, moved, &mut drained);
            drained.release();
            recipient_tbl
                .register_revocation_hook(recv_id, weak)
                .unwrap();

            assert!(mapper.unmaps().is_empty());

            grantor.remove(root).unwrap().release();

            assert_eq!(
                mapper.unmaps(),
                [UnmapCall {
                    va: base.start().as_usize(),
                    size: PAGE_SIZE.get()
                }]
            );
        }

        #[test]
        fn dropped_keepalive_makes_revocation_noop() {
            let (recipient_vm, mapper, base) = recipient_with_mapping();
            let mapping = Arc::new(MemoryMapping {
                user_vm: recipient_vm.downgrade(),
                range: base,
            });
            let hook: Arc<dyn RevocationHook> = mapping.clone();
            let weak: Weak<dyn RevocationHook> = Arc::downgrade(&hook);

            let mut table = HandleTable::new();
            let rights = Rights::DUPLICATE | Rights::READ;
            let id = table
                .insert(Capability::new(CapabilityTarget::Memory(region()), rights))
                .unwrap();
            table.register_revocation_hook(id, weak).unwrap();

            drop(hook);
            drop(mapping);

            table.remove(id).unwrap().release();
            assert!(mapper.unmaps().is_empty());
        }

        #[test]
        fn keepalive_weak_does_not_retain_address_space() {
            let (recipient_vm, _mapper, base) = recipient_with_mapping();
            let alloc_weak = Arc::downgrade(recipient_vm.allocator());
            let mapping = Arc::new(MemoryMapping {
                user_vm: recipient_vm.downgrade(),
                range: base,
            });

            drop(recipient_vm);
            assert!(
                alloc_weak.upgrade().is_none(),
                "AS must not leak through mapping keep-alive"
            );

            let hook: Arc<dyn RevocationHook> = mapping;
            hook.revoke();
        }
    }
}
