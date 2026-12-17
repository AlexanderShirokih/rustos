//! Загрузка закреплённого стороннего кода: архив релиза со сверкой суммы sha256 и дерево git
//! на заданном коммите.
//!
//! Запись раскладывается в свой каталог. Архив с пустым списком `members` распаковывается
//! целиком, а с непустым - только каталоги из списка. Отпечаток пина лежит в `<dir>/.pin`, и
//! подготовка без `force` с тем же пином оставляет каталог как есть. Одновременные подготовки
//! одной записи разводит замок `<dir>.lock`.
//!
//! Архив лежит рядом с каталогом под именем файла из основного URL. Загрузка перебирает
//! основной URL и зеркала, публикуя только архив с верной суммой.
//! Пересоздание каталога распаковывает уже загруженный архив. При отказе загрузки ошибка
//! называет URL и путь, по которому архив кладётся вручную. Дерево git сверяется с пином по
//! хешу полученного коммита.

use std::{
    ffi::OsString,
    fs, iter,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};

use crate::{context::lock_tree, shell};

const PIN_FILE: &str = ".pin";

#[derive(Debug)]
pub(crate) enum Pin {
    Archive {
        url: &'static str,
        sha256: &'static str,
        format: Format,
        members: &'static [&'static str],
    },
    GitCommit {
        repo: &'static str,
        commit: &'static str,
    },
}

#[derive(Debug)]
pub(crate) enum Format {
    TarXz,
    TarGz,
    TarBz2,
    Zip,
}

pub(crate) fn materialize(name: &str, dir: &Path, pin: &Pin, force: bool) -> Result<PathBuf> {
    materialize_with_mirrors(name, dir, pin, force, &[])
}

pub(crate) fn materialize_with_mirrors(
    name: &str,
    dir: &Path,
    pin: &Pin,
    force: bool,
    mirrors: &[&str],
) -> Result<PathBuf> {
    // Вызов, пришедший вторым, ждёт освобождения и получает готовый каталог.
    let _lock = lock_tree(&beside(dir, ".lock"), name)?;

    let pin_path = dir.join(PIN_FILE);
    let fingerprint = format!("{pin:?}");
    if !force && fs::read_to_string(&pin_path).ok().as_deref() == Some(fingerprint.as_str()) {
        return Ok(dir.to_path_buf());
    }

    match pin {
        Pin::Archive {
            url,
            sha256,
            format,
            members,
        } => unpack(name, dir, url, sha256, format, members, mirrors)?,
        Pin::GitCommit { repo, commit } => checkout(name, dir, repo, commit)?,
    }
    fs::write(&pin_path, &fingerprint)
        .with_context(|| format!("Failed to write {}", pin_path.display()))?;

    println!("{name}: prepared under {}", dir.display());
    Ok(dir.to_path_buf())
}

fn beside(dir: &Path, suffix: &str) -> PathBuf {
    let mut path = OsString::from(dir.as_os_str());
    path.push(suffix);
    PathBuf::from(path)
}

pub(crate) fn recreate(dir: &Path) -> Result<()> {
    if dir.exists() {
        fs::remove_dir_all(dir).with_context(|| format!("Failed to clear {}", dir.display()))?;
    }
    fs::create_dir_all(dir).with_context(|| format!("Failed to create {}", dir.display()))
}

fn unpack(
    name: &str,
    dir: &Path,
    url: &str,
    sha256: &str,
    format: &Format,
    members: &[&str],
    mirrors: &[&str],
) -> Result<()> {
    let file_name = url
        .rsplit('/')
        .next()
        .filter(|file_name| !file_name.is_empty())
        .with_context(|| format!("URL {url} of {name} names no file"))?;
    let archive = dir.with_file_name(file_name);
    if archive.is_file() {
        verify_archive(&archive, sha256).with_context(|| {
            format!(
                "{} does not match the pinned {name}; delete it to download again",
                archive.display()
            )
        })?;
    } else {
        download(name, url, mirrors, sha256, &archive, curl)?;
    }

    recreate(dir)?;
    let mut command = match format {
        Format::TarXz => untar("-xJf", &archive, dir, members),
        Format::TarGz => untar("-xzf", &archive, dir, members),
        Format::TarBz2 => untar("-xjf", &archive, dir, members),
        Format::Zip => {
            let mut command = Command::new("unzip");
            command
                .arg("-q")
                .arg(&archive)
                .args(members.iter().map(|member| format!("{member}/*")))
                .arg("-d")
                .arg(dir);
            command
        }
    };
    shell::run(&mut command, &format!("unpacking {}", archive.display()))
}

fn untar(extract: &str, archive: &Path, dir: &Path, members: &[&str]) -> Command {
    let mut command = Command::new("tar");
    command
        .arg(extract)
        .arg(archive)
        .arg("-C")
        .arg(dir)
        .arg("--")
        .args(members);
    command
}

fn download(
    name: &str,
    url: &str,
    mirrors: &[&str],
    sha256: &str,
    archive: &Path,
    mut fetch: impl FnMut(&str, &Path) -> Result<()>,
) -> Result<()> {
    let partial = archive.with_extension("part");
    let mut failures = Vec::new();
    for source in iter::once(url).chain(mirrors.iter().copied()) {
        match fetch(source, &partial).and_then(|()| verify_archive(&partial, sha256)) {
            Ok(()) => {
                fs::rename(&partial, archive).with_context(|| {
                    format!("Failed to move the archive to {}", archive.display())
                })?;
                println!("{name}: downloaded from {source}");
                return Ok(());
            }
            Err(error) => {
                let _ = fs::remove_file(&partial);
                let failure = format!("{source}: {error:#}");
                eprintln!("{name}: {failure}");
                failures.push(failure);
            }
        }
    }
    bail!(
        "Failed to download {name}; put {url} at {} by hand\n  {}",
        archive.display(),
        failures.join("\n  ")
    )
}

fn curl(url: &str, partial: &Path) -> Result<()> {
    let mut command = Command::new("curl");
    command
        .args(["--proto", "=https", "--tlsv1.2", "-sSfL", "-o"])
        .arg(partial)
        .arg(url);
    shell::run(&mut command, &format!("curl {url}"))
}

fn verify_archive(path: &Path, expected: &str) -> Result<()> {
    let bytes = fs::read(path).with_context(|| format!("Failed to read {}", path.display()))?;
    verify_sha256(&bytes, expected)
}

fn verify_sha256(bytes: &[u8], expected: &str) -> Result<()> {
    let actual = format!("{:x}", Sha256::digest(bytes));
    if actual != expected {
        bail!("SHA-256 mismatch: expected {expected}, got {actual}");
    }
    Ok(())
}

fn checkout(name: &str, dir: &Path, repo: &str, commit: &str) -> Result<()> {
    // Дерево собирается в соседнем каталоге и заменяет каталог записи после сверки коммита.
    let staging = beside(dir, ".partial");
    recreate(&staging)?;
    shell::run(
        &mut git(&staging, &["init", "--quiet"]),
        &format!("git init for {name}"),
    )?;
    shell::run(
        &mut git(
            &staging,
            &["fetch", "--quiet", "--depth", "1", repo, commit],
        ),
        &format!("git fetch for {name}"),
    )
    .with_context(|| format!("Failed to fetch {name} {commit} from {repo}"))?;
    shell::run(
        &mut git(&staging, &["checkout", "--quiet", "--detach", "FETCH_HEAD"]),
        &format!("git checkout for {name}"),
    )?;
    let head = shell::output(
        &mut git(&staging, &["rev-parse", "HEAD"]),
        &format!("git rev-parse for {name}"),
    )?;
    verify_commit(head.trim(), commit)
        .with_context(|| format!("{repo} gave {name} a commit other than the pinned one"))?;

    if dir.exists() {
        fs::remove_dir_all(dir).with_context(|| format!("Failed to clear {}", dir.display()))?;
    }
    fs::rename(&staging, dir)
        .with_context(|| format!("Failed to move the tree to {}", dir.display()))
}

fn git(dir: &Path, args: &[&str]) -> Command {
    let mut command = Command::new("git");
    // В git-хуке git экспортирует эти переменные для репозитория проекта.
    command
        .args(args)
        .current_dir(dir)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE");
    command
}

fn verify_commit(actual: &str, expected: &str) -> Result<()> {
    if actual != expected {
        bail!("commit mismatch: expected {expected}, got {actual}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_download_and_a_bad_checksum_both_try_the_next_mirror() {
        let root = std::env::temp_dir().join(format!("xtask-fetch-mirrors-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let archive = root.join("original.tar.gz");
        let good = b"pinned archive";
        let sha256 = format!("{:x}", Sha256::digest(good));
        let mut sources = Vec::new();
        download(
            "entry",
            "primary",
            &["bad-mirror", "good-mirror"],
            &sha256,
            &archive,
            |url, partial| {
                assert!(!archive.exists());
                assert!(!partial.exists());
                sources.push(url.to_owned());
                if url == "primary" {
                    fs::write(partial, b"incomplete")?;
                    bail!("connection failed");
                }
                if url == "bad-mirror" {
                    fs::write(partial, b"wrong bytes")?;
                } else {
                    fs::write(partial, good)?;
                }
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(sources, ["primary", "bad-mirror", "good-mirror"]);
        assert_eq!(fs::read(&archive).unwrap(), good);
        assert!(!archive.with_extension("part").exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn exhausting_all_sources_leaves_no_archive() {
        let root = std::env::temp_dir().join(format!("xtask-fetch-failed-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let archive = root.join("original.tar.gz");
        let error = download(
            "entry",
            "primary",
            &["mirror"],
            "0",
            &archive,
            |url, partial| {
                if url == "primary" {
                    bail!("connection failed");
                }
                fs::write(partial, b"wrong bytes")?;
                Ok(())
            },
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("primary: connection failed"), "{error}");
        assert!(error.contains("mirror: SHA-256 mismatch"), "{error}");
        assert!(!archive.exists());
        assert!(!archive.with_extension("part").exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_mismatching_archive_names_both_sums() {
        let expected = "0".repeat(64);
        let error = verify_sha256(b"picolibc", &expected)
            .unwrap_err()
            .to_string();
        assert!(error.contains(&expected), "{error}");
        assert!(
            error.contains(&format!("{:x}", Sha256::digest(b"picolibc"))),
            "{error}"
        );
    }

    #[test]
    fn a_mismatching_commit_names_both_hashes() {
        let expected = "a".repeat(40);
        let actual = "b".repeat(40);
        let error = verify_commit(&actual, &expected).unwrap_err().to_string();
        assert!(error.contains(&expected), "{error}");
        assert!(error.contains(&actual), "{error}");
    }

    #[test]
    fn a_corrupt_archive_stops_before_the_tree_is_replaced() {
        let root = std::env::temp_dir().join(format!("xtask-fetch-corrupt-{}", std::process::id()));
        let dir = root.join("entry");
        let pin = Pin::Archive {
            url: "https://example.invalid/entry.zip",
            sha256: "0",
            format: Format::Zip,
            members: &[],
        };
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("kept"), b"").unwrap();
        fs::write(root.join("entry.zip"), b"corrupt").unwrap();

        assert!(materialize("entry", &dir, &pin, false).is_err());
        assert!(dir.join("kept").is_file());

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_tree_with_the_same_pin_is_kept_without_a_download() {
        let root = std::env::temp_dir().join(format!("xtask-fetch-{}", std::process::id()));
        let dir = root.join("entry");
        let pin = Pin::Archive {
            url: "https://example.invalid/entry.zip",
            sha256: "0",
            format: Format::Zip,
            members: &[],
        };
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(PIN_FILE), format!("{pin:?}")).unwrap();
        fs::write(dir.join("kept"), b"").unwrap();

        assert_eq!(materialize("entry", &dir, &pin, false).unwrap(), dir);
        assert!(dir.join("kept").is_file());

        fs::remove_dir_all(&root).unwrap();
    }

    fn unpacks_only_named_members(pack: &str, file_name: &str, format: Format) {
        let root = std::env::temp_dir().join(format!(
            "xtask-fetch-members-{file_name}-{}",
            std::process::id()
        ));
        let content = root.join("content");
        for member in ["release/kept", "release/skipped"] {
            fs::create_dir_all(content.join(member)).unwrap();
            fs::write(content.join(member).join("file"), member).unwrap();
        }
        let archive = root.join(file_name);
        let packed = Command::new("tar")
            .arg(pack)
            .arg(&archive)
            .arg("-C")
            .arg(&content)
            .arg("release")
            .status()
            .unwrap();
        assert!(packed.success());
        let sha256 = format!("{:x}", Sha256::digest(fs::read(&archive).unwrap()));
        let pin = Pin::Archive {
            url: Box::leak(format!("https://example.invalid/{file_name}").into_boxed_str()),
            sha256: Box::leak(sha256.into_boxed_str()),
            format,
            members: &["release/kept"],
        };

        let dir = materialize("entry", &root.join("entry"), &pin, false).unwrap();
        assert!(dir.join("release/kept/file").is_file());
        assert!(!dir.join("release/skipped").exists());

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn named_members_are_the_only_unpacked_directories() {
        unpacks_only_named_members("-cJf", "entry.tar.xz", Format::TarXz);
    }

    #[test]
    fn a_gzip_archive_unpacks_like_an_xz_one() {
        unpacks_only_named_members("-czf", "entry.tar.gz", Format::TarGz);
    }

    #[test]
    fn a_bzip2_archive_unpacks_like_an_xz_one() {
        unpacks_only_named_members("-cjf", "entry.tar.bz2", Format::TarBz2);
    }
}
