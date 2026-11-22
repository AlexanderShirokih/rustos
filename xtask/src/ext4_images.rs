//! Образы ext4 из дерева файлов, которые собирают программы e2fsprogs.
//!
//! Каталог образов host-тестов передаёт тестам переменная `MOLECULAR_EXT4_FIXTURES` из `[env]`
//! корневого `.cargo/config.toml`, и путь в ней совпадает с `TEST_IMAGES_DIR`.
//!
//! Том `storage` собирается из каталога `source` и гостевых программ, которые реестр гостей
//! называет этому каталогу. С гостями том собирается из копии каталога в `target/build`, и
//! каталог-источник остаётся прежним.

use std::{
    collections::BTreeMap,
    env,
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use anyhow::{Context, Result, bail};
use userland_image_tool::ExtraFile;

use crate::{
    context::{Volume, VolumeFormat, storage_image},
    guest, shell,
};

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
const VOLUME_SLACK_BYTES: u64 = 16 * 1024 * 1024;

struct E2fsprogs {
    mke2fs: PathBuf,
    e2fsck: PathBuf,
    resize2fs: PathBuf,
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

        match (program("mke2fs"), program("e2fsck"), program("resize2fs")) {
            (Some(mke2fs), Some(e2fsck), Some(resize2fs)) => Ok(Self {
                mke2fs,
                e2fsck,
                resize2fs,
            }),
            (Some(mke2fs), ..) => bail!(
                "e2fsck or resize2fs is not in PATH, mke2fs found at {} comes without them: put \
                 the sbin directory of e2fsprogs first in PATH",
                mke2fs.display()
            ),
            (None, ..) => bail!("mke2fs is not in PATH: install e2fsprogs"),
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

    fn shrink(&self, image: &Path) -> Result<()> {
        let mut resize2fs = Command::new(&self.resize2fs);
        resize2fs.arg("-M").arg(image).stdin(Stdio::null());

        shell::run(
            &mut resize2fs,
            &format!("resize2fs for {}", image.display()),
        )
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

pub(crate) fn build_storage(
    root: &Path,
    storage: &BTreeMap<String, Volume>,
    arch: &str,
) -> Result<()> {
    if storage.is_empty() {
        return Ok(());
    }

    let tools = E2fsprogs::find()?;
    for (name, volume) in storage {
        let guests = guest::volume_files(root, &volume.source, arch)?;
        build_storage_volume(&tools, root, name, volume, &guests)?;
    }

    Ok(())
}

fn build_storage_volume(
    tools: &E2fsprogs,
    root: &Path,
    name: &str,
    volume: &Volume,
    guests: &[ExtraFile],
) -> Result<()> {
    let image = root.join(storage_image(name));
    if image.exists() {
        fs::remove_file(&image).with_context(|| format!("Failed to remove {}", image.display()))?;
    } else if let Some(dir) = image.parent() {
        create_dir(dir)?;
    }

    let source = root.join(&volume.source);
    let tree = if guests.is_empty() {
        source
    } else {
        let tree = image.with_file_name(format!("storage-{name}-tree"));
        recreate(&tree)?;
        copy_tree(&source, &tree)?;
        for guest in guests {
            place_guest(root, &tree, guest)?;
        }
        tree
    };

    let size = format!("{}K", (tree_bytes(&tree)? * 2 + VOLUME_SLACK_BYTES) / 1024);
    match volume.format {
        VolumeFormat::Ext4 => {
            tools.build_volume(&tree, &image, &size, &["-b", "4096"])?;
            tools.shrink(&image)?;
        }
    }

    Ok(())
}

fn place_guest(root: &Path, tree: &Path, guest: &ExtraFile) -> Result<()> {
    let target = tree.join(guest.path.trim_start_matches('/'));
    if let Some(dir) = target.parent() {
        create_dir(dir)?;
    }
    let source = root.join(&guest.source);
    fs::copy(&source, &target).with_context(|| {
        format!(
            "Failed to copy {} to {}",
            source.display(),
            target.display()
        )
    })?;

    Ok(())
}

fn copy_tree(source: &Path, target: &Path) -> Result<()> {
    for entry in
        fs::read_dir(source).with_context(|| format!("Failed to read {}", source.display()))?
    {
        let entry = entry?;
        let destination = target.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_dir() {
            create_dir(&destination)?;
            copy_tree(&entry.path(), &destination)?;
        } else if kind.is_symlink() {
            let link = fs::read_link(entry.path())?;
            std::os::unix::fs::symlink(&link, &destination)
                .with_context(|| format!("Failed to create {}", destination.display()))?;
        } else {
            fs::copy(entry.path(), &destination)
                .with_context(|| format!("Failed to copy {}", entry.path().display()))?;
        }
    }

    Ok(())
}

fn tree_bytes(dir: &Path) -> Result<u64> {
    let mut total = 0;
    for entry in fs::read_dir(dir).with_context(|| format!("Failed to read {}", dir.display()))? {
        let entry = entry?;
        let metadata = entry.metadata()?;
        total += if metadata.is_dir() {
            tree_bytes(&entry.path())?
        } else {
            metadata.len()
        };
    }

    Ok(total)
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

    use ext4::Volume as Ext4Volume;
    use ext4_test::MemorySource;
    use ipc_test::complete;

    use super::*;

    const ROOT_INODE: u32 = 2;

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

    #[test]
    fn a_storage_volume_holds_its_directory_in_a_minimal_image() {
        let root = temp_dir("storage");
        let tree = root.join("tree");
        create_dir(&tree.join("dir")).unwrap();
        fs::write(tree.join("hello.txt"), b"hello\n").unwrap();
        fs::write(tree.join("dir/nested.txt"), b"nested\n").unwrap();
        let storage = BTreeMap::from([(
            String::from("data"),
            Volume {
                format: VolumeFormat::Ext4,
                source: PathBuf::from("tree"),
            },
        )]);

        build_storage(&root, &storage, "aarch64").unwrap();
        build_storage(&root, &storage, "aarch64").unwrap();
        let image = fs::read(root.join(storage_image("data"))).unwrap();
        let volume = complete(Ext4Volume::open(MemorySource::new(image.clone(), 512))).unwrap();
        let directory = complete(volume.inode(ROOT_INODE)).unwrap();
        let hello = complete(volume.find(&directory, b"hello.txt")).unwrap();
        let nested = complete(volume.find(&directory, b"dir")).unwrap();

        assert!(hello.is_some());
        assert!(nested.is_some());
        assert!(
            u64::try_from(image.len()).unwrap() < VOLUME_SLACK_BYTES,
            "{}",
            image.len()
        );

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_storage_volume_with_a_guest_holds_it_beside_the_directory_files() {
        let root = temp_dir("storage-guest");
        let tree = root.join("tree");
        create_dir(&tree.join("dir")).unwrap();
        fs::write(tree.join("hello.txt"), b"hello\n").unwrap();
        fs::write(root.join("guest"), b"guest program").unwrap();
        let volume = Volume {
            format: VolumeFormat::Ext4,
            source: PathBuf::from("tree"),
        };
        let guests = [ExtraFile {
            path: String::from("/bin/busybox"),
            source: PathBuf::from("guest"),
        }];

        let tools = E2fsprogs::find().unwrap();
        build_storage_volume(&tools, &root, "data", &volume, &guests).unwrap();
        let image = fs::read(root.join(storage_image("data"))).unwrap();
        let volume = complete(Ext4Volume::open(MemorySource::new(image, 512))).unwrap();
        let directory = complete(volume.inode(ROOT_INODE)).unwrap();
        let hello = complete(volume.find(&directory, b"hello.txt")).unwrap();
        let bin = complete(volume.find(&directory, b"bin")).unwrap().unwrap();
        let bin = complete(volume.inode(bin)).unwrap();
        let program = complete(volume.find(&bin, b"busybox")).unwrap();

        assert!(hello.is_some());
        assert!(program.is_some());
        assert!(!tree.join("bin").exists());

        fs::remove_dir_all(root).unwrap();
    }
}
