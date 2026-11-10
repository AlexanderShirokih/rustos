use alloc::vec::Vec;
use std::{env, fs, path::PathBuf};

/// Каталог образов из переменной `MOLECULAR_EXT4_FIXTURES`.
pub fn fixtures() -> PathBuf {
    PathBuf::from(env::var_os("MOLECULAR_EXT4_FIXTURES").unwrap_or_else(|| {
        panic!("MOLECULAR_EXT4_FIXTURES is not set: run the tests with `cargo xtask test`")
    }))
}

/// Байты образа `name` из каталога образов.
pub fn image(name: &str) -> Vec<u8> {
    let path = fixtures().join(name);
    fs::read(&path).unwrap_or_else(|error| {
        panic!(
            "{}: {error}; the ext4 test images come from `cargo xtask test`",
            path.display()
        )
    })
}
