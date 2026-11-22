//! Обработчик Linux-процесса - первая программа каждого процесса персональности Linux.
//!
//! Обработчик получает у сервера блок запуска с программой, размещает её сегменты, собирает
//! начальный стек, регистрирует себя обработчиком исключений потока и входит в программу.
//! Вызовы и исключения гостя приходят ему кадрами. Место вызова внутри образа после первого
//! вызова ведёт в заглушку, и следующий вызов с него исполняется без входа в ядро.
//! Вывод гостя в стандартные потоки обработчик передаёт серверу, файлы гостя открывает клиентом
//! файловой системы. Отказ любого шага старта завершает процесс кодом
//! [`START_FAILED_EXIT_CODE`].
#![no_std]
#![no_main]
#![feature(thread_local)]

extern crate alloc;

#[cfg(target_arch = "aarch64")]
mod aarch64;
mod calls;
mod comm;
mod descriptors;
mod directory;
mod filesystem;
mod guest;
mod layout;
mod memory;
mod signals;
mod start;
mod stubs;
mod threads;

#[cfg(target_arch = "aarch64")]
use aarch64 as arch;
use kernel_objects::Port;
use runtime::ExitCode;

const START_FAILED_EXIT_CODE: u32 = 127;

#[program_entry::process]
fn run(server: &Port) -> ExitCode {
    let start::Failed = start::enter(server);

    ExitCode::from(START_FAILED_EXIT_CODE)
}
