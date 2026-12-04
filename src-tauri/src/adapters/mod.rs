//! Independent, read-only adapters for the pinned Cockpit storage and usage protocol.
//! Protocol references are recorded in docs/UPSTREAM.md; no upstream implementation is imported.
pub mod cockpit;
pub mod usage;

pub mod source;

pub mod providers;
pub mod sources;
pub mod antigravity_local;
pub mod codex_local;
