//! Now Playing Tracker: a tray app that keeps a record of what Apple Music for Windows
//! is playing, so the last song survives crashes, shutdowns and power cuts.

#![cfg_attr(not(test), windows_subsystem = "windows")]
// The Windows-only parts are left out elsewhere, which leaves some helpers unused.
#![cfg_attr(not(windows), allow(dead_code))]

mod matching;
mod model;
mod musicdb;
mod settings;
mod store;
mod util;

#[cfg(windows)]
mod app;
#[cfg(windows)]
mod autostart;
#[cfg(windows)]
mod lookup;
#[cfg(windows)]
mod tracker;

#[cfg(windows)]
fn main() {
    app::run();
}

/// The logic modules build anywhere so their tests can run on any machine.
#[cfg(not(windows))]
fn main() {
    eprintln!("Now Playing Tracker runs on Windows only.");
}
