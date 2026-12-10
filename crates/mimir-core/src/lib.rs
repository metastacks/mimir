//! `mimir-core`: Portable, OS-agnostic domain types, traits, event bus, config,
//! and embedded SQLite + FTS5 persistence for Mimir (`SPEC-00`).
//!
//! Boundary invariant (`REQ-ARCH-01`): `mimir-core` has zero UI, audio-driver, or
//! macOS-only dependencies so it compiles across macOS, Linux, and Android.

pub mod build_info;
pub mod bus;
pub mod config;
pub mod events;
pub mod guard_types;
pub mod ids;
pub mod store;
pub mod traits;

pub use build_info::{current_build_info, BuildInfo};
pub use bus::EventBus;
pub use config::{MimirConfig, RuntimeAudioTuning, RuntimeBrainTuning};
pub use events::*;
pub use guard_types::{GuardVerdict, GuardedText, RedactionKind};
pub use ids::*;
pub use store::MimirStore;
pub use traits::*;
