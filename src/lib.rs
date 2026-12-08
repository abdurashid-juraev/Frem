#![cfg_attr(not(test), deny(clippy::unwrap_used))]

pub mod capture;
pub mod config;
pub mod coord;
pub mod daemon;
pub mod draw;
pub mod geometry;
pub mod interaction;
pub mod linux_desktop;
pub mod mp4_muxer;
pub mod recorder;
pub mod recording_curtain;
pub mod state;
pub mod updater;
#[cfg(target_os = "linux")]
pub mod wayland_capture;
#[cfg(target_os = "linux")]
pub mod wayland_recorder;
#[cfg(target_os = "windows")]
pub mod windows_capture;
pub mod windows_platform;
