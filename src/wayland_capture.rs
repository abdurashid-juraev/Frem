//! Native 3-tier Linux Wayland still-screen capture engine.
//!
//! Tier 1: `zwlr_screencopy_manager_v1` (instant, zero-dialog, zero disk I/O on wlroots
//!         compositors: Sway, Hyprland, River, Niri, COSMIC).
//! Tier 2: `ashpd::desktop::screenshot::Screenshot` (`org.freedesktop.portal.Screenshot`):
//!         - Attempt 2a: `interactive(false)` + `modal(false)` for instant silent capture.
//!         - Attempt 2b: `interactive(true)` + `modal(false)` when portal rejects silent capture
//!           (e.g. first-time permission not yet granted or hotkey-grab cancel race on GNOME).
//!           Distinguishes intentional user cancel (`CaptureError::Canceled`) from portal rejection.
//! Tier 3: `ashpd` `ScreenCast` + PipeWire single-frame capture via [`crate::wayland_recorder`],
//!         reusing `UserConfig::wayland_restore_tokens` for zero-prompt captures once authorized.

use crate::capture::{
    crop_image_clamped, get_cursor_pos, is_all_black_frame, CaptureError, RawCapturedFrame,
};
use crate::linux_desktop::block_on_timeout;
use crate::wayland_recorder;
use ashpd::desktop::screenshot::Screenshot;
use ashpd::desktop::ResponseError;
use image::RgbaImage;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::os::fd::AsFd;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use wayland_client::protocol::{wl_buffer, wl_output, wl_registry, wl_shm, wl_shm_pool};
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1, zwlr_screencopy_manager_v1,
};

static WLR_SHM_SEQ: AtomicU64 = AtomicU64::new(1);

/// Minimum elapsed time for a non-interactive portal `Cancelled` response to be treated as
/// an intentional human click on a permission dialog rather than an instant portal refusal
/// or hotkey-grab cancel race on GNOME.
const INSTANT_CANCEL_RACE_THRESHOLD: Duration = Duration::from_millis(250);

/// How long the portal may take, including the user answering a permission dialog.
const SILENT_SHOT_TIMEOUT: Duration = Duration::from_secs(60);
/// Same for the interactive portal, where the user also picks what to capture.
const INTERACTIVE_SHOT_TIMEOUT: Duration = Duration::from_secs(180);

/// Captures a single still screenshot on Linux Wayland using the 3-tier native pipeline.
pub fn capture_wayland_screen() -> Result<RawCapturedFrame, CaptureError> {
    let mut diagnostics: Vec<String> = Vec::new();
    let mut black_fallback: Option<RawCapturedFrame> = None;
    let mut last_permission_err: Option<String> = None;
    let mut last_transient_err: Option<String> = None;

    // ------------------------------------------------------------------------
    // Tier 1: wlr-screencopy (Sway, Hyprland, River, Niri, COSMIC)
    // ------------------------------------------------------------------------
    match try_wlr_screencopy() {
        Ok(frame) => {
            if !is_all_black_frame(&frame.raw_image) {
                return Ok(frame);
            }
            diagnostics.push("wlr-screencopy returned an all-black frame".to_string());
            black_fallback = Some(frame);
        }
        Err(CaptureError::BackendUnavailable(msg)) => {
            diagnostics.push(format!("wlr-screencopy: {}", msg));
        }
        Err(CaptureError::Transient(msg)) => {
            diagnostics.push(format!("wlr-screencopy: {}", msg));
            last_transient_err = Some(msg);
        }
        Err(err) => {
            diagnostics.push(format!("wlr-screencopy: {}", err));
        }
    }

    // ------------------------------------------------------------------------
    // Tier 2: ashpd org.freedesktop.portal.Screenshot (GNOME, KDE, etc.)
    // ------------------------------------------------------------------------
    match try_ashpd_screenshot() {
        Ok(frame) => {
            if !is_all_black_frame(&frame.raw_image) {
                return Ok(frame);
            }
            diagnostics.push("portal Screenshot returned an all-black frame".to_string());
            black_fallback = Some(frame);
        }
        Err(CaptureError::Canceled) => {
            // Intentional user cancel: stop immediately without popping up ScreenCast.
            return Err(CaptureError::Canceled);
        }
        Err(err @ CaptureError::TimedOut(_)) => {
            // ScreenCast is served by the same stuck portal: do not wait a second time.
            return Err(err);
        }
        Err(CaptureError::PermissionDenied(msg)) => {
            diagnostics.push(format!("portal Screenshot: {}", msg));
            last_permission_err = Some(msg);
        }
        Err(CaptureError::Transient(msg)) => {
            diagnostics.push(format!("portal Screenshot: {}", msg));
            last_transient_err = Some(msg);
        }
        Err(err) => {
            diagnostics.push(format!("portal Screenshot: {}", err));
        }
    }

    // ------------------------------------------------------------------------
    // Tier 3: ashpd ScreenCast + PipeWire 1-frame capture (uses restore_token)
    // ------------------------------------------------------------------------
    match wayland_recorder::capture_single_frame_via_screencast() {
        Ok(frame) => {
            // Final native Wayland backend succeeded cleanly without OS/DRM error;
            // accept even if the user's screen happens to be solid black.
            return Ok(frame);
        }
        Err(CaptureError::Canceled) => {
            return Err(CaptureError::Canceled);
        }
        Err(CaptureError::PermissionDenied(msg)) => {
            diagnostics.push(format!("ScreenCast+PipeWire: {}", msg));
            last_permission_err = Some(msg);
        }
        Err(CaptureError::Transient(msg)) => {
            diagnostics.push(format!("ScreenCast+PipeWire: {}", msg));
            last_transient_err = Some(msg);
        }
        Err(err) => {
            diagnostics.push(format!("ScreenCast+PipeWire: {}", err));
        }
    }

    // If an earlier native tier captured a valid frame that happened to be solid black,
    // and no permission error blocked us, accept it rather than blocking dark screens.
    if let Some(frame) = black_fallback {
        if last_permission_err.is_none() {
            return Ok(frame);
        }
    }

    let summary = diagnostics.join(" | ");
    if last_permission_err.is_some() {
        Err(CaptureError::PermissionDenied(summary))
    } else if last_transient_err.is_some() {
        Err(CaptureError::Transient(summary))
    } else {
        Err(CaptureError::BackendUnavailable(summary))
    }
}

// ============================================================================
// Tier 1: Native `zwlr_screencopy_manager_v1`
// ============================================================================

struct WlOutputInfo {
    output: wl_output::WlOutput,
    geometry: OutputGeometry,
}

/// Properties of a `wl_output`. `width` and `height` are the panel's native mode, before
/// `transform` is applied.
#[derive(Debug, Clone)]
struct OutputGeometry {
    name: Option<String>,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    scale: i32,
    transform: wl_output::Transform,
}

impl OutputGeometry {
    fn unknown() -> Self {
        Self {
            name: None,
            x: 0,
            y: 0,
            width: 0,
            height: 0,
            scale: 1,
            transform: wl_output::Transform::Normal,
        }
    }

    /// Physical size as the user sees it: swapped for monitors in portrait orientation.
    fn upright_size(&self) -> (i32, i32) {
        use wl_output::Transform;
        match self.transform {
            Transform::_90 | Transform::_270 | Transform::Flipped90 | Transform::Flipped270 => {
                (self.height, self.width)
            }
            _ => (self.width, self.height),
        }
    }
}

#[derive(Clone, Copy)]
struct ShmFrameSpec {
    format: wl_shm::Format,
    width: u32,
    height: u32,
    stride: u32,
}

struct ScreencopyState {
    shm: Option<wl_shm::WlShm>,
    manager: Option<zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1>,
    manager_version: u32,
    outputs: Vec<WlOutputInfo>,
    shm_spec: Option<ShmFrameSpec>,
    buffer_done: bool,
    y_invert: bool,
    ready: bool,
    failed: bool,
}

impl Dispatch<wl_registry::WlRegistry, ()> for ScreencopyState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_shm" if state.shm.is_none() => {
                    state.shm = Some(registry.bind::<wl_shm::WlShm, _, _>(name, 1, qh, ()));
                }
                "zwlr_screencopy_manager_v1" if state.manager.is_none() => {
                    let bound_ver = version.min(3);
                    state.manager_version = bound_ver;
                    state.manager = Some(
                        registry.bind::<zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1, _, _>(
                            name,
                            bound_ver,
                            qh,
                            (),
                        ),
                    );
                }
                "wl_output" => {
                    let idx = state.outputs.len();
                    let bound_ver = version.min(4);
                    let output =
                        registry.bind::<wl_output::WlOutput, _, _>(name, bound_ver, qh, idx);
                    state.outputs.push(WlOutputInfo {
                        output,
                        geometry: OutputGeometry::unknown(),
                    });
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<wl_shm::WlShm, ()> for ScreencopyState {
    fn event(
        _: &mut Self,
        _: &wl_shm::WlShm,
        _: wl_shm::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_shm_pool::WlShmPool, ()> for ScreencopyState {
    fn event(
        _: &mut Self,
        _: &wl_shm_pool::WlShmPool,
        _: wl_shm_pool::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_buffer::WlBuffer, ()> for ScreencopyState {
    fn event(
        _: &mut Self,
        _: &wl_buffer::WlBuffer,
        _: wl_buffer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_output::WlOutput, usize> for ScreencopyState {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        idx: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(info) = state.outputs.get_mut(*idx).map(|o| &mut o.geometry) else {
            return;
        };
        match event {
            wl_output::Event::Geometry {
                x, y, transform, ..
            } => {
                info.x = x;
                info.y = y;
                if let WEnum::Value(transform) = transform {
                    info.transform = transform;
                }
            }
            wl_output::Event::Name { name } => {
                info.name = Some(name);
            }
            wl_output::Event::Mode {
                flags,
                width,
                height,
                ..
            } => {
                if let WEnum::Value(mode_flags) = flags {
                    if mode_flags.contains(wl_output::Mode::Current) {
                        info.width = width;
                        info.height = height;
                    }
                } else if info.width == 0 {
                    info.width = width;
                    info.height = height;
                }
            }
            wl_output::Event::Scale { factor } => {
                info.scale = factor.max(1);
            }
            _ => {}
        }
    }
}

impl Dispatch<zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1, ()> for ScreencopyState {
    fn event(
        _: &mut Self,
        _: &zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
        _: zwlr_screencopy_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1, ()> for ScreencopyState {
    fn event(
        state: &mut Self,
        _: &zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1,
        event: zwlr_screencopy_frame_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_screencopy_frame_v1::Event::Buffer {
                format: WEnum::Value(fmt),
                width,
                height,
                stride,
            } => {
                if is_supported_shm_format(fmt) && state.shm_spec.is_none() {
                    state.shm_spec = Some(ShmFrameSpec {
                        format: fmt,
                        width,
                        height,
                        stride,
                    });
                }
            }
            zwlr_screencopy_frame_v1::Event::BufferDone => {
                state.buffer_done = true;
            }
            zwlr_screencopy_frame_v1::Event::Flags {
                flags: WEnum::Value(f),
            } => {
                state.y_invert = f.contains(zwlr_screencopy_frame_v1::Flags::YInvert);
            }
            zwlr_screencopy_frame_v1::Event::Ready { .. } => {
                state.ready = true;
            }
            zwlr_screencopy_frame_v1::Event::Failed => {
                state.failed = true;
            }
            _ => {}
        }
    }
}

fn is_supported_shm_format(fmt: wl_shm::Format) -> bool {
    matches!(
        fmt,
        wl_shm::Format::Argb8888
            | wl_shm::Format::Xrgb8888
            | wl_shm::Format::Abgr8888
            | wl_shm::Format::Xbgr8888
            | wl_shm::Format::Bgra8888
            | wl_shm::Format::Bgrx8888
            | wl_shm::Format::Rgba8888
            | wl_shm::Format::Rgbx8888
    )
}

fn create_shm_file(size: usize) -> Option<File> {
    let pid = std::process::id();
    let base_dirs = [std::path::PathBuf::from("/dev/shm"), std::env::temp_dir()];
    for dir in base_dirs {
        if !dir.is_dir() {
            continue;
        }
        for _ in 0..16 {
            let seq = WLR_SHM_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = dir.join(format!("frem_screencopy_{}_{}", pid, seq));
            if let Ok(file) = OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&path)
            {
                let _ = std::fs::remove_file(&path);
                if file.set_len(size as u64).is_ok() {
                    return Some(file);
                }
            }
        }
    }
    None
}

/// Converts raw Wayland SHM pixel bytes into RGBA8 (`alpha = 255`), handling row stride
/// and optional vertical inversion (`y_invert`).
fn convert_shm_to_rgba(
    raw: &[u8],
    width: u32,
    height: u32,
    stride: u32,
    format: wl_shm::Format,
    y_invert: bool,
) -> Option<RgbaImage> {
    let w = width as usize;
    let h = height as usize;
    let stride_usize = stride as usize;
    if w == 0 || h == 0 || stride_usize < w.checked_mul(4)? {
        return None;
    }
    let min_bytes = stride_usize.checked_mul(h)?;
    if raw.len() < min_bytes {
        return None;
    }

    let mut out = vec![0u8; w.checked_mul(h)?.checked_mul(4)?];
    for row in 0..h {
        let src_row_idx = if y_invert { h - 1 - row } else { row };
        let src_row = &raw[src_row_idx * stride_usize..src_row_idx * stride_usize + w * 4];
        let dst_row = &mut out[row * w * 4..(row + 1) * w * 4];

        let (dst_chunks, _) = dst_row.as_chunks_mut::<4>();
        let (src_chunks, _) = src_row.as_chunks::<4>();
        for (dst_px, src_px) in dst_chunks.iter_mut().zip(src_chunks.iter()) {
            match format {
                // Little-endian memory layout: [B, G, R, A/X]
                wl_shm::Format::Argb8888 | wl_shm::Format::Xrgb8888 => {
                    dst_px[0] = src_px[2];
                    dst_px[1] = src_px[1];
                    dst_px[2] = src_px[0];
                    dst_px[3] = 255;
                }
                // Little-endian memory layout: [R, G, B, A/X]
                wl_shm::Format::Abgr8888 | wl_shm::Format::Xbgr8888 => {
                    dst_px[0] = src_px[0];
                    dst_px[1] = src_px[1];
                    dst_px[2] = src_px[2];
                    dst_px[3] = 255;
                }
                // Little-endian memory layout: [A/X, R, G, B]
                wl_shm::Format::Bgra8888 | wl_shm::Format::Bgrx8888 => {
                    dst_px[0] = src_px[1];
                    dst_px[1] = src_px[2];
                    dst_px[2] = src_px[3];
                    dst_px[3] = 255;
                }
                // Little-endian memory layout: [A/X, B, G, R]
                wl_shm::Format::Rgba8888 | wl_shm::Format::Rgbx8888 => {
                    dst_px[0] = src_px[3];
                    dst_px[1] = src_px[2];
                    dst_px[2] = src_px[1];
                    dst_px[3] = 255;
                }
                _ => return None,
            }
        }
    }

    RgbaImage::from_raw(width, height, out)
}

/// Undoes the output transform, since wlr-screencopy returns the panel's native framebuffer.
///
/// `wl_output` transforms describe a counter-clockwise rotation of the (optionally mirrored)
/// content, so they are reverted by a clockwise rotation followed by the mirroring.
fn to_upright(img: RgbaImage, transform: wl_output::Transform) -> RgbaImage {
    use image::imageops::{flip_horizontal, rotate180, rotate270, rotate90};
    use wl_output::Transform;
    match transform {
        Transform::_90 => rotate90(&img),
        Transform::_180 => rotate180(&img),
        Transform::_270 => rotate270(&img),
        Transform::Flipped => flip_horizontal(&img),
        Transform::Flipped90 => flip_horizontal(&rotate90(&img)),
        Transform::Flipped180 => flip_horizontal(&rotate180(&img)),
        Transform::Flipped270 => flip_horizontal(&rotate270(&img)),
        _ => img,
    }
}

/// Extracts the focused output name from `swaymsg -t get_outputs` / `hyprctl -j monitors`.
/// Both print a JSON array of objects with `name` and `focused`.
fn parse_focused_output(json: &[u8]) -> Option<String> {
    let outputs: serde_json::Value = serde_json::from_slice(json).ok()?;
    outputs
        .as_array()?
        .iter()
        .find(|o| o.get("focused").and_then(|f| f.as_bool()) == Some(true))?
        .get("name")?
        .as_str()
        .map(str::to_string)
}

/// Asks Sway or Hyprland which output is focused. Wayland hides the cursor position, and the
/// one reported by XWayland is outdated while the cursor is over a native Wayland window.
fn focused_output_name() -> Option<String> {
    let mut command = if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some() {
        let mut c = std::process::Command::new("hyprctl");
        c.args(["-j", "monitors"]);
        c
    } else if std::env::var_os("SWAYSOCK").is_some() {
        let mut c = std::process::Command::new("swaymsg");
        c.args(["-r", "-t", "get_outputs"]);
        c
    } else {
        return None;
    };
    let result = command.stdin(std::process::Stdio::null()).output().ok()?;
    if !result.status.success() {
        return None;
    }
    parse_focused_output(&result.stdout)
}

/// Picks the focused output, then the one under the cursor, then the first usable one.
fn select_wl_output_index(
    outputs: &[&OutputGeometry],
    focused: Option<&str>,
    cursor: Option<(i32, i32)>,
) -> Option<usize> {
    if outputs.is_empty() {
        return None;
    }
    if let Some(idx) = focused.and_then(|name| {
        outputs
            .iter()
            .position(|o| o.width > 0 && o.height > 0 && o.name.as_deref() == Some(name))
    }) {
        return Some(idx);
    }
    if let Some((cx, cy)) = cursor {
        let covers = |o: &OutputGeometry, scale: i32| {
            let (w, h) = o.upright_size();
            cx >= o.x && cy >= o.y && cx < o.x + w / scale && cy < o.y + h / scale
        };
        // The cursor is normally in logical pixels.
        if let Some(idx) = outputs.iter().position(|o| covers(o, o.scale.max(1))) {
            return Some(idx);
        }
        // Fractional scales are rounded up in `wl_output`, so also try the physical size.
        // It can overlap the neighbours: prefer the output that starts closest to the cursor.
        if let Some((idx, _)) = outputs
            .iter()
            .enumerate()
            .filter(|(_, o)| covers(o, 1))
            .min_by_key(|(_, o)| (cx - o.x) + (cy - o.y))
        {
            return Some(idx);
        }
    }
    outputs
        .iter()
        .position(|o| o.width > 0 && o.height > 0)
        .or(Some(0))
}

fn select_active_output(outputs: &[WlOutputInfo]) -> Option<usize> {
    let geometries: Vec<&OutputGeometry> = outputs.iter().map(|o| &o.geometry).collect();
    let focused = if outputs.len() > 1 {
        focused_output_name()
    } else {
        None
    };
    select_wl_output_index(&geometries, focused.as_deref(), get_cursor_pos())
}

/// Queries the active Wayland `wl_output` physical pixel bounds `(x, y, width, height)` directly
/// via the core Wayland protocol (works on GNOME, KDE, Sway, Hyprland, and pure Wayland sessions
/// without XWayland, returning true physical mode dimensions on fractional/HiDPI setups).
pub fn query_active_wayland_output() -> Option<(i32, i32, u32, u32)> {
    let outputs = query_wayland_outputs()?;
    let info = &outputs.get(select_active_output(&outputs)?)?.geometry;
    let (width, height) = info.upright_size();
    if width <= 0 || height <= 0 {
        return None;
    }
    Some((info.x, info.y, width as u32, height as u32))
}

/// Lists the top-left corner of every Wayland output in compositor coordinates.
pub(crate) fn wayland_output_origins() -> Vec<(i32, i32)> {
    query_wayland_outputs()
        .unwrap_or_default()
        .iter()
        .map(|o| (o.geometry.x, o.geometry.y))
        .collect()
}

fn query_wayland_outputs() -> Option<Vec<WlOutputInfo>> {
    let conn = Connection::connect_to_env().ok()?;
    let mut event_queue = conn.new_event_queue::<ScreencopyState>();
    let qh = event_queue.handle();

    let display = conn.display();
    let _registry = display.get_registry(&qh, ());

    let mut state = ScreencopyState {
        shm: None,
        manager: None,
        manager_version: 0,
        outputs: Vec::new(),
        shm_spec: None,
        buffer_done: false,
        y_invert: false,
        ready: false,
        failed: false,
    };

    event_queue.roundtrip(&mut state).ok()?;
    event_queue.roundtrip(&mut state).ok()?;

    if let Some(m) = state.manager.take() {
        m.destroy();
    }
    Some(state.outputs)
}

fn try_wlr_screencopy() -> Result<RawCapturedFrame, CaptureError> {
    let conn = Connection::connect_to_env().map_err(|e| {
        CaptureError::BackendUnavailable(format!("Wayland display connection failed: {}", e))
    })?;
    let mut event_queue = conn.new_event_queue::<ScreencopyState>();
    let qh = event_queue.handle();

    let display = conn.display();
    let _registry = display.get_registry(&qh, ());

    let mut state = ScreencopyState {
        shm: None,
        manager: None,
        manager_version: 0,
        outputs: Vec::new(),
        shm_spec: None,
        buffer_done: false,
        y_invert: false,
        ready: false,
        failed: false,
    };

    // First roundtrip discovers globals; second roundtrip collects wl_output geometry/mode/scale.
    event_queue.roundtrip(&mut state).map_err(|e| {
        CaptureError::BackendUnavailable(format!("Wayland registry roundtrip failed: {}", e))
    })?;
    event_queue.roundtrip(&mut state).map_err(|e| {
        CaptureError::BackendUnavailable(format!("Wayland output roundtrip failed: {}", e))
    })?;

    let manager = match state.manager.clone() {
        Some(m) => m,
        None => {
            return Err(CaptureError::BackendUnavailable(
                "zwlr_screencopy_manager_v1 not advertised by compositor".to_string(),
            ));
        }
    };
    let shm = match state.shm.clone() {
        Some(s) => s,
        None => {
            manager.destroy();
            return Err(CaptureError::BackendUnavailable(
                "wl_shm global unavailable".to_string(),
            ));
        }
    };

    let output_idx = match select_active_output(&state.outputs) {
        Some(idx) => idx,
        None => {
            manager.destroy();
            return Err(CaptureError::BackendUnavailable(
                "No Wayland wl_output found".to_string(),
            ));
        }
    };
    let output_x = state.outputs[output_idx].geometry.x;
    let output_y = state.outputs[output_idx].geometry.y;
    let output_transform = state.outputs[output_idx].geometry.transform;
    let output = state.outputs[output_idx].output.clone();

    // overlay_cursor = 0 so still screenshots do not bake in a frozen cursor.
    let frame = manager.capture_output(0, &output, &qh, ());
    event_queue.roundtrip(&mut state).map_err(|e| {
        frame.destroy();
        manager.destroy();
        CaptureError::Transient(format!("wlr-screencopy buffer negotiation failed: {}", e))
    })?;

    if state.failed {
        frame.destroy();
        manager.destroy();
        return Err(CaptureError::Transient(
            "Compositor reported wlr-screencopy failed during negotiation".to_string(),
        ));
    }

    // For v3 managers, if BufferDone wasn't delivered on the first roundtrip, do one more.
    if state.manager_version >= 3 && !state.buffer_done && !state.failed {
        let _ = event_queue.roundtrip(&mut state);
    }

    let spec = match state.shm_spec {
        Some(s) => s,
        None => {
            frame.destroy();
            manager.destroy();
            return Err(CaptureError::BackendUnavailable(
                "Compositor advertised no supported wl_shm format for wlr-screencopy".to_string(),
            ));
        }
    };

    let byte_len = (spec.stride as usize).saturating_mul(spec.height as usize);
    let mut shm_file = match create_shm_file(byte_len) {
        Some(f) => f,
        None => {
            frame.destroy();
            manager.destroy();
            return Err(CaptureError::Transient(
                "Failed to allocate SHM buffer for wlr-screencopy".to_string(),
            ));
        }
    };

    let pool = shm.create_pool(shm_file.as_fd(), byte_len as i32, &qh, ());
    let buffer = pool.create_buffer(
        0,
        spec.width as i32,
        spec.height as i32,
        spec.stride as i32,
        spec.format,
        &qh,
        (),
    );

    frame.copy(&buffer);
    let _ = conn.flush();

    let deadline = Instant::now() + Duration::from_secs(3);
    while !state.ready && !state.failed && Instant::now() < deadline {
        if let Err(e) = event_queue.roundtrip(&mut state) {
            buffer.destroy();
            pool.destroy();
            frame.destroy();
            manager.destroy();
            return Err(CaptureError::Transient(format!(
                "wlr-screencopy copy wait failed: {}",
                e
            )));
        }
        if !state.ready && !state.failed {
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    buffer.destroy();
    pool.destroy();
    frame.destroy();
    manager.destroy();
    let _ = conn.flush();

    if state.failed || !state.ready {
        return Err(CaptureError::Transient(
            "wlr-screencopy frame copy failed or timed out".to_string(),
        ));
    }

    let mut raw = vec![0u8; byte_len];
    shm_file
        .seek(SeekFrom::Start(0))
        .and_then(|_| shm_file.read_exact(&mut raw))
        .map_err(|e| {
            CaptureError::Transient(format!("Failed reading wlr-screencopy SHM file: {}", e))
        })?;

    let raw_image = convert_shm_to_rgba(
        &raw,
        spec.width,
        spec.height,
        spec.stride,
        spec.format,
        state.y_invert,
    )
    .ok_or_else(|| {
        CaptureError::Transient("Failed converting wlr-screencopy pixels to RGBA".to_string())
    })?;
    let raw_image = to_upright(raw_image, output_transform);
    let (width, height) = raw_image.dimensions();

    Ok(RawCapturedFrame {
        raw_image,
        x: output_x,
        y: output_y,
        width,
        height,
    })
}

// ============================================================================
// Tier 2: Native `ashpd::desktop::screenshot::Screenshot`
// ============================================================================

enum PortalShotError {
    UserCanceled,
    PermissionOrRejected(String),
    Unavailable(String),
    TimedOut(String),
    Transient(String),
}

fn classify_portal_screenshot_error(err: ashpd::Error) -> PortalShotError {
    match err {
        ashpd::Error::Response(ResponseError::Cancelled)
        | ashpd::Error::Portal(ashpd::PortalError::Cancelled(_)) => PortalShotError::UserCanceled,
        ashpd::Error::Response(ResponseError::Other) => PortalShotError::PermissionOrRejected(
            "Portal returned status=Other (non-interactive permission not granted or desktop busy)"
                .to_string(),
        ),
        ashpd::Error::Portal(ashpd::PortalError::NotAllowed(msg)) => {
            PortalShotError::PermissionOrRejected(format!("Portal NotAllowed: {}", msg))
        }
        ashpd::Error::Portal(ashpd::PortalError::Failed(msg)) => {
            PortalShotError::PermissionOrRejected(format!("Portal Failed: {}", msg))
        }
        ashpd::Error::PortalNotFound(iface) => {
            PortalShotError::Unavailable(format!("Portal interface `{}` not found", iface))
        }
        ashpd::Error::Zbus(e) => {
            let s = e.to_string();
            if s.contains("ServiceUnknown") || s.contains("UnknownObject") || s.contains("NoReply")
            {
                PortalShotError::Unavailable(format!("D-Bus portal unavailable: {}", s))
            } else {
                PortalShotError::Transient(format!("D-Bus error: {}", s))
            }
        }
        ashpd::Error::NoResponse => {
            PortalShotError::Transient("Portal returned no response signal".to_string())
        }
        other => PortalShotError::Transient(other.to_string()),
    }
}

fn run_ashpd_screenshot(interactive: bool) -> Result<RawCapturedFrame, PortalShotError> {
    let timeout = if interactive {
        INTERACTIVE_SHOT_TIMEOUT
    } else {
        SILENT_SHOT_TIMEOUT
    };
    let request = async move {
        Screenshot::request()
            .interactive(interactive)
            .modal(false)
            .send()
            .await?
            .response()
    };
    let shot = block_on_timeout(request, timeout)
        .ok_or_else(|| {
            PortalShotError::TimedOut(format!(
                "Screenshot portal did not respond within {} seconds",
                timeout.as_secs()
            ))
        })?
        .map_err(classify_portal_screenshot_error)?;

    let path = shot.uri().to_file_path().map_err(|_| {
        PortalShotError::Transient(format!(
            "Portal returned non-file screenshot URI: {}",
            shot.uri()
        ))
    })?;

    let load_res = image::open(&path).map(|img| img.to_rgba8());
    // Always remove the temporary portal file so user Pictures/tmp directories stay clean.
    let _ = std::fs::remove_file(&path);

    let full_img = load_res.map_err(|e| {
        PortalShotError::Transient(format!(
            "Failed decoding portal screenshot PNG ({}): {}",
            path.display(),
            e
        ))
    })?;

    Ok(maybe_crop_portal_monitor(full_img))
}

/// If the portal returned a multi-monitor virtual desktop image and we can unambiguously
/// identify the active monitor's sub-rectangle inside it, crop cleanly to that monitor.
/// Otherwise (single monitor, interactive selection, or fractional-scale mismatch), return
/// the captured image untouched so we never fail on coordinate rounding.
fn maybe_crop_portal_monitor(full_img: RgbaImage) -> RawCapturedFrame {
    let (img_w, img_h) = full_img.dimensions();
    if let Ok(monitors) = xcap::Monitor::all() {
        if monitors.len() > 1 {
            let cursor_pos = get_cursor_pos();
            // xcap geometry is divided by the scale factor while the cursor is physical, so
            // match the monitor by RandR output id first.
            let active = crate::capture::active_x11_monitor();
            let chosen = active
                .as_ref()
                .and_then(|p| {
                    monitors
                        .iter()
                        .find(|m| p.output_ids.contains(&m.id()))
                        .cloned()
                })
                .or_else(|| cursor_pos.and_then(|(cx, cy)| xcap::Monitor::from_point(cx, cy).ok()))
                .or_else(|| monitors.iter().find(|m| m.is_primary()).cloned())
                .or_else(|| monitors.first().cloned());

            if let Some(m) = chosen {
                // Compute virtual-desktop minimum origin so negative monitor coordinates map to (0, 0).
                let min_x = monitors.iter().map(|mon| mon.x()).min().unwrap_or(0);
                let min_y = monitors.iter().map(|mon| mon.y()).min().unwrap_or(0);
                let scale = m.scale_factor().max(1.0);
                let rel_x = (((m.x() - min_x) as f32) * scale).round() as i32;
                let rel_y = (((m.y() - min_y) as f32) * scale).round() as i32;
                let mon_w = ((m.width() as f32) * scale).round() as u32;
                let mon_h = ((m.height() as f32) * scale).round() as u32;

                // Only crop if the portal image is actually larger than this monitor and
                // fully covers the target rectangle (protects against interactive single-monitor
                // or single-window portal screenshots).
                if (img_w > mon_w || img_h > mon_h)
                    && rel_x >= 0
                    && rel_y >= 0
                    && (rel_x as u32).saturating_add(mon_w) <= img_w.saturating_add(2)
                    && (rel_y as u32).saturating_add(mon_h) <= img_h.saturating_add(2)
                {
                    if let Some(cropped) = crop_image_clamped(&full_img, rel_x, rel_y, mon_w, mon_h)
                    {
                        let (cw, ch) = cropped.dimensions();
                        // Report root coordinates, which the recording curtain also uses.
                        let (x, y) = active
                            .filter(|p| p.output_ids.contains(&m.id()))
                            .map_or_else(|| (m.x(), m.y()), |p| (p.x, p.y));
                        return RawCapturedFrame {
                            raw_image: cropped,
                            x,
                            y,
                            width: cw,
                            height: ch,
                        };
                    }
                }
            }
        }
    }

    RawCapturedFrame {
        raw_image: full_img,
        x: 0,
        y: 0,
        width: img_w,
        height: img_h,
    }
}

fn try_ashpd_screenshot() -> Result<RawCapturedFrame, CaptureError> {
    // Attempt 2a: fast non-interactive screenshot.
    let start = Instant::now();
    match run_ashpd_screenshot(false) {
        Ok(frame) => return Ok(frame),
        Err(PortalShotError::UserCanceled) => {
            if start.elapsed() >= INSTANT_CANCEL_RACE_THRESHOLD {
                // User saw a permission dialog and explicitly canceled it.
                return Err(CaptureError::Canceled);
            }
            // Instantaneous Cancelled (< 250ms) on GNOME frequently indicates silent portal
            // rejection or hotkey-grab contention; fall through to interactive portal attempt.
            eprintln!(
                "Frem: non-interactive Screenshot portal returned instant cancel ({}ms); retrying interactively.",
                start.elapsed().as_millis()
            );
        }
        Err(PortalShotError::Unavailable(msg)) => {
            return Err(CaptureError::BackendUnavailable(msg));
        }
        Err(PortalShotError::TimedOut(msg)) => return Err(CaptureError::TimedOut(msg)),
        Err(PortalShotError::PermissionOrRejected(msg)) => {
            eprintln!(
                "Frem: non-interactive Screenshot portal rejected ({}); falling back to interactive prompt.",
                msg
            );
        }
        Err(PortalShotError::Transient(msg)) => {
            eprintln!(
                "Frem: non-interactive Screenshot portal failed ({}); falling back to interactive prompt.",
                msg
            );
        }
    }

    // Attempt 2b: interactive portal screenshot (allows user to grant/confirm cleanly).
    match run_ashpd_screenshot(true) {
        Ok(frame) => Ok(frame),
        Err(PortalShotError::UserCanceled) => Err(CaptureError::Canceled),
        Err(PortalShotError::PermissionOrRejected(msg)) => Err(CaptureError::PermissionDenied(msg)),
        Err(PortalShotError::Unavailable(msg)) => Err(CaptureError::BackendUnavailable(msg)),
        Err(PortalShotError::TimedOut(msg)) => Err(CaptureError::TimedOut(msg)),
        Err(PortalShotError::Transient(msg)) => Err(CaptureError::Transient(msg)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    #[test]
    fn test_convert_shm_argb8888_and_y_invert() {
        // 2x2 image, stride = 12 (4 bytes padding per row)
        // Row 0: pixel(0,0) BGRA=[10,20,30,0], pixel(1,0) BGRA=[40,50,60,128], pad=[0,0,0,0]
        // Row 1: pixel(0,1) BGRA=[70,80,90,255], pixel(1,1) BGRA=[1,2,3,0], pad=[0,0,0,0]
        let raw = vec![
            10, 20, 30, 0, 40, 50, 60, 128, 0, 0, 0, 0, // row 0
            70, 80, 90, 255, 1, 2, 3, 0, 0, 0, 0, 0, // row 1
        ];

        let normal =
            convert_shm_to_rgba(&raw, 2, 2, 12, wl_shm::Format::Argb8888, false).expect("normal");
        assert_eq!(*normal.get_pixel(0, 0), Rgba([30, 20, 10, 255]));
        assert_eq!(*normal.get_pixel(1, 0), Rgba([60, 50, 40, 255]));
        assert_eq!(*normal.get_pixel(0, 1), Rgba([90, 80, 70, 255]));
        assert_eq!(*normal.get_pixel(1, 1), Rgba([3, 2, 1, 255]));

        let flipped =
            convert_shm_to_rgba(&raw, 2, 2, 12, wl_shm::Format::Argb8888, true).expect("flipped");
        assert_eq!(*flipped.get_pixel(0, 0), Rgba([90, 80, 70, 255]));
        assert_eq!(*flipped.get_pixel(1, 1), Rgba([60, 50, 40, 255]));
    }

    #[test]
    fn test_convert_shm_abgr8888_forces_opaque_alpha() {
        let raw = vec![12, 34, 56, 0];
        let img = convert_shm_to_rgba(&raw, 1, 1, 4, wl_shm::Format::Xbgr8888, false).expect("img");
        assert_eq!(*img.get_pixel(0, 0), Rgba([12, 34, 56, 255]));
    }

    fn output(name: &str, x: i32, width: i32, height: i32, scale: i32) -> OutputGeometry {
        OutputGeometry {
            name: Some(name.to_string()),
            x,
            width,
            height,
            scale,
            ..OutputGeometry::unknown()
        }
    }

    #[test]
    fn test_select_output_prefers_focus_then_cursor() {
        // A 2x 4K monitor (logical 1920x1080) next to a plain 1080p one.
        let (hidpi, plain) = (
            output("DP-1", 0, 3840, 2160, 2),
            output("DP-2", 1920, 1920, 1080, 1),
        );
        let outputs = [&hidpi, &plain];
        assert_eq!(
            select_wl_output_index(&outputs, None, Some((100, 100))),
            Some(0)
        );
        // Inside DP-2, although the physical size of DP-1 reaches this far too.
        assert_eq!(
            select_wl_output_index(&outputs, None, Some((2500, 100))),
            Some(1)
        );
        // The compositor's focus wins over a possibly outdated XWayland cursor.
        assert_eq!(
            select_wl_output_index(&outputs, Some("DP-2"), Some((100, 100))),
            Some(1)
        );
        assert_eq!(
            select_wl_output_index(&outputs, Some("gone"), None),
            Some(0)
        );
        assert_eq!(select_wl_output_index(&[], None, None), None);

        // 1.5x fractional scale is announced as 2, so the logical size is underestimated.
        let fractional = output("DP-1", 0, 2880, 1620, 2);
        let outputs = [&fractional, &plain];
        assert_eq!(
            select_wl_output_index(&outputs, None, Some((1800, 900))),
            Some(0)
        );
        assert_eq!(
            select_wl_output_index(&outputs, None, Some((2000, 1000))),
            Some(1)
        );
    }

    #[test]
    fn test_portrait_output_is_measured_upright() {
        let mut portrait = output("DP-1", 0, 1920, 1080, 1);
        portrait.transform = wl_output::Transform::_90;
        assert_eq!(portrait.upright_size(), (1080, 1920));
        assert_eq!(
            select_wl_output_index(&[&portrait], None, Some((500, 1800))),
            Some(0)
        );
    }

    #[test]
    fn test_to_upright_reverts_every_transform() {
        use image::imageops::{flip_horizontal, rotate180, rotate270, rotate90};
        use wl_output::Transform;

        let upright = RgbaImage::from_fn(3, 2, |x, y| Rgba([x as u8, y as u8, 7, 255]));
        let mirrored = flip_horizontal(&upright);
        // Counter-clockwise by 90 degrees is clockwise by 270 and vice versa.
        let framebuffers = [
            (Transform::Normal, upright.clone()),
            (Transform::_90, rotate270(&upright)),
            (Transform::_180, rotate180(&upright)),
            (Transform::_270, rotate90(&upright)),
            (Transform::Flipped, mirrored.clone()),
            (Transform::Flipped90, rotate270(&mirrored)),
            (Transform::Flipped180, rotate180(&mirrored)),
            (Transform::Flipped270, rotate90(&mirrored)),
        ];
        for (transform, framebuffer) in framebuffers {
            assert_eq!(to_upright(framebuffer, transform), upright, "{transform:?}");
        }
    }

    #[test]
    fn test_parse_focused_output() {
        let json = br#"[{"name":"DP-1","focused":false},{"name":"HDMI-A-1","focused":true}]"#;
        assert_eq!(parse_focused_output(json), Some("HDMI-A-1".to_string()));
        assert_eq!(parse_focused_output(br#"[{"name":"DP-1"}]"#), None);
        assert_eq!(parse_focused_output(b"not json"), None);
    }

    #[test]
    fn test_convert_shm_rejects_short_buffer() {
        let raw = vec![0u8; 4];
        assert!(convert_shm_to_rgba(&raw, 2, 2, 8, wl_shm::Format::Argb8888, false).is_none());
    }
}
