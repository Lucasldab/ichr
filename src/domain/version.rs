//! Minecraft version domain types.
//!
//! The canonical schema types live in `crate::mojang::types`.
//! The legacy `McVersion` / `VersionType` placeholders are retained only
//! for older tests that import them from here.

pub use crate::mojang::{VersionEntry, VersionManifest};

/// Legacy placeholder retained for test compatibility. New code
/// should use `mojang::VersionEntry` directly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VersionType {
    Release,
    Snapshot,
    OldBeta,
    OldAlpha,
}

/// Legacy placeholder retained for test compatibility.
#[derive(Debug, Clone)]
pub struct McVersion {
    pub id: String,
    pub version_type: VersionType,
}
