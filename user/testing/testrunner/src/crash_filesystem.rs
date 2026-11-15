#![no_std]
#![no_main]

extern crate alloc;

use component_abi::Attributes;
use component_startup::{SessionError, component_manifest};
use filesystem_abi::file_system;
use filesystem_server::serve_volumes;
use runtime::{FAILED_EXIT_CODE, exit};
use syscall::{Handle, USER_VA_END, kind};

mod probed_ram;

use probed_ram::{Probe, ProbedRam};

component_manifest! {
    exports: [file_system::Protocol => [{ fs = "crash" }]],
}

const BUILD_KEY: &[u8] = b"build";
const REFUSED_ONCE: &[u8] = b"refused-once";

struct Crash;

impl Probe for Crash {
    fn renamed(&self) {
        kill_process_by_fault()
    }
}

#[allow(unsafe_code)]
fn kill_process_by_fault() -> ! {
    let unmapped = USER_VA_END as *const u64;
    // SAFETY: адрес намеренно недоступен из EL0 - фикстура проверяет завершение процесса ядром.
    unsafe {
        unmapped.read_volatile();
    }
    exit(FAILED_EXIT_CODE)
}

#[program_entry::component]
fn run(parent: Handle<kind::Port>) -> filesystem_server::Result<()> {
    // Первая заявка с `build=refused-once` получает отказ построителя, следующие строят том.
    let mut refused = false;
    let backend = async move |attributes: Attributes<'_>| {
        if !refused && attributes.value(BUILD_KEY) == Some(REFUSED_ONCE) {
            refused = true;
            return Err(SessionError::Refused);
        }
        Ok(ProbedRam::new(Crash))
    };
    let Err(error) = serve_volumes(parent, backend);
    Err(error)
}
