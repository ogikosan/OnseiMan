//! OnseiMan の OS ごとの仕組み（Windows / macOS）を共通の口で包む。

pub mod audio_mute;
pub mod beep;
pub mod binding;
pub mod caret;
pub mod clipboard;
pub mod hotkey;
pub mod overlay;
pub mod paste;
pub mod recorder;
pub mod secret_store;
pub mod startup;
pub mod tray;
pub mod uia_watcher;
pub mod watchdog;
pub mod window;
