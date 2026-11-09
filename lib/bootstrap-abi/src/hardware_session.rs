//! Контракт [`hardware`] держателя устройств машины с ядром.

use syscall::kind;

/// Код отказа `acquire_device_memory`: диапазон пустой, не выровнен на страницу либо его
/// конец выходит за разрядность физического адреса машины.
pub const DEVICE_RANGE_INVALID: u32 = 2;

/// Код отказа `acquire_device_memory`: диапазон затрагивает RAM вне регионов `no-map` либо
/// страницы устройств, которыми владеет ядро.
pub const DEVICE_RANGE_CLOSED: u32 = 3;

ipc::wire_value! {
    /// Boot FDT: регион поверх страниц с блобом и его начало внутри региона.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct BootFdt<M = ipc::wire::Cap<kind::MemoryRegion>> {
        /// Read-only регион, целиком покрывающий блоб.
        pub region: M,
        /// Смещение первого байта блоба от начала региона.
        pub offset: u32,
    }
}

ipc::protocol! {
    /// Канал держателя устройств машины к ядру.
    pub mod hardware {
        name = "Hardware";

        /// Выдаёт копию корневого `IrqControl` в таблицу вызывателя (оригинал
        /// остаётся у ядра). `Err` - ненулевой код ошибки выдачи.
        call fn acquire_irq_control() -> own Result<ipc::wire::Cap<kind::IrqControl>, u32>;

        /// Выдаёт вызывателю read-only capability на регион поверх байт boot FDT (DTB)
        /// вместе со смещением блоба внутри региона.
        call fn acquire_boot_fdt() -> own Result<BootFdt, u32>;

        /// Выдаёт регион профиля `Device` над физическим диапазоном `base..base + size`.
        /// Выданные диапазоны ядро не учитывает: повторный запрос получает новый регион.
        /// `Err` - [`DEVICE_RANGE_INVALID`], [`DEVICE_RANGE_CLOSED`] либо отказ выдачи.
        call fn acquire_device_memory(base: u64, size: u64) -> own Result<ipc::wire::Cap<kind::MemoryRegion>, u32>;
    }
}

#[cfg(test)]
mod tests {
    use std::thread;

    use ipc::{IntoWireValue, wire::Cap};
    use ipc_test::{MockHandle, MockResources};
    use syscall::{ObjectKind, kind};

    use super::{BootFdt, DEVICE_RANGE_CLOSED, hardware};

    fn cap<K: ObjectKind>(raw: u32) -> MockHandle<K> {
        MockHandle::new(raw)
    }

    struct Sink;

    impl hardware::Service<MockResources> for Sink {
        fn acquire_irq_control(
            &self,
            _frame: &MockResources,
        ) -> impl IntoWireValue<MockResources, Read = Result<Cap<kind::IrqControl>, u32>> {
            Ok::<_, u32>(cap::<kind::IrqControl>(0x77))
        }

        fn acquire_boot_fdt(
            &self,
            _frame: &MockResources,
        ) -> impl IntoWireValue<MockResources, Read = Result<BootFdt, u32>> {
            Ok::<_, u32>(BootFdt {
                region: cap::<kind::MemoryRegion>(0x99),
                offset: 0x600,
            })
        }

        fn acquire_device_memory(
            &self,
            _frame: &MockResources,
            base: u64,
            size: u64,
        ) -> impl IntoWireValue<MockResources, Read = Result<Cap<kind::MemoryRegion>, u32>>
        {
            if (base, size) != (0xa00_0000, 0x1000) {
                return Err(DEVICE_RANGE_CLOSED);
            }
            Ok(cap::<kind::MemoryRegion>(0x91))
        }
    }

    #[test]
    fn device_acquisitions_answer_with_their_capability_or_refusal() {
        let (client_end, server_end) = ipc_test::pair();
        let client = hardware::Client::new(client_end);
        thread::scope(|scope| {
            scope.spawn(|| {
                let sink = Sink;
                for _ in 0..4 {
                    server_end
                        .serve(|frame| hardware::dispatch(&sink, frame))
                        .expect("dispatch ok");
                }
            });
            assert_eq!(client.acquire_irq_control().wait(), Ok(cap(0x77)));
            assert_eq!(
                client.acquire_boot_fdt().wait(),
                Ok(BootFdt {
                    region: cap(0x99),
                    offset: 0x600,
                })
            );
            assert_eq!(
                client.acquire_device_memory(0xa00_0000, 0x1000).wait(),
                Ok(cap(0x91))
            );
            assert_eq!(
                client.acquire_device_memory(0x4000_0000, 0x1000).wait(),
                Err(ipc::CallError::Remote(DEVICE_RANGE_CLOSED))
            );
        });
    }
}
