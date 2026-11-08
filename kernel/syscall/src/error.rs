//! Кодирование syscall-возврата и преобразования доменных ошибок ядра в
//! [`SyscallError`].

use capability::{IpcError, SpawnError};
use memory::memory_mapper::MemoryMappingError;
use syscall::SyscallError;

pub(super) fn map_ipc_error(e: IpcError) -> SyscallError {
    match e {
        IpcError::BadHandle => SyscallError::BadHandle,
        IpcError::WrongType => SyscallError::WrongType,
        IpcError::AccessDenied => SyscallError::AccessDenied,
        IpcError::ShouldWait => SyscallError::ShouldWait,
        IpcError::PeerClosed => SyscallError::PeerClosed,
        IpcError::SenderGone => SyscallError::SenderGone,
        IpcError::Timeout => SyscallError::Timeout,
        IpcError::BufferTooSmall => SyscallError::BufferTooSmall,
        IpcError::MessageTooBig => SyscallError::MessageTooBig,
        IpcError::OutOfHandles => SyscallError::OutOfHandles,
        IpcError::Canceled => SyscallError::Canceled,
        IpcError::Interrupted => SyscallError::Interrupted,
        IpcError::ResourceExhausted => SyscallError::ResourceExhausted,
        IpcError::Revoked => SyscallError::Revoked,
        IpcError::AlreadyBound => SyscallError::AlreadyBound,
    }
}

pub(super) fn map_spawn_error(e: SpawnError) -> SyscallError {
    match e {
        SpawnError::NoFreeProcessSlots
        | SpawnError::NoFreeThreadSlots
        | SpawnError::StackAllocationFailed
        | SpawnError::IpcBufferAllocationFailed
        | SpawnError::AddressSpaceCreationFailed => SyscallError::OutOfMemory,
        SpawnError::MappingTableFull => SyscallError::OutOfMappings,
        SpawnError::InvalidName | SpawnError::InvalidPriority | SpawnError::InvalidStackPages => {
            SyscallError::InvalidArgument
        }
        SpawnError::ImageNotLoaded | SpawnError::ProcessTerminated => SyscallError::WrongType,
    }
}

pub(super) fn map_mapping_error(e: &MemoryMappingError) -> SyscallError {
    match e {
        MemoryMappingError::OutOfMemory => SyscallError::OutOfMemory,
        MemoryMappingError::AlreadyMapped
        | MemoryMappingError::VirtualMappingError
        | MemoryMappingError::InitExceedsMapping => SyscallError::InvalidArgument,
    }
}

pub(super) fn encode_return(r: Result<u64, SyscallError>) -> i64 {
    match r {
        Ok(v) => i64::try_from(v).unwrap_or(i64::MAX),
        Err(e) => e.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn map_err_mapping() {
        assert_eq!(
            map_mapping_error(&MemoryMappingError::OutOfMemory),
            SyscallError::OutOfMemory
        );
        assert_eq!(
            map_mapping_error(&MemoryMappingError::AlreadyMapped),
            SyscallError::InvalidArgument
        );
        assert_eq!(
            map_mapping_error(&MemoryMappingError::VirtualMappingError),
            SyscallError::InvalidArgument
        );
        assert_eq!(
            map_mapping_error(&MemoryMappingError::InitExceedsMapping),
            SyscallError::InvalidArgument
        );
    }

    #[test]
    fn ipc_error_maps_to_syscall_error() {
        assert_eq!(map_ipc_error(IpcError::Canceled), SyscallError::Canceled);
        assert_eq!(
            map_ipc_error(IpcError::Interrupted),
            SyscallError::Interrupted
        );
        assert_eq!(map_ipc_error(IpcError::BadHandle), SyscallError::BadHandle);
        assert_eq!(map_ipc_error(IpcError::WrongType), SyscallError::WrongType);
        assert_eq!(
            map_ipc_error(IpcError::AccessDenied),
            SyscallError::AccessDenied
        );
        assert_eq!(
            map_ipc_error(IpcError::ShouldWait),
            SyscallError::ShouldWait
        );
        assert_eq!(
            map_ipc_error(IpcError::PeerClosed),
            SyscallError::PeerClosed
        );
        assert_eq!(
            map_ipc_error(IpcError::SenderGone),
            SyscallError::SenderGone
        );
        assert_eq!(map_ipc_error(IpcError::Timeout), SyscallError::Timeout);
        assert_eq!(
            map_ipc_error(IpcError::BufferTooSmall),
            SyscallError::BufferTooSmall
        );
        assert_eq!(
            map_ipc_error(IpcError::MessageTooBig),
            SyscallError::MessageTooBig
        );
        assert_eq!(
            map_ipc_error(IpcError::OutOfHandles),
            SyscallError::OutOfHandles
        );
        assert_eq!(
            map_ipc_error(IpcError::ResourceExhausted),
            SyscallError::ResourceExhausted
        );
        assert_eq!(map_ipc_error(IpcError::Revoked), SyscallError::Revoked);
    }

    #[test]
    fn spawn_error_maps_to_syscall_error() {
        // OOM-семейство.
        for e in [
            SpawnError::NoFreeProcessSlots,
            SpawnError::NoFreeThreadSlots,
            SpawnError::StackAllocationFailed,
            SpawnError::IpcBufferAllocationFailed,
            SpawnError::AddressSpaceCreationFailed,
        ] {
            assert_eq!(map_spawn_error(e), SyscallError::OutOfMemory, "{e:?}");
        }
        // Невалидные аргументы.
        for e in [
            SpawnError::InvalidName,
            SpawnError::InvalidPriority,
            SpawnError::InvalidStackPages,
        ] {
            assert_eq!(map_spawn_error(e), SyscallError::InvalidArgument, "{e:?}");
        }
        // Состояние объекта.
        for e in [SpawnError::ImageNotLoaded, SpawnError::ProcessTerminated] {
            assert_eq!(map_spawn_error(e), SyscallError::WrongType, "{e:?}");
        }
        assert_eq!(
            map_spawn_error(SpawnError::MappingTableFull),
            SyscallError::OutOfMappings
        );
    }

    #[test]
    fn encode_return_passes_through_success_value() {
        assert_eq!(encode_return(Ok(0)), 0);
        assert_eq!(encode_return(Ok(42)), 42);
    }

    #[test]
    fn encode_return_clamps_oversized_success_to_i64_max() {
        assert_eq!(encode_return(Ok(u64::MAX)), i64::MAX);
        assert_eq!(encode_return(Ok(i64::MAX as u64 + 1)), i64::MAX);
    }

    #[test]
    fn encode_return_encodes_error_as_negative() {
        assert_eq!(
            encode_return(Err(SyscallError::BadHandle)),
            SyscallError::BadHandle.as_return_value()
        );
    }
}
