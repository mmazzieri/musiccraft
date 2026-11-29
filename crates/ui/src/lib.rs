//! The MusicCraft window. The layout follows the conventions music-library programs share: a
//! header with the controls and what is playing, a sidebar, and the songs. Every shape, icon
//! and colour is drawn here.
#![forbid(unsafe_code)]
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unimplemented,
    clippy::todo,
    clippy::unreachable
)]

mod albums;
mod app;
mod chooser;
mod dialogs;
mod fonts;
mod header;
mod i18n;
mod icons;
mod menus;
mod services;
mod sidebar;
mod software;
mod table;
mod theme;
mod views;

pub use app::{App, Options, View};
pub use software::check_drawing;

/// Hands files to the window already open on this computer; true when it took them.
pub fn hand_over(files: &[std::path::PathBuf]) -> bool {
    musiccraft_engine::settings::data_dir().is_some_and(|dir| musiccraft_engine::handoff::hand_over(&dir, files))
}
