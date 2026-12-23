//! galahub-core — the Tauri-free core of the GalaHub GPUI rework.
//!
//! Everything here is UI-agnostic Rust: paths, the SQLite store, downloads,
//! source resolvers and so on. Modules are ported from the Tauri crate at
//! `E:/MediaHub/src-tauri/src` one at a time, keeping their unit tests; see
//! `docs/PORT-PLAN.md` for the order and the rules.

pub mod adblock;
pub mod cinejoy;
pub mod db;
pub mod downloads;
pub mod downloads_glue;
pub mod downloads_runner;
pub mod movy;
pub mod mpv_ipc;
pub mod mpv_window;
pub mod organize;
pub mod paths;
pub mod player;
pub mod poster_store;
pub mod posters;
pub mod subtitles;
pub mod system;
pub mod writes;
