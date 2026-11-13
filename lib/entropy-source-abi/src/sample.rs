ipc::wire_value! {
    /// 256 бит, выданных устройством, четырьмя словами в порядке выдачи.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Sample {
        pub w0: u64,
        pub w1: u64,
        pub w2: u64,
        pub w3: u64,
    }
}
