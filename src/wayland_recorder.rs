//! Native Linux Wayland screen capturer using `xdg-desktop-portal` ScreenCast + PipeWire.
//!
//! Works across GNOME, KDE Plasma, Sway, Hyprland, and other Wayland compositors without
//! spawning external processes. Saves a portal `restore_token` per monitor in `UserConfig` so
//! subsequent recordings on GNOME/KDE skip the permission dialog automatically.

use crate::capture::{CaptureError, RawCapturedFrame};
use crate::config;
use crate::linux_desktop::block_on_timeout;
use crate::recorder::{FrameCapturer, RecordingRegion};
use ashpd::desktop::screencast::{CursorMode, Screencast, SourceType};
use ashpd::desktop::{PersistMode, ResponseError, Session};
use image::RgbaImage;
use parking_lot::{Condvar, Mutex};
use pipewire as pw;
use pw::{properties::properties, spa};
use spa::param::video::VideoFormat;
use spa::pod::Pod;
use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Once};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

static PIPEWIRE_INIT: Once = Once::new();

/// Limit for the whole ScreenCast handshake, including the user answering the share dialog.
const SCREENCAST_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(120);

/// Latest decoded full-stream RGBA frame pushed by the PipeWire callback thread.
struct LatestFrame {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
    ready: bool,
    fatal_error: Option<String>,
    trace: Vec<String>,
}

struct SharedFrameSlot {
    state: Mutex<LatestFrame>,
    condvar: Condvar,
    paused: AtomicBool,
    quit_flag: AtomicBool,
}

struct PortalSessionInfo {
    node_id: u32,
    pw_fd: OwnedFd,
    /// Monitor origin in compositor coordinates, if the portal reports it.
    position: Option<(i32, i32)>,
    restore_token: Option<String>,
    _session: Session<'static, Screencast<'static>>,
}

fn classify_screencast_ashpd_err(stage: &str, err: ashpd::Error) -> CaptureError {
    match err {
        ashpd::Error::Response(ResponseError::Cancelled)
        | ashpd::Error::Portal(ashpd::PortalError::Cancelled(_)) => CaptureError::Canceled,
        ashpd::Error::Portal(ashpd::PortalError::NotAllowed(msg)) => {
            CaptureError::PermissionDenied(format!("{}: {}", stage, msg))
        }
        ashpd::Error::PortalNotFound(iface) => {
            CaptureError::BackendUnavailable(format!("{}: portal `{}` not found", stage, iface))
        }
        ashpd::Error::Response(ResponseError::Other) => {
            CaptureError::PermissionDenied(format!("{}: portal rejected request", stage))
        }
        ashpd::Error::NoResponse => {
            CaptureError::Transient(format!("{}: portal returned no response", stage))
        }
        other => CaptureError::Transient(format!("{}: {}", stage, other)),
    }
}

fn monitor_key((x, y): (i32, i32)) -> String {
    format!("{},{}", x, y)
}

fn saved_restore_token(monitor: (i32, i32)) -> Option<String> {
    config::load_user_config()
        .wayland_restore_tokens
        .remove(&monitor_key(monitor))
}

/// Remembers (or, with `None`, forgets) the token that silently re-shares `monitor`.
fn store_restore_token(monitor: (i32, i32), token: Option<&str>) {
    let _ = config::update_user_config(|cfg| {
        let key = monitor_key(monitor);
        match token {
            Some(token) => {
                cfg.wayland_restore_tokens.insert(key, token.to_string());
            }
            None => {
                cfg.wayland_restore_tokens.remove(&key);
            }
        }
    });
}

/// Returns true if the portal shares a monitor that is certainly not the `wanted` one.
///
/// Only decides when both positions are known output origins, because the portal and XWayland
/// may use different coordinate systems on HiDPI desktops.
fn is_other_monitor(
    wanted: (i32, i32),
    shared: Option<(i32, i32)>,
    output_origins: &[(i32, i32)],
) -> bool {
    shared.is_some_and(|shared| {
        shared != wanted && output_origins.contains(&wanted) && output_origins.contains(&shared)
    })
}

/// Opens a Wayland ScreenCast portal session via `ashpd` and returns the PipeWire node ID and FD.
/// Automatically retries once without the token saved for `monitor` if the portal rejects a
/// stale or revoked token.
fn open_portal_screencast_with_cursor(
    cursor_mode: CursorMode,
    monitor: (i32, i32),
) -> Result<PortalSessionInfo, CaptureError> {
    let saved_token = saved_restore_token(monitor);
    match open_portal_screencast_attempt(cursor_mode, saved_token.as_deref()) {
        Ok(info) => Ok(info),
        Err(err)
            if saved_token.is_some()
                && matches!(
                    err,
                    CaptureError::PermissionDenied(_) | CaptureError::Transient(_)
                ) =>
        {
            eprintln!(
                "Frem: Wayland ScreenCast with saved restore_token failed ({}); clearing token and retrying.",
                err
            );
            store_restore_token(monitor, None);
            open_portal_screencast_attempt(cursor_mode, None)
        }
        Err(err) => Err(err),
    }
}

fn open_portal_screencast_attempt(
    cursor_mode: CursorMode,
    restore_token: Option<&str>,
) -> Result<PortalSessionInfo, CaptureError> {
    let handshake = async move {
        let proxy = Screencast::new()
            .await
            .map_err(|e| classify_screencast_ashpd_err("ScreenCast connect", e))?;

        let session = proxy
            .create_session()
            .await
            .map_err(|e| classify_screencast_ashpd_err("ScreenCast create_session", e))?;

        proxy
            .select_sources(
                &session,
                cursor_mode,
                SourceType::Monitor.into(),
                false,
                restore_token,
                PersistMode::ExplicitlyRevoked,
            )
            .await
            .map_err(|e| classify_screencast_ashpd_err("ScreenCast SelectSources", e))?
            .response()
            .map_err(|e| classify_screencast_ashpd_err("ScreenCast SelectSources response", e))?;

        let response = proxy
            .start(&session, None)
            .await
            .map_err(|e| classify_screencast_ashpd_err("ScreenCast Start", e))?
            .response()
            .map_err(|e| classify_screencast_ashpd_err("ScreenCast Start response", e))?;

        let restore_token = response.restore_token().map(str::to_string);
        let stream = response.streams().first().ok_or_else(|| {
            CaptureError::BackendUnavailable(
                "Wayland ScreenCast portal returned no video streams.".to_string(),
            )
        })?;
        let node_id = stream.pipe_wire_node_id();
        let position = stream.position();

        let pw_fd = proxy
            .open_pipe_wire_remote(&session)
            .await
            .map_err(|e| classify_screencast_ashpd_err("ScreenCast open_pipe_wire_remote", e))?;

        Ok(PortalSessionInfo {
            node_id,
            pw_fd,
            position,
            restore_token,
            _session: session,
        })
    };
    block_on_timeout(handshake, SCREENCAST_HANDSHAKE_TIMEOUT).unwrap_or_else(|| {
        Err(CaptureError::TimedOut(format!(
            "ScreenCast portal did not respond within {} seconds",
            SCREENCAST_HANDSHAKE_TIMEOUT.as_secs()
        )))
    })
}

/// Closes a portal session off-thread so a slow portal daemon never delays the caller.
fn close_session_in_background(session: Session<'static, Screencast<'static>>) {
    let _ = thread::Builder::new()
        .name("frem-portal-close".into())
        .spawn(move || {
            let _ = futures_executor::block_on(session.close());
        });
}

/// Opens a ScreenCast of the monitor at `monitor`, asking the user again if the saved
/// permission turns out to belong to a different monitor.
fn open_portal_screencast(monitor: (i32, i32)) -> Result<PortalSessionInfo, String> {
    let output_origins = crate::wayland_capture::wayland_output_origins();
    let had_token = saved_restore_token(monitor).is_some();
    for _ in 0..if had_token { 2 } else { 1 } {
        let portal = open_portal_screencast_with_cursor(CursorMode::Embedded, monitor)
            .map_err(|e| e.to_string())?;
        if !is_other_monitor(monitor, portal.position, &output_origins) {
            if let Some(token) = &portal.restore_token {
                store_restore_token(monitor, Some(token));
            }
            return Ok(portal);
        }
        store_restore_token(monitor, None);
        close_session_in_background(portal._session);
    }
    Err(
        "A different screen was shared than the one with the selected area.\n\
         Please try again and choose the screen you want to record."
            .to_string(),
    )
}

/// Captures a single still screenshot frame via `xdg-desktop-portal` ScreenCast + PipeWire.
///
/// Reuses `UserConfig::wayland_restore_tokens` so GNOME/KDE skip the permission prompt on
/// subsequent captures once authorized. Used as Tier 3 fallback when `wlr-screencopy` and
/// `org.freedesktop.portal.Screenshot` cannot capture.
pub fn capture_single_frame_via_screencast() -> Result<RawCapturedFrame, CaptureError> {
    let monitor =
        crate::wayland_capture::query_active_wayland_output().map_or((0, 0), |(x, y, _, _)| (x, y));
    let PortalSessionInfo {
        node_id,
        pw_fd,
        position,
        restore_token,
        _session: session,
    } = open_portal_screencast_with_cursor(CursorMode::Hidden, monitor)?;
    let (pos_x, pos_y) = position.unwrap_or(monitor);
    if let Some(token) = &restore_token {
        // The user may have picked another screen in the dialog: file the token under that one.
        let origins = crate::wayland_capture::wayland_output_origins();
        if is_other_monitor(monitor, position, &origins) {
            store_restore_token(monitor, None);
            store_restore_token((pos_x, pos_y), Some(token));
        } else {
            store_restore_token(monitor, Some(token));
        }
    }
    let mut session = Some(session);

    let slot = Arc::new(SharedFrameSlot {
        state: Mutex::new(LatestFrame {
            width: 0,
            height: 0,
            rgba: Vec::new(),
            ready: false,
            fatal_error: None,
            trace: Vec::new(),
        }),
        condvar: Condvar::new(),
        paused: AtomicBool::new(false),
        quit_flag: AtomicBool::new(false),
    });

    let (quit_tx, quit_rx) = pw::channel::channel::<()>();
    let slot_worker = slot.clone();

    let pw_thread = match thread::Builder::new()
        .name("frem-pipewire-still".into())
        .spawn(move || {
            run_pipewire_loop(pw_fd, node_id, quit_rx, slot_worker);
        }) {
        Ok(handle) => handle,
        Err(e) => {
            if let Some(s) = session.take() {
                let _ = thread::Builder::new()
                    .name("frem-portal-close".into())
                    .spawn(move || {
                        let _ = futures_executor::block_on(s.close());
                    });
            }
            return Err(CaptureError::Transient(format!(
                "Failed to spawn PipeWire still thread: {}",
                e
            )));
        }
    };

    // Wait up to 4 seconds for the first negotiated PipeWire video frame.
    let deadline = Instant::now() + Duration::from_secs(4);
    let result = {
        let mut guard = slot.state.lock();
        while !guard.ready && guard.fatal_error.is_none() {
            let res = slot.condvar.wait_until(&mut guard, deadline);
            if res.timed_out() {
                break;
            }
        }
        if let Some(err) = guard.fatal_error.clone() {
            Err(CaptureError::Transient(format!(
                "PipeWire still capture error: {}",
                err
            )))
        } else if !guard.ready || guard.width == 0 || guard.height == 0 {
            let trace_str = guard.trace.join(" -> ");
            Err(CaptureError::Transient(format!(
                "Timed out waiting for PipeWire still frame (trace: {})",
                trace_str
            )))
        } else {
            let width = guard.width;
            let height = guard.height;
            let rgba = std::mem::take(&mut guard.rgba);
            match RgbaImage::from_raw(width, height, rgba) {
                Some(raw_image) => Ok(RawCapturedFrame {
                    raw_image,
                    x: pos_x,
                    y: pos_y,
                    width,
                    height,
                }),
                None => Err(CaptureError::Transient(
                    "PipeWire returned invalid RGBA buffer dimensions.".to_string(),
                )),
            }
        }
    };

    slot.quit_flag.store(true, Ordering::SeqCst);
    let _ = quit_tx.send(());
    let _ = pw_thread.join();

    // Close the portal D-Bus session off-thread so a slow portal daemon never delays UI opening.
    if let Some(s) = session.take() {
        let _ = thread::Builder::new()
            .name("frem-portal-close".into())
            .spawn(move || {
                let _ = futures_executor::block_on(s.close());
            });
    }

    result
}

/// Resolves stream-local `(rel_x, rel_y)` coordinates for `region` inside a PipeWire monitor
/// stream of size `(src_w, src_h)` located at global desktop origin `stream_origin`.
///
/// Prefers translating global coordinates by `-stream_origin` (`region.x - stream_origin.0`),
/// while gracefully handling monitor-local `(0, 0)` screenshot regions when a portal screenshot
/// did not report global monitor offsets.
pub(crate) fn compute_stream_crop_offset(
    region: RecordingRegion,
    stream_origin: (i32, i32),
    src_w: u32,
    src_h: u32,
) -> (i32, i32) {
    let translated = (
        region.x.saturating_sub(stream_origin.0),
        region.y.saturating_sub(stream_origin.1),
    );
    if stream_origin == (0, 0) || src_w == 0 || src_h == 0 {
        return translated;
    }

    let overlap_area = |(rx, ry): (i32, i32)| -> u64 {
        let x0 = rx.clamp(0, src_w as i32);
        let y0 = ry.clamp(0, src_h as i32);
        let x1 = rx
            .saturating_add(region.width as i32)
            .clamp(x0, src_w as i32);
        let y1 = ry
            .saturating_add(region.height as i32)
            .clamp(y0, src_h as i32);
        ((x1 - x0) as u64) * ((y1 - y0) as u64)
    };

    let raw = (region.x, region.y);
    if overlap_area(translated) >= overlap_area(raw) {
        translated
    } else {
        raw
    }
}

/// Native Wayland PipeWire region capturer implementing [`FrameCapturer`].
pub struct WaylandPipeWireCapturer {
    region: RecordingRegion,
    stream_origin: (i32, i32),
    slot: Arc<SharedFrameSlot>,
    pw_quit_tx: Option<pw::channel::Sender<()>>,
    pw_thread: Option<JoinHandle<()>>,
    portal_session: Option<Session<'static, Screencast<'static>>>,
}

impl WaylandPipeWireCapturer {
    /// Records `region`, which lies on the monitor whose top-left corner is `monitor_origin`.
    pub fn new(region: RecordingRegion, monitor_origin: (i32, i32)) -> Result<Self, String> {
        let portal = open_portal_screencast(monitor_origin)?;
        let stream_origin = portal.position.unwrap_or(monitor_origin);

        let slot = Arc::new(SharedFrameSlot {
            state: Mutex::new(LatestFrame {
                width: 0,
                height: 0,
                rgba: Vec::new(),
                ready: false,
                fatal_error: None,
                trace: Vec::new(),
            }),
            condvar: Condvar::new(),
            paused: AtomicBool::new(false),
            quit_flag: AtomicBool::new(false),
        });

        let (quit_tx, quit_rx) = pw::channel::channel::<()>();
        let slot_worker = slot.clone();
        let node_id = portal.node_id;
        let pw_fd = portal.pw_fd;

        let pw_thread = thread::Builder::new()
            .name("frem-pipewire".into())
            .spawn(move || {
                run_pipewire_loop(pw_fd, node_id, quit_rx, slot_worker);
            })
            .map_err(|e| format!("Failed to spawn PipeWire thread: {}", e))?;

        // Wait up to 4 seconds for the first negotiated PipeWire video frame.
        let deadline = Instant::now() + Duration::from_secs(4);
        {
            let mut guard = slot.state.lock();
            while !guard.ready && guard.fatal_error.is_none() {
                let res = slot.condvar.wait_until(&mut guard, deadline);
                if res.timed_out() {
                    break;
                }
            }
            if let Some(err) = guard.fatal_error.clone() {
                drop(guard);
                slot.quit_flag.store(true, Ordering::SeqCst);
                let _ = quit_tx.send(());
                let _ = pw_thread.join();
                let session = portal._session;
                let _ = thread::Builder::new()
                    .name("frem-portal-close".into())
                    .spawn(move || {
                        let _ = futures_executor::block_on(session.close());
                    });
                return Err(err);
            }
            if !guard.ready {
                let trace_str = guard.trace.join(" -> ");
                drop(guard);
                slot.quit_flag.store(true, Ordering::SeqCst);
                let _ = quit_tx.send(());
                let _ = pw_thread.join();
                let session = portal._session;
                let _ = thread::Builder::new()
                    .name("frem-portal-close".into())
                    .spawn(move || {
                        let _ = futures_executor::block_on(session.close());
                    });
                return Err(format!(
                    "Timed out waiting for first video frame from Wayland PipeWire stream.\n\nTrace: {}",
                    trace_str
                ));
            }
        }

        Ok(Self {
            region,
            stream_origin,
            slot,
            pw_quit_tx: Some(quit_tx),
            pw_thread: Some(pw_thread),
            portal_session: Some(portal._session),
        })
    }
}

impl Drop for WaylandPipeWireCapturer {
    fn drop(&mut self) {
        self.slot.quit_flag.store(true, Ordering::SeqCst);
        if let Some(tx) = self.pw_quit_tx.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.pw_thread.take() {
            let _ = handle.join();
        }
        // Explicitly release the full-screen RGBA frame buffer immediately.
        {
            let mut guard = self.slot.state.lock();
            guard.rgba = Vec::new();
            guard.trace = Vec::new();
            guard.ready = false;
        }
        // Close the portal D-Bus session off the finalize thread so a slow portal
        // daemon can never hang recording finalization or leak the finalize thread.
        if let Some(session) = self.portal_session.take() {
            let _ = thread::Builder::new()
                .name("frem-portal-close".into())
                .spawn(move || {
                    let _ = futures_executor::block_on(session.close());
                });
        }
    }
}

impl FrameCapturer for WaylandPipeWireCapturer {
    fn dimensions(&self) -> (u32, u32) {
        (self.region.width, self.region.height)
    }

    fn set_paused(&mut self, paused: bool) {
        self.slot.paused.store(paused, Ordering::Relaxed);
    }

    fn capture_rgba(&mut self, rgba_out: &mut Vec<u8>) -> Result<(), String> {
        let guard = self.slot.state.lock();
        if let Some(err) = &guard.fatal_error {
            return Err(err.clone());
        }
        if !guard.ready || guard.width == 0 || guard.height == 0 {
            return Err("Wayland PipeWire frame buffer is not ready.".to_string());
        }

        let dst_w = self.region.width as usize;
        let dst_h = self.region.height as usize;
        let expected = dst_w * dst_h * 4;
        if rgba_out.len() != expected {
            rgba_out.resize(expected, 255);
        }

        let src_w = guard.width as usize;
        let src_h = guard.height as usize;
        let (rel_x, rel_y) =
            compute_stream_crop_offset(self.region, self.stream_origin, guard.width, guard.height);

        // Fast path: full-frame exact size match (common for Full Screen recording).
        if rel_x == 0
            && rel_y == 0
            && dst_w == src_w
            && dst_h == src_h
            && guard.rgba.len() >= expected
        {
            rgba_out.copy_from_slice(&guard.rgba[..expected]);
            return Ok(());
        }

        // Cropped region path: copy intersecting rows, zero-fill any out-of-bounds edges.
        let src_x = rel_x.max(0) as usize;
        let src_y = rel_y.max(0) as usize;
        let dst_x = (-rel_x).max(0) as usize;
        let dst_y = (-rel_y).max(0) as usize;
        let copy_w = dst_w.saturating_sub(dst_x).min(src_w.saturating_sub(src_x));
        let copy_h = dst_h.saturating_sub(dst_y).min(src_h.saturating_sub(src_y));

        if copy_w < dst_w || copy_h < dst_h {
            rgba_out.fill(0);
        }

        for row in 0..copy_h {
            let src_start = ((src_y + row) * src_w + src_x) * 4;
            let src_end = src_start + copy_w * 4;
            let dst_start = ((dst_y + row) * dst_w + dst_x) * 4;
            let dst_end = dst_start + copy_w * 4;
            if src_end <= guard.rgba.len() && dst_end <= rgba_out.len() {
                rgba_out[dst_start..dst_end].copy_from_slice(&guard.rgba[src_start..src_end]);
            }
        }

        Ok(())
    }
}

struct PwStreamUserData {
    format: spa::param::video::VideoInfoRaw,
    slot: Arc<SharedFrameSlot>,
}

fn set_fatal(slot: &SharedFrameSlot, msg: String) {
    let mut guard = slot.state.lock();
    guard.fatal_error = Some(msg);
    slot.condvar.notify_all();
}

fn push_trace(slot: &SharedFrameSlot, entry: String) {
    let mut guard = slot.state.lock();
    if guard.trace.len() < 16 {
        guard.trace.push(entry);
    }
}

fn run_pipewire_loop(
    pw_fd: OwnedFd,
    node_id: u32,
    quit_rx: pw::channel::Receiver<()>,
    slot: Arc<SharedFrameSlot>,
) {
    PIPEWIRE_INIT.call_once(|| {
        pw::init();
    });

    let mainloop = match pw::main_loop::MainLoopRc::new(None) {
        Ok(m) => m,
        Err(e) => {
            set_fatal(&slot, format!("PipeWire MainLoop init failed: {}", e));
            return;
        }
    };
    let context = match pw::context::ContextRc::new(&mainloop, None) {
        Ok(c) => c,
        Err(e) => {
            set_fatal(&slot, format!("PipeWire Context init failed: {}", e));
            return;
        }
    };
    let core = match context.connect_fd_rc(pw_fd, None) {
        Ok(c) => c,
        Err(e) => {
            set_fatal(&slot, format!("PipeWire connect_fd failed: {}", e));
            return;
        }
    };

    let mainloop_quit = mainloop.clone();
    let slot_quit = slot.clone();
    let _quit_attached = quit_rx.attach(mainloop.loop_(), move |_| {
        slot_quit.quit_flag.store(true, Ordering::SeqCst);
        mainloop_quit.quit();
    });

    // Discover the ScreenCast portal node's `node.name` (e.g. `"gnome-shell"`) from the
    // PipeWire registry. In WirePlumber's `find-defined-target.lua`, a non-numeric
    // `target.object` iterates `SiLinkable` and matches `target_props["node.name"]`,
    // whereas numeric `object.serial`/`node.id` Constraint lookups fail on portal streams.
    let target_name: std::rc::Rc<std::cell::RefCell<Option<String>>> =
        std::rc::Rc::new(std::cell::RefCell::new(None));
    let found_target = std::rc::Rc::new(std::cell::Cell::new(false));

    if let Ok(registry) = core.get_registry_rc() {
        for attempt in 0..6 {
            let done = std::rc::Rc::new(std::cell::Cell::new(false));
            let done_c = done.clone();
            let ml_c = mainloop.clone();
            let tn_c = target_name.clone();
            let ft_c = found_target.clone();

            if let Ok(pending) = core.sync(0) {
                let _core_listener = core
                    .add_listener_local()
                    .done(move |id, seq| {
                        if id == pw::core::PW_ID_CORE && seq == pending {
                            done_c.set(true);
                            ml_c.quit();
                        }
                    })
                    .register();
                let _reg_listener = registry
                    .add_listener_local()
                    .global(move |global| {
                        if global.type_ == pw::types::ObjectType::Node && global.id == node_id {
                            ft_c.set(true);
                            if let Some(props) = global.props {
                                if let Some(name) = props.get("node.name").filter(|s| !s.is_empty())
                                {
                                    *tn_c.borrow_mut() = Some(name.to_string());
                                }
                            }
                        }
                    })
                    .register();

                while !done.get() && !slot.quit_flag.load(Ordering::SeqCst) {
                    mainloop.run();
                }
            }

            if found_target.get() || slot.quit_flag.load(Ordering::SeqCst) {
                break;
            }
            if attempt < 5 {
                thread::sleep(Duration::from_millis(80));
            }
        }
    }

    if slot.quit_flag.load(Ordering::SeqCst) {
        return;
    }

    let resolved_name = target_name.borrow().clone();
    push_trace(
        &slot,
        format!("portal(id={},name={:?})", node_id, resolved_name),
    );

    let fallback_node = node_id.to_string();
    let mut stream_props = properties! {
        *pw::keys::MEDIA_TYPE => "Video",
        *pw::keys::MEDIA_CATEGORY => "Capture",
        *pw::keys::MEDIA_ROLE => "Screen",
        "node.dont-fallback" => "true",
        "node.dont-move" => "true",
        "node.linger" => "true",
    };
    if let Some(ref name) = resolved_name {
        stream_props.insert("target.object", name.as_str());
    } else {
        stream_props.insert("node.target", fallback_node.as_str());
    }

    let stream = match pw::stream::StreamBox::new(&core, "frem-screen-capture", stream_props) {
        Ok(s) => s,
        Err(e) => {
            set_fatal(&slot, format!("PipeWire Stream creation failed: {}", e));
            return;
        }
    };

    let user_data = PwStreamUserData {
        format: spa::param::video::VideoInfoRaw::default(),
        slot: slot.clone(),
    };

    let mainloop_err = mainloop.clone();
    let _listener = match stream
        .add_local_listener_with_user_data(user_data)
        .state_changed(move |stream, ud, old, new| {
            let sid = stream.node_id();
            push_trace(
                &ud.slot,
                format!("stream({:?}->{:?},sid={})", old, new, sid),
            );
            if let pw::stream::StreamState::Error(msg) = new {
                set_fatal(&ud.slot, format!("PipeWire stream error: {}", msg));
                mainloop_err.quit();
            }
        })
        .param_changed(|stream, ud, id, param| {
            let Some(param) = param else {
                return;
            };
            if id != spa::param::ParamType::Format.as_raw() {
                return;
            }
            let Ok((media_type, media_subtype)) = spa::param::format_utils::parse_format(param)
            else {
                return;
            };
            if media_type != spa::param::format::MediaType::Video
                || media_subtype != spa::param::format::MediaSubtype::Raw
            {
                return;
            }
            if ud.format.parse(param).is_err() {
                return;
            }
            push_trace(
                &ud.slot,
                format!(
                    "fmt({:?},{}x{})",
                    ud.format.format(),
                    ud.format.size().width,
                    ud.format.size().height
                ),
            );

            // Tell GNOME Mutter / PipeWire to provide CPU-mappable shared memory buffers
            // (MemFd / MemPtr) rather than GPU-only DMA-BUF.
            let data_types = (1i32 << spa::buffer::DataType::MemFd.as_raw())
                | (1i32 << spa::buffer::DataType::MemPtr.as_raw());
            let buffers_obj = spa::pod::Object {
                type_: spa::utils::SpaTypes::ObjectParamBuffers.as_raw(),
                id: spa::param::ParamType::Buffers.as_raw(),
                properties: vec![
                    spa::pod::Property {
                        key: spa::sys::SPA_PARAM_BUFFERS_blocks,
                        flags: spa::pod::PropertyFlags::empty(),
                        value: spa::pod::Value::Int(1),
                    },
                    spa::pod::Property {
                        key: spa::sys::SPA_PARAM_BUFFERS_align,
                        flags: spa::pod::PropertyFlags::empty(),
                        value: spa::pod::Value::Int(16),
                    },
                    spa::pod::Property {
                        key: spa::sys::SPA_PARAM_BUFFERS_dataType,
                        flags: spa::pod::PropertyFlags::empty(),
                        value: spa::pod::Value::Choice(spa::pod::ChoiceValue::Int(
                            spa::utils::Choice(
                                spa::utils::ChoiceFlags::empty(),
                                spa::utils::ChoiceEnum::Flags {
                                    default: data_types,
                                    flags: vec![data_types],
                                },
                            ),
                        )),
                    },
                    spa::pod::Property {
                        key: spa::sys::SPA_PARAM_BUFFERS_buffers,
                        flags: spa::pod::PropertyFlags::empty(),
                        value: spa::pod::Value::Choice(spa::pod::ChoiceValue::Int(
                            spa::utils::Choice(
                                spa::utils::ChoiceFlags::empty(),
                                spa::utils::ChoiceEnum::Range {
                                    default: 4,
                                    min: 1,
                                    max: 16,
                                },
                            ),
                        )),
                    },
                ],
            };
            if let Ok((cursor, _)) = spa::pod::serialize::PodSerializer::serialize(
                std::io::Cursor::new(Vec::new()),
                &spa::pod::Value::Object(buffers_obj),
            ) {
                let bytes = cursor.into_inner();
                if let Some(pod) = Pod::from_bytes(&bytes) {
                    let _ = stream.update_params(&mut [pod]);
                }
            }
        })
        .process(|stream, ud| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            // Skip CPU conversion & mutex lock while recording is paused (still dequeue
            // so PipeWire's buffer ring stays drained and never stalls the compositor).
            if ud.slot.paused.load(Ordering::Relaxed) {
                return;
            }
            let width = ud.format.size().width;
            let height = ud.format.size().height;
            if width == 0 || height == 0 {
                return;
            }
            let format = ud.format.format();
            let datas = buffer.datas_mut();
            if datas.is_empty() {
                return;
            }
            let data = &mut datas[0];
            let chunk_offset = data.chunk().offset() as usize;
            let chunk_size = data.chunk().size() as usize;
            let chunk_stride = data.chunk().stride() as usize;
            if chunk_size == 0 {
                return;
            }
            let Some(raw) = data.data() else {
                return;
            };
            if chunk_offset >= raw.len() {
                return;
            }
            let avail = &raw[chunk_offset..raw.len().min(chunk_offset + chunk_size)];
            let w = width as usize;
            let h = height as usize;
            let stride = if chunk_stride >= w * 4 {
                chunk_stride
            } else {
                w * 4
            };
            if avail.len() < stride * (h.saturating_sub(1)) + w * 4 {
                return;
            }

            let is_bgr = matches!(format, VideoFormat::BGRx | VideoFormat::BGRA);
            let is_rgb = matches!(format, VideoFormat::RGBx | VideoFormat::RGBA);
            if !is_bgr && !is_rgb {
                return;
            }

            let mut guard = ud.slot.state.lock();
            let expected = w * h * 4;
            if guard.rgba.len() != expected {
                guard.rgba.resize(expected, 255);
            }
            guard.width = width;
            guard.height = height;

            for row in 0..h {
                let src_row = &avail[row * stride..row * stride + w * 4];
                let dst_row = &mut guard.rgba[row * w * 4..(row + 1) * w * 4];
                if is_bgr {
                    let (dst_pxs, _) = dst_row.as_chunks_mut::<4>();
                    let (src_pxs, _) = src_row.as_chunks::<4>();
                    for (d, s) in dst_pxs.iter_mut().zip(src_pxs.iter()) {
                        d[0] = s[2];
                        d[1] = s[1];
                        d[2] = s[0];
                        d[3] = 255;
                    }
                } else {
                    dst_row.copy_from_slice(src_row);
                    let (dst_pxs, _) = dst_row.as_chunks_mut::<4>();
                    for d in dst_pxs.iter_mut() {
                        d[3] = 255;
                    }
                }
            }

            guard.ready = true;
            ud.slot.condvar.notify_all();
        })
        .register()
    {
        Ok(l) => l,
        Err(e) => {
            set_fatal(&slot, format!("PipeWire listener register failed: {}", e));
            return;
        }
    };

    let obj = spa::pod::object!(
        spa::utils::SpaTypes::ObjectParamFormat,
        spa::param::ParamType::EnumFormat,
        spa::pod::property!(
            spa::param::format::FormatProperties::MediaType,
            Id,
            spa::param::format::MediaType::Video
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::MediaSubtype,
            Id,
            spa::param::format::MediaSubtype::Raw
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::VideoFormat,
            Choice,
            Enum,
            Id,
            VideoFormat::BGRx,
            VideoFormat::BGRx,
            VideoFormat::BGRA,
            VideoFormat::RGBx,
            VideoFormat::RGBA,
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::VideoSize,
            Choice,
            Range,
            Rectangle,
            spa::utils::Rectangle {
                width: 1920,
                height: 1080,
            },
            spa::utils::Rectangle {
                width: 1,
                height: 1,
            },
            spa::utils::Rectangle {
                width: 8192,
                height: 8192,
            }
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::VideoFramerate,
            Choice,
            Range,
            Fraction,
            spa::utils::Fraction { num: 60, denom: 1 },
            spa::utils::Fraction { num: 0, denom: 1 },
            spa::utils::Fraction {
                num: 1000,
                denom: 1
            }
        ),
    );

    let pod_bytes = match spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(obj),
    ) {
        Ok((cursor, _)) => cursor.into_inner(),
        Err(e) => {
            set_fatal(
                &slot,
                format!("PipeWire SPA pod serialization failed: {:?}", e),
            );
            return;
        }
    };

    let Some(pod) = Pod::from_bytes(&pod_bytes) else {
        set_fatal(
            &slot,
            "Failed to build PipeWire SPA format Pod.".to_string(),
        );
        return;
    };

    let mut params = [pod];
    if let Err(e) = stream.connect(
        spa::utils::Direction::Input,
        None,
        pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
        &mut params,
    ) {
        set_fatal(&slot, format!("PipeWire stream connect failed: {}", e));
        return;
    }

    mainloop.run();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_other_monitor_only_when_certain() {
        let origins = [(0, 0), (1920, 0)];
        assert!(is_other_monitor((0, 0), Some((1920, 0)), &origins));
        assert!(!is_other_monitor((1920, 0), Some((1920, 0)), &origins));
        // Unknown position, or coordinates from a different (HiDPI) system: cannot tell.
        assert!(!is_other_monitor((0, 0), None, &origins));
        assert!(!is_other_monitor((3840, 0), Some((1920, 0)), &origins));
    }

    #[test]
    fn test_compute_stream_crop_offset_multi_monitor() {
        // Secondary right monitor at (1920, 0): global region (2120, 100, 800, 600) -> local (200, 100)
        let right_reg = RecordingRegion {
            x: 2120,
            y: 100,
            width: 800,
            height: 600,
        };
        assert_eq!(
            compute_stream_crop_offset(right_reg, (1920, 0), 1920, 1080),
            (200, 100)
        );

        // Secondary left monitor at (-1920, 0): global region (-1720, 50, 1800, 900) -> local (200, 50)
        let left_reg = RecordingRegion {
            x: -1720,
            y: 50,
            width: 1800,
            height: 900,
        };
        assert_eq!(
            compute_stream_crop_offset(left_reg, (-1920, 0), 1920, 1080),
            (200, 50)
        );

        // Monitor-local portal screenshot fallback (monitor_x=0) while ScreenCast reports (1920, 0)
        let local_reg = RecordingRegion {
            x: 200,
            y: 100,
            width: 800,
            height: 600,
        };
        assert_eq!(
            compute_stream_crop_offset(local_reg, (1920, 0), 1920, 1080),
            (200, 100)
        );
    }
}
