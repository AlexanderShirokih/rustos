//! Обработчики memory-syscall.
//!
//! ABI флагов памяти: 0 = RW, 1 = RO, 2 = RX.

use alloc::sync::Arc;
use core::num::NonZeroUsize;

use capability::{Capability, IpcError, ResourceBudgetRefund, RevocationHook, Rights};
use kbase::LockCell;
use memory::{
    AccessMask, MappingBacking, MappingTag, MemFlags, MemoryRegion, PAGE_SIZE, RegionCreateError,
    RegionSliceError, SliceProfile, UserVmContext, WeakUserVmContext,
    memory_mapper::{MemoryMappingError, MemoryRemappingError},
    range_allocator::{AllocateError, RangeError},
    virtual_address::PageAlignedVirtualAddress,
};
use syscall::{
    MEMORY_ALLOCATE_GUARD_PAGE, MEMORY_REGION_CONTIGUOUS, MEMORY_REGION_WRITE_COMBINING,
    SyscallError, UserMemFlags,
};

use super::{
    bridge::{SyscallFrame, parse_handle_id},
    error::{encode_return, map_ipc_error},
    flags::{mem_flags_for, to_mem_flags},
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

struct MemoryMapping {
    user_vm: WeakUserVmContext,
    base: PageAlignedVirtualAddress,
    size: NonZeroUsize,
}

impl RevocationHook for MemoryMapping {
    fn revoke(&self) {
        // None -> AS уже разрушено (процесс завершился), срывать нечего.
        if let Some(user_vm) = self.user_vm.upgrade() {
            user_vm.revoke_range(self.base, self.size, |tag| {
                tag.backing
                    .as_ref()
                    .and_then(|backing| backing.revocation.as_ref())
                    .and_then(|hook| hook.downcast_ref::<Self>())
                    .is_some_and(|mapping| core::ptr::eq(mapping, self))
            });
        }
    }
}

fn parse_flags(raw: u64) -> Result<UserMemFlags, SyscallError> {
    UserMemFlags::from_raw(raw).map_err(|_| SyscallError::InvalidArgument)
}

fn parse_allocate_flags(raw: u64) -> Result<(UserMemFlags, usize), SyscallError> {
    let guard_pages = usize::from(raw & MEMORY_ALLOCATE_GUARD_PAGE != 0);
    let flags = parse_flags(raw & !MEMORY_ALLOCATE_GUARD_PAGE)?;
    Ok((flags, guard_pages))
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

fn parse_access_mask(raw: u64) -> Result<AccessMask, SyscallError> {
    // Значимы только младшие три бита ABI.
    let bits = (raw & 0b111) as u8;
    let mask = AccessMask::from_bits_truncate(bits);
    if mask.bits() == 0 {
        return Err(SyscallError::InvalidArgument);
    }
    Ok(mask)
}

fn rights_for_access(flags: UserMemFlags) -> Rights {
    match flags {
        UserMemFlags::ReadOnly => Rights::READ,
        UserMemFlags::ReadWrite => Rights::READ | Rights::WRITE,
        UserMemFlags::ReadExecute => Rights::READ | Rights::EXECUTE,
    }
}

fn access_mask_for(flags: UserMemFlags) -> AccessMask {
    match flags {
        UserMemFlags::ReadOnly => AccessMask::R,
        UserMemFlags::ReadWrite => AccessMask::RW,
        UserMemFlags::ReadExecute => AccessMask::RX,
    }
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
    let pages = NonZeroUsize::new(size.get() / PAGE_SIZE).ok_or(SyscallError::InvalidArgument)?;
    if pages.get() * PAGE_SIZE.get() != size.get() {
        return Err(SyscallError::InvalidArgument);
    }

    let table = capability::runtime()
        .current_handle_table()
        .ok_or(SyscallError::BadHandle)?;
    let resource = table
        .with_lock(|tbl| tbl.get_object::<capability::Resource>(resource_id, Rights::WRITE))
        .map_err(map_ipc_error)?;

    let user_vm = runtime().current_user_vm().ok_or(SyscallError::WrongType)?;
    let fa = runtime()
        .frame_allocator()
        .ok_or(SyscallError::OutOfMemory)?;
    let region = if contiguous {
        MemoryRegion::create_contiguous(fa, pages, access)
    } else {
        MemoryRegion::create_virtual(fa, pages, access)
    }
    .map_err(|e| region_create_err_to_syscall(&e))?;
    // Метерим после выделения. На нехватке бюджета регион дропается (фреймы
    // возвращаются в FA), и нет списания. Списать раньше нельзя - refund существует
    // только на регионе, а до его создания утёк бы при OOM фреймов.
    resource
        .try_consume(pages.get() as u64)
        .map_err(map_ipc_error)?;
    let region = region
        .zero(user_vm.mapper())
        .with_refund(ResourceBudgetRefund::new(&resource, pages.get() as u64));
    let region_arc = Arc::new(region);
    let handle = Capability::new_with_default_rights(region_arc);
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
) -> Result<u64, SyscallError> {
    let resource_id = parse_handle_id(resource_h)?;
    let size = parse_size(size_bytes)?;
    let (flags, guard_pages) = parse_allocate_flags(flags_raw)?;
    let mem_flags = to_mem_flags(flags);
    let access = access_mask_for(flags);

    let table = capability::runtime()
        .current_handle_table()
        .ok_or(SyscallError::BadHandle)?;
    let resource = table
        .with_lock(|tbl| tbl.get_object::<capability::Resource>(resource_id, Rights::WRITE))
        .map_err(map_ipc_error)?;

    let user_vm = runtime().current_user_vm().ok_or(SyscallError::WrongType)?;
    let fa = runtime()
        .frame_allocator()
        .ok_or(SyscallError::OutOfMemory)?;

    let pages_count =
        NonZeroUsize::new(size.get() / PAGE_SIZE).ok_or(SyscallError::InvalidArgument)?;
    if pages_count.get() * PAGE_SIZE.get() != size.get() {
        return Err(SyscallError::InvalidArgument);
    }

    // Заполненная таблица отвергает вызов до выделения кадров и списания бюджета, иначе
    // их нехватка скрыла бы `OutOfMappings`.
    user_vm
        .allocator()
        .with_lock(|alloc| alloc.ensure_free_slot())
        .map_err(allocate_err_to_syscall)?;
    let region = MemoryRegion::create_virtual(fa, pages_count, access)
        .map_err(|e| region_create_err_to_syscall(&e))?;
    // Метерим после выделения. На нехватке бюджета регион дропается (фреймы
    // возвращаются в FA), и нет списания.
    resource
        .try_consume(pages_count.get() as u64)
        .map_err(map_ipc_error)?;
    let region = Arc::new(
        region
            .zero(user_vm.mapper())
            .with_refund(ResourceBudgetRefund::new(
                &resource,
                pages_count.get() as u64,
            )),
    );

    // Fastpath без handle: caller владеет полным access_mask нового региона.
    let grant = region.access_mask();

    let allocated = user_vm
        .allocator()
        .with_lock(|alloc| {
            alloc.allocate_guarded(
                size,
                guard_pages,
                MappingTag {
                    flags: mem_flags,
                    backing: Some(MappingBacking {
                        region: region.clone(),
                        // Анонимный fastpath без публичной капы. Отзывать нечего,
                        // маппинг снимается только при memory_free/смерти AS.
                        revocation: None,
                    }),
                    grant,
                },
            )
        })
        .map_err(allocate_err_to_syscall)?;
    let base = allocated.base();

    if let Err(e) = region.install(user_vm.mapper(), base, mem_flags) {
        user_vm.allocator().with_lock(|alloc| {
            let released = alloc.free(base, size);
            debug_assert!(
                released.is_ok(),
                "rollback of just-allocated region must succeed"
            );
        });
        return Err(map_err_to_syscall(&e));
    }

    Ok(base.as_usize() as u64)
}

pub(crate) fn sys_memory_map(
    handle_raw: u64,
    size_bytes: u64,
    flags_raw: u64,
) -> Result<u64, SyscallError> {
    let id = parse_handle_id(handle_raw)?;
    let size = parse_size(size_bytes)?;
    let flags = parse_flags(flags_raw)?;
    let need = rights_for_access(flags);

    let (region, grant) = lookup_memory_grant(id, need)?;

    if !grant.allows(access_mask_for(flags)) {
        return Err(SyscallError::InvalidArgument);
    }
    if region.size_bytes() != size {
        return Err(SyscallError::InvalidArgument);
    }

    let mem_flags = mem_flags_for(region.profile(), flags);

    let user_vm = runtime().current_user_vm().ok_or(SyscallError::WrongType)?;

    let allocated = user_vm
        .allocator()
        .with_lock(|alloc| {
            alloc.allocate(
                size,
                MappingTag {
                    flags: mem_flags,
                    backing: Some(MappingBacking {
                        region: region.clone(),
                        // Заполняется ниже, когда известен base.
                        revocation: None,
                    }),
                    grant,
                },
            )
        })
        .map_err(allocate_err_to_syscall)?;
    let base = allocated.base();

    if let Err(e) = region.install(user_vm.mapper(), base, mem_flags) {
        user_vm.allocator().with_lock(|alloc| {
            let released = alloc.free(base, size);
            debug_assert!(
                released.is_ok(),
                "rollback of just-allocated region must succeed"
            );
        });
        return Err(map_err_to_syscall(&e));
    }

    // Привязываем отзыв. Маппинг действует ровно столько, сколько авторизовавшая
    // его капа. Если капа отозвана в гонке после lookup, регистрация падает -
    // тогда маппинг снимается и syscall возвращает ошибку (а не живой VA на
    // отозванную капу).
    register_mapping_revocation(&user_vm, base, size, id, mem_flags, grant, region)?;

    Ok(base.as_usize() as u64)
}

fn register_mapping_revocation(
    user_vm: &UserVmContext,
    base: PageAlignedVirtualAddress,
    size: NonZeroUsize,
    cap_id: capability::HandleId,
    flags: MemFlags,
    grant: AccessMask,
    region: Arc<MemoryRegion>,
) -> Result<(), SyscallError> {
    // Снимок AS получателя держится слабым. Сильную ссылку на сам
    // `MemoryMapping` хранит `MappingBacking::revocation`, и weak-ссылка разрывает
    // цикл `MappingTag -> MemoryMapping -> AS -> MappingTag`. Иначе AS не освобождается
    // после передачи капы, когда `HandleTable::Drop` процесса её уже не
    // отзывает.
    let mapping = Arc::new(MemoryMapping {
        user_vm: user_vm.downgrade(),
        base,
        size,
    });
    let hook: Arc<dyn RevocationHook> = mapping.clone();
    let weak = Arc::downgrade(&hook);
    let tag = MappingTag {
        flags,
        backing: Some(MappingBacking {
            region,
            revocation: Some(mapping as Arc<dyn core::any::Any + Send + Sync>),
        }),
        grant,
    };

    user_vm.allocator().with_lock(|alloc| {
        let result = alloc.set_tag(base, size, tag);
        debug_assert!(result.is_ok(), "range must exist right after install");
    });

    // Порядок локов: чужой UserVmContext (выше) уже отпущен, теперь HandleTable.
    let registered = capability::runtime()
        .current_handle_table()
        .map_or(Err(IpcError::BadHandle), |table| {
            table.with_lock(|tbl| tbl.register_revocation_hook(cap_id, weak))
        });

    // Отозванная в гонке до регистрации капа не оставляет за собой живой VA:
    // маппинг срывается здесь, и syscall возвращает ошибку.
    if registered.is_err() {
        user_vm.unmap_range(base, size);
        return Err(SyscallError::Revoked);
    }
    Ok(())
}

pub(crate) fn sys_memory_remap(
    va_raw: u64,
    size_bytes: u64,
    flags_raw: u64,
) -> Result<u64, SyscallError> {
    let size = parse_size(size_bytes)?;
    let va_usize = usize::try_from(va_raw).map_err(|_| SyscallError::InvalidArgument)?;
    let flags = parse_flags(flags_raw)?;
    let base =
        PageAlignedVirtualAddress::from_usize(va_usize).ok_or(SyscallError::InvalidArgument)?;

    let user_vm = runtime().current_user_vm().ok_or(SyscallError::WrongType)?;

    user_vm.allocator().with_lock(|allocator| {
        let mut tag = allocator
            .lookup(base, size)
            .map_err(region_err_to_syscall)?
            .tag()
            .clone();
        let region = &tag.backing.as_ref().ok_or(SyscallError::Revoked)?.region;
        if !tag.grant.allows(access_mask_for(flags)) {
            return Err(SyscallError::InvalidArgument);
        }

        let mem_flags = mem_flags_for(region.profile(), flags);
        user_vm
            .mapper()
            .remap(base, size.get(), mem_flags)
            .map_err(|error| remap_err_to_syscall(&error))?;
        tag.flags = mem_flags;
        allocator
            .set_tag(base, size, tag)
            .map_err(region_err_to_syscall)?;
        Ok(0)
    })
}

pub(crate) fn sys_memory_free(va_raw: u64, size_bytes: u64) -> Result<u64, SyscallError> {
    let size = parse_size(size_bytes)?;
    let va_usize = usize::try_from(va_raw).map_err(|_| SyscallError::InvalidArgument)?;
    let base =
        PageAlignedVirtualAddress::from_usize(va_usize).ok_or(SyscallError::InvalidArgument)?;

    let user_vm = runtime().current_user_vm().ok_or(SyscallError::WrongType)?;

    // Явная валидация: free на не-выделенный диапазон обязан вернуть NotFound
    // (в отличие от идемпотентного отзыва, который такой случай глотает).
    user_vm
        .allocator()
        .with_lock(|alloc| alloc.lookup(base, size).map(|_| ()))
        .map_err(region_err_to_syscall)?;

    user_vm.unmap_range(base, size);

    Ok(0)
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
    }
}

fn map_err_to_syscall(err: &MemoryMappingError) -> SyscallError {
    match err {
        MemoryMappingError::OutOfMemory => SyscallError::OutOfMemory,
        MemoryMappingError::AlreadyMapped
        | MemoryMappingError::VirtualMappingError
        | MemoryMappingError::InitExceedsMapping => SyscallError::InvalidArgument,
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
        RangeError::UnalignedSize => SyscallError::InvalidArgument,
    }
}

fn remap_err_to_syscall(err: &MemoryRemappingError) -> SyscallError {
    match err {
        MemoryRemappingError::NotMapped => SyscallError::NotFound,
        MemoryRemappingError::MisalignedRange | MemoryRemappingError::UnsupportedBlockMapping => {
            SyscallError::InvalidArgument
        }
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
            parse_allocate_flags(guarded),
            Ok((UserMemFlags::ReadWrite, 1))
        );
        assert_eq!(
            parse_allocate_flags(UserMemFlags::ReadOnly.raw()),
            Ok((UserMemFlags::ReadOnly, 0))
        );
        assert_eq!(
            parse_allocate_flags(MEMORY_ALLOCATE_GUARD_PAGE | 3),
            Err(SyscallError::InvalidArgument)
        );
        assert_eq!(parse_flags(guarded), Err(SyscallError::InvalidArgument));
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
    }

    #[test]
    fn region_err_mapping() {
        assert_eq!(
            region_err_to_syscall(RangeError::NotFound),
            SyscallError::NotFound
        );
        assert_eq!(
            region_err_to_syscall(RangeError::UnalignedSize),
            SyscallError::InvalidArgument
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
    fn map_err_mapping() {
        assert_eq!(
            map_err_to_syscall(&MemoryMappingError::OutOfMemory),
            SyscallError::OutOfMemory
        );
        assert_eq!(
            map_err_to_syscall(&MemoryMappingError::AlreadyMapped),
            SyscallError::InvalidArgument
        );
        assert_eq!(
            map_err_to_syscall(&MemoryMappingError::VirtualMappingError),
            SyscallError::InvalidArgument
        );
        assert_eq!(
            map_err_to_syscall(&MemoryMappingError::InitExceedsMapping),
            SyscallError::InvalidArgument
        );
    }

    #[test]
    fn remap_err_mapping() {
        assert_eq!(
            remap_err_to_syscall(&MemoryRemappingError::NotMapped),
            SyscallError::NotFound
        );
        assert_eq!(
            remap_err_to_syscall(&MemoryRemappingError::MisalignedRange),
            SyscallError::InvalidArgument
        );
        assert_eq!(
            remap_err_to_syscall(&MemoryRemappingError::UnsupportedBlockMapping),
            SyscallError::InvalidArgument
        );
    }

    #[test]
    fn rights_for_access_combinations() {
        assert_eq!(rights_for_access(UserMemFlags::ReadOnly), Rights::READ);
        assert_eq!(
            rights_for_access(UserMemFlags::ReadWrite),
            Rights::READ | Rights::WRITE
        );
        assert_eq!(
            rights_for_access(UserMemFlags::ReadExecute),
            Rights::READ | Rights::EXECUTE
        );
    }

    #[test]
    fn access_mask_for_combinations() {
        assert_eq!(
            access_mask_for(UserMemFlags::ReadOnly).bits(),
            AccessMask::R.bits()
        );
        assert_eq!(
            access_mask_for(UserMemFlags::ReadWrite).bits(),
            AccessMask::RW.bits()
        );
        assert_eq!(
            access_mask_for(UserMemFlags::ReadExecute).bits(),
            AccessMask::RX.bits()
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
            virtual_address::VirtualAddress,
        };

        use super::*;

        const ARENA: usize = 0x4000_0000;

        fn region() -> Arc<MemoryRegion> {
            Arc::new(MemoryRegion::create_physical_device(
                PageAlignedAddress::from_usize(0x8000_0000).unwrap(),
                PAGE_SIZE,
                AccessMask::RW,
            ))
        }

        fn recipient_with_mapping() -> (UserVmContext, Arc<PageMapper>, PageAlignedVirtualAddress) {
            let mapper = Arc::new(PageMapper::new());
            let region = region();
            let mut alloc = UserVmAllocator::new(
                PageAlignedVirtualAddress::from_usize(ARENA).unwrap(),
                VirtualAddress::new(ARENA + 16 * PAGE_SIZE.get()),
            );
            let allocated = alloc
                .allocate(
                    PAGE_SIZE,
                    MappingTag {
                        flags: MemFlags::user_rw(),
                        backing: Some(MappingBacking {
                            region: region.clone(),
                            revocation: None,
                        }),
                        grant: AccessMask::RW,
                    },
                )
                .unwrap();
            let base = allocated.base();
            region
                .install(mapper.as_ref(), base, MemFlags::user_rw())
                .unwrap();
            let ctx = UserVmContext::new(mapper.clone(), Arc::new(MutexCell::new(alloc)));
            (ctx, mapper, base)
        }

        fn attach_mapping(vm: &UserVmContext, mapping: &Arc<MemoryMapping>) {
            vm.allocator().with_lock(|allocator| {
                let mut tag = allocator
                    .lookup(mapping.base, mapping.size)
                    .unwrap()
                    .tag()
                    .clone();
                tag.backing.as_mut().unwrap().revocation = Some(mapping.clone());
                allocator.set_tag(mapping.base, mapping.size, tag).unwrap();
            });
        }

        #[test]
        fn delayed_revocation_preserves_a_reused_mapping() {
            let (vm, mapper, base) = recipient_with_mapping();
            let old = Arc::new(MemoryMapping {
                user_vm: vm.downgrade(),
                base,
                size: PAGE_SIZE,
            });
            attach_mapping(&vm, &old);
            vm.unmap_range(base, PAGE_SIZE);
            let replacement = region();
            let reused = vm
                .allocator()
                .with_lock(|allocator| {
                    allocator.allocate(
                        PAGE_SIZE,
                        MappingTag {
                            flags: MemFlags::user_rw(),
                            backing: Some(MappingBacking {
                                region: replacement.clone(),
                                revocation: None,
                            }),
                            grant: AccessMask::RW,
                        },
                    )
                })
                .unwrap()
                .base();
            assert_eq!(reused, base);
            replacement
                .install(mapper.as_ref(), reused, MemFlags::user_rw())
                .unwrap();
            let current = Arc::new(MemoryMapping {
                user_vm: vm.downgrade(),
                base: reused,
                size: PAGE_SIZE,
            });
            attach_mapping(&vm, &current);
            old.revoke();
            assert_eq!(mapper.unmaps().len(), 1);
            vm.allocator().with_lock(|allocator| {
                assert!(
                    allocator
                        .lookup(reused, PAGE_SIZE)
                        .unwrap()
                        .tag()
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
                base,
                size: PAGE_SIZE,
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
                    va: base.as_usize(),
                    size: PAGE_SIZE.get()
                }]
            );
        }

        #[test]
        fn dropped_keepalive_makes_revocation_noop() {
            let (recipient_vm, mapper, base) = recipient_with_mapping();
            let mapping = Arc::new(MemoryMapping {
                user_vm: recipient_vm.downgrade(),
                base,
                size: PAGE_SIZE,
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
                base,
                size: PAGE_SIZE,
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
