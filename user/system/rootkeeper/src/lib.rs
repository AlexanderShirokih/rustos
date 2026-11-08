//! Поднимает композицию образа и служит родителем её записей.
//!
//! [`run`] принимает handle bootstrap-порта от ядра и возвращает код завершения процесса
//! [`Stopped`].
#![no_std]

extern crate alloc;

mod boot;
mod builtin;
mod catalog;
mod component;
mod features;
mod importers;
mod records;
pub mod relay;
mod searches;
mod server;
mod system;

pub use boot::{BootFailure, run};
pub use component::{Component, ImporterRequirement};
pub use searches::{SEARCH_LIMITS, SearchLimits};
pub use server::serve;
pub use system::{
    AddFailure, BUDGET_RETURN_TIMEOUT, BudgetFailure, ImporterRefusal, RecordState, RootSystem,
    Stopped, SystemImage,
};
