#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
mod ffi;
mod models;
mod net;
mod platform;
mod storage;

use net::{catalog, fckcensor, lyrics, sources, yandex};
use platform::{hotkeys, media};
use storage::{cache, db, local};

slint::include_modules!();

#[path = "main/mod.rs"]
mod app;

fn main() -> Result<(), slint::PlatformError> {
    #[cfg(windows)]
    unsafe {
        if std::env::var_os("SLINT_DESTROY_WINDOW_ON_HIDE").is_none() {
            std::env::set_var("SLINT_DESTROY_WINDOW_ON_HIDE", "1");
        }
    }
    app::run()
}
