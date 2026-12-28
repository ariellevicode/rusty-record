//! Rusty Record core.
//!
//! Everything in this crate is UI-agnostic so it can be reused by the desktop
//! app today and a mobile (Tauri Android/iOS) build later.

pub mod db;
pub mod decode;
pub mod direct;
pub mod downloader;
pub mod links;
pub mod models;
pub mod player;
pub mod proc;
pub mod session;
pub mod settings;
pub mod tools;
mod track;
pub mod util;

pub use db::Db;
pub use models::*;
pub use player::{Player, PlayerState, Repeat};
pub use session::{Session, SessionSaver};
pub use settings::Settings;
