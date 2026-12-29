#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
// Item 7: deny unwrap_used for all non-test code.
#![cfg_attr(not(test), deny(clippy::unwrap_used))]

mod cli;
mod clipboard;
mod keyboard;

use cli::{parse_cli_args, spawn_detached_daemon_and_send, CliAction};
use clipboard::{ClipboardService, SystemClipboard};
#[cfg(target_os = "windows")]
use frem::windows_platform;
use frem::{
    capture, config, coord,
    daemon::{self, DaemonInitResult, IpcCommand},
    draw::{self, Tool},
    geometry,
    interaction::{self, SelectionMachine},
    linux_desktop,
    recorder::{self, RecorderController, RecordingRegion},
    recording_curtain::{
        CurtainGeometry, CurtainVisualState, RecordingBarCallbacks, RecordingCurtain,
    },
    state::{AppState, SelectionRect},
    updater,
};
use image::RgbaImage;
use parking_lot::Mutex;
use rfd::{MessageButtons, MessageDialog, MessageLevel};
use slint::winit_030::WinitWindowAccessor;
use slint::{PhysicalPosition, PhysicalSize};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use zeroize::Zeroize;

#[allow(clippy::unwrap_used)]
mod ui {
    slint::include_modules!();
}
use ui::*;

use capture::MAX_SAFE_TEXTURE_DIM;

/// Converts a physical bounding-box preview buffer into `preview-image` on the overlay.
fn sync_preview_layer(overlay: &OverlayWindow, bx: u32, by: u32, bw: u32, bh: u32, rgba: &[u8]) {
    let mut buffer = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(bw, bh);
    let dst = buffer.make_mut_bytes();
    let len = dst.len().min(rgba.len());
    dst[..len].copy_from_slice(&rgba[..len]);
    let img = slint::Image::from_rgba8(buffer);

    let scale = overlay.window().scale_factor();
    let (lx, ly, lw, lh) = coord::physical_to_logical_rect(bx as i32, by as i32, bw, bh, scale);

    overlay.set_preview_image(img);
    overlay.set_preview_x(lx);
    overlay.set_preview_y(ly);
    overlay.set_preview_w(lw);
    overlay.set_preview_h(lh);
}

/// Clears the live preview layer without touching `background-image`.
fn clear_preview_layer(overlay: &OverlayWindow) {
    overlay.set_preview_image(slint::Image::default());
    overlay.set_preview_x(0.0);
    overlay.set_preview_y(0.0);
    overlay.set_preview_w(0.0);
    overlay.set_preview_h(0.0);
}

/// Synchronizes `background-image` (or `bg-tiles` if the frame exceeds `MAX_SAFE_TEXTURE_DIM`)
/// with an in-memory RGBA buffer. Called ONLY on capture, commit, undo, or redo.
fn sync_overlay(overlay_weak: &slint::Weak<OverlayWindow>, img: &RgbaImage) {
    let Some(overlay) = overlay_weak.upgrade() else {
        return;
    };
    let (w, h) = img.dimensions();
    if w <= MAX_SAFE_TEXTURE_DIM && h <= MAX_SAFE_TEXTURE_DIM {
        overlay.set_bg_tiles(slint::ModelRc::default());
        overlay.set_background_image(capture::rgba_to_slint_image(img));
        return;
    }

    let scale = overlay.window().scale_factor();
    let mut tiles = Vec::new();
    for ty in (0..h).step_by(MAX_SAFE_TEXTURE_DIM as usize) {
        let th = MAX_SAFE_TEXTURE_DIM.min(h - ty);
        for tx in (0..w).step_by(MAX_SAFE_TEXTURE_DIM as usize) {
            let tw = MAX_SAFE_TEXTURE_DIM.min(w - tx);
            let sub = image::imageops::crop_imm(img, tx, ty, tw, th).to_image();
            let tile_img = capture::rgba_to_slint_image(&sub);
            let (lx, ly, lw, lh) =
                coord::physical_to_logical_rect(tx as i32, ty as i32, tw, th, scale);
            tiles.push(ImageTile {
                img: tile_img,
                x: lx,
                y: ly,
                w: lw,
                h: lh,
            });
        }
    }
    overlay.set_background_image(slint::Image::default());
    overlay.set_bg_tiles(slint::ModelRc::new(slint::VecModel::from(tiles)));
}

/// Configures the winit backend on Linux so every Slint window advertises
/// `app_id = "frem"` / `WM_CLASS = "frem"` matching `frem.desktop`,
/// preventing GNOME Shell from showing an "Unknown" icon in the taskbar.
#[cfg(target_os = "linux")]
fn init_linux_winit_app_id(software_renderer: bool) {
    use slint::winit_030::winit::platform::wayland::WindowAttributesExtWayland;
    use slint::winit_030::winit::platform::x11::WindowAttributesExtX11;

    let mut selector = slint::BackendSelector::new()
        .backend_name("winit".into())
        .with_winit_window_attributes_hook(|attrs| {
            let attrs = WindowAttributesExtWayland::with_name(attrs, "frem", "frem");
            WindowAttributesExtX11::with_name(attrs, "frem", "frem")
        });
    if software_renderer {
        selector = selector.renderer_name("software".into());
    }
    let _ = selector.select();
}

/// Creates the Slint overlay window with automatic fallback to the software renderer
/// if the default GL context cannot be created (VM, RDP, or old drivers).
fn create_overlay_with_fallback() -> Result<OverlayWindow, slint::PlatformError> {
    #[cfg(target_os = "linux")]
    init_linux_winit_app_id(false);

    match OverlayWindow::new() {
        Ok(win) => Ok(win),
        Err(err) => {
            eprintln!(
                "Frem: Default renderer failed ({}), falling back to software renderer.",
                err
            );
            #[cfg(target_os = "linux")]
            init_linux_winit_app_id(true);
            #[cfg(not(target_os = "linux"))]
            let _ = slint::BackendSelector::new()
                .renderer_name("software".into())
                .select();
            OverlayWindow::new()
        }
    }
}

/// Reports current process RSS memory (best-effort) after dismissing buffers.
fn report_memory_after_dismiss() {
    recorder::trim_process_memory();
    #[cfg(target_os = "linux")]
    {
        if let Ok(statm) = std::fs::read_to_string("/proc/self/statm") {
            if let Some(rss_pages) = statm
                .split_whitespace()
                .nth(1)
                .and_then(|s| s.parse::<u64>().ok())
            {
                let rss_mb = (rss_pages * 4096) as f64 / (1024.0 * 1024.0);
                eprintln!("Frem: Dismissed buffers; process RSS = {:.1} MiB", rss_mb);
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("Frem: Dismissed and released all image buffers.");
    }
}

/// Updates Slint tool, thickness, active color, and undo/redo availability from AppState.
fn sync_tool_and_history_ui(overlay: &OverlayWindow, state: &AppState) {
    let c = state.active_color();
    overlay.set_active_draw_color(slint::Color::from_argb_u8(255, c[0], c[1], c[2]));
    overlay.set_active_thickness(state.active_thickness());
    overlay.set_text_font_size(state.thickness_for(Tool::Text) as f32);
    overlay.set_can_undo(state.can_undo());
    overlay.set_can_redo(state.can_redo());
}

/// Updates Slint selection properties and dual toolbar layout from current AppState
fn sync_selection_to_overlay(overlay: &OverlayWindow, state: &AppState) {
    let scale = overlay.window().scale_factor();
    let frame_w = state.raw_base.width();
    let frame_h = state.raw_base.height();

    let (lx, ly, lw, lh) = coord::physical_to_logical_rect(
        state.selection.x,
        state.selection.y,
        state.selection.w,
        state.selection.h,
        scale,
    );

    overlay.set_sel_x(lx);
    overlay.set_sel_y(ly);
    overlay.set_sel_w(lw);
    overlay.set_sel_h(lh);

    let is_selecting = state.machine == SelectionMachine::Selecting;
    let has_selection = state.machine != SelectionMachine::Idle && !state.selection.is_empty();

    overlay.set_is_selecting(is_selecting);
    overlay.set_has_selection(has_selection);

    if has_selection || is_selecting {
        overlay.set_dimension_text(format!("{} x {}", state.selection.w, state.selection.h).into());
    } else {
        overlay.set_dimension_text("".into());
    }

    if state.machine == SelectionMachine::Selected && !state.selection.is_empty() {
        let screen_logical = (
            coord::physical_to_logical(frame_w as f32, scale),
            coord::physical_to_logical(frame_h as f32, scale),
        );
        let sel_logical = interaction::RectF {
            x: lx,
            y: ly,
            w: lw,
            h: lh,
        };
        if overlay.get_overlay_mode() == OverlayMode::RecordSelect {
            let (bx, by) = interaction::calculate_single_bar_position(
                sel_logical,
                screen_logical,
                (320.0, 46.0),
            );
            overlay.set_horiz_toolbar_x(bx);
            overlay.set_horiz_toolbar_y(by);
            overlay.set_show_toolbars(true);
        } else {
            let vert_size = (48.0, 500.0);
            let horiz_size = (200.0, 46.0);

            let pos = interaction::calculate_toolbar_positions(
                sel_logical,
                screen_logical,
                vert_size,
                horiz_size,
            );

            overlay.set_vert_toolbar_x(pos.vert.0);
            overlay.set_vert_toolbar_y(pos.vert.1);
            overlay.set_horiz_toolbar_x(pos.horiz.0);
            overlay.set_horiz_toolbar_y(pos.horiz.1);
            overlay.set_show_toolbars(true);
        }
    } else {
        overlay.set_show_toolbars(false);
    }
}

/// Maps an interaction resize handle to its corresponding cursor identifier
fn cursor_for_handle(handle: interaction::Handle) -> &'static str {
    match handle {
        interaction::Handle::TopLeft | interaction::Handle::BottomRight => "nwse-resize",
        interaction::Handle::TopRight | interaction::Handle::BottomLeft => "nesw-resize",
        interaction::Handle::Top | interaction::Handle::Bottom => "ns-resize",
        interaction::Handle::Left | interaction::Handle::Right => "ew-resize",
    }
}

/// Positions the overlay window precisely over the target monitor,
/// resets OS-level cascading offsets, and reveals the window.
fn position_and_show_overlay(overlay: &OverlayWindow, x: i32, y: i32, width: u32, height: u32) {
    let window = overlay.window();

    #[cfg(target_os = "linux")]
    let is_wayland = linux_desktop::is_wayland_session();
    #[cfg(not(target_os = "linux"))]
    let is_wayland = false;

    if is_wayland {
        // Wayland xdg-toplevel does not support global positioning or always-on-top;
        // show first so the surface maps cleanly, then enter fullscreen and request focus.
        if let Err(e) = overlay.show() {
            eprintln!("Frem: overlay show error: {}", e);
        }
        window.set_fullscreen(true);
        let _ = window.with_winit_window(|w| {
            w.focus_window();
        });
    } else {
        window.set_position(PhysicalPosition::new(x, y));
        window.set_size(PhysicalSize::new(width, height));
        if let Err(e) = overlay.show() {
            eprintln!("Frem: overlay show error: {}", e);
        }
        // Reinforce position post-show to eliminate OS cascading/DWM shadow drift on repeat toggles
        window.set_position(PhysicalPosition::new(x, y));
        window.set_size(PhysicalSize::new(width, height));

        #[cfg(target_os = "windows")]
        windows_platform::setup_overlay_window(overlay.window());
        #[cfg(target_os = "linux")]
        linux_desktop::setup_x11_overlay_window_for(overlay.window());
    }
}

/// Returns whether capture retries should be attempted (disabled on Wayland so
/// the XDG Desktop Portal permission dialog is not spammed every 150 ms).
fn should_retry_capture(is_wayland: bool) -> bool {
    !is_wayland
}

static CAPTURE_IN_PROGRESS: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

struct CaptureInProgressGuard;

impl Drop for CaptureInProgressGuard {
    fn drop(&mut self) {
        CAPTURE_IN_PROGRESS.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Captures raw RGBA screen bytes with retry + backoff ONLY for transient failures
/// (1 gentle retry on Wayland for portal key-grab contention; 2 retries on X11/Windows
/// for display mode switches or UAC transitions). Intentional user cancellations and
/// hard permission errors abort immediately without retrying.
fn capture_raw_with_retry() -> Result<capture::RawCapturedFrame, capture::CaptureError> {
    #[cfg(target_os = "linux")]
    let is_wayland = linux_desktop::is_wayland_session();
    #[cfg(not(target_os = "linux"))]
    let is_wayland = false;

    let backoffs: &[u64] = if should_retry_capture(is_wayland) {
        &[100, 250]
    } else {
        // Single gentle retry on Wayland for transient portal key-grab contention.
        &[220]
    };

    let mut last_err =
        capture::CaptureError::BackendUnavailable("Screen capture did not execute.".to_string());
    for attempt in 0..=backoffs.len() {
        match capture::capture_raw_screen() {
            Ok(raw) => return Ok(raw),
            Err(e) => {
                if !e.is_retryable() {
                    return Err(e);
                }
                last_err = e;
                if let Some(&delay_ms) = backoffs.get(attempt) {
                    std::thread::sleep(std::time::Duration::from_millis(delay_ms));
                }
            }
        }
    }
    Err(last_err)
}

/// Captures the screen with retry + backoff, returning a UI-ready `CapturedFrame`.
fn capture_with_retry() -> Result<capture::CapturedFrame, capture::CaptureError> {
    Ok(capture::frame_from_raw(capture_raw_with_retry()?))
}

fn show_error_dialog_blocking(title: &str, message: &str) {
    eprintln!("{}: {}", title, message);
    MessageDialog::new()
        .set_title(title)
        .set_description(message)
        .set_buttons(MessageButtons::Ok)
        .set_level(MessageLevel::Error)
        .show();
}

/// Non-blocking error dialog safe to call from the Slint UI event loop without freezing it.
fn show_error_dialog_async(title: &str, message: &str) {
    show_error_dialog_async_then(title, message, false);
}

/// Non-blocking error dialog that optionally quits the Slint event loop after dismissal.
fn show_error_dialog_async_then(title: &str, message: &str, quit_after: bool) {
    eprintln!("{}: {}", title, message);
    let title = title.to_string();
    let message = message.to_string();
    let _ = std::thread::Builder::new()
        .name("frem-err-dialog".into())
        .spawn(move || {
            MessageDialog::new()
                .set_title(&title)
                .set_description(&message)
                .set_buttons(MessageButtons::Ok)
                .set_level(MessageLevel::Error)
                .show();
            if quit_after {
                let _ = slint::invoke_from_event_loop(|| {
                    let _ = slint::quit_event_loop();
                });
            }
        });
}

/// Shows the hidden overlay again with its current capture, selection and annotations.
fn reshow_overlay(overlay: &OverlayWindow) {
    if daemon::is_overlay_active() {
        let _ = overlay.show();
        #[cfg(target_os = "windows")]
        windows_platform::setup_overlay_window(overlay.window());
    }
}

fn show_info_notification(title: &str, message: &str) {
    #[cfg(target_os = "linux")]
    {
        linux_desktop::spawn_and_reap(
            std::process::Command::new("notify-send").args(["-a", "Frem", title, message]),
        );
    }
    #[cfg(target_os = "windows")]
    {
        windows_platform::show_balloon_notification(title, message);
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        println!("{}: {}", title, message);
    }
}

fn run_guarded<F: FnOnce()>(label: &str, f: F) {
    if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        let msg = if let Some(s) = payload.downcast_ref::<&str>() {
            *s
        } else if let Some(s) = payload.downcast_ref::<String>() {
            s.as_str()
        } else {
            "unknown panic payload"
        };
        eprintln!("Frem: Recovered from panic in {}: {}", label, msg);
    }
}

fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "unknown".to_string());
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            *s
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.as_str()
        } else {
            "non-string panic payload"
        };
        let line = format!(
            "[{}] panic at {}: {}\n",
            chrono::Local::now().to_rfc3339(),
            location,
            payload
        );
        eprintln!("Frem panic: {}", line.trim_end());
        if let Some(base) = dirs::cache_dir().or_else(dirs::data_local_dir) {
            let log_dir = base.join("frem");
            if std::fs::create_dir_all(&log_dir).is_ok() {
                if let Ok(mut file) = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(log_dir.join("panic.log"))
                {
                    use std::io::Write;
                    let _ = file.write_all(line.as_bytes());
                }
            }
        }
    }));
}

/// Applies a freshly captured frame to `AppState` and reveals the overlay on the UI thread.
fn apply_captured_frame(
    overlay: &OverlayWindow,
    state_lock: &Arc<Mutex<Option<AppState>>>,
    frame: capture::CapturedFrame,
    record_select_mode: bool,
    perf_start: std::time::Instant,
    capture_ms: f64,
) {
    let perf_enabled = std::env::var_os("FREM_PERF").is_some();
    let mode = if record_select_mode {
        OverlayMode::RecordSelect
    } else {
        OverlayMode::Screenshot
    };

    let slint_img = frame.slint_image.clone();
    let (x, y, w, h) = (frame.x, frame.y, frame.width, frame.height);
    let mut guard = state_lock.lock();
    if let Some(state) = guard.as_mut() {
        state.reset(frame);
    } else {
        *guard = Some(AppState::new(frame));
    }
    drop(guard);

    daemon::set_overlay_active(true);
    clear_preview_layer(overlay);
    overlay.set_overlay_mode(mode);
    overlay.set_recording_fps(daemon::get_recording_fps().as_u32() as i32);
    overlay.set_rec_is_finalizing(false);
    overlay.set_rec_is_paused(false);
    overlay.set_is_selecting(false);
    overlay.set_has_selection(false);
    overlay.set_show_toolbars(false);
    overlay.set_sel_x(0.0);
    overlay.set_sel_y(0.0);
    overlay.set_sel_w(0.0);
    overlay.set_sel_h(0.0);
    overlay.set_dimension_text("".into());
    overlay.set_active_tool(Tool::Select.as_str_id().into());
    overlay.set_active_color_idx(0);
    overlay.set_active_thickness(0);
    overlay.set_text_font_size(config::TEXT_DEFAULT_SIZE as f32);
    overlay.set_can_undo(false);
    overlay.set_can_redo(false);
    overlay.set_show_color_picker(false);
    overlay.set_show_thickness_picker(false);
    overlay.set_text_editing(false);
    overlay.set_text_edit_value("".into());
    overlay.set_active_draw_color(slint::Color::from_argb_u8(
        255,
        config::PALETTE[0].rgba[0],
        config::PALETTE[0].rgba[1],
        config::PALETTE[0].rgba[2],
    ));
    overlay.set_loupe_enabled(cfg!(feature = "loupe"));
    overlay.set_loupe_visible(false);
    overlay.set_cursor_name("crosshair".into());

    // Position and show BEFORE tiled sync_overlay so scale_factor() reflects the target monitor's DPI.
    if let Some(img) = slint_img {
        overlay.set_bg_tiles(slint::ModelRc::default());
        overlay.set_background_image(img);
        position_and_show_overlay(overlay, x, y, w, h);
    } else {
        position_and_show_overlay(overlay, x, y, w, h);
        let overlay_weak = overlay.as_weak();
        let tiled_img = {
            let guard = state_lock.lock();
            guard.as_ref().map(|s| s.composited_image().clone())
        };
        if let Some(img) = tiled_img {
            sync_overlay(&overlay_weak, &img);
        }
    }
    overlay.invoke_focus_key_handler();
    if perf_enabled {
        let total_ms = perf_start.elapsed().as_secs_f64() * 1000.0;
        eprintln!(
            "[PERF] capture_ms={:.2} overlay_ready_ms={:.2} size={}x{}",
            capture_ms, total_ms, w, h
        );
    }
}

/// Starts screen capture on a background thread (never blocking the Slint/Wayland event loop)
/// with an atomic guard so rapid PrtSc repeats cannot collide on the XDG Screenshot portal.
fn trigger_capture_async(
    overlay_weak: slint::Weak<OverlayWindow>,
    state_lock: Arc<Mutex<Option<AppState>>>,
    record_select_mode: bool,
) {
    if daemon::is_recording_active() {
        return;
    }
    if daemon::is_overlay_active() {
        let mode = if record_select_mode {
            OverlayMode::RecordSelect
        } else {
            OverlayMode::Screenshot
        };
        let _ = overlay_weak.upgrade_in_event_loop(move |overlay| {
            run_guarded("focus_existing_overlay", || {
                overlay.set_overlay_mode(mode);
                overlay.set_recording_fps(daemon::get_recording_fps().as_u32() as i32);
                if let Some(state) = state_lock.lock().as_ref() {
                    sync_selection_to_overlay(&overlay, state);
                }
                if let Err(e) = overlay.show() {
                    eprintln!("Frem: overlay focus error: {}", e);
                }
                #[cfg(target_os = "windows")]
                windows_platform::setup_overlay_window(overlay.window());
                #[cfg(target_os = "linux")]
                if !linux_desktop::is_wayland_session() {
                    linux_desktop::setup_x11_overlay_window_for(overlay.window());
                }
            });
        });
        return;
    }

    if CAPTURE_IN_PROGRESS.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return;
    }

    std::thread::spawn(move || {
        let _guard = CaptureInProgressGuard;
        let perf_start = std::time::Instant::now();
        let res = capture_raw_with_retry();
        let capture_ms = perf_start.elapsed().as_secs_f64() * 1000.0;

        let _ = overlay_weak.upgrade_in_event_loop(move |overlay| {
            run_guarded("apply_async_capture", || {
                if daemon::is_recording_active() {
                    return;
                }
                match res {
                    Ok(raw) => {
                        let frame = capture::frame_from_raw(raw);
                        apply_captured_frame(
                            &overlay,
                            &state_lock,
                            frame,
                            record_select_mode,
                            perf_start,
                            capture_ms,
                        );
                    }
                    Err(e) => {
                        if e.is_canceled() {
                            eprintln!("Frem: Screen capture canceled by user.");
                        } else {
                            show_error_dialog_async("Frem — Capture Failed", &e.user_message());
                        }
                    }
                }
            });
        });
    });
}

/// Synchronous capture entry point used by `--oneshot` mode before entering the event loop.
fn perform_capture(
    overlay: &OverlayWindow,
    state_lock: &Arc<Mutex<Option<AppState>>>,
    record_select_mode: bool,
) -> bool {
    if daemon::is_recording_active() {
        return false;
    }
    let perf_start = std::time::Instant::now();
    match capture_with_retry() {
        Ok(frame) => {
            let capture_ms = perf_start.elapsed().as_secs_f64() * 1000.0;
            apply_captured_frame(
                overlay,
                state_lock,
                frame,
                record_select_mode,
                perf_start,
                capture_ms,
            );
            true
        }
        Err(e) => {
            if e.is_canceled() {
                eprintln!("Frem: Screen capture canceled by user.");
            } else {
                show_error_dialog_blocking("Frem — Capture Failed", &e.user_message());
            }
            false
        }
    }
}

/// Captures the cursor's monitor, copies to clipboard, saves to default folder,
/// and shows a notification without opening the overlay.
fn perform_full_capture() {
    match capture_with_retry() {
        Ok(frame) => {
            let mut raw = frame.raw_image;
            drop(frame.slint_image);

            let copy_res = SystemClipboard.copy_image(&raw);
            let save_res = config::save_image_unique_in_dir(
                &raw,
                &config::default_save_dir(),
                &config::default_filename(),
            );
            raw.as_mut().zeroize();

            match (copy_res, save_res) {
                (Ok(()), Ok(path)) => {
                    show_info_notification(
                        "Frem — Full Screen Captured",
                        &format!("Copied to clipboard and saved to {}", path.display()),
                    );
                }
                (Err(ce), Ok(path)) => {
                    show_error_dialog_blocking(
                        "Frem — Partial Capture Warning",
                        &format!(
                            "Saved to {}, but failed to copy to clipboard:\n{}",
                            path.display(),
                            ce
                        ),
                    );
                }
                (Ok(()), Err(se)) => {
                    show_error_dialog_blocking(
                        "Frem — Partial Capture Warning",
                        &format!("Copied to clipboard, but failed to save file:\n{}", se),
                    );
                }
                (Err(ce), Err(se)) => {
                    show_error_dialog_blocking(
                        "Frem — Full Capture Failed",
                        &format!("Clipboard error: {}\nSave error: {}", ce, se),
                    );
                }
            }
        }
        Err(e) => {
            if e.is_canceled() {
                eprintln!("Frem: Full screen capture canceled by user.");
            } else {
                show_error_dialog_blocking("Frem — Full Capture Failed", &e.user_message());
            }
        }
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(target_os = "windows")]
    windows_platform::harden_dll_search_order();

    install_panic_hook();

    #[cfg(target_os = "linux")]
    if std::env::var("WAYLAND_APP_ID").is_err() {
        std::env::set_var("WAYLAND_APP_ID", "frem");
    }

    let args: Vec<String> = std::env::args().skip(1).collect();
    let cli_action = parse_cli_args(args.iter().map(String::as_str));

    match cli_action {
        CliAction::CheckUpdates => {
            updater::check_for_updates_direct(true);
            return Ok(());
        }
        CliAction::WaylandHelp => {
            #[cfg(target_os = "linux")]
            linux_desktop::show_wayland_help_dialog();
            #[cfg(not(target_os = "linux"))]
            println!("{}", linux_desktop::wayland_shortcuts_help_text());
            return Ok(());
        }
        CliAction::Quit => {
            match daemon::send_ipc_command(IpcCommand::Quit) {
                Ok(_) => println!("Frem daemon signaled to quit."),
                Err(e) => println!("Frem daemon is not running ({}).", e),
            }
            return Ok(());
        }
        CliAction::Area => {
            if let Err(e) = spawn_detached_daemon_and_send(IpcCommand::CaptureArea) {
                show_error_dialog_blocking("Frem — Daemon Error", &e);
            }
            return Ok(());
        }
        CliAction::Full => {
            if let Err(e) = spawn_detached_daemon_and_send(IpcCommand::CaptureFull) {
                show_error_dialog_blocking("Frem — Daemon Error", &e);
            }
            return Ok(());
        }
        CliAction::RecordArea => {
            if let Err(e) = spawn_detached_daemon_and_send(IpcCommand::RecordArea) {
                show_error_dialog_blocking("Frem — Daemon Error", &e);
            }
            return Ok(());
        }
        CliAction::RecordFull => {
            if let Err(e) = spawn_detached_daemon_and_send(IpcCommand::RecordFull) {
                show_error_dialog_blocking("Frem — Daemon Error", &e);
            }
            return Ok(());
        }
        CliAction::RecordPause => {
            if let Err(e) = daemon::send_ipc_command(IpcCommand::RecordPause) {
                eprintln!("Frem: Cannot pause recording ({}).", e);
            }
            return Ok(());
        }
        CliAction::RecordStop => {
            if let Err(e) = daemon::send_ipc_command(IpcCommand::RecordStop) {
                eprintln!("Frem: Cannot stop recording ({}).", e);
            }
            return Ok(());
        }
        CliAction::RecordCancel => {
            if let Err(e) = daemon::send_ipc_command(IpcCommand::RecordCancel) {
                eprintln!("Frem: Cannot cancel recording ({}).", e);
            }
            return Ok(());
        }
        CliAction::Daemon | CliAction::Oneshot => {}
    }

    let is_oneshot = cli_action == CliAction::Oneshot;
    if !is_oneshot {
        match daemon::check_or_signal_existing_instance(IpcCommand::Ping) {
            DaemonInitResult::AlreadyRunningSignaled => {
                println!("Frem daemon is already running.");
                return Ok(());
            }
            DaemonInitResult::BindFailed(err) => {
                eprintln!("Frem: Failed to bind daemon IPC socket: {}", err);
                return Err(format!("Failed to bind Frem daemon IPC socket: {}", err).into());
            }
            DaemonInitResult::PrimaryInstance => {}
        }
    }

    let _daemon_state = if is_oneshot {
        let user_cfg = config::load_user_config();
        daemon::set_recording_fps(recorder::RecordingFps::from_u32(user_cfg.recording_fps));
        daemon::set_ask_save_video_dialog(user_cfg.ask_save_video_dialog);
        daemon::set_dim_outside_while_recording(user_cfg.dim_outside_while_recording);
        None
    } else {
        Some(daemon::init_daemon())
    };

    // Clean up orphaned temp recordings (>24h old) and leftover staged updates (>1h old).
    let _ = recorder::cleanup_stale_temp_recordings(std::time::Duration::from_secs(24 * 3600));
    let _ = updater::cleanup_stale_staged_updates(std::time::Duration::from_secs(3600));

    // Spawn non-blocking background auto-update check (respects 24h cooldown)
    updater::spawn_background_update_check();

    let overlay = create_overlay_with_fallback()?;
    let state_lock: Arc<Mutex<Option<AppState>>> = Arc::new(Mutex::new(None));
    let last_save_dir: Arc<Mutex<Option<PathBuf>>> = Arc::new(Mutex::new(None));
    let pending_text_pos: Arc<Mutex<Option<(i32, i32)>>> = Arc::new(Mutex::new(None));
    let recorder_ctrl = Arc::new(RecorderController::new());
    let quit_after_save = Arc::new(AtomicBool::new(false));
    let save_dialog_open = Arc::new(AtomicBool::new(false));
    let cancel_confirm_open = Arc::new(AtomicBool::new(false));
    let cancel_confirm_was_paused = Arc::new(AtomicBool::new(false));
    let overlay_weak = overlay.as_weak();

    std::thread_local! {
        static RECORDING_UI_TIMER: std::cell::RefCell<Option<slint::Timer>> =
            const { std::cell::RefCell::new(None) };
        static ACTIVE_RECORDING_BAR: std::cell::RefCell<Option<RecordingBar>> =
            const { std::cell::RefCell::new(None) };
        static ACTIVE_RECORDING_CURTAIN: std::cell::RefCell<Option<RecordingCurtain>> =
            const { std::cell::RefCell::new(None) };
    }

    // Hide AND drop RecordingBar + decoupled RecordingCurtain so no surface, HWND,
    // or OS region ever lingers after recording stops, cancels, or quits.
    let destroy_recording_ui = {
        let overlay_weak = overlay_weak.clone();
        let cancel_confirm_open = cancel_confirm_open.clone();
        let cancel_confirm_was_paused = cancel_confirm_was_paused.clone();
        move || {
            cancel_confirm_open.store(false, Ordering::SeqCst);
            cancel_confirm_was_paused.store(false, Ordering::SeqCst);
            RECORDING_UI_TIMER.with(|cell| {
                if let Some(t) = cell.borrow_mut().take() {
                    t.stop();
                }
            });
            ACTIVE_RECORDING_BAR.with(|cell| {
                if let Some(bar) = cell.borrow_mut().take() {
                    let _ = bar.hide();
                    drop(bar);
                }
            });
            ACTIVE_RECORDING_CURTAIN.with(|cell| {
                if let Some(curtain) = cell.borrow_mut().take() {
                    drop(curtain);
                }
            });
            if let Some(ov) = overlay_weak.upgrade() {
                if ov.get_overlay_mode() == OverlayMode::Recording {
                    let _ = ov.hide();
                    ov.set_overlay_mode(OverlayMode::Screenshot);
                    ov.set_rec_is_finalizing(false);
                    ov.set_rec_is_paused(false);
                    ov.set_background_image(slint::Image::default());
                    ov.set_bg_tiles(slint::ModelRc::default());
                    clear_preview_layer(&ov);
                    daemon::set_overlay_active(false);
                }
            }
        }
    };

    let pause_recording = {
        let recorder_ctrl = recorder_ctrl.clone();
        let overlay_weak = overlay_weak.clone();
        let cancel_confirm_open = cancel_confirm_open.clone();
        move || {
            if !recorder_ctrl.is_active() || cancel_confirm_open.load(Ordering::SeqCst) {
                return;
            }
            let paused = recorder_ctrl.toggle_pause();
            if let Some(ov) = overlay_weak.upgrade() {
                if ov.get_overlay_mode() == OverlayMode::Recording {
                    ov.set_rec_is_paused(paused);
                }
            }
            ACTIVE_RECORDING_BAR.with(|cell| {
                if let Some(bar) = cell.borrow().as_ref() {
                    bar.set_is_paused(paused);
                }
            });
            ACTIVE_RECORDING_CURTAIN.with(|cell| {
                if let Some(curtain) = cell.borrow().as_ref() {
                    curtain.set_state(if paused {
                        CurtainVisualState::Paused
                    } else {
                        CurtainVisualState::Recording
                    });
                }
            });
        }
    };

    let stop_recording_and_save = {
        let recorder_ctrl = recorder_ctrl.clone();
        let overlay_weak = overlay_weak.clone();
        let destroy_recording_ui = destroy_recording_ui.clone();
        let last_save_dir = last_save_dir.clone();
        let quit_after_save = quit_after_save.clone();
        let cancel_confirm_open = cancel_confirm_open.clone();
        move || {
            let Some(handle) = recorder_ctrl.begin_stop() else {
                return;
            };
            cancel_confirm_open.store(false, Ordering::SeqCst);
            // Immediately reflect Finalizing state on UI buttons to prevent double clicks.
            if let Some(ov) = overlay_weak.upgrade() {
                if ov.get_overlay_mode() == OverlayMode::Recording {
                    ov.set_rec_is_finalizing(true);
                }
            }
            ACTIVE_RECORDING_BAR.with(|cell| {
                if let Some(bar) = cell.borrow().as_ref() {
                    bar.set_is_confirming_cancel(false);
                    bar.set_is_finalizing(true);
                }
            });
            ACTIVE_RECORDING_CURTAIN.with(|cell| {
                if let Some(curtain) = cell.borrow().as_ref() {
                    curtain.set_state(CurtainVisualState::Finalizing);
                }
            });

            let destroy_ui_ok = destroy_recording_ui.clone();
            let destroy_ui_err = destroy_recording_ui.clone();
            let last_save_dir = last_save_dir.clone();
            let quit_after_save_ok = quit_after_save.clone();
            let quit_after_save_err = quit_after_save.clone();
            let ask_save_dialog = daemon::get_ask_save_video_dialog();
            std::thread::spawn(move || {
                run_guarded("stop_recording_and_save", || {
                    match handle.finalize_for_save() {
                        Ok((summary, saving_guard)) => {
                            let _guard = saving_guard;
                            let _ = slint::invoke_from_event_loop(move || {
                                run_guarded("destroy_rec_ui_before_save", &destroy_ui_ok);
                            });

                            if ask_save_dialog {
                                let initial_dir = last_save_dir
                                    .lock()
                                    .clone()
                                    .unwrap_or_else(config::default_video_save_dir);
                                let chosen = rfd::FileDialog::new()
                                    .set_title("Save Recording As")
                                    .set_directory(initial_dir)
                                    .set_file_name(config::default_recording_filename())
                                    .add_filter("MP4 Video (*.mp4)", &["mp4"])
                                    .save_file();

                                if let Some(selected) = chosen {
                                    let target_path = config::ensure_mp4_extension(&selected);
                                    if let Some(parent) = target_path.parent() {
                                        if !parent.as_os_str().is_empty() {
                                            *last_save_dir.lock() = Some(parent.to_path_buf());
                                        }
                                    }
                                    match recorder::move_temp_recording(
                                        &summary.temp_path,
                                        &target_path,
                                    ) {
                                        Ok(()) => {
                                            show_info_notification(
                                                "Frem — Recording Saved",
                                                &format!(
                                                    "Saved {} ({}, {} frames)",
                                                    target_path.display(),
                                                    recorder::format_duration_ms(
                                                        summary.duration.as_millis() as u64
                                                    ),
                                                    summary.frame_count
                                                ),
                                            );
                                        }
                                        Err(e) => {
                                            show_error_dialog_blocking(
                                                "Frem — Save Recording Failed",
                                                &format!(
                                                    "{}\n\nTemporary recording preserved at:\n{}",
                                                    e,
                                                    summary.temp_path.display()
                                                ),
                                            );
                                        }
                                    }
                                } else {
                                    // User canceled Save As: preserve recording via collision-safe auto-save.
                                    match recorder::move_temp_recording_unique_in_dir(
                                        &summary.temp_path,
                                        &config::default_video_save_dir(),
                                        &config::default_recording_filename(),
                                    ) {
                                        Ok(fallback_path) => {
                                            show_info_notification(
                                                "Frem — Recording Auto-Saved",
                                                &format!(
                                                    "Save dialog canceled; saved to {}",
                                                    fallback_path.display()
                                                ),
                                            );
                                        }
                                        Err(e) => {
                                            // Keep temp_path intact so user never loses their recording.
                                            show_error_dialog_blocking(
                                                "Frem — Save Recording Failed",
                                                &format!(
                                                    "{}\n\nTemporary recording preserved at:\n{}",
                                                    e,
                                                    summary.temp_path.display()
                                                ),
                                            );
                                        }
                                    }
                                }
                            } else {
                                match recorder::move_temp_recording_unique_in_dir(
                                    &summary.temp_path,
                                    &config::default_video_save_dir(),
                                    &config::default_recording_filename(),
                                ) {
                                    Ok(target_path) => {
                                        show_info_notification(
                                            "Frem — Recording Saved",
                                            &format!(
                                                "Saved {} ({}, {} frames)",
                                                target_path.display(),
                                                recorder::format_duration_ms(
                                                    summary.duration.as_millis() as u64
                                                ),
                                                summary.frame_count
                                            ),
                                        );
                                    }
                                    Err(e) => {
                                        // Keep temp_path intact so user never loses their recording.
                                        show_error_dialog_blocking(
                                            "Frem — Save Recording Failed",
                                            &format!(
                                                "{}\n\nTemporary recording preserved at:\n{}",
                                                e,
                                                summary.temp_path.display()
                                            ),
                                        );
                                    }
                                }
                            }

                            drop(_guard);
                            daemon::set_recording_active(false);
                            if is_oneshot || quit_after_save_ok.load(Ordering::SeqCst) {
                                let _ = slint::invoke_from_event_loop(|| {
                                    let _ = slint::quit_event_loop();
                                });
                            }
                        }
                        Err(e) => {
                            let _ = slint::invoke_from_event_loop(move || {
                                run_guarded("destroy_rec_ui_on_err", &destroy_ui_err);
                            });
                            daemon::set_recording_active(false);
                            show_error_dialog_blocking("Frem — Recording Failed", &e);
                            if is_oneshot || quit_after_save_err.load(Ordering::SeqCst) {
                                let _ = slint::invoke_from_event_loop(|| {
                                    let _ = slint::quit_event_loop();
                                });
                            }
                        }
                    }
                });
            });
        }
    };

    let discard_recording = {
        let recorder_ctrl = recorder_ctrl.clone();
        let destroy_recording_ui = destroy_recording_ui.clone();
        move |quit_after: bool| {
            let _ = recorder_ctrl.cancel_starting();
            let handle = recorder_ctrl.begin_stop();
            destroy_recording_ui();
            daemon::set_recording_active(false);
            if let Some(handle) = handle {
                std::thread::spawn(move || {
                    run_guarded("discard_recording", || {
                        handle.cancel();
                    });
                    if is_oneshot || quit_after {
                        let _ = slint::invoke_from_event_loop(|| {
                            let _ = slint::quit_event_loop();
                        });
                    }
                });
            } else if is_oneshot || quit_after {
                let _ = slint::quit_event_loop();
            }
        }
    };

    // Non-blocking inline cancel confirmation inside RecordingBar / native bar:
    // auto-pauses recording and switches bar to [Save] [Delete] [Back] without ever
    // spawning a blocking external zenity/OS dialog on the Slint event loop.
    let cancel_recording = {
        let recorder_ctrl = recorder_ctrl.clone();
        let discard_rec = discard_recording.clone();
        let cancel_confirm_open = cancel_confirm_open.clone();
        let cancel_confirm_was_paused = cancel_confirm_was_paused.clone();
        move || {
            match recorder_ctrl.phase() {
                recorder::RecordingPhase::Idle
                | recorder::RecordingPhase::Finalizing
                | recorder::RecordingPhase::Saving => return,
                recorder::RecordingPhase::Starting => {
                    discard_rec(false);
                    return;
                }
                recorder::RecordingPhase::Recording | recorder::RecordingPhase::Paused => {}
            }
            if cancel_confirm_open.swap(true, Ordering::SeqCst) {
                return;
            }
            let was_paused = recorder_ctrl.is_paused();
            cancel_confirm_was_paused.store(was_paused, Ordering::SeqCst);
            if !was_paused {
                recorder_ctrl.set_paused(true);
            }
            ACTIVE_RECORDING_BAR.with(|cell| {
                if let Some(bar) = cell.borrow().as_ref() {
                    bar.set_is_paused(true);
                    bar.set_is_confirming_cancel(true);
                }
            });
            ACTIVE_RECORDING_CURTAIN.with(|cell| {
                if let Some(curtain) = cell.borrow().as_ref() {
                    curtain.set_state(CurtainVisualState::ConfirmCancel);
                }
            });
        }
    };

    let confirm_cancel_discard = {
        let discard_rec = discard_recording.clone();
        let cancel_confirm_open = cancel_confirm_open.clone();
        move || {
            cancel_confirm_open.store(false, Ordering::SeqCst);
            discard_rec(false);
        }
    };

    let confirm_cancel_back = {
        let recorder_ctrl = recorder_ctrl.clone();
        let cancel_confirm_open = cancel_confirm_open.clone();
        let cancel_confirm_was_paused = cancel_confirm_was_paused.clone();
        move || {
            if !cancel_confirm_open.swap(false, Ordering::SeqCst) {
                return;
            }
            let was_paused = cancel_confirm_was_paused.load(Ordering::SeqCst);
            if !was_paused && recorder_ctrl.is_active() {
                recorder_ctrl.set_paused(false);
            }
            let now_paused = recorder_ctrl.is_paused();
            ACTIVE_RECORDING_BAR.with(|cell| {
                if let Some(bar) = cell.borrow().as_ref() {
                    bar.set_is_confirming_cancel(false);
                    bar.set_is_paused(now_paused);
                }
            });
            ACTIVE_RECORDING_CURTAIN.with(|cell| {
                if let Some(curtain) = cell.borrow().as_ref() {
                    curtain.set_state(if now_paused {
                        CurtainVisualState::Paused
                    } else {
                        CurtainVisualState::Recording
                    });
                }
            });
        }
    };

    // Tray / CLI Quit: non-blocking auto-save-and-quit if recording is active so
    // the app never freezes and recorded video is never lost.
    let quit_application = {
        let recorder_ctrl = recorder_ctrl.clone();
        let stop_rec = stop_recording_and_save.clone();
        let discard_rec = discard_recording.clone();
        let quit_after_save = quit_after_save.clone();
        move || match recorder_ctrl.phase() {
            recorder::RecordingPhase::Idle => {
                let _ = slint::quit_event_loop();
            }
            recorder::RecordingPhase::Starting => {
                discard_rec(true);
            }
            recorder::RecordingPhase::Recording | recorder::RecordingPhase::Paused => {
                quit_after_save.store(true, Ordering::SeqCst);
                stop_rec();
            }
            recorder::RecordingPhase::Finalizing | recorder::RecordingPhase::Saving => {
                quit_after_save.store(true, Ordering::SeqCst);
            }
        }
    };

    let start_recording_region = {
        let recorder_ctrl = recorder_ctrl.clone();
        let overlay_weak = overlay_weak.clone();
        let pause_fn_outer = pause_recording.clone();
        let stop_fn_outer = stop_recording_and_save.clone();
        let cancel_fn_outer = cancel_recording.clone();
        let confirm_discard_outer = confirm_cancel_discard.clone();
        let confirm_back_outer = confirm_cancel_back.clone();
        let destroy_ui_outer = destroy_recording_ui.clone();
        let cancel_confirm_open_outer = cancel_confirm_open.clone();
        move |region: RecordingRegion, screen_bounds: Option<(i32, i32, u32, u32)>| {
            let Ok(start_guard) = recorder_ctrl.begin_starting() else {
                return;
            };
            daemon::set_recording_active(true);

            let fps = daemon::get_recording_fps();
            let recorder_ctrl_bg = recorder_ctrl.clone();
            let overlay_weak_bg = overlay_weak.clone();
            let pause_fn_bg = pause_fn_outer.clone();
            let stop_fn_bg = stop_fn_outer.clone();
            let cancel_fn_bg = cancel_fn_outer.clone();
            let confirm_discard_bg = confirm_discard_outer.clone();
            let confirm_back_bg = confirm_back_outer.clone();
            let destroy_ui_bg = destroy_ui_outer.clone();
            let cancel_confirm_open_bg = cancel_confirm_open_outer.clone();

            // Run portal handshake + PipeWire/GDI/X11 setup off the Slint UI thread so
            // windows never freeze or become unresponsive to the desktop compositor.
            std::thread::spawn(move || {
                let start_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    // Without `screen_bounds` the region is a whole monitor.
                    let monitor_origin =
                        screen_bounds.map_or((region.x, region.y), |(x, y, _, _)| (x, y));
                    recorder_ctrl_bg.start_with_guard(start_guard, region, monitor_origin, fps)
                }))
                .unwrap_or_else(|_| Err("Recorder startup panicked.".to_string()));

                match start_res {
                    Ok(()) => {
                        let _ = slint::invoke_from_event_loop(move || {
                            run_guarded("show_recording_ui", || {
                                if !recorder_ctrl_bg.is_active() {
                                    daemon::set_recording_active(false);
                                    return;
                                }

                                // Decoupled Recording Curtain + Control Bar strategy:
                                // - Windows: Native Win32 4-strip layered curtain + 4-strip 2px
                                //   outer border (0 MB RAM, 0 GPU context, exact physical DPI)
                                //   stacked directly below Slint `RecordingBar` (WDA_EXCLUDEFROMCAPTURE).
                                // - Linux X11: Native XCB 32-bit ARGB + XShape curtain alongside
                                //   Slint `RecordingBar`.
                                // - Linux Wayland (auto-cascade):
                                //   1) Native `wlr-layer-shell` (Layer::Top curtain + Layer::Overlay bar)
                                //   2) GNOME XWayland `XShape` curtain + stacked XWayland bar
                                //   3) Standalone Slint `RecordingBar` fallback.
                                // - Full Screen (`screen_bounds == None`): Standalone `RecordingBar`.
                                let mut curtain_owns_bar = false;
                                if let Some((sx, sy, sw, sh)) = screen_bounds {
                                    let geom = CurtainGeometry {
                                        monitor_x: sx,
                                        monitor_y: sy,
                                        monitor_w: sw,
                                        monitor_h: sh,
                                        hole_x: region.x - sx,
                                        hole_y: region.y - sy,
                                        hole_w: region.width,
                                        hole_h: region.height,
                                    };
                                    let pause_cb = pause_fn_bg.clone();
                                    let stop_cb = stop_fn_bg.clone();
                                    let cancel_cb = cancel_fn_bg.clone();
                                    let discard_cb = confirm_discard_bg.clone();
                                    let back_cb = confirm_back_bg.clone();
                                    let callbacks = RecordingBarCallbacks {
                                        on_pause: Arc::new(move || {
                                            let f = pause_cb.clone();
                                            let _ = slint::invoke_from_event_loop(move || {
                                                run_guarded("curtain_bar_pause", &f);
                                            });
                                        }),
                                        on_stop: Arc::new(move || {
                                            let f = stop_cb.clone();
                                            let _ = slint::invoke_from_event_loop(move || {
                                                run_guarded("curtain_bar_stop", &f);
                                            });
                                        }),
                                        on_cancel: Arc::new(move || {
                                            let f = cancel_cb.clone();
                                            let _ = slint::invoke_from_event_loop(move || {
                                                run_guarded("curtain_bar_cancel", &f);
                                            });
                                        }),
                                        on_confirm_discard: Arc::new(move || {
                                            let f = discard_cb.clone();
                                            let _ = slint::invoke_from_event_loop(move || {
                                                run_guarded("curtain_bar_confirm_discard", &f);
                                            });
                                        }),
                                        on_confirm_back: Arc::new(move || {
                                            let f = back_cb.clone();
                                            let _ = slint::invoke_from_event_loop(move || {
                                                run_guarded("curtain_bar_confirm_back", &f);
                                            });
                                        }),
                                    };
                                    let dim_outside = daemon::get_dim_outside_while_recording();
                                    let curtain = RecordingCurtain::spawn(
                                        geom,
                                        dim_outside,
                                        fps.as_u32(),
                                        Some(callbacks),
                                    );
                                    curtain_owns_bar =
                                        curtain.as_ref().is_some_and(|c| c.owns_control_bar());
                                    ACTIVE_RECORDING_CURTAIN.with(|cell| {
                                        *cell.borrow_mut() = curtain;
                                    });
                                }

                                let mut bar_weak_opt: Option<slint::Weak<RecordingBar>> = None;
                                if !curtain_owns_bar {
                                    let bar = match RecordingBar::new() {
                                        Ok(b) => b,
                                        Err(e) => {
                                            eprintln!("Frem: RecordingBar creation failed: {}", e);
                                            return;
                                        }
                                    };
                                    let bar_weak = bar.as_weak();

                                    {
                                        let pause_fn = pause_fn_bg.clone();
                                        bar.on_pause_toggled(move || {
                                            run_guarded("recording_bar_pause", &pause_fn);
                                        });
                                    }
                                    {
                                        let stop_fn = stop_fn_bg.clone();
                                        bar.on_stop_requested(move || {
                                            run_guarded("recording_bar_stop", &stop_fn);
                                        });
                                    }
                                    {
                                        let cancel_fn = cancel_fn_bg.clone();
                                        bar.on_cancel_requested(move || {
                                            run_guarded("recording_bar_cancel", &cancel_fn);
                                        });
                                    }
                                    {
                                        let discard_fn = confirm_discard_bg.clone();
                                        bar.on_cancel_discard_requested(move || {
                                            run_guarded(
                                                "recording_bar_cancel_discard",
                                                &discard_fn,
                                            );
                                        });
                                    }
                                    {
                                        let back_fn = confirm_back_bg.clone();
                                        bar.on_cancel_back_requested(move || {
                                            run_guarded("recording_bar_cancel_back", &back_fn);
                                        });
                                    }
                                    {
                                        let bw = bar_weak.clone();
                                        let drag_anchor: std::rc::Rc<
                                            std::cell::Cell<Option<(f32, f32)>>,
                                        > = std::rc::Rc::new(std::cell::Cell::new(None));
                                        bar.on_drag_event(move |kind, mx, my| {
                                            run_guarded("recording_bar_drag", || {
                                                let Some(b) = bw.upgrade() else {
                                                    return;
                                                };
                                                #[cfg(target_os = "linux")]
                                                let is_wayland =
                                                    linux_desktop::is_wayland_session();
                                                #[cfg(not(target_os = "linux"))]
                                                let is_wayland = false;

                                                if is_wayland {
                                                    // Handled in `on_winit_window_event` BEFORE
                                                    // Slint's WinitWindowAdapter sees Pressed, so
                                                    // pointer grab can never get stuck on Wayland.
                                                    return;
                                                }

                                                // On X11 & Windows: move directly via set_position()
                                                // without OS pointer grab stealing, so Slint always
                                                // receives PointerReleased and buttons stay 100% responsive.
                                                match kind.as_str() {
                                                    "down" => {
                                                        drag_anchor.set(Some((mx, my)));
                                                    }
                                                    "move" => {
                                                        if let Some((ax, ay)) = drag_anchor.get() {
                                                            let scale =
                                                                b.window().scale_factor().max(1.0);
                                                            let dx =
                                                                ((mx - ax) * scale).round() as i32;
                                                            let dy =
                                                                ((my - ay) * scale).round() as i32;
                                                            if dx != 0 || dy != 0 {
                                                                let cur = b.window().position();
                                                                b.window().set_position(
                                                                    PhysicalPosition::new(
                                                                        cur.x + dx,
                                                                        cur.y + dy,
                                                                    ),
                                                                );
                                                            }
                                                        }
                                                    }
                                                    "up" => {
                                                        drag_anchor.set(None);
                                                    }
                                                    _ => {}
                                                }
                                            });
                                        });
                                    }
                                    {
                                        let stop_fn = stop_fn_bg.clone();
                                        bar.window().on_close_requested(move || {
                                            run_guarded("recording_bar_wm_close", &stop_fn);
                                            slint::CloseRequestResponse::HideWindow
                                        });
                                    }

                                    bar.set_elapsed_text("00:00".into());
                                    bar.set_fps_text(format!("{} FPS", fps.as_u32()).into());
                                    bar.set_is_paused(false);
                                    bar.set_is_finalizing(false);

                                    let scale = bar.window().scale_factor().max(1.0);
                                    let bar_w_phys = (320.0 * scale).round() as u32;
                                    let bar_h_phys = (48.0 * scale).round() as u32;
                                    let margin_phys = (12.0 * scale).round() as i32;
                                    let (bar_x, bar_y) =
                                        if let Some((sx, sy, sw, sh)) = screen_bounds {
                                            geometry::compute_recording_bar_position(
                                                sx,
                                                sy,
                                                sw,
                                                sh,
                                                region.x,
                                                region.y,
                                                region.width,
                                                region.height,
                                                bar_w_phys,
                                                bar_h_phys,
                                                margin_phys,
                                            )
                                        } else {
                                            let bx = region.x
                                                + ((region.width as i32) - (bar_w_phys as i32)) / 2;
                                            let by = region.y + margin_phys;
                                            (bx, by)
                                        };
                                    bar.window()
                                        .set_position(PhysicalPosition::new(bar_x, bar_y));
                                    if let Err(e) = bar.show() {
                                        eprintln!("Frem: recording bar show error: {}", e);
                                    }
                                    // Re-read scale_factor after moving to target monitor for mixed-DPI accuracy.
                                    let real_scale = bar.window().scale_factor().max(1.0);
                                    if (real_scale - scale).abs() > 0.01 {
                                        let bw_p = (320.0 * real_scale).round() as u32;
                                        let bh_p = (48.0 * real_scale).round() as u32;
                                        let m_p = (12.0 * real_scale).round() as i32;
                                        let (rx, ry) = if let Some((sx, sy, sw, sh)) = screen_bounds
                                        {
                                            geometry::compute_recording_bar_position(
                                                sx,
                                                sy,
                                                sw,
                                                sh,
                                                region.x,
                                                region.y,
                                                region.width,
                                                region.height,
                                                bw_p,
                                                bh_p,
                                                m_p,
                                            )
                                        } else {
                                            let bx = region.x
                                                + ((region.width as i32) - (bw_p as i32)) / 2;
                                            (bx, region.y + m_p)
                                        };
                                        bar.window().set_position(PhysicalPosition::new(rx, ry));
                                    }
                                    let _ = bar.window().with_winit_window(|w| {
                                        w.set_window_level(
                                            slint::winit_030::winit::window::WindowLevel::AlwaysOnTop,
                                        );
                                        w.focus_window();
                                    });
                                    #[cfg(target_os = "linux")]
                                    if linux_desktop::is_wayland_session() {
                                        let last_x_logical =
                                            std::rc::Rc::new(std::cell::Cell::new(0.0_f64));
                                        let confirm_flag = cancel_confirm_open_bg.clone();
                                        bar.window().on_winit_window_event(
                                            move |slint_win, event| {
                                                use slint::winit_030::winit::event::{
                                                    ElementState, MouseButton, WindowEvent,
                                                };
                                                match event {
                                                    WindowEvent::CursorMoved {
                                                        position, ..
                                                    } => {
                                                        let sf = f64::from(
                                                            slint_win.scale_factor().max(1.0),
                                                        );
                                                        last_x_logical.set(position.x / sf);
                                                        slint::winit_030::EventResult::Propagate
                                                    }
                                                    WindowEvent::MouseInput {
                                                        state: ElementState::Pressed,
                                                        button: MouseButton::Left,
                                                        ..
                                                    } if last_x_logical.get()
                                                        < if confirm_flag.load(Ordering::Relaxed) {
                                                            104.0
                                                        } else {
                                                            170.0
                                                        } =>
                                                    {
                                                        // Intercept drag BEFORE Slint sees Pressed
                                                        // so WinitWindowAdapter::pressed and Slint's
                                                        // TouchArea grabber are NEVER set -> zero
                                                        // stuck `grab` cursor and Stop/Pause always work.
                                                        let _ =
                                                            slint_win.with_winit_window(|w| {
                                                                let _ = w.drag_window();
                                                            });
                                                        slint::winit_030::EventResult::PreventDefault
                                                    }
                                                    _ => slint::winit_030::EventResult::Propagate,
                                                }
                                            },
                                        );
                                    }
                                    #[cfg(target_os = "windows")]
                                    let _ =
                                        windows_platform::setup_recording_bar_window(bar.window());

                                    ACTIVE_RECORDING_CURTAIN.with(|cell| {
                                        if let Some(curtain) = cell.borrow().as_ref() {
                                            curtain.sync_below_bar_window(bar.window());
                                        }
                                    });

                                    ACTIVE_RECORDING_BAR.with(|cell| {
                                        if let Some(old) = cell.borrow_mut().replace(bar) {
                                            let _ = old.hide();
                                            drop(old);
                                        }
                                    });
                                    bar_weak_opt = Some(bar_weak);
                                }

                                let timer = slint::Timer::default();
                                let ctrl_t = recorder_ctrl_bg.clone();
                                let stop_fn_t = stop_fn_bg.clone();
                                let destroy_ui_t = destroy_ui_bg.clone();
                                let ov_weak_t = overlay_weak_bg.clone();
                                timer.start(
                                    slint::TimerMode::Repeated,
                                    std::time::Duration::from_millis(200),
                                    move || {
                                        if let Some(err) = ctrl_t.take_background_error() {
                                            if ctrl_t.frame_count() > 0 {
                                                // Salvage all frames recorded before the interruption.
                                                show_info_notification(
                                                    "Frem — Recording Interrupted",
                                                    &format!(
                                                        "Capture interrupted ({}); saving recorded video...",
                                                        err
                                                    ),
                                                );
                                                stop_fn_t();
                                            } else {
                                                destroy_ui_t();
                                                daemon::set_recording_active(false);
                                                if let Some(handle) = ctrl_t.begin_stop() {
                                                    std::thread::spawn(move || {
                                                        handle.cancel();
                                                    });
                                                }
                                                show_error_dialog_async_then(
                                                    "Frem — Recording Interrupted",
                                                    &err,
                                                    is_oneshot,
                                                );
                                            }
                                            return;
                                        }
                                        let ms = ctrl_t.elapsed_ms();
                                        let elapsed_fmt = recorder::format_duration_ms(ms);
                                        let elapsed_str: slint::SharedString =
                                            elapsed_fmt.as_str().into();
                                        let paused = ctrl_t.is_paused();
                                        let is_active = ctrl_t.is_active();
                                        let confirming =
                                            cancel_confirm_open_bg.load(Ordering::Relaxed);
                                        if let Some(ov) = ov_weak_t.upgrade() {
                                            if ov.get_overlay_mode() == OverlayMode::Recording {
                                                ov.set_rec_elapsed_text(elapsed_str.clone());
                                                ov.set_rec_is_paused(paused);
                                            }
                                        }
                                        if let Some(bw) = &bar_weak_opt {
                                            if let Some(b) = bw.upgrade() {
                                                b.set_elapsed_text(elapsed_str);
                                                b.set_is_paused(paused);
                                            }
                                        }
                                        ACTIVE_RECORDING_CURTAIN.with(|cell| {
                                            if let Some(curtain) = cell.borrow().as_ref() {
                                                curtain.set_elapsed(&elapsed_fmt);
                                                if is_active && !confirming {
                                                    curtain.set_state(if paused {
                                                        CurtainVisualState::Paused
                                                    } else {
                                                        CurtainVisualState::Recording
                                                    });
                                                }
                                            }
                                        });
                                    },
                                );
                                RECORDING_UI_TIMER.with(|cell| {
                                    if let Some(old) = cell.borrow_mut().replace(timer) {
                                        old.stop();
                                    }
                                });
                            });
                        });
                    }
                    Err(e) => {
                        daemon::set_recording_active(false);
                        show_error_dialog_async_then("Frem — Recording Failed", &e, is_oneshot);
                    }
                }
            });
        }
    };

    // Helper closure to dismiss overlay, release image buffers, and sanitize state.
    // The daemon process stays alive on BOTH Windows and Linux until Quit.
    let dismiss = {
        let overlay_weak = overlay_weak.clone();
        let state_lock = state_lock.clone();
        let pending_text_pos = pending_text_pos.clone();
        move || {
            if let Some(overlay) = overlay_weak.upgrade() {
                let _ = overlay.hide();
                overlay.set_background_image(slint::Image::default());
                overlay.set_bg_tiles(slint::ModelRc::default());
                clear_preview_layer(&overlay);
                overlay.set_is_selecting(false);
                overlay.set_has_selection(false);
                overlay.set_show_toolbars(false);
                overlay.set_show_color_picker(false);
                overlay.set_show_thickness_picker(false);
                overlay.set_text_editing(false);
                overlay.set_text_edit_value("".into());
                overlay.set_loupe_visible(false);
            }
            *pending_text_pos.lock() = None;
            {
                let mut guard = state_lock.lock();
                if let Some(state) = guard.as_mut() {
                    state.sanitize();
                }
                *guard = None;
            }
            report_memory_after_dismiss();
            daemon::set_overlay_active(false);
            if is_oneshot && !daemon::is_recording_active() {
                let _ = slint::quit_event_loop();
            }
        }
    };

    {
        let dismiss = dismiss.clone();
        let stop_rec = stop_recording_and_save.clone();
        let overlay_weak = overlay_weak.clone();
        overlay.window().on_close_requested(move || {
            let in_recording = overlay_weak
                .upgrade()
                .is_some_and(|ov| ov.get_overlay_mode() == OverlayMode::Recording);
            if in_recording {
                run_guarded("overlay_recording_wm_close", &stop_rec);
            } else {
                run_guarded("overlay_wm_close", &dismiss);
            }
            slint::CloseRequestResponse::HideWindow
        });
    }

    // Setup global background daemon callbacks
    if !is_oneshot {
        {
            let overlay_weak = overlay_weak.clone();
            let state_lock = state_lock.clone();
            let recorder_ctrl = recorder_ctrl.clone();
            daemon::set_capture_callback(move || {
                if recorder_ctrl.is_busy() {
                    return;
                }
                trigger_capture_async(overlay_weak.clone(), state_lock.clone(), false);
            });
        }

        daemon::set_full_capture_callback(|| {
            std::thread::spawn(|| {
                run_guarded("full_capture_callback", perform_full_capture);
            });
        });

        {
            let overlay_weak = overlay_weak.clone();
            let state_lock = state_lock.clone();
            let recorder_ctrl = recorder_ctrl.clone();
            daemon::set_record_area_callback(move || {
                if recorder_ctrl.is_busy() {
                    return;
                }
                trigger_capture_async(overlay_weak.clone(), state_lock.clone(), true);
            });
        }

        {
            let overlay_weak = overlay_weak.clone();
            let state_lock = state_lock.clone();
            let pending_text_pos = pending_text_pos.clone();
            let start_rec = start_recording_region.clone();
            let stop_rec = stop_recording_and_save.clone();
            let recorder_ctrl = recorder_ctrl.clone();
            daemon::set_record_full_callback(move || {
                let state_lock = state_lock.clone();
                let pending_text_pos = pending_text_pos.clone();
                let start_rec = start_rec.clone();
                let stop_rec = stop_rec.clone();
                let recorder_ctrl = recorder_ctrl.clone();
                let _ = overlay_weak.upgrade_in_event_loop(move |overlay| {
                    run_guarded("record_full_callback", || {
                        if recorder_ctrl.is_active() {
                            stop_rec();
                            return;
                        }
                        if recorder_ctrl.is_busy() {
                            return;
                        }
                        if daemon::is_overlay_active() {
                            let _ = overlay.hide();
                            overlay.set_background_image(slint::Image::default());
                            overlay.set_bg_tiles(slint::ModelRc::default());
                            clear_preview_layer(&overlay);
                            *pending_text_pos.lock() = None;
                            {
                                let mut guard = state_lock.lock();
                                if let Some(state) = guard.as_mut() {
                                    state.sanitize();
                                }
                                *guard = None;
                            }
                            daemon::set_overlay_active(false);
                        }
                        match recorder::active_monitor_region() {
                            Ok(region) => start_rec(region, None),
                            Err(e) => show_error_dialog_async("Frem — Recording Failed", &e),
                        }
                    });
                });
            });
        }

        {
            let pause_rec = pause_recording.clone();
            daemon::set_record_pause_callback(move || {
                let pause_rec = pause_rec.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    run_guarded("daemon_record_pause", &pause_rec);
                });
            });
        }

        {
            let stop_rec = stop_recording_and_save.clone();
            daemon::set_record_stop_callback(move || {
                let stop_rec = stop_rec.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    run_guarded("daemon_record_stop", &stop_rec);
                });
            });
        }

        {
            let cancel_rec = cancel_recording.clone();
            daemon::set_record_cancel_callback(move || {
                let cancel_rec = cancel_rec.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    run_guarded("daemon_record_cancel", &cancel_rec);
                });
            });
        }

        {
            let quit_app = quit_application.clone();
            daemon::set_quit_callback(move || {
                let quit_app = quit_app.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    run_guarded("daemon_quit", &quit_app);
                });
            });
        }

        daemon::set_update_callback(|| {
            std::thread::spawn(|| {
                run_guarded("update_callback", || {
                    updater::check_for_updates(true);
                });
            });
        });
    }

    // Helper to commit active inline text annotation if one is open
    let commit_pending_text = {
        let state_lock = state_lock.clone();
        let overlay_weak = overlay_weak.clone();
        let pending_text_pos = pending_text_pos.clone();
        move || {
            let Some(overlay) = overlay_weak.upgrade() else {
                return;
            };
            if !overlay.get_text_editing() {
                return;
            }
            let text = overlay.get_text_edit_value().to_string();
            overlay.set_text_editing(false);
            overlay.set_text_edit_value("".into());
            overlay.invoke_focus_key_handler();
            let pos = pending_text_pos.lock().take();

            if !text.trim().is_empty() {
                if let Some((px, py)) = pos {
                    let mut guard = state_lock.lock();
                    if let Some(state) = guard.as_mut() {
                        let ann = draw::Annotation::Text {
                            x: px,
                            y: py,
                            text,
                            color: state.active_color(),
                            font_size: state.thickness_for(Tool::Text) as f32,
                        };
                        state.commit_annotation(ann);
                        sync_overlay(&overlay_weak, state.composited_image());
                        sync_tool_and_history_ui(&overlay, state);
                    }
                }
            }
        }
    };

    // Copy action (Ctrl+C, Enter or Copy button)
    let copy_action = {
        let state_lock = state_lock.clone();
        let overlay_weak = overlay_weak.clone();
        let dismiss = dismiss.clone();
        let commit_pending_text = commit_pending_text.clone();
        move || {
            commit_pending_text();
            let crop = {
                let guard = state_lock.lock();
                guard.as_ref().and_then(|s| s.get_final_crop())
            };
            if let Some(mut cropped) = crop {
                if is_oneshot {
                    // Hide overlay before SetExtLinux::wait() so the screen isn't blocked
                    // while waiting for another application to claim clipboard ownership.
                    if let Some(overlay) = overlay_weak.upgrade() {
                        let _ = overlay.hide();
                    }
                }
                let res = if is_oneshot {
                    clipboard::copy_rgba_oneshot(&cropped)
                } else {
                    SystemClipboard
                        .copy_image(&cropped)
                        .map_err(|e| e.to_string())
                };
                cropped.as_mut().zeroize();
                match res {
                    Ok(()) => dismiss(),
                    Err(e) => {
                        // Keep the capture: bring the overlay back so the user can retry or
                        // save to a file (in --oneshot mode it was hidden before copying).
                        let overlay_weak = overlay_weak.clone();
                        if let Some(overlay) = overlay_weak.upgrade() {
                            let _ = overlay.hide();
                        }
                        let _ = std::thread::Builder::new()
                            .name("frem-err-dialog".into())
                            .spawn(move || {
                                show_error_dialog_blocking(
                                    "Frem — Copy Failed",
                                    &format!("Could not copy image to clipboard:\n{}", e),
                                );
                                let _ = overlay_weak
                                    .upgrade_in_event_loop(|overlay| reshow_overlay(&overlay));
                            });
                    }
                }
            }
        }
    };

    // Save action (Ctrl+S or Save button) — runs FileDialog off the Slint UI thread
    let save_action = {
        let state_lock = state_lock.clone();
        let overlay_weak = overlay_weak.clone();
        let last_save_dir = last_save_dir.clone();
        let dismiss = dismiss.clone();
        let commit_pending_text = commit_pending_text.clone();
        let save_dialog_open = save_dialog_open.clone();
        move || {
            if save_dialog_open.load(Ordering::SeqCst) {
                return;
            }
            commit_pending_text();
            let crop = {
                let guard = state_lock.lock();
                guard.as_ref().and_then(|s| s.get_final_crop())
            };
            if let Some(mut cropped) = crop {
                save_dialog_open.store(true, Ordering::SeqCst);
                // Hide overlay before opening rfd dialog so the dialog isn't obscured.
                if let Some(overlay) = overlay_weak.upgrade() {
                    let _ = overlay.hide();
                }

                let initial_dir = last_save_dir
                    .lock()
                    .clone()
                    .unwrap_or_else(config::default_save_dir);
                let last_save_dir_bg = last_save_dir.clone();
                let overlay_weak_bg = overlay_weak.clone();
                let dismiss_bg = dismiss.clone();
                let save_dialog_open_bg = save_dialog_open.clone();

                let _ = std::thread::Builder::new()
                    .name("frem-save-dialog".into())
                    .spawn(move || {
                        let dialog = rfd::FileDialog::new()
                            .set_title("Save Screenshot As")
                            .set_directory(initial_dir)
                            .set_file_name(config::default_filename())
                            .add_filter("PNG Image (*.png)", &["png"])
                            .add_filter("JPEG Image (*.jpg, *.jpeg)", &["jpg", "jpeg"])
                            .add_filter("BMP Image (*.bmp)", &["bmp"]);

                        if let Some(selected_path) = dialog.save_file() {
                            let target_path = config::ensure_supported_extension(&selected_path);
                            if let Some(parent) = target_path.parent() {
                                if !parent.as_os_str().is_empty() {
                                    *last_save_dir_bg.lock() = Some(parent.to_path_buf());
                                }
                            }

                            let save_res = config::save_image_atomic(&cropped, &target_path);
                            cropped.as_mut().zeroize();
                            if let Err(e) = save_res {
                                show_error_dialog_blocking(
                                    "Frem — Save Failed",
                                    &format!(
                                        "Could not save screenshot to {}:\n{}",
                                        target_path.display(),
                                        e
                                    ),
                                );
                                // Keep the capture so the user can pick another location.
                                let _ = overlay_weak_bg.upgrade_in_event_loop(move |overlay| {
                                    save_dialog_open_bg.store(false, Ordering::SeqCst);
                                    reshow_overlay(&overlay);
                                });
                                return;
                            }
                            let _ = slint::invoke_from_event_loop(move || {
                                save_dialog_open_bg.store(false, Ordering::SeqCst);
                                run_guarded("dismiss_after_save", &dismiss_bg);
                            });
                        } else {
                            cropped.as_mut().zeroize();
                            // User canceled the dialog: restore the overlay with existing annotations.
                            let _ = overlay_weak_bg.upgrade_in_event_loop(move |overlay| {
                                save_dialog_open_bg.store(false, Ordering::SeqCst);
                                reshow_overlay(&overlay);
                            });
                        }
                    });
            }
        }
    };

    // Record selected region action (Record button, Enter in record-select, or Ctrl+R in overlay)
    let record_action = {
        let state_lock = state_lock.clone();
        let dismiss = dismiss.clone();
        let start_recording_region = start_recording_region.clone();
        let commit_pending_text = commit_pending_text.clone();
        move || {
            commit_pending_text();
            let captured = {
                let guard = state_lock.lock();
                guard.as_ref().and_then(|s| {
                    let (w, h) = s.raw_base.dimensions();
                    s.selection.crop_bounds(w, h).map(|(cx, cy, cw, ch)| {
                        (
                            RecordingRegion {
                                x: s.monitor_x + cx as i32,
                                y: s.monitor_y + cy as i32,
                                width: cw,
                                height: ch,
                            },
                            (s.monitor_x, s.monitor_y, w, h),
                        )
                    })
                })
            };
            if let Some((region, screen_bounds)) = captured {
                // Mark recording active before dismiss() so --oneshot mode does not quit early.
                daemon::set_recording_active(true);
                dismiss();
                start_recording_region(region, Some(screen_bounds));
            }
        }
    };

    // Copy / Save / Record / Close / Recording Cutout Bar / FPS bindings
    {
        let copy_action = copy_action.clone();
        let record_action = record_action.clone();
        let overlay_weak = overlay_weak.clone();
        overlay.on_copy_requested(move || {
            let mode = overlay_weak
                .upgrade()
                .map(|ov| ov.get_overlay_mode())
                .unwrap_or(OverlayMode::Screenshot);
            if mode == OverlayMode::RecordSelect {
                run_guarded("on_enter_record_select", &record_action);
            } else if mode == OverlayMode::Screenshot {
                run_guarded("on_copy_requested", &copy_action);
            }
        });
    }

    {
        let save_action = save_action.clone();
        overlay.on_save_requested(move || {
            run_guarded("on_save_requested", &save_action);
        });
    }

    {
        let record_action = record_action.clone();
        overlay.on_record_requested(move || {
            run_guarded("on_record_requested", &record_action);
        });
    }

    {
        let overlay_weak = overlay_weak.clone();
        overlay.on_fps_selected(move |fps_val| {
            run_guarded("on_fps_selected", || {
                let fps = recorder::RecordingFps::from_u32(fps_val.max(15) as u32);
                daemon::set_recording_fps(fps);
                let _ = config::update_user_config(|cfg| {
                    cfg.recording_fps = fps.as_u32();
                });
                if let Some(ov) = overlay_weak.upgrade() {
                    ov.set_recording_fps(fps.as_u32() as i32);
                }
            });
        });
    }

    {
        let pause_recording = pause_recording.clone();
        overlay.on_rec_pause_toggled(move || {
            run_guarded("overlay_rec_pause", &pause_recording);
        });
    }

    {
        let stop_recording_and_save = stop_recording_and_save.clone();
        overlay.on_rec_stop_requested(move || {
            run_guarded("overlay_rec_stop", &stop_recording_and_save);
        });
    }

    {
        let cancel_recording = cancel_recording.clone();
        overlay.on_rec_cancel_requested(move || {
            run_guarded("overlay_rec_cancel", &cancel_recording);
        });
    }

    {
        let dismiss = dismiss.clone();
        overlay.on_close_requested(move || {
            run_guarded("on_close_requested", &dismiss);
        });
    }

    // Undo requested
    {
        let state_lock = state_lock.clone();
        let overlay_weak = overlay_weak.clone();
        let commit_pending_text = commit_pending_text.clone();
        overlay.on_undo_requested(move || {
            run_guarded("on_undo_requested", || {
                commit_pending_text();
                let mut guard = state_lock.lock();
                if let Some(state) = guard.as_mut() {
                    if state.undo() {
                        sync_overlay(&overlay_weak, state.composited_image());
                    }
                    if let Some(overlay) = overlay_weak.upgrade() {
                        sync_tool_and_history_ui(&overlay, state);
                    }
                }
            });
        });
    }

    // Redo requested
    {
        let state_lock = state_lock.clone();
        let overlay_weak = overlay_weak.clone();
        let commit_pending_text = commit_pending_text.clone();
        overlay.on_redo_requested(move || {
            run_guarded("on_redo_requested", || {
                commit_pending_text();
                let mut guard = state_lock.lock();
                if let Some(state) = guard.as_mut() {
                    if state.redo() {
                        sync_overlay(&overlay_weak, state.composited_image());
                    }
                    if let Some(overlay) = overlay_weak.upgrade() {
                        sync_tool_and_history_ui(&overlay, state);
                    }
                }
            });
        });
    }

    // Tool selection
    {
        let state_lock = state_lock.clone();
        let overlay_weak = overlay_weak.clone();
        let commit_pending_text = commit_pending_text.clone();
        overlay.on_tool_selected(move |tool_str| {
            run_guarded("on_tool_selected", || {
                commit_pending_text();
                let tool = Tool::from_str_id(tool_str.as_str());
                let mut guard = state_lock.lock();
                if let Some(state) = guard.as_mut() {
                    state.set_tool(tool);
                    if let Some(overlay) = overlay_weak.upgrade() {
                        if !AppState::tool_supports_thickness(tool) {
                            overlay.set_show_thickness_picker(false);
                        }
                        sync_tool_and_history_ui(&overlay, state);
                    }
                }
            });
        });
    }

    // Color selection
    {
        let state_lock = state_lock.clone();
        let overlay_weak = overlay_weak.clone();
        overlay.on_color_selected(move |idx| {
            run_guarded("on_color_selected", || {
                let mut guard = state_lock.lock();
                if let Some(state) = guard.as_mut() {
                    state.set_color_idx(idx as usize);
                    if let Some(overlay) = overlay_weak.upgrade() {
                        overlay.set_show_color_picker(false);
                        sync_tool_and_history_ui(&overlay, state);
                    }
                }
            });
        });
    }

    // Thickness delta (UI +/- and mouse wheel)
    {
        let state_lock = state_lock.clone();
        let overlay_weak = overlay_weak.clone();
        overlay.on_thickness_delta(move |delta| {
            run_guarded("on_thickness_delta", || {
                let mut guard = state_lock.lock();
                if let Some(state) = guard.as_mut() {
                    state.adjust_active_thickness(delta);
                    if let Some(overlay) = overlay_weak.upgrade() {
                        sync_tool_and_history_ui(&overlay, state);
                    }
                }
            });
        });
    }

    // Direct thickness set (slider and quick preset pills)
    {
        let state_lock = state_lock.clone();
        let overlay_weak = overlay_weak.clone();
        overlay.on_thickness_set(move |value| {
            run_guarded("on_thickness_set", || {
                let mut guard = state_lock.lock();
                if let Some(state) = guard.as_mut() {
                    state.set_active_thickness(value);
                    if let Some(overlay) = overlay_weak.upgrade() {
                        sync_tool_and_history_ui(&overlay, state);
                    }
                }
            });
        });
    }

    // Custom color HSV picker
    {
        let state_lock = state_lock.clone();
        let overlay_weak = overlay_weak.clone();
        overlay.on_custom_color_hsv_changed(move |h, s, v| {
            run_guarded("on_custom_color_hsv_changed", || {
                let rgba = config::hsv_to_rgba(h, s, v);
                let hue_rgba = config::hsv_to_rgba(h, 1.0, 1.0);
                let hex = config::format_hex_color(rgba);
                let mut guard = state_lock.lock();
                if let Some(state) = guard.as_mut() {
                    state.set_custom_color(rgba);
                    if let Some(overlay) = overlay_weak.upgrade() {
                        overlay.set_picker_h(h);
                        overlay.set_picker_s(s);
                        overlay.set_picker_v(v);
                        overlay.set_picker_hue_color(slint::Color::from_argb_u8(
                            255,
                            hue_rgba[0],
                            hue_rgba[1],
                            hue_rgba[2],
                        ));
                        overlay.set_custom_color(slint::Color::from_argb_u8(
                            255, rgba[0], rgba[1], rgba[2],
                        ));
                        overlay.set_custom_color_hex(hex.into());
                        overlay.set_active_color_idx(config::PALETTE.len() as i32);
                        sync_tool_and_history_ui(&overlay, state);
                    }
                }
            });
        });
    }

    // Custom color hex input
    {
        let state_lock = state_lock.clone();
        let overlay_weak = overlay_weak.clone();
        overlay.on_custom_color_hex_changed(move |hex_str| {
            run_guarded("on_custom_color_hex_changed", || {
                if let Some(rgba) = config::parse_hex_color(hex_str.as_str()) {
                    let (h, s, v) = config::rgba_to_hsv(rgba);
                    let hue_rgba = config::hsv_to_rgba(h, 1.0, 1.0);
                    let mut guard = state_lock.lock();
                    if let Some(state) = guard.as_mut() {
                        state.set_custom_color(rgba);
                        if let Some(overlay) = overlay_weak.upgrade() {
                            overlay.set_picker_h(h);
                            overlay.set_picker_s(s);
                            overlay.set_picker_v(v);
                            overlay.set_picker_hue_color(slint::Color::from_argb_u8(
                                255,
                                hue_rgba[0],
                                hue_rgba[1],
                                hue_rgba[2],
                            ));
                            overlay.set_custom_color(slint::Color::from_argb_u8(
                                255, rgba[0], rgba[1], rgba[2],
                            ));
                            overlay.set_active_color_idx(config::PALETTE.len() as i32);
                            sync_tool_and_history_ui(&overlay, state);
                        }
                    }
                }
            });
        });
    }

    // Inline text commit / cancel callbacks
    {
        let commit_pending_text = commit_pending_text.clone();
        overlay.on_text_commit_requested(move |_text| {
            run_guarded("on_text_commit_requested", &commit_pending_text);
        });
    }
    {
        let overlay_weak = overlay_weak.clone();
        let pending_text_pos = pending_text_pos.clone();
        overlay.on_text_cancel_requested(move || {
            run_guarded("on_text_cancel_requested", || {
                *pending_text_pos.lock() = None;
                if let Some(overlay) = overlay_weak.upgrade() {
                    overlay.set_text_editing(false);
                    overlay.set_text_edit_value("".into());
                    overlay.invoke_focus_key_handler();
                }
            });
        });
    }

    // Coalesced preview state: at most one preview render per display frame (~16 ms)
    #[derive(Default)]
    struct PreviewCoalescer {
        last_render: Option<std::time::Instant>,
        pending: Option<((i32, i32), bool)>,
    }
    let preview_coalescer = Arc::new(Mutex::new(PreviewCoalescer::default()));
    let preview_timer = Rc::new(slint::Timer::default());

    // Unified pointer/touch event handling (kind: down / move / up)
    {
        let state_lock = state_lock.clone();
        let overlay_weak = overlay_weak.clone();
        let preview_coalescer = preview_coalescer.clone();
        let preview_timer = preview_timer.clone();
        let commit_pending_text = commit_pending_text.clone();
        let pending_text_pos = pending_text_pos.clone();
        overlay.on_touch_event(move |kind, lx, ly, modifiers, pressed| {
            let Some(overlay) = overlay_weak.upgrade() else {
                return;
            };
            if kind.as_str() == "down" {
                if overlay.get_text_editing() {
                    commit_pending_text();
                }
                overlay.set_show_color_picker(false);
                overlay.set_show_thickness_picker(false);
            }
            let scale = overlay.window().scale_factor();
            let (phys_x, phys_y) = coord::logical_to_physical_point(lx, ly, scale);

            let mut guard = state_lock.lock();
            let Some(state) = guard.as_mut() else {
                return;
            };

            let frame_w = state.raw_base.width();
            let frame_h = state.raw_base.height();

            match kind.as_str() {
                "down" => {
                    let mut start_text_edit = false;
                    let mut text_bounds = (0.0_f32, 0.0_f32, 100.0_f32, 40.0_f32);
                    match state.machine {
                        SelectionMachine::Idle => {
                            state.machine = SelectionMachine::Selecting;
                            state.drag_start = (phys_x, phys_y);
                            state.selection = SelectionRect {
                                x: phys_x,
                                y: phys_y,
                                w: 0,
                                h: 0,
                            };
                        }
                        SelectionMachine::Selected => {
                            // Test resize handles only when Tool::Select is active (matching UI handle visibility)
                            let handle_tol = geometry::dpi_scaled_tolerance(8.0, scale);
                            let resize_handle = if state.tool == Tool::Select {
                                interaction::hit_test_handle(
                                    &state.selection,
                                    (phys_x, phys_y),
                                    handle_tol,
                                )
                            } else {
                                None
                            };
                            if let Some(handle) = resize_handle {
                                state.machine = SelectionMachine::Resizing(handle);
                                state.drag_start = (phys_x, phys_y);
                                state.initial_rect = state.selection;
                            } else if state.tool == Tool::Select
                                && interaction::hit_test_selection(
                                    &state.selection,
                                    (phys_x, phys_y),
                                )
                            {
                                state.machine = SelectionMachine::Moving;
                                state.drag_start = (phys_x, phys_y);
                                state.initial_rect = state.selection;
                            } else if state.tool == Tool::Text
                                && interaction::hit_test_selection(
                                    &state.selection,
                                    (phys_x, phys_y),
                                )
                            {
                                *pending_text_pos.lock() = Some((phys_x, phys_y));
                                let (sel_lx, sel_ly, sel_lw, sel_lh) =
                                    coord::physical_to_logical_rect(
                                        state.selection.x,
                                        state.selection.y,
                                        state.selection.w,
                                        state.selection.h,
                                        scale,
                                    );
                                let max_w = (sel_lx + sel_lw - lx).max(40.0);
                                let max_h = (sel_ly + sel_lh - ly).max(28.0);
                                text_bounds = (lx, ly, max_w, max_h);
                                start_text_edit = true;
                            } else if state.tool != Tool::Select
                                && interaction::hit_test_selection(
                                    &state.selection,
                                    (phys_x, phys_y),
                                )
                            {
                                state.machine = SelectionMachine::Drawing;
                                state.start_drawing(phys_x, phys_y);
                            } else {
                                // Clicked outside existing selection -> start fresh selection
                                state.machine = SelectionMachine::Selecting;
                                state.drag_start = (phys_x, phys_y);
                                state.selection = SelectionRect {
                                    x: phys_x,
                                    y: phys_y,
                                    w: 0,
                                    h: 0,
                                };
                            }
                        }
                        _ => {}
                    }
                    sync_selection_to_overlay(&overlay, state);
                    if start_text_edit {
                        sync_tool_and_history_ui(&overlay, state);
                        drop(guard);
                        overlay.set_text_edit_x(text_bounds.0);
                        overlay.set_text_edit_y(text_bounds.1);
                        overlay.set_text_edit_max_w(text_bounds.2);
                        overlay.set_text_edit_max_h(text_bounds.3);
                        overlay.set_text_edit_value("".into());
                        overlay.set_text_editing(true);
                        overlay.invoke_focus_text_editor();
                    }
                }
                "move" => {
                    // Update hover cursor when not actively dragging
                    if !pressed && state.machine == SelectionMachine::Selected {
                        let handle_tol = geometry::dpi_scaled_tolerance(8.0, scale);
                        let resize_handle = if state.tool == Tool::Select {
                            interaction::hit_test_handle(
                                &state.selection,
                                (phys_x, phys_y),
                                handle_tol,
                            )
                        } else {
                            None
                        };
                        let cursor = if let Some(h) = resize_handle {
                            cursor_for_handle(h)
                        } else if interaction::hit_test_selection(
                            &state.selection,
                            (phys_x, phys_y),
                        ) {
                            if state.tool == Tool::Select {
                                "move"
                            } else if state.tool == Tool::Text {
                                "text"
                            } else {
                                "crosshair"
                            }
                        } else {
                            "crosshair"
                        };
                        overlay.set_cursor_name(cursor.into());
                    }

                    #[cfg(feature = "loupe")]
                    {
                        let (bytes, lw_px, lh_px, hex) =
                            state::render_loupe_rgba(state.composited_image(), phys_x, phys_y);
                        let mut buf =
                            slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(lw_px, lh_px);
                        let dst = buf.make_mut_bytes();
                        let len = dst.len().min(bytes.len());
                        dst[..len].copy_from_slice(&bytes[..len]);
                        overlay.set_loupe_image(slint::Image::from_rgba8(buf));
                        let screen_lw = coord::physical_to_logical(frame_w as f32, scale);
                        let screen_lh = coord::physical_to_logical(frame_h as f32, scale);
                        let pos_x = if lx + 142.0 > screen_lw {
                            (lx - 134.0).max(4.0)
                        } else {
                            lx + 16.0
                        };
                        let pos_y = if ly + 160.0 > screen_lh {
                            (ly - 150.0).max(4.0)
                        } else {
                            ly + 16.0
                        };
                        overlay.set_loupe_x(pos_x);
                        overlay.set_loupe_y(pos_y);
                        overlay.set_loupe_text(format!("({}, {}) {}", phys_x, phys_y, hex).into());
                        overlay.set_loupe_visible(true);
                    }

                    if pressed {
                        match state.machine {
                            SelectionMachine::Selecting => {
                                state.selection =
                                    interaction::normalize_rect(state.drag_start, (phys_x, phys_y));
                                sync_selection_to_overlay(&overlay, state);
                            }
                            SelectionMachine::Moving => {
                                let delta =
                                    (phys_x - state.drag_start.0, phys_y - state.drag_start.1);
                                state.selection = interaction::apply_move(
                                    &state.initial_rect,
                                    delta,
                                    frame_w,
                                    frame_h,
                                );
                                sync_selection_to_overlay(&overlay, state);
                            }
                            SelectionMachine::Resizing(handle) => {
                                let delta =
                                    (phys_x - state.drag_start.0, phys_y - state.drag_start.1);
                                state.selection = interaction::apply_resize(
                                    &state.initial_rect,
                                    handle,
                                    delta,
                                    frame_w,
                                    frame_h,
                                    16,
                                );
                                sync_selection_to_overlay(&overlay, state);
                            }
                            SelectionMachine::Drawing => {
                                let clamped_pt = interaction::clamp_point_to_selection(
                                    (phys_x, phys_y),
                                    &state.selection,
                                );
                                state.add_drawing_point(clamped_pt.0, clamped_pt.1);
                                let now = std::time::Instant::now();
                                let frame_interval = std::time::Duration::from_millis(16);
                                let should_render_now = {
                                    let mut coal = preview_coalescer.lock();
                                    let due = coal
                                        .last_render
                                        .map(|t| now.duration_since(t) >= frame_interval)
                                        .unwrap_or(true);
                                    if due {
                                        coal.last_render = Some(now);
                                        coal.pending = None;
                                        true
                                    } else {
                                        coal.pending = Some((clamped_pt, modifiers.shift));
                                        false
                                    }
                                };

                                if should_render_now {
                                    preview_timer.stop();
                                    if let Some((bx, by, bw, bh, rgba)) =
                                        state.render_preview_layer(clamped_pt, modifiers.shift)
                                    {
                                        sync_preview_layer(&overlay, bx, by, bw, bh, &rgba);
                                    }
                                } else if !preview_timer.running() {
                                    let state_lock_t = state_lock.clone();
                                    let overlay_weak_t = overlay_weak.clone();
                                    let coalescer_t = preview_coalescer.clone();
                                    preview_timer.start(
                                        slint::TimerMode::SingleShot,
                                        frame_interval,
                                        move || {
                                            let pending = {
                                                let mut coal = coalescer_t.lock();
                                                coal.last_render = Some(std::time::Instant::now());
                                                coal.pending.take()
                                            };
                                            if let Some((pt, shift)) = pending {
                                                let preview_data = {
                                                    let guard = state_lock_t.lock();
                                                    guard.as_ref().and_then(|s| {
                                                        if s.machine == SelectionMachine::Drawing {
                                                            s.render_preview_layer(pt, shift)
                                                        } else {
                                                            None
                                                        }
                                                    })
                                                };
                                                if let (Some(ov), Some((bx, by, bw, bh, rgba))) =
                                                    (overlay_weak_t.upgrade(), preview_data)
                                                {
                                                    sync_preview_layer(&ov, bx, by, bw, bh, &rgba);
                                                }
                                            }
                                        },
                                    );
                                }
                            }
                            _ => {}
                        }
                    }
                }
                "up" => {
                    match state.machine {
                        SelectionMachine::Selecting => {
                            let min_dim = if overlay.get_overlay_mode() == OverlayMode::RecordSelect
                            {
                                recorder::MIN_RECORDING_DIM
                            } else {
                                interaction::MIN_SELECTION_SIZE
                            };
                            if state.selection.w >= min_dim && state.selection.h >= min_dim {
                                state.machine = SelectionMachine::Selected;
                            } else {
                                state.machine = SelectionMachine::Idle;
                                state.selection = SelectionRect::default();
                            }
                        }
                        SelectionMachine::Moving | SelectionMachine::Resizing(_) => {
                            state.machine = SelectionMachine::Selected;
                        }
                        SelectionMachine::Drawing => {
                            preview_timer.stop();
                            {
                                let mut coal = preview_coalescer.lock();
                                coal.pending = None;
                                coal.last_render = None;
                            }
                            clear_preview_layer(&overlay);
                            let clamped_pt = interaction::clamp_point_to_selection(
                                (phys_x, phys_y),
                                &state.selection,
                            );
                            if let Some(ann) = state
                                .build_current_annotation_with_redact(clamped_pt, modifiers.shift)
                            {
                                state.commit_annotation(ann);
                                state.finish_drawing();
                                sync_overlay(&overlay_weak, state.composited_image());
                                sync_tool_and_history_ui(&overlay, state);
                            } else {
                                state.finish_drawing();
                            }
                            state.machine = SelectionMachine::Selected;
                        }
                        _ => {}
                    }
                    sync_selection_to_overlay(&overlay, state);
                }
                _ => {}
            }
        });
    }

    // Escape handler: cancels current drag/edit first, clears selection next, closes overlay if idle
    {
        let state_lock = state_lock.clone();
        let overlay_weak = overlay_weak.clone();
        let dismiss = dismiss.clone();
        overlay.on_escape_pressed(move || {
            let Some(overlay) = overlay_weak.upgrade() else {
                return;
            };
            if overlay.get_overlay_mode() == OverlayMode::Recording {
                return;
            }
            if overlay.get_show_thickness_picker() || overlay.get_show_color_picker() {
                overlay.set_show_thickness_picker(false);
                overlay.set_show_color_picker(false);
                return;
            }
            if overlay.get_text_editing() {
                *pending_text_pos.lock() = None;
                overlay.set_text_editing(false);
                overlay.set_text_edit_value("".into());
                overlay.invoke_focus_key_handler();
                return;
            }
            let mut guard = state_lock.lock();
            let Some(state) = guard.as_mut() else {
                // `dismiss` locks the state itself, so release it first.
                drop(guard);
                dismiss();
                return;
            };

            match state.machine {
                SelectionMachine::Selecting => {
                    // Cancel active selection drag
                    state.selection = SelectionRect::default();
                    state.machine = SelectionMachine::Idle;
                    sync_selection_to_overlay(&overlay, state);
                }
                SelectionMachine::Moving | SelectionMachine::Resizing(_) => {
                    // Cancel active move or resize, restore initial rect
                    state.selection = state.initial_rect;
                    state.machine = SelectionMachine::Selected;
                    sync_selection_to_overlay(&overlay, state);
                }
                SelectionMachine::Drawing => {
                    // Cancel active drawing stroke
                    preview_timer.stop();
                    {
                        let mut coal = preview_coalescer.lock();
                        coal.pending = None;
                        coal.last_render = None;
                    }
                    clear_preview_layer(&overlay);
                    state.finish_drawing();
                    state.machine = SelectionMachine::Selected;
                    sync_selection_to_overlay(&overlay, state);
                }
                SelectionMachine::Selected => {
                    // Clear selection and return to idle
                    state.selection = SelectionRect::default();
                    state.machine = SelectionMachine::Idle;
                    sync_selection_to_overlay(&overlay, state);
                }
                SelectionMachine::Idle => {
                    drop(guard);
                    dismiss();
                }
            }
        });
    }

    // Keyboard shortcuts (normalized across Latin QWERTY and Cyrillic Russian/Uzbek layouts)
    {
        let state_lock = state_lock.clone();
        let overlay_weak = overlay_weak.clone();
        let copy_action = copy_action.clone();
        let save_action = save_action.clone();
        let record_action = record_action.clone();
        overlay.on_key_event(move |text, ctrl, shift, alt| {
            let Some(key) = keyboard::normalize_key_text(&text) else {
                return;
            };
            let Some(overlay) = overlay_weak.upgrade() else {
                return;
            };
            let mode = overlay.get_overlay_mode();
            if mode == OverlayMode::Recording || overlay.get_text_editing() {
                return;
            }
            {
                let guard = state_lock.lock();
                if guard.as_ref().is_some_and(|s| {
                    matches!(
                        s.machine,
                        SelectionMachine::Selecting
                            | SelectionMachine::Moving
                            | SelectionMachine::Resizing(_)
                            | SelectionMachine::Drawing
                    )
                }) {
                    return;
                }
            }

            if ctrl {
                match key {
                    'a' => {
                        let mut guard = state_lock.lock();
                        if let Some(state) = guard.as_mut() {
                            let w = state.raw_base.width();
                            let h = state.raw_base.height();
                            state.selection.set_bounds(0, 0, w, h);
                            state.machine = SelectionMachine::Selected;
                            sync_selection_to_overlay(&overlay, state);
                        }
                    }
                    'c' if mode == OverlayMode::Screenshot => {
                        copy_action();
                    }
                    's' if mode == OverlayMode::Screenshot => {
                        save_action();
                    }
                    'r' => {
                        record_action();
                    }
                    'z' if !shift && mode == OverlayMode::Screenshot => {
                        let mut guard = state_lock.lock();
                        if let Some(state) = guard.as_mut() {
                            if state.undo() {
                                sync_overlay(&overlay_weak, state.composited_image());
                            }
                            sync_tool_and_history_ui(&overlay, state);
                        }
                    }
                    'y' | 'z' if mode == OverlayMode::Screenshot => {
                        let mut guard = state_lock.lock();
                        if let Some(state) = guard.as_mut() {
                            if state.redo() {
                                sync_overlay(&overlay_weak, state.composited_image());
                            }
                            sync_tool_and_history_ui(&overlay, state);
                        }
                    }
                    _ => {}
                }
            } else if !alt && mode == OverlayMode::Screenshot {
                let tool = match key {
                    'p' => Some(Tool::Pen),
                    'l' => Some(Tool::Line),
                    'a' => Some(Tool::Arrow),
                    'r' => Some(Tool::Rectangle),
                    'm' => Some(Tool::Marker),
                    'b' => Some(Tool::Redact),
                    't' => Some(Tool::Text),
                    _ => None,
                };
                if let Some(t) = tool {
                    let mut guard = state_lock.lock();
                    if let Some(state) = guard.as_mut() {
                        let new_tool = if state.tool == t { Tool::Select } else { t };
                        state.set_tool(new_tool);
                        overlay.set_active_tool(new_tool.as_str_id().into());
                        sync_tool_and_history_ui(&overlay, state);
                    }
                }
            }
        });
    }

    if is_oneshot {
        if !perform_capture(&overlay, &state_lock, false) {
            eprintln!("Frem: Could not capture screen, aborting without opening blank window.");
            return Ok(());
        }
    } else {
        println!("Frem: Running silently in daemon mode.");
        // Replay commands (e.g. the first `frem --area`) received while starting up.
        daemon::mark_ready();
    }

    // Keep daemon alive on both Windows and Linux until explicit Quit.
    slint::run_event_loop_until_quit()?;

    destroy_recording_ui();
    recorder_ctrl.cancel();
    daemon::set_recording_active(false);
    if !is_oneshot {
        daemon::cleanup_ipc_socket();
    }

    {
        let mut guard = state_lock.lock();
        if let Some(state) = guard.as_mut() {
            state.sanitize();
        }
        *guard = None;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_should_retry_capture() {
        assert!(should_retry_capture(false));
        assert!(!should_retry_capture(true));
    }
}
