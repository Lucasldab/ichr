//! Launcher: compose JVM command, spawn Minecraft, drain stdio.
//!
//! Layered:
//!   * Pure composition (`command`, `substitute`, `classpath`, `offline`,
//!     `argfile`) -- synchronous functions, no I/O, unit-testable on
//!     fixtures.
//!   * IO layer (`spawn`, `service`) -- async, owns process lifecycle,
//!     drains stdio to the per-instance log file, updates the manifest.

pub mod argfile;
pub mod classpath;
pub mod command;
pub mod offline;
pub mod service;
pub mod spawn;
pub mod substitute;

pub use crate::auth::AuthContext;
