//! Библиотека C гостевых программ Linux: musl и builtins compiler-rt из закреплённых релизов
//! под архитектуру реестра, для которой заданы флаги гостя.
//!
//! Таблица флагов по имени архитектуры - единственная платформенная часть подготовки.
//! Библиотека собирается позиционно-независимой под компоновку гостя в static-pie.

mod busybox;
mod program;

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    thread,
};

use anyhow::{Context, Result};

pub(crate) use self::{busybox::volume_files, program::image_files};
use crate::{
    context::{lock_tree, project_root},
    fetch::{self, Format, Pin},
    layers::arch_registry,
    libc_src::{self, LLVM_RELEASE},
    shell,
};

const MUSL_RELEASE: Pin = Pin::Archive {
    url: "https://musl.libc.org/releases/musl-1.2.6.tar.gz",
    sha256: "d585fd3b613c66151fc3249e8ed44f77020cb5e6c1e635a616d3f9f82460512a",
    format: Format::TarGz,
    members: &[],
};

const MUSL_MIRRORS: &[&str] = &[
    "https://deb.debian.org/debian/pool/main/m/musl/musl_1.2.6.orig.tar.gz",
    "https://sources.buildroot.net/musl/musl-1.2.6.tar.gz",
];

const MUSL_TREE: &str = "musl-1.2.6";

const SOURCE_DIR: &str = "target/musl-src";

const BUILD_DIR: &str = "target/guest-build";

const SYSROOT_DIR: &str = "target/guest-sysroot";

const LOCK: &str = "target/guest-sysroot.lock";

const BUILTINS_LIBRARY: &str = "libclang_rt.builtins.a";

const BUILTINS_OPTIONS: &[&str] = &[
    "-DCMAKE_BUILD_TYPE=Release",
    "-DCMAKE_SYSTEM_NAME=Linux",
    // У компилятора хоста нет `crt1.o` и builtins для пробной компоновки.
    "-DCMAKE_TRY_COMPILE_TARGET_TYPE=STATIC_LIBRARY",
    "-DCOMPILER_RT_DEFAULT_TARGET_ONLY=ON",
    "-DLLVM_ENABLE_PER_TARGET_RUNTIME_DIR=ON",
    "-DCOMPILER_RT_BUILD_BUILTINS=ON",
    "-DCOMPILER_RT_BUILD_SANITIZERS=OFF",
    "-DCOMPILER_RT_BUILD_XRAY=OFF",
    "-DCOMPILER_RT_BUILD_LIBFUZZER=OFF",
    "-DCOMPILER_RT_BUILD_PROFILE=OFF",
    "-DCOMPILER_RT_BUILD_MEMPROF=OFF",
    "-DCOMPILER_RT_BUILD_ORC=OFF",
    "-DCOMPILER_RT_BUILD_GWP_ASAN=OFF",
];

pub(crate) struct Sysroot {
    pub(crate) dir: PathBuf,
    pub(crate) cflags: Vec<String>,
    pub(crate) stamp: String,
}

struct GuestFlags {
    name: &'static str,
    triple: &'static str,
    cflags: &'static [&'static str],
}

struct Tools {
    clang: String,
    cmake: String,
    make: String,
    archiver: String,
}

const GUEST_FLAGS: &[GuestFlags] = &[GuestFlags {
    name: "aarch64",
    triple: "aarch64-unknown-linux-musl",
    // clang для Linux выносит атомарные операции в функции builtins, выбирающие LSE по
    // `AT_HWCAP`. С `-mno-outline-atomics` инструкции LL/SC остаются в коде.
    cflags: &["-march=armv8-a", "-fPIE", "-mno-outline-atomics"],
}];

pub(crate) fn materialize(arch: &str, force: bool) -> Result<Sysroot> {
    let flags = guest_flags(arch)?;
    let root = project_root();
    // Вызов, пришедший вторым, ждёт освобождения и получает готовый sysroot.
    let _lock = lock_tree(&root.join(LOCK), "guest-sysroot")?;

    let tools = probe_tools()?;
    let stamp = stamp_for(&MUSL_RELEASE, &LLVM_RELEASE, &tools, flags);
    let sysroot = Sysroot {
        dir: root.join(SYSROOT_DIR).join(flags.name),
        cflags: cflags(flags),
        stamp,
    };
    let stamp_path = sysroot.dir.join(".stamp");
    if !force && libc_src::stamp_matches(&stamp_path, &sysroot.stamp) {
        return Ok(sysroot);
    }

    build_sysroot(&root, flags, &tools.archiver, &sysroot.dir, force)?;

    fs::write(&stamp_path, &sysroot.stamp)
        .with_context(|| format!("Failed to write {}", stamp_path.display()))?;
    println!(
        "guest-sysroot: {MUSL_TREE} and the compiler-rt builtins built under {}",
        sysroot.dir.display()
    );

    Ok(sysroot)
}

pub(crate) fn run(force: bool) -> Result<()> {
    for entry in arch_registry(&project_root())? {
        if guest_flags(&entry.name).is_ok() {
            let sysroot = materialize(&entry.name, force)?;
            println!("guest-sysroot: {}", sysroot.dir.display());
        }
    }

    Ok(())
}

fn guest_flags(arch: &str) -> Result<&'static GuestFlags> {
    GUEST_FLAGS
        .iter()
        .find(|flags| flags.name == arch)
        .with_context(|| {
            format!("architecture `{arch}` has no guest compiler flags in xtask/src/guest.rs")
        })
}

fn build_sysroot(
    root: &Path,
    arch: &GuestFlags,
    archiver: &str,
    prefix: &Path,
    force: bool,
) -> Result<()> {
    let musl = fetch::materialize_with_mirrors(
        "musl",
        &root.join(SOURCE_DIR),
        &MUSL_RELEASE,
        force,
        MUSL_MIRRORS,
    )?
    .join(MUSL_TREE);
    // Дерево LLVM читает сборка `libc-src` под своим замком, и здесь оно не пересоздаётся.
    let llvm = libc_src::llvm_sources(root, false)?;

    fetch::recreate(prefix)?;
    let build = root.join(BUILD_DIR);
    build_musl(arch, archiver, &musl, &build, prefix)?;

    build_builtins(arch, archiver, &llvm, &build, prefix)
}

fn probe_tools() -> Result<Tools> {
    let clang = libc_src::clang_version()?;
    libc_src::check_clang(&clang)?;
    let archiver = libc_src::archiver()?;
    libc_src::check_archiver(&archiver)?;
    let cmake = libc_src::cmake_version()?;

    let mut command = Command::new("make");
    command.arg("--version");
    let make = shell::output(&mut command, "make --version")
        .context("make is required to build musl, see docs/environment.md")?;

    Ok(Tools {
        clang,
        cmake,
        make: make.lines().next().unwrap_or_default().to_string(),
        archiver,
    })
}

fn stamp_for(musl: &Pin, llvm: &Pin, tools: &Tools, arch: &GuestFlags) -> String {
    format!(
        "{musl:?}\n{llvm:?}\nclang {}\n{}\n{}\narchiver {}\n{}\n{} {}\n",
        tools.clang,
        tools.cmake,
        tools.make,
        tools.archiver,
        BUILTINS_OPTIONS.join(" "),
        arch.name,
        cflags(arch).join(" "),
    )
}

fn cflags(arch: &GuestFlags) -> Vec<String> {
    [format!("--target={}", arch.triple)]
        .into_iter()
        .chain(arch.cflags.iter().copied().map(String::from))
        .collect()
}

fn build_musl(
    arch: &GuestFlags,
    archiver: &str,
    sources: &Path,
    build_root: &Path,
    prefix: &Path,
) -> Result<()> {
    let build = build_root.join(arch.name);
    fetch::recreate(&build)?;

    let mut configure = Command::new(sources.join("configure"));
    configure
        .current_dir(&build)
        .arg(format!("--target={}", arch.name))
        .arg("--disable-shared")
        .arg(format!("--prefix={}", prefix.display()))
        .arg("CC=clang")
        .arg(format!("CFLAGS={}", cflags(arch).join(" ")))
        .arg(format!("AR={archiver}"))
        .arg(format!("RANLIB={archiver} s"));
    shell::run(&mut configure, &format!("musl configure for {}", arch.name))?;

    let jobs = thread::available_parallelism().map_or(1, usize::from);
    let mut install = Command::new("make");
    install
        .current_dir(&build)
        .arg("--silent")
        .arg(format!("--jobs={jobs}"))
        .arg("install");
    shell::run(&mut install, &format!("make install for {}", arch.name))
}

fn build_builtins(
    arch: &GuestFlags,
    archiver: &str,
    sources: &Path,
    build_root: &Path,
    prefix: &Path,
) -> Result<()> {
    let build = build_root.join(format!("{}-builtins", arch.name));
    fetch::recreate(&build)?;
    let flags = cflags(arch)
        .into_iter()
        .chain([format!("--sysroot={}", prefix.display())])
        .collect::<Vec<_>>()
        .join(" ");

    let mut configure = libc_src::cmake_configure(
        &sources.join("compiler-rt"),
        &build,
        arch.name,
        &flags,
        archiver,
    );
    configure
        .arg(format!("-DCMAKE_C_COMPILER_TARGET={}", arch.triple))
        .args(BUILTINS_OPTIONS);
    shell::run(
        &mut configure,
        &format!("cmake configure of the builtins for {}", arch.name),
    )?;

    let mut compile = Command::new("cmake");
    compile
        .arg("--build")
        .arg(&build)
        .args(["--target", "builtins"]);
    shell::run(
        &mut compile,
        &format!("cmake build of the builtins for {}", arch.name),
    )?;

    let archive = build.join("lib").join(arch.triple).join(BUILTINS_LIBRARY);
    let installed = prefix.join("lib").join(BUILTINS_LIBRARY);
    fs::copy(&archive, &installed)
        .with_context(|| format!("Failed to copy {} to the sysroot", archive.display()))?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stamp(musl: &Pin, arch: &GuestFlags) -> String {
        let tools = Tools {
            clang: "18.1.3".to_string(),
            cmake: "cmake version 3.28.3".to_string(),
            make: "GNU Make 4.3".to_string(),
            archiver: "ar".to_string(),
        };

        stamp_for(musl, &LLVM_RELEASE, &tools, arch)
    }

    #[test]
    fn an_architecture_without_guest_flags_is_named_in_the_error() {
        assert!(guest_flags("aarch64").is_ok());
        let error = guest_flags("riscv64").err().unwrap().to_string();
        assert!(error.contains("`riscv64`"), "{error}");
    }

    #[test]
    fn the_stamp_follows_the_musl_release_and_the_arch_flags() {
        let other_musl = Pin::Archive {
            url: "https://example.invalid/musl.tar.gz",
            sha256: "0",
            format: Format::TarGz,
            members: &[],
        };
        let arch = &GUEST_FLAGS[0];
        let other_flags = GuestFlags {
            name: arch.name,
            triple: arch.triple,
            cflags: &["-march=armv8.1-a"],
        };

        let pinned = stamp(&MUSL_RELEASE, arch);
        assert_ne!(pinned, stamp(&other_musl, arch));
        assert_ne!(pinned, stamp(&MUSL_RELEASE, &other_flags));
    }
}
