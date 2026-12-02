//! Repository-only supervisor for real Akibiyori preview processes.

mod inputs;
mod process;
mod proxy;
mod supervisor;

pub use supervisor::{Options, RunEvent, run};
