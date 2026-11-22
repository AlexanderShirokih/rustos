//! Гостевые программы Linux, которые сборка кладёт в образ userland файлами.
//!
//! Запись реестра называет манифест образа, путь файла в образе и C-исходники от корня
//! проекта. Программу, которую отвергает `linux_process::decode`, сборка не принимает.

use std::{ffi::OsString, fs, path::Path, process::Command};

use anyhow::{Context, Result, anyhow};
use userland_image_tool::ExtraFile;

use super::Sysroot;
use crate::shell;

pub(super) const OUTPUT_DIR: &str = "target/guests";

const COMPILE_FLAGS: &[&str] = &["-O2", "-Wall", "-Wextra", "-Werror"];

const LINK_FLAGS: &[&str] = &[
    "-static",
    "-pie",
    "--no-dynamic-linker",
    "-z",
    "max-page-size=4096",
];

const LEADING_OBJECTS: [&str; 2] = ["rcrt1.o", "crti.o"];

const TRAILING_OBJECTS: [&str; 3] = ["libc.a", "libclang_rt.builtins.a", "crtn.o"];

struct GuestProgram {
    image: &'static str,
    path: &'static str,
    sources: &'static [&'static str],
}

const PROGRAMS: &[GuestProgram] = &[
    GuestProgram {
        image: "user/testing/testrunner/image.toml",
        path: "/testrunner/guests/hello",
        sources: &["user/testing/guests/hello.c"],
    },
    GuestProgram {
        image: "user/testing/testrunner/image.toml",
        path: "/testrunner/guests/start",
        sources: &["user/testing/guests/start.c"],
    },
    GuestProgram {
        image: "user/testing/testrunner/image.toml",
        path: "/testrunner/guests/stdio",
        sources: &["user/testing/guests/stdio.c"],
    },
    GuestProgram {
        image: "user/testing/testrunner/image.toml",
        path: "/testrunner/guests/memory",
        sources: &["user/testing/guests/memory.c"],
    },
    GuestProgram {
        image: "user/testing/testrunner/image.toml",
        path: "/testrunner/guests/time",
        sources: &["user/testing/guests/time.c"],
    },
    GuestProgram {
        image: "user/testing/testrunner/image.toml",
        path: "/testrunner/guests/files",
        sources: &["user/testing/guests/files.c"],
    },
    GuestProgram {
        image: "user/testing/testrunner/image.toml",
        path: "/testrunner/guests/signals",
        sources: &["user/testing/guests/signals.c"],
    },
    GuestProgram {
        image: "user/testing/testrunner/image.toml",
        path: "/testrunner/guests/threads",
        sources: &["user/testing/guests/threads.c"],
    },
    GuestProgram {
        image: "user/testing/testrunner/image.toml",
        path: "/testrunner/guests/calls",
        sources: &["user/testing/guests/calls.c"],
    },
];

pub(crate) fn image_files(root: &Path, manifest: &Path, arch: &str) -> Result<Vec<ExtraFile>> {
    let programs = programs_of(root, manifest);
    if programs.is_empty() {
        return Ok(Vec::new());
    }

    let sysroot = super::materialize(arch, false)?;
    let output_root = Path::new(OUTPUT_DIR).join(arch);

    programs
        .into_iter()
        .map(|program| build(root, &sysroot, &output_root, program))
        .collect()
}

fn programs_of(root: &Path, manifest: &Path) -> Vec<&'static GuestProgram> {
    PROGRAMS
        .iter()
        .filter(|program| root.join(program.image) == manifest)
        .collect()
}

fn build(
    root: &Path,
    sysroot: &Sysroot,
    output_root: &Path,
    program: &GuestProgram,
) -> Result<ExtraFile> {
    let source = output_root.join(program.path.trim_start_matches('/'));
    let output = root.join(&source);
    if let Some(directory) = output.parent() {
        fs::create_dir_all(directory)
            .with_context(|| format!("Failed to create {}", directory.display()))?;
    }

    let mut objects = Vec::with_capacity(program.sources.len());
    for (index, file) in program.sources.iter().enumerate() {
        let object = object_path(&output, index);
        let mut clang = Command::new("clang");
        clang
            .args(&sysroot.cflags)
            .arg("--sysroot")
            .arg(&sysroot.dir)
            .args(COMPILE_FLAGS)
            .arg("-c")
            .arg(root.join(file))
            .arg("-o")
            .arg(&object);
        shell::run(&mut clang, &format!("clang for guest '{}'", program.path))?;

        objects.push(object);
    }

    let library = sysroot.dir.join("lib");
    let mut linker = Command::new("ld.lld");
    linker
        .args(LINK_FLAGS)
        .args(LEADING_OBJECTS.map(|name| library.join(name)))
        .args(&objects)
        .args(TRAILING_OBJECTS.map(|name| library.join(name)))
        .arg("-o")
        .arg(&output);
    shell::run(&mut linker, &format!("ld.lld for guest '{}'", program.path))?;

    let bytes =
        fs::read(&output).with_context(|| format!("Failed to read {}", output.display()))?;
    check_program(program.path, &bytes)?;

    Ok(ExtraFile {
        path: program.path.to_string(),
        source,
    })
}

fn object_path(output: &Path, index: usize) -> OsString {
    let mut object = OsString::from(output.as_os_str());
    object.push(format!(".{index}.o"));

    object
}

pub(super) fn check_program(path: &str, bytes: &[u8]) -> Result<()> {
    linux_process::decode(bytes)
        .map(drop)
        .map_err(|error| anyhow!("guest '{path}' is not a Linux program: {error:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn guest_paths(manifest: &str) -> Vec<&'static str> {
        let root = Path::new("/project");

        programs_of(root, &root.join(manifest))
            .iter()
            .map(|program| program.path)
            .collect()
    }

    #[test]
    fn only_the_image_named_by_the_registry_gets_its_guests() {
        assert_eq!(
            guest_paths("user/testing/testrunner/image.toml"),
            [
                "/testrunner/guests/hello",
                "/testrunner/guests/start",
                "/testrunner/guests/stdio",
                "/testrunner/guests/memory",
                "/testrunner/guests/time",
                "/testrunner/guests/files",
                "/testrunner/guests/signals",
                "/testrunner/guests/threads",
                "/testrunner/guests/calls"
            ]
        );
        assert!(guest_paths("user/system/rootkeeper/image.toml").is_empty());
    }

    #[test]
    fn a_program_the_decoder_rejects_stops_the_build() {
        let error = check_program("/testrunner/guests/hello", b"not a Linux program")
            .unwrap_err()
            .to_string();
        assert!(
            error.starts_with("guest '/testrunner/guests/hello' is not a Linux program: Elf("),
            "{error}"
        );
    }

    #[test]
    fn objects_of_one_program_lie_beside_it_under_distinct_names() {
        let output = Path::new("target/guests/aarch64/testrunner/guests/hello");

        assert_eq!(
            object_path(output, 0),
            "target/guests/aarch64/testrunner/guests/hello.0.o"
        );
        assert_ne!(object_path(output, 0), object_path(output, 1));
    }
}
