use io::MemoryRange;
use kernel_objects::MemoryRegion;
use syscall::kind;

ipc::wire_value! {
    /// Окно регистров устройства из региона и байтов окна в нём.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct MmioWindow<M = ipc::wire::Cap<kind::MemoryRegion>> {
        /// Регион, который целиком содержит окно.
        pub region: M,
        /// Байты окна из описания устройства. Они отсчитываются от начала региона.
        pub bytes: MemoryRange<u64>,
    }
}

impl<M: Into<MemoryRegion>> From<MmioWindow<M>> for kernel_objects::MmioWindow {
    fn from(window: MmioWindow<M>) -> Self {
        Self {
            region: window.region.into(),
            bytes: window.bytes,
        }
    }
}
