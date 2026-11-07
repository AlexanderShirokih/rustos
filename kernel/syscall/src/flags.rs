use memory::{
    AccessMask, MemFlags, MemoryProfile,
    mem_flags::{Owners, UncachedPermission},
};
use syscall::{RemapFlags, Rights, UserMemFlags};

pub(super) fn rights_for_access(flags: UserMemFlags) -> Rights {
    match flags {
        UserMemFlags::ReadOnly => Rights::READ,
        UserMemFlags::ReadWrite => Rights::READ | Rights::WRITE,
        UserMemFlags::ReadExecute => Rights::READ | Rights::EXECUTE,
    }
}

pub(super) fn access_mask_for(flags: UserMemFlags) -> AccessMask {
    match flags {
        UserMemFlags::ReadOnly => AccessMask::R,
        UserMemFlags::ReadWrite => AccessMask::RW,
        UserMemFlags::ReadExecute => AccessMask::RX,
    }
}

pub(super) fn remap_allowed(grant: AccessMask, flags: RemapFlags) -> bool {
    match flags {
        RemapFlags::Access(flags) => grant.allows(access_mask_for(flags)),
        RemapFlags::NoAccess => true,
    }
}

pub(super) fn remap_mem_flags(profile: MemoryProfile, flags: RemapFlags) -> MemFlags {
    match (flags, profile) {
        (RemapFlags::Access(flags), profile) => mem_flags_for(profile, flags),
        (RemapFlags::NoAccess, MemoryProfile::Cached) => MemFlags::user_no_access(),
        (RemapFlags::NoAccess, MemoryProfile::WriteCombining) => {
            MemFlags::WriteCombining(Owners::kernel(UncachedPermission::default()))
        }
        (RemapFlags::NoAccess, MemoryProfile::Device) => {
            MemFlags::Device(Owners::kernel(UncachedPermission::default()))
        }
    }
}

pub(super) const fn to_mem_flags(flags: UserMemFlags) -> MemFlags {
    match flags {
        UserMemFlags::ReadWrite => MemFlags::user_rw(),
        UserMemFlags::ReadOnly => MemFlags::user_ro(),
        UserMemFlags::ReadExecute => MemFlags::user_rx(),
    }
}

pub(super) fn mem_flags_for(profile: MemoryProfile, flags: UserMemFlags) -> MemFlags {
    match profile {
        MemoryProfile::Cached => to_mem_flags(flags),
        MemoryProfile::WriteCombining => MemFlags::WriteCombining(uncached_owners(flags)),
        MemoryProfile::Device => MemFlags::Device(uncached_owners(flags)),
    }
}

fn uncached_owners(flags: UserMemFlags) -> Owners<UncachedPermission> {
    // Память вне кэша не исполняется, и `ReadExecute` сводится к read.
    let user = match flags {
        UserMemFlags::ReadWrite => UncachedPermission::writable(),
        UserMemFlags::ReadOnly | UserMemFlags::ReadExecute => UncachedPermission::readonly(),
    };

    Owners {
        kernel: UncachedPermission::default(),
        user,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, PartialEq, Eq)]
    struct UserRwx {
        read: bool,
        write: bool,
        exec: bool,
    }

    fn user_rwx(flags: MemFlags) -> UserRwx {
        use memory::mem_flags::{AccessMode, Executable};
        match flags {
            MemFlags::Cached(o) => UserRwx {
                read: matches!(o.user.access, AccessMode::Readonly | AccessMode::Writable),
                write: matches!(o.user.access, AccessMode::Writable),
                exec: matches!(o.user.executable, Executable::Allowed),
            },
            MemFlags::WriteCombining(_) | MemFlags::Device(_) => UserRwx {
                read: false,
                write: false,
                exec: false,
            },
        }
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
    fn map_to_matching_mem_flags() {
        assert_eq!(
            user_rwx(to_mem_flags(UserMemFlags::ReadWrite)),
            UserRwx {
                read: true,
                write: true,
                exec: false,
            }
        );
        assert_eq!(
            user_rwx(to_mem_flags(UserMemFlags::ReadOnly)),
            UserRwx {
                read: true,
                write: false,
                exec: false,
            }
        );
        assert_eq!(
            user_rwx(to_mem_flags(UserMemFlags::ReadExecute)),
            UserRwx {
                read: true,
                write: false,
                exec: true,
            }
        );
    }

    fn uncached_user_access(flags: MemFlags) -> memory::mem_flags::AccessMode {
        match flags {
            MemFlags::WriteCombining(o) | MemFlags::Device(o) => o.user.access,
            MemFlags::Cached(_) => panic!("uncached profile must map to uncached flags"),
        }
    }

    #[test]
    fn cached_region_keeps_cached_flags() {
        assert!(matches!(
            mem_flags_for(MemoryProfile::Cached, UserMemFlags::ReadWrite),
            MemFlags::Cached(_)
        ));
    }

    #[test]
    fn uncached_region_keeps_its_profile() {
        assert!(matches!(
            mem_flags_for(MemoryProfile::Device, UserMemFlags::ReadWrite),
            MemFlags::Device(_)
        ));
        assert!(matches!(
            mem_flags_for(MemoryProfile::WriteCombining, UserMemFlags::ReadWrite),
            MemFlags::WriteCombining(_)
        ));
    }

    #[test]
    fn uncached_region_maps_to_uncached_flags() {
        use memory::mem_flags::AccessMode;
        for profile in [MemoryProfile::Device, MemoryProfile::WriteCombining] {
            assert!(matches!(
                uncached_user_access(mem_flags_for(profile, UserMemFlags::ReadWrite)),
                AccessMode::Writable
            ));
            assert!(matches!(
                uncached_user_access(mem_flags_for(profile, UserMemFlags::ReadOnly)),
                AccessMode::Readonly
            ));
            // Execute вне кэша не представим и сводится к read.
            assert!(matches!(
                uncached_user_access(mem_flags_for(profile, UserMemFlags::ReadExecute)),
                AccessMode::Readonly
            ));
        }
    }

    #[test]
    fn no_access_remap_needs_no_grant() {
        assert!(remap_allowed(AccessMask::NONE, RemapFlags::NoAccess));
        assert!(!remap_allowed(
            AccessMask::RW,
            RemapFlags::Access(UserMemFlags::ReadExecute)
        ));
    }

    #[test]
    fn no_access_remap_keeps_profile_without_user_access() {
        use memory::mem_flags::AccessMode;
        assert_eq!(
            user_rwx(remap_mem_flags(MemoryProfile::Cached, RemapFlags::NoAccess)),
            UserRwx {
                read: false,
                write: false,
                exec: false,
            }
        );
        for profile in [MemoryProfile::Device, MemoryProfile::WriteCombining] {
            assert!(matches!(
                uncached_user_access(remap_mem_flags(profile, RemapFlags::NoAccess)),
                AccessMode::None
            ));
        }
    }
}
