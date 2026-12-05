//! Mojang protocol: version manifest, version JSON, asset index, library schema.
//!
//! Pure types + pure logic only (args/inherits/natives/rules/types).
//! HTTP client and disk cache live in client.rs and cache.rs respectively.

pub mod args;
pub mod cache;
pub mod client;
pub mod inherits;
pub mod natives;
pub mod rules;
pub mod types;

pub use types::{
    ArgValue, ArgumentEntry, Arguments, AssetIndex, AssetIndexFile, AssetObject, ConditionalArg,
    DownloadArtifact, ExtractConfig, JavaVersion, LatestVersions, Library, LibraryArtifact,
    LibraryDownloads, LoggingClient, LoggingConfig, LoggingFile, OsRule, Rule, VersionDownloads,
    VersionEntry, VersionJson, VersionManifest,
};
