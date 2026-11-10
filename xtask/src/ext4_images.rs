//! Образы ext4 для host-тестов и seed fuzz-цели. Тома собирают из дерева файлов программы
//! `mke2fs` и `e2fsck` пакета e2fsprogs.
//!
//! Каталог образов host-тестов передаёт тестам переменная `MOLECULAR_EXT4_FIXTURES` из `[env]`
//! корневого `.cargo/config.toml`, и путь в ней совпадает с `TEST_IMAGES_DIR`.

use std::{
    env,
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use anyhow::{Context, Result, bail};

use crate::shell;

const TEST_IMAGES_DIR: &str = "target/ext4-fixtures";
const SEED_DIR: &str = "target/ext4-seed";
const TEST_IMAGE_SIZE: &str = "16M";
const SEED_IMAGE_SIZE: &str = "128K";
const LARGE_DIRECTORY_FILES: usize = 500;
const SPARSE_RUNS: u8 = 6;
const SPARSE_RUN_BYTES: usize = 4096;
const SPARSE_HOLE_BYTES: usize = 8192;
const CONTIGUOUS_BYTES: usize = 3 * 4096 + 1234;
const SMALL_BLOCKS_PER_GROUP: &str = "480";
const LONG_NAME_BYTES: usize = 64;

struct E2fsprogs {
    mke2fs: PathBuf,
    e2fsck: PathBuf,
}

impl E2fsprogs {
    fn find() -> Result<Self> {
        Self::find_in(&env::var_os("PATH").unwrap_or_default())
    }

    fn find_in(path: &OsStr) -> Result<Self> {
        let program = |name| {
            env::split_paths(path)
                .map(|dir| dir.join(name))
                .find(|candidate| candidate.is_file())
        };

        match (program("mke2fs"), program("e2fsck")) {
            (Some(mke2fs), Some(e2fsck)) => Ok(Self { mke2fs, e2fsck }),
            (Some(mke2fs), None) => bail!(
                "e2fsck is not in PATH, mke2fs found at {} comes without it: put the sbin \
                 directory of e2fsprogs first in PATH",
                mke2fs.display()
            ),
            (None, _) => bail!("mke2fs is not in PATH: install e2fsprogs"),
        }
    }

    fn build_volume(&self, tree: &Path, image: &Path, size: &str, options: &[&str]) -> Result<()> {
        let mut mke2fs = Command::new(&self.mke2fs);
        mke2fs
            .args(["-q", "-t", "ext4"])
            .args(options)
            .arg("-d")
            .arg(tree)
            .arg(image)
            .arg(size)
            .stdin(Stdio::null());
        shell::run(&mut mke2fs, &format!("mke2fs for {}", image.display()))?;

        // `-D` сводит большие каталоги в htree. Код 1 означает исправленный том, и
        // перестройку каталогов e2fsck может сообщить им.
        let output = Command::new(&self.e2fsck)
            .arg("-fyD")
            .arg(image)
            .stdin(Stdio::null())
            .output()
            .with_context(|| format!("Failed to run e2fsck for {}", image.display()))?;
        if !matches!(output.status.code(), Some(0 | 1)) {
            bail!(
                "e2fsck for {} failed with {}:\n{}{}",
                image.display(),
                output.status,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }

        Ok(())
    }
}

pub(crate) fn write_test_images(root: &Path) -> Result<()> {
    let tools = E2fsprogs::find()?;
    let dir = root.join(TEST_IMAGES_DIR);
    let tree = dir.join("tree");
    let large = tree.join("large");

    recreate(&dir)?;
    create_dir(&large)?;
    create_dir(&tree.join("dir"))?;
    fs::write(tree.join("hello.txt"), b"hello, ext4\n")?;
    fs::write(tree.join("sparse"), sparse_file())?;
    fs::write(tree.join("contiguous"), contiguous_file())?;
    fs::write(tree.join("dir/nested.txt"), b"nested\n")?;
    fs::write(tree.join("l".repeat(LONG_NAME_BYTES)), b"long\n")?;
    std::os::unix::fs::symlink("hello.txt", tree.join("link"))
        .with_context(|| format!("Failed to create a symbolic link in {}", tree.display()))?;
    for index in 0..LARGE_DIRECTORY_FILES {
        fs::write(large.join(format!("file{index:03}")), [])?;
    }

    tools.build_volume(
        &tree,
        &dir.join("default.img"),
        TEST_IMAGE_SIZE,
        &["-b", "4096"],
    )?;

    tools.build_volume(
        &tree,
        &dir.join("small.img"),
        TEST_IMAGE_SIZE,
        &[
            "-b",
            "1024",
            "-g",
            SMALL_BLOCKS_PER_GROUP,
            "-O",
            "^64bit,^metadata_csum",
        ],
    )
}

pub(crate) fn fuzz_seed(root: &Path) -> Result<Vec<u8>> {
    let tools = E2fsprogs::find()?;
    let dir = root.join(SEED_DIR);
    let tree = dir.join("tree");
    let image = dir.join("volume.img");

    recreate(&dir)?;
    create_dir(&tree.join("dir"))?;
    fs::write(tree.join("file.txt"), b"seed\n")?;
    fs::write(tree.join("dir/nested.txt"), b"nested\n")?;
    fs::write(tree.join("sparse"), sparse_file())?;

    tools.build_volume(&tree, &image, SEED_IMAGE_SIZE, &["-b", "1024"])?;

    fs::read(&image).with_context(|| format!("Failed to read {}", image.display()))
}

fn sparse_file() -> Vec<u8> {
    // `mke2fs -d` записывает нулевые блоки дырами, и шесть участков данных между ними дают
    // файлу дерево extents глубины 1.
    (0..SPARSE_RUNS)
        .flat_map(|run| {
            std::iter::repeat_n(b'A' + run, SPARSE_RUN_BYTES)
                .chain(std::iter::repeat_n(0, SPARSE_HOLE_BYTES))
        })
        .collect()
}

fn contiguous_file() -> Vec<u8> {
    // Байты без нулей не дают `mke2fs -d` дыр, и файл занимает несколько блоков подряд.
    (0..CONTIGUOUS_BYTES)
        .map(|index| u8::try_from(index % 251 + 1).unwrap_or(1))
        .collect()
}

fn recreate(dir: &Path) -> Result<()> {
    if dir.exists() {
        fs::remove_dir_all(dir).with_context(|| format!("Failed to remove {}", dir.display()))?;
    }

    create_dir(dir)
}

fn create_dir(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir).with_context(|| format!("Failed to create {}", dir.display()))
}

#[cfg(test)]
mod tests {
    use std::env;

    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!("xtask-e2fsprogs-{name}-{}", std::process::id()));
        recreate(&dir).unwrap();

        dir
    }

    #[test]
    fn a_path_without_mke2fs_is_refused_with_the_package_name() {
        let empty = temp_dir("empty");
        let path = env::join_paths([&empty]).unwrap();
        let error = E2fsprogs::find_in(&path).err().unwrap().to_string();

        assert!(error.contains("e2fsprogs"), "{error}");

        fs::remove_dir_all(empty).unwrap();
    }

    #[test]
    fn a_path_with_mke2fs_alone_is_refused_with_the_found_program() {
        let partial = temp_dir("partial");
        fs::write(partial.join("mke2fs"), []).unwrap();
        let path = env::join_paths([&partial]).unwrap();
        let error = E2fsprogs::find_in(&path).err().unwrap().to_string();

        assert!(error.contains("e2fsprogs"), "{error}");
        assert!(
            error.contains(&partial.join("mke2fs").display().to_string()),
            "{error}"
        );

        fs::remove_dir_all(partial).unwrap();
    }
}
