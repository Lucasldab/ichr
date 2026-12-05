//! Background task system. `TaskManager` owns a bounded semaphore and a
//! progress channel; each job receives a `CancellationToken` so the TUI
//! can cancel individual work without touching the rest.

pub mod cancel;
pub mod job;
pub mod manager;

pub use cancel::CancellationToken;
pub use job::{JobId, TaskEvent, TaskResult};
pub use manager::TaskManager;

/// Default maximum concurrent jobs. Sized for the download
/// semaphore and to keep downloads bounded.
pub const DEFAULT_MAX_CONCURRENT: usize = 8;
