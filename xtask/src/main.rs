//! Команды сборки и проверок проекта: загрузочный образ устройства, образ userland, прогоны
//! под QEMU, линты и статические проверки рабочего дерева.
//!
//! Список команд с их аргументами отдаёт `cargo xtask --help`.

#![allow(clippy::std_instead_of_core)]

mod artifacts;
mod build;
mod check;
mod context;
mod ext4_images;
mod fetch;
mod fmt;
mod fuzz;
mod guest;
mod layers;
mod libc_src;
mod lint;
mod qemu_test;
mod race;
mod shell;
mod similarity;
mod sources;
mod spec;
mod std_src;
mod style;
mod third_party;
mod userland;

use std::{path::PathBuf, process::ExitCode};

use anyhow::Result;
use clap::{Parser, Subcommand};
use userland_image_tool::ExtraFile;

use crate::{
    build::BuildArgs, check::CheckArgs, lint::ClippyArgs, similarity::SimilarityArgs,
    style::StyleArgs,
};

const STD_VERIFY_ARGS: [&str; 4] = ["build", "--release", "--package", "hello-std"];

#[derive(Parser)]
#[command(name = "xtask")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Run the main checks over the working tree
    Check(CheckArgs),
    /// Build the kernel for a device
    Build(BuildArgs),
    /// Run the testrunner integration tests on the spec machine
    QemuTest {
        /// Run only the tests whose path contains this substring
        filter: Option<String>,
        /// Timeout in seconds
        #[arg(long, default_value_t = 120)]
        timeout: u64,
        /// Device spec to run against
        #[arg(long, default_value = qemu_test::DEFAULT_SPEC)]
        spec: PathBuf,
        /// Print the given number of slowest tests of each pass
        #[arg(long, default_value_t = 0)]
        durations: usize,
    },
    /// Run the userspace benchmarks on the spec machine
    Bench {
        /// Run only the benchmarks whose path contains this substring
        filter: Option<String>,
        /// Timeout in seconds
        #[arg(long, default_value_t = 120)]
        timeout: u64,
        /// Device spec to run against
        #[arg(long, default_value = qemu_test::DEFAULT_SPEC)]
        spec: PathBuf,
    },
    /// Run reproducible userspace stress tests in QEMU
    Stress {
        /// First deterministic seed
        #[arg(long, default_value_t = 1)]
        seed: u64,
        /// Number of consecutive seeds
        #[arg(long, default_value_t = 4)]
        seeds: u64,
        /// Operations generated for each seed
        #[arg(long, default_value_t = 64)]
        steps: u64,
        /// Operations in one epoch of a seed
        #[arg(long, default_value_t = 16)]
        epoch: u64,
        /// Index of this shard of the seed range
        #[arg(long, default_value_t = 0)]
        shard: u64,
        /// Number of shards the seed range is split into
        #[arg(long, default_value_t = 1)]
        shards: u64,
        /// CPUs of the QEMU machine and threads of each parallel stress test
        #[arg(long, default_value_t = 4)]
        cpus: u64,
        /// Memory of the QEMU machine in MiB
        #[arg(long, default_value_t = 512)]
        memory: u64,
        /// Timeout in seconds
        #[arg(long, default_value_t = 120)]
        timeout: u64,
    },
    /// Run host concurrency tests under ThreadSanitizer
    Race,
    /// Run one bounded libFuzzer target
    Fuzz {
        /// Fuzz target name, as listed by `cargo fuzz list --fuzz-dir fuzz`
        target: String,
        /// Maximum fuzzing time in seconds
        #[arg(long, default_value_t = 60)]
        seconds: u64,
    },
    /// Build userland.img from a TOML image manifest
    BuildUserland {
        /// Relative path to the image manifest
        #[arg(long, default_value = "user/system/rootkeeper/image.toml")]
        image: PathBuf,
        /// Registered architecture to build for; default is the first registered one
        #[arg(long, value_name = "NAME")]
        arch: Option<String>,
        /// Extra image file as 'path=source'; repeat for several files
        #[arg(long = "file", value_name = "PATH=SOURCE")]
        files: Vec<ExtraFile>,
    },
    /// Run cargo in the userspace workspace, against the patched `std` sources
    Userland {
        /// cargo arguments, for example `clippy --workspace -- -D warnings`
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, num_args = 1..)]
        args: Vec<String>,
    },
    /// Run rustfmt over the root workspace and every detached one
    Fmt {
        /// Report the files that need formatting instead of rewriting them
        #[arg(long)]
        check: bool,
    },
    /// Check the layer rules between workspace crates
    CheckLayers,
    /// Run clippy over every workspace by its build profile
    Clippy(ClippyArgs),
    /// Run the host tests of every workspace whose profile has them
    Test,
    /// Run rustdoc over every workspace by its build profile
    Doc,
    /// Materialize the patched `std` sources under target/std-src
    StdSrc {
        /// Rebuild the tree even when the overlay and the toolchain are unchanged
        #[arg(long)]
        force: bool,
        /// Build the image program that runs on `std` to prove the tree works
        #[arg(long)]
        verify: bool,
        /// Verify for the named architecture only; default is every registered one
        #[arg(long, value_name = "NAME", requires = "verify")]
        arch: Option<String>,
    },
    /// Build the pinned picolibc under target/libc-sysroot for every registered architecture
    LibcSrc {
        /// Rebuild the library even when the release, clang and flags are unchanged
        #[arg(long)]
        force: bool,
    },
    /// Build the pinned musl and compiler-rt builtins under target/guest-sysroot for guest programs
    GuestSysroot {
        /// Rebuild the library even when the releases, tools and flags are unchanged
        #[arg(long)]
        force: bool,
    },
    /// Fetch the pinned third-party sources and data under target/third-party
    ThirdParty {
        /// Prepare every entry again even when its pin is unchanged
        #[arg(long)]
        force: bool,
    },
    /// Check the code style conventions
    Style(StyleArgs),
    /// Check the duplicate functions against the accepted baseline
    Similarity(SimilarityArgs),
}

fn main() -> Result<ExitCode> {
    let cli = Cli::parse();

    match cli.command {
        Commands::Check(args) => {
            let code = check::run(&args)?;
            if code != 0 {
                return Ok(ExitCode::from(code));
            }
        }
        Commands::Build(args) => build::run(args)?,
        Commands::QemuTest {
            filter,
            timeout,
            spec,
            durations,
        } => qemu_test::qemu_test(timeout, &spec, filter.as_deref(), durations)?,
        Commands::Bench {
            filter,
            timeout,
            spec,
        } => qemu_test::qemu_bench(timeout, &spec, filter.as_deref())?,
        Commands::Stress {
            seed,
            seeds,
            steps,
            epoch,
            shard,
            shards,
            cpus,
            memory,
            timeout,
        } => qemu_test::qemu_stress(qemu_test::StressRun {
            seed,
            seeds,
            steps,
            epoch,
            shard,
            shards,
            machine: qemu_test::Machine {
                cpus,
                memory_mib: memory,
            },
            timeout,
        })?,
        Commands::Race => race::run()?,
        Commands::Fuzz { target, seconds } => fuzz::run(&target, seconds)?,
        Commands::BuildUserland { image, arch, files } => {
            let output = userland::build_standalone_image(&image, arch.as_deref(), &files)?;
            println!("Done: {}", output.display());
        }
        Commands::Userland { args } => userland::run(&args)?,
        Commands::Fmt { check } => fmt::run(check)?,
        Commands::CheckLayers => layers::run()?,
        Commands::Clippy(args) => lint::clippy(&args)?,
        Commands::Test => lint::test()?,
        Commands::Doc => lint::doc()?,
        Commands::StdSrc {
            force,
            verify,
            arch,
        } => {
            std_src::run(force)?;
            if verify {
                // Оверлей обязан не только ложиться, но и давать дерево, из которого
                // собирается программа образа, под системным таргетом каждой архитектуры.
                let root = context::project_root();
                let registry = layers::arch_registry(&root)?;
                let selected: Vec<&layers::ArchEntry> = match &arch {
                    Some(name) => vec![layers::registered(name, &registry)?],
                    None => registry.iter().collect(),
                };
                for entry in selected {
                    userland::run_for_arch(entry, &STD_VERIFY_ARGS.map(String::from))?;
                }
            }
        }
        Commands::LibcSrc { force } => libc_src::run(force)?,
        Commands::GuestSysroot { force } => guest::run(force)?,
        Commands::ThirdParty { force } => third_party::run(force)?,
        Commands::Similarity(args) => similarity::run(args)?,
        Commands::Style(args) => {
            let code = style::run(args)?;
            if code != 0 {
                return Ok(ExitCode::from(u8::try_from(code).unwrap_or(1)));
            }
        }
    }

    Ok(ExitCode::SUCCESS)
}
