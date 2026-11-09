//! Контракт [`hardware`] держателя устройств машины с ядром.

use io::MemoryRange;
use syscall::kind;

/// Код отказа `acquire_device_memory` для диапазона, не выровненного на страницу или с концом за
/// разрядностью физического адреса машины.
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

        /// Выдаёт регион профиля `Device` над физическим диапазоном `window`.
        /// Выданные диапазоны ядро не учитывает: повторный запрос получает новый регион.
        /// `Err` - [`DEVICE_RANGE_INVALID`], [`DEVICE_RANGE_CLOSED`] либо отказ выдачи.
        call fn acquire_device_memory(window: MemoryRange<u64>) -> own Result<ipc::wire::Cap<kind::MemoryRegion>, u32>;
    }
}

#[cfg(test)]
mod tests {
    use core::{cell::Cell, num::NonZeroU64};
    use std::thread;

    use ipc::{
        Channel, IntoWireValue, Timeout,
        wire::{Cap, Header, IpcError, MessageBuf},
    };
    use ipc_test::{MockHandle, MockResources};
    use syscall::{ObjectKind, kind};

    use super::{BootFdt, DEVICE_RANGE_CLOSED, MemoryRange, hardware};

    fn cap<K: ObjectKind>(raw: u32) -> MockHandle<K> {
        MockHandle::new(raw)
    }

    fn page(start: u64) -> MemoryRange<u64> {
        MemoryRange::new(start, NonZeroU64::new(0x1000).unwrap()).unwrap()
    }

    #[derive(Default)]
    struct Sink {
        device_requests: Cell<usize>,
    }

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
            window: MemoryRange<u64>,
        ) -> impl IntoWireValue<MockResources, Read = Result<Cap<kind::MemoryRegion>, u32>>
        {
            self.device_requests.set(self.device_requests.get() + 1);
            if window != page(0xa00_0000) {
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
                let sink = Sink::default();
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
                client.acquire_device_memory(page(0xa00_0000)).wait(),
                Ok(cap(0x91))
            );
            assert_eq!(
                client.acquire_device_memory(page(0x4000_0000)).wait(),
                Err(ipc::CallError::Remote(DEVICE_RANGE_CLOSED))
            );
        });
    }

    #[test]
    fn an_empty_device_range_reaches_no_handler() {
        let (channel, listener) = ipc_test::pair();
        let sink = Sink::default();

        let dispatched = thread::scope(|scope| {
            scope.spawn(move || {
                let mut frame = device_memory_request(0xa00_0000, 0);
                channel.call(frame.outgoing(), Timeout::INFINITE).map(drop)
            });
            listener.serve(|frame| hardware::dispatch(&sink, frame))
        });

        assert_eq!(dispatched, Err(IpcError::InvalidValue));
        assert_eq!(sink.device_requests.get(), 0);
    }

    fn device_memory_request(start: u64, size: u64) -> MessageBuf<MockResources> {
        let mut window: MessageBuf = MessageBuf::new();
        window.write_field(1, &start.to_le_bytes()).expect("start");
        window.write_field(2, &size.to_le_bytes()).expect("size");
        window.finish().expect("window");

        let mut frame = MessageBuf::new();
        frame
            .write_header(&Header::new(hardware::acquire_device_memory::ORDINAL))
            .expect("header");
        frame
            .write_field(1, window.as_bytes())
            .expect("window field");
        frame.finish().expect("frame");

        frame
    }
}
