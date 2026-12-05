//! CurseForge for Studios REST API v1 client (sub-submodule).

pub mod api_key;
pub mod client;
pub mod error;
pub mod filter;
pub mod installer;
pub mod service;
pub mod types;
pub mod url;

pub use client::CurseForgeClient;
pub use error::CurseForgeError;
pub use service::CurseForgeService;
