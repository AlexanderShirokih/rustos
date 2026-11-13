use crate::Sample;

ipc::protocol! {
    /// Источник энтропии на сервисном порту драйвера устройства.
    pub mod entropy_source {
        name = "EntropySource";

        /// Очередные 256 бит устройства.
        call async fn read() -> Sample;
    }
}
