//! Сборка закреплённого релиза BusyBox с конфигурацией проекта для гостевого тома.

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
};

use anyhow::{Context, Result, bail};
use userland_image_tool::ExtraFile;

use super::{
    Sysroot, materialize,
    program::{OUTPUT_DIR, check_program},
};
use crate::{
    context::lock_tree,
    fetch::{self, Format, Pin},
    libc_src, shell,
};

const BUSYBOX_RELEASE: Pin = Pin::Archive {
    url: "https://busybox.net/downloads/busybox-1.37.0.tar.bz2",
    sha256: "3311dff32e746499f4df0d5df04d7eb396382d7e108bb9250e7b519b837043a4",
    format: Format::TarBz2,
    members: &[],
};

const BUSYBOX_TREE: &str = "busybox-1.37.0";

const SOURCE_DIR: &str = "target/busybox-src";

const LOCK: &str = "target/busybox.lock";

const BUILD_NAME: &str = "busybox";

const PROGRAM: &str = "busybox_unstripped";

const STAMP_FILE: &str = ".stamp";

const FRAGMENT: &str = "user/testing/guests/busybox.config";

const VOLUME_SOURCE: &str = "user/testing/testrunner/assets/ext4";

const VOLUME_PATH: &str = "/bin/busybox";

const PIE_LINK_FLAGS: &[&str] = &[
    "-nostdlib",
    "-static-pie",
    "-Wl,--no-dynamic-linker",
    "-Wl,-z,max-page-size=4096",
];

const LEADING_OBJECTS: [&str; 2] = ["rcrt1.o", "crti.o"];

const TRAILING_LIBRARIES: &str = "-l:libc.a -l:libclang_rt.builtins.a -l:crtn.o";

#[derive(Debug, PartialEq, Eq)]
struct Setting {
    name: String,
    value: String,
}

pub(crate) fn volume_files(root: &Path, source: &Path, arch: &str) -> Result<Vec<ExtraFile>> {
    if root.join(source) != root.join(VOLUME_SOURCE) {
        return Ok(Vec::new());
    }

    let sysroot = materialize(arch, false)?;
    let program = build(root, arch, &sysroot)?;

    Ok(vec![ExtraFile {
        path: VOLUME_PATH.to_string(),
        source: program,
    }])
}

fn build(root: &Path, arch: &str, sysroot: &Sysroot) -> Result<PathBuf> {
    let _lock = lock_tree(&root.join(LOCK), "busybox")?;

    let fragment_path = root.join(FRAGMENT);
    let fragment = fs::read_to_string(&fragment_path)
        .with_context(|| format!("Failed to read {}", fragment_path.display()))?;
    let settings = parse_fragment(&fragment)?;
    let build_dir = Path::new(OUTPUT_DIR).join(arch).join(BUILD_NAME);
    let program = build_dir.join(PROGRAM);
    let stamp = stamp_for(&fragment, sysroot);
    let stamp_path = root.join(&build_dir).join(STAMP_FILE);
    if root.join(&program).is_file() && libc_src::stamp_matches(&stamp_path, &stamp) {
        return Ok(program);
    }

    let sources = fetch::materialize("busybox", &root.join(SOURCE_DIR), &BUSYBOX_RELEASE, false)?
        .join(BUSYBOX_TREE);
    let objects = root.join(&build_dir);
    fetch::recreate(&objects)?;
    configure(&sources, &objects, &settings)?;
    compile(&sources, &objects, sysroot)?;

    let output = root.join(&program);
    let bytes =
        fs::read(&output).with_context(|| format!("Failed to read {}", output.display()))?;
    check_program(VOLUME_PATH, &bytes)?;
    fs::write(&stamp_path, &stamp)
        .with_context(|| format!("Failed to write {}", stamp_path.display()))?;
    println!("busybox: {BUSYBOX_TREE} built as {}", output.display());

    Ok(program)
}

fn stamp_for(fragment: &str, sysroot: &Sysroot) -> String {
    format!(
        "{BUSYBOX_RELEASE:?}\n{fragment}\nsysroot\n{}\n{}\n{}\n",
        sysroot.stamp,
        PIE_LINK_FLAGS.join(" "),
        TRAILING_LIBRARIES,
    )
}

fn make(sources: &Path, objects: &Path) -> Command {
    let mut make = Command::new("make");
    make.current_dir(sources)
        .arg("--silent")
        .arg(format!("O={}", objects.display()))
        .arg("HOSTCC=cc")
        .arg("CC=clang");
    make
}

fn configure(sources: &Path, objects: &Path, settings: &[Setting]) -> Result<()> {
    // `allnoconfig` и `oldconfig` спрашивают о новых параметрах, и ответы по умолчанию берутся с
    // пустого ввода.
    let mut allnoconfig = make(sources, objects);
    allnoconfig
        .arg("allnoconfig")
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    shell::run(&mut allnoconfig, "make allnoconfig for BusyBox")?;

    let config_path = objects.join(".config");
    let config = fs::read_to_string(&config_path)
        .with_context(|| format!("Failed to read {}", config_path.display()))?;
    fs::write(&config_path, apply_fragment(&config, settings)?)
        .with_context(|| format!("Failed to write {}", config_path.display()))?;

    let mut oldconfig = make(sources, objects);
    oldconfig
        .arg("oldconfig")
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    shell::run(&mut oldconfig, "make oldconfig for BusyBox")?;

    let config = fs::read_to_string(&config_path)
        .with_context(|| format!("Failed to read {}", config_path.display()))?;
    verify_fragment(&config, settings)
}

fn compile(sources: &Path, objects: &Path, sysroot: &Sysroot) -> Result<()> {
    let archiver = libc_src::archiver()?;
    let library = sysroot.dir.join("lib");
    let target = sysroot
        .cflags
        .iter()
        .find(|flag| flag.starts_with("--target="))
        .with_context(|| "guest compiler flags name no --target")?;
    let c_flags = sysroot
        .cflags
        .iter()
        .cloned()
        .chain([format!("--sysroot={}", sysroot.dir.display())])
        .collect::<Vec<_>>()
        .join(" ");
    let link_flags = PIE_LINK_FLAGS
        .iter()
        .map(|flag| (*flag).to_string())
        .chain(
            LEADING_OBJECTS
                .iter()
                .map(|name| library.join(name).display().to_string()),
        )
        .chain([format!("-L{}", library.display())])
        .collect::<Vec<_>>()
        .join(" ");

    let jobs = thread::available_parallelism().map_or(1, usize::from);
    let mut command = make(sources, objects);
    command
        .arg(format!("--jobs={jobs}"))
        .arg(format!("AR={archiver}"))
        .arg(format!("EXTRA_CFLAGS={c_flags}"))
        // Флаги идут и в `ld -r` промежуточных объектов, поэтому нужна цель, а не только линкер.
        .arg(format!("EXTRA_LDFLAGS={target} -fuse-ld=lld"))
        .arg(format!("CFLAGS_busybox={link_flags}"))
        .arg(format!("CONFIG_EXTRA_LDLIBS={TRAILING_LIBRARIES}"))
        .arg(PROGRAM);
    shell::run(&mut command, "make for BusyBox")
}

fn parse_fragment(text: &str) -> Result<Vec<Setting>> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| match line.split_once('=') {
            Some((name, value)) if name.starts_with("CONFIG_") && !value.is_empty() => {
                Ok(Setting {
                    name: name.to_string(),
                    value: value.to_string(),
                })
            }
            _ => bail!("BusyBox fragment line `{line}` is not `CONFIG_NAME=value`"),
        })
        .collect()
}

fn apply_fragment(config: &str, settings: &[Setting]) -> Result<String> {
    let mut found = vec![false; settings.len()];
    let mut lines = Vec::new();
    for line in config.lines() {
        let index = settings.iter().position(|setting| {
            line == format!("# {} is not set", setting.name)
                || line.starts_with(&format!("{}=", setting.name))
        });
        let applied = index.and_then(|index| {
            *found.get_mut(index)? = true;
            let setting = settings.get(index)?;

            Some(format!("{}={}", setting.name, setting.value))
        });
        lines.push(applied.unwrap_or_else(|| line.to_string()));
    }

    for (setting, seen) in settings.iter().zip(found) {
        if !seen {
            bail!("BusyBox has no parameter {}", setting.name);
        }
    }

    Ok(lines.join("\n") + "\n")
}

fn verify_fragment(config: &str, settings: &[Setting]) -> Result<()> {
    for setting in settings {
        let line = format!("{}={}", setting.name, setting.value);
        if !config.lines().any(|candidate| candidate == line) {
            bail!(
                "BusyBox dropped {} from the configuration: its dependencies are not enabled",
                setting.name
            );
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONFIG: &str = "CONFIG_ASH=y\n# CONFIG_LS is not set\n# CONFIG_CAT is not set\n";

    fn settings(text: &str) -> Vec<Setting> {
        parse_fragment(text).unwrap()
    }

    #[test]
    fn a_parameter_replaces_its_is_not_set_line() {
        let applied = apply_fragment(CONFIG, &settings("# comment\n\nCONFIG_LS=y\n")).unwrap();

        assert_eq!(
            applied,
            "CONFIG_ASH=y\nCONFIG_LS=y\n# CONFIG_CAT is not set\n"
        );
    }

    #[test]
    fn a_parameter_replaces_an_earlier_value() {
        let applied = apply_fragment(CONFIG, &settings("CONFIG_ASH=n\n")).unwrap();

        assert!(applied.starts_with("CONFIG_ASH=n\n"), "{applied}");
    }

    #[test]
    fn an_unknown_parameter_is_named_in_the_error() {
        let error = apply_fragment(CONFIG, &settings("CONFIG_LS=y\nCONFIG_NOSUCH=y\n"))
            .unwrap_err()
            .to_string();

        assert!(error.contains("CONFIG_NOSUCH"), "{error}");
    }

    #[test]
    fn a_parameter_lost_after_oldconfig_is_named_in_the_error() {
        let settings = settings("CONFIG_LS=y\nCONFIG_CAT=y\n");
        let after_oldconfig = "CONFIG_LS=y\n# CONFIG_CAT is not set\n";

        let error = verify_fragment(after_oldconfig, &settings)
            .unwrap_err()
            .to_string();

        assert!(error.contains("CONFIG_CAT"), "{error}");
        assert!(!error.contains("CONFIG_LS"), "{error}");
        assert!(verify_fragment("CONFIG_LS=y\nCONFIG_CAT=y\n", &settings).is_ok());
    }

    #[test]
    fn a_line_that_is_not_a_parameter_is_refused() {
        assert!(parse_fragment("LS=y\n").is_err());
        assert!(parse_fragment("CONFIG_LS\n").is_err());
    }

    #[test]
    fn the_stamp_follows_the_fragment() {
        let sysroot = Sysroot {
            dir: PathBuf::from("sysroot"),
            cflags: Vec::new(),
            stamp: "sysroot stamp".to_string(),
        };

        let first = stamp_for("CONFIG_LS=y\n", &sysroot);

        assert_eq!(first, stamp_for("CONFIG_LS=y\n", &sysroot));
        assert_ne!(first, stamp_for("CONFIG_LS=y\nCONFIG_CAT=y\n", &sysroot));
    }

    #[test]
    fn a_volume_without_a_guest_names_no_files_and_prepares_no_library() {
        let root = Path::new("/project");

        let files = volume_files(root, Path::new("user/system/rootkeeper/data"), "aarch64");

        assert!(files.unwrap().is_empty());
    }
}
