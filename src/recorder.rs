//! Native Rust screen recorder backend producing H.264 MP4 files (silent, v1).
//!
//! Architecture:
//! - [`RecorderController`] enforces a single typed lifecycle FSM
//!   (`Idle -> Starting -> Recording <-> Paused -> Finalizing -> Saving -> Idle`)
//!   with RAII guards so panics or early returns can never leave the recorder stuck.
//! - 2-stage bounded zero-alloc pipeline:
//!   - Stage 1 (`frem-rec-capture`): captures RGBA frames into a fixed 3-buffer
//!     ring pool and pauses with 0% CPU via `Condvar`.
//!   - Stage 2 (`frem-rec-encode`): converts RGBA -> YUV420 via OpenH264 SIMD,
//!     encodes H.264, and streams NAL units directly to [`crate::mp4_muxer::Mp4Writer`].
//! - Memory stays strictly bounded regardless of recording length, and OS working
//!   memory is trimmed after finalization on both Linux and Windows.

use crate::mp4_muxer::{Mp4Writer, VIDEO_TIMESCALE};
use openh264::encoder::{
    BitRate, Complexity, Encoder, EncoderConfig, FrameRate, FrameType, IntraFramePeriod,
    RateControlMode, UsageType, VuiConfig,
};
use openh264::formats::{RgbaSliceU8, YUVBuffer};
use openh264::{OpenH264API, Timestamp};
use parking_lot::{Condvar, Mutex};
use std::fs::{self, File};
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

/// Minimum even width/height accepted by H.264 macroblocks.
pub const MIN_RECORDING_DIM: u32 = 16;
/// Maximum horizontal dimension supported by OpenH264 Level 5.2.
pub const MAX_RECORDING_LONG_EDGE: u32 = 3840;
/// Maximum vertical dimension supported by OpenH264 Level 5.2.
pub const MAX_RECORDING_SHORT_EDGE: u32 = 2160;
/// Fixed number of reusable RGBA frame buffers in the capture->encode ring pool.
const FRAME_POOL_SIZE: usize = 3;

/// Supported recording frame rates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordingFps {
    Fps15 = 15,
    Fps30 = 30,
    Fps60 = 60,
}

impl RecordingFps {
    pub const fn as_u32(self) -> u32 {
        self as u32
    }

    pub const fn from_u32(v: u32) -> Self {
        match v {
            15 => Self::Fps15,
            60 => Self::Fps60,
            _ => Self::Fps30,
        }
    }

    pub const fn frame_interval(self) -> Duration {
        match self {
            Self::Fps15 => Duration::from_nanos(1_000_000_000 / 15),
            Self::Fps30 => Duration::from_nanos(1_000_000_000 / 30),
            Self::Fps60 => Duration::from_nanos(1_000_000_000 / 60),
        }
    }
}

/// Physical screen coordinates of the region to record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordingRegion {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl RecordingRegion {
    /// Aligns width and height down to even numbers and validates minimum H.264 macroblock size.
    /// Does NOT crop regions larger than 4K — those are proportionally downscaled at capture time
    /// via [`RecordingRegion::output_dimensions`].
    pub fn aligned(self) -> Result<Self, String> {
        let w = self.width & !1;
        let h = self.height & !1;

        if w < MIN_RECORDING_DIM || h < MIN_RECORDING_DIM {
            return Err(format!(
                "Selected region ({}x{}) is too small for video recording (minimum {}x{}).",
                self.width, self.height, MIN_RECORDING_DIM, MIN_RECORDING_DIM
            ));
        }

        Ok(Self {
            x: self.x,
            y: self.y,
            width: w,
            height: h,
        })
    }

    /// Computes proportional even encoder output dimensions fitting within OpenH264 Level 5.2
    /// (`3840x2160` landscape or `2160x3840` portrait) without cropping any part of the region.
    pub fn output_dimensions(self) -> Result<(u32, u32), String> {
        crate::geometry::compute_proportional_recording_dims(
            self.width,
            self.height,
            MIN_RECORDING_DIM,
            MAX_RECORDING_LONG_EDGE,
            MAX_RECORDING_SHORT_EDGE,
        )
        .ok_or_else(|| {
            format!(
                "Selected region ({}x{}) is too small for video recording (minimum {}x{}).",
                self.width, self.height, MIN_RECORDING_DIM, MIN_RECORDING_DIM
            )
        })
    }
}

/// Summary returned after successfully finalizing a recording.
#[derive(Debug, Clone)]
pub struct RecordingSummary {
    pub temp_path: PathBuf,
    pub frame_count: u64,
    pub dropped_frames: u64,
    pub duration: Duration,
    pub width: u32,
    pub height: u32,
    pub fps: RecordingFps,
}

/// Observable lifecycle phase of [`RecorderController`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordingPhase {
    Idle,
    Starting,
    Recording,
    Paused,
    Finalizing,
    Saving,
}

/// Abstraction for capturing sequential RGBA frames of a fixed region.
/// Allows swapping OS backends (X11, Windows GDI, Wayland PipeWire) and mocking in tests.
pub trait FrameCapturer: Send {
    fn dimensions(&self) -> (u32, u32);
    fn capture_rgba(&mut self, rgba_out: &mut Vec<u8>) -> Result<(), String>;
    /// Optional hint so backends (like Wayland PipeWire) can skip CPU conversion while paused.
    fn set_paused(&mut self, _paused: bool) {}
}

/// Selects a sensible H.264 target bitrate for desktop/screen content based on resolution and FPS.
pub fn recommended_bitrate_bps(width: u32, height: u32, fps: RecordingFps) -> u32 {
    let pixels = u64::from(width) * u64::from(height);
    let fps_scale = match fps {
        RecordingFps::Fps15 => 65u64,
        RecordingFps::Fps30 => 100u64,
        RecordingFps::Fps60 => 155u64,
    };
    // ~5 Mbps for 1080p30, scaled proportionally and clamped to [800 kbps, 14 Mbps].
    let base_bps = (pixels * 5_000_000) / (1920 * 1080);
    let scaled = (base_bps * fps_scale) / 100;
    scaled.clamp(800_000, 14_000_000) as u32
}

/// Returns the cache directory where temporary recordings are stored.
pub fn temp_recording_dir() -> PathBuf {
    dirs::cache_dir()
        .or_else(dirs::data_local_dir)
        .map(|p| p.join("frem").join("recordings"))
        .unwrap_or_else(|| std::env::temp_dir().join("frem-recordings"))
}

static TEMP_REC_SEQ: AtomicU64 = AtomicU64::new(1);

/// Creates a unique temporary `.mp4` path in the app cache or system temp directory.
pub fn create_temp_recording_path() -> Result<PathBuf, String> {
    let base_dir = temp_recording_dir();
    fs::create_dir_all(&base_dir)
        .map_err(|e| format!("Failed to create temporary recording directory: {}", e))?;

    let stamp = chrono::Local::now().format("%Y%m%d_%H%M%S_%3f");
    let pid = std::process::id();
    let seq = TEMP_REC_SEQ.fetch_add(1, Ordering::Relaxed);
    Ok(base_dir.join(format!("frem_rec_{}_{}_{}.mp4", stamp, pid, seq)))
}

/// Removes orphaned temporary `frem_rec_*.mp4` files older than `max_age`.
/// Called safely on daemon startup to prevent disk leaks after crashes.
pub fn cleanup_stale_temp_recordings(max_age: Duration) -> usize {
    let dir = temp_recording_dir();
    let Ok(entries) = fs::read_dir(&dir) else {
        return 0;
    };
    let now = SystemTime::now();
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with("frem_rec_") || !name.ends_with(".mp4") {
            continue;
        }
        let is_stale = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|mtime| now.duration_since(mtime).ok())
            .is_some_and(|age| age >= max_age);
        if is_stale && fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Releases freed heap pages back to the OS on Linux (glibc).
/// On Windows, we deliberately avoid `SetProcessWorkingSetSize(-1, -1)` because forcing
/// the entire working set to the pagefile causes hard page-fault stutters on the next `PrtScn`.
pub fn trim_process_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        extern "C" {
            fn malloc_trim(pad: usize) -> i32;
        }
        unsafe {
            malloc_trim(0);
        }
    }
}

/// Formats elapsed milliseconds as `MM:SS` (or `HH:MM:SS` if >= 1 hour).
pub fn format_duration_ms(ms: u64) -> String {
    let total_secs = ms / 1000;
    let hours = total_secs / 3600;
    let mins = (total_secs % 3600) / 60;
    let secs = total_secs % 60;
    if hours > 0 {
        format!("{:02}:{:02}:{:02}", hours, mins, secs)
    } else {
        format!("{:02}:{:02}", mins, secs)
    }
}

/// Moves a temporary recording to `dest`, falling back to copy + remove across filesystems.
pub fn move_temp_recording(temp_path: &Path, dest: &Path) -> Result<(), String> {
    if let Some(parent) = dest.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Failed to create destination folder: {}", e))?;
        }
    }

    match fs::rename(temp_path, dest) {
        Ok(()) => Ok(()),
        Err(_) => {
            fs::copy(temp_path, dest)
                .map_err(|e| format!("Failed to save recording to {}: {}", dest.display(), e))?;
            let _ = fs::remove_file(temp_path);
            Ok(())
        }
    }
}

/// Atomically reserves a non-colliding `.mp4` path in `dir` (`Recording_....mp4`, `_1.mp4`, ...)
/// and moves `temp_path` into it so rapid back-to-back recordings never overwrite each other.
pub fn move_temp_recording_unique_in_dir(
    temp_path: &Path,
    dir: &Path,
    filename: &str,
) -> Result<PathBuf, String> {
    fs::create_dir_all(dir).map_err(|e| format!("Failed to create destination folder: {}", e))?;

    let base_path = Path::new(filename);
    let stem = crate::config::sanitize_filename_part(
        base_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("Recording"),
        "Recording",
    );
    let ext = crate::config::sanitize_filename_part(
        base_path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("mp4"),
        "mp4",
    );

    let mut reserved_path = None;
    for idx in 0..10_000u32 {
        let candidate_name = if idx == 0 {
            format!("{}.{}", stem, ext)
        } else {
            format!("{}_{}.{}", stem, idx, ext)
        };
        let candidate = dir.join(candidate_name);
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => {
                drop(file);
                reserved_path = Some(candidate);
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(format!(
                    "Failed to reserve output recording path {}: {}",
                    candidate.display(),
                    e
                ));
            }
        }
    }

    let dest = reserved_path
        .ok_or_else(|| "Exhausted numeric suffixes for recording filename.".to_string())?;

    if let Err(e) = move_temp_recording(temp_path, &dest) {
        let _ = fs::remove_file(&dest);
        return Err(e);
    }
    Ok(dest)
}

/// Detects the full-screen physical bounds of the monitor currently under the cursor.
pub fn active_monitor_region() -> Result<RecordingRegion, String> {
    #[cfg(target_os = "linux")]
    if crate::linux_desktop::is_wayland_session() {
        if let Some((x, y, width, height)) = crate::wayland_capture::query_active_wayland_output() {
            return RecordingRegion {
                x,
                y,
                width,
                height,
            }
            .aligned();
        }
    } else if let Some(m) = crate::capture::active_x11_monitor() {
        return RecordingRegion {
            x: m.x,
            y: m.y,
            width: m.width,
            height: m.height,
        }
        .aligned();
    }

    let monitors = xcap::Monitor::all().map_err(|e| format!("Failed to list monitors: {}", e))?;
    if monitors.is_empty() {
        return Err("No monitor detected for screen recording.".to_string());
    }
    let cursor = crate::capture::get_cursor_pos();
    let monitor = cursor
        .and_then(|(cx, cy)| xcap::Monitor::from_point(cx, cy).ok())
        .or_else(|| monitors.iter().find(|m| m.is_primary()).cloned())
        .or_else(|| monitors.first().cloned())
        .ok_or_else(|| "Failed to select active monitor.".to_string())?;

    let region = RecordingRegion {
        x: monitor.x(),
        y: monitor.y(),
        width: monitor.width(),
        height: monitor.height(),
    };
    region.aligned()
}

/// Shared atomic + condvar control state for an active 2-stage recording session.
struct SharedSessionState {
    stop_requested: AtomicBool,
    cancel_requested: AtomicBool,
    paused: AtomicBool,
    pause_mu: Mutex<()>,
    pause_cv: Condvar,
    elapsed_ms: AtomicU64,
    frame_count: AtomicU64,
    dropped_frames: AtomicU64,
    last_error: Mutex<Option<String>>,
}

impl SharedSessionState {
    fn new() -> Self {
        Self {
            stop_requested: AtomicBool::new(false),
            cancel_requested: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            pause_mu: Mutex::new(()),
            pause_cv: Condvar::new(),
            elapsed_ms: AtomicU64::new(0),
            frame_count: AtomicU64::new(0),
            dropped_frames: AtomicU64::new(0),
            last_error: Mutex::new(None),
        }
    }

    fn signal_stop(&self, cancel: bool) {
        if cancel {
            self.cancel_requested.store(true, Ordering::SeqCst);
        }
        self.stop_requested.store(true, Ordering::SeqCst);
        let _g = self.pause_mu.lock();
        self.pause_cv.notify_all();
    }

    fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::SeqCst);
        let _g = self.pause_mu.lock();
        self.pause_cv.notify_all();
    }

    fn toggle_pause(&self) -> bool {
        let prev = self.paused.fetch_xor(true, Ordering::SeqCst);
        let now_paused = !prev;
        let _g = self.pause_mu.lock();
        self.pause_cv.notify_all();
        now_paused
    }

    fn record_error(&self, msg: String) {
        let mut guard = self.last_error.lock();
        if guard.is_none() {
            *guard = Some(msg);
        }
    }
}

struct ActiveSession {
    shared: Arc<SharedSessionState>,
    capture_worker: Option<JoinHandle<()>>,
    encode_worker: Option<JoinHandle<Result<RecordingSummary, String>>>,
    temp_path: PathBuf,
}

enum ControllerState {
    Idle,
    Starting { cancel_requested: Arc<AtomicBool> },
    Active(ActiveSession),
    Finalizing,
    Saving,
}

/// RAII guard for the `Starting` phase. Automatically reverts to `Idle` on drop
/// unless [`StartGuard::commit`] transitions it to `Active`.
pub struct StartGuard {
    inner: Arc<Mutex<ControllerState>>,
    cancel_requested: Arc<AtomicBool>,
    committed: bool,
}

impl StartGuard {
    pub fn is_cancelled(&self) -> bool {
        self.cancel_requested.load(Ordering::SeqCst)
    }

    fn commit(mut self, session: ActiveSession) -> Result<(), String> {
        let mut guard = self.inner.lock();
        if self.cancel_requested.load(Ordering::SeqCst) {
            *guard = ControllerState::Idle;
            self.committed = true;
            drop(guard);
            // Stop & clean up the freshly spawned session cleanly.
            let handle = RecordingJoinHandle {
                session: Some(session),
                inner: self.inner.clone(),
                transition_on_drop: false,
            };
            handle.cancel();
            return Err("Recording cancelled during startup.".to_string());
        }
        *guard = ControllerState::Active(session);
        self.committed = true;
        Ok(())
    }
}

impl Drop for StartGuard {
    fn drop(&mut self) {
        if !self.committed {
            let mut guard = self.inner.lock();
            if matches!(*guard, ControllerState::Starting { .. }) {
                *guard = ControllerState::Idle;
            }
        }
    }
}

/// RAII guard for the `Saving` phase (while Save As dialog is open).
/// Guarantees transition back to `Idle` even on panic or early return.
pub struct SavingGuard {
    inner: Arc<Mutex<ControllerState>>,
}

impl Drop for SavingGuard {
    fn drop(&mut self) {
        let mut guard = self.inner.lock();
        if matches!(*guard, ControllerState::Saving) {
            *guard = ControllerState::Idle;
        }
        drop(guard);
        trim_process_memory();
    }
}

/// Handle returned by [`RecorderController::begin_stop`] so the caller can release
/// the active slot synchronously and finish joining/finalizing on a background thread.
pub struct RecordingJoinHandle {
    session: Option<ActiveSession>,
    inner: Arc<Mutex<ControllerState>>,
    transition_on_drop: bool,
}

impl RecordingJoinHandle {
    /// Waits for capture and encode threads to finalize the MP4 file, returning
    /// the summary plus a [`SavingGuard`] that holds the `Saving` state until dropped.
    pub fn finalize_for_save(mut self) -> Result<(RecordingSummary, SavingGuard), String> {
        let mut session = self
            .session
            .take()
            .ok_or_else(|| "Recording session already consumed.".to_string())?;
        session.shared.signal_stop(false);

        if let Some(cap) = session.capture_worker.take() {
            let _ = cap.join();
        }
        let res = match session.encode_worker.take() {
            Some(enc) => match enc.join() {
                Ok(r) => r,
                Err(_) => {
                    let _ = fs::remove_file(&session.temp_path);
                    Err("Recording encoder thread panicked.".to_string())
                }
            },
            None => Err("Recording encoder thread missing.".to_string()),
        };

        self.transition_on_drop = false;
        match res {
            Ok(summary) => {
                {
                    let mut guard = self.inner.lock();
                    if matches!(*guard, ControllerState::Finalizing) {
                        *guard = ControllerState::Saving;
                    }
                }
                trim_process_memory();
                Ok((
                    summary,
                    SavingGuard {
                        inner: self.inner.clone(),
                    },
                ))
            }
            Err(e) => {
                {
                    let mut guard = self.inner.lock();
                    if matches!(*guard, ControllerState::Finalizing) {
                        *guard = ControllerState::Idle;
                    }
                }
                trim_process_memory();
                Err(e)
            }
        }
    }

    /// Waits for the worker threads to finalize the MP4 file and immediately resets
    /// the controller to `Idle` (used by tests and callers without a Save dialog).
    pub fn finalize(self) -> Result<RecordingSummary, String> {
        let (summary, saving_guard) = self.finalize_for_save()?;
        drop(saving_guard);
        Ok(summary)
    }

    /// Signals cancellation, joins both threads, removes the temp file, and resets to `Idle`.
    pub fn cancel(mut self) {
        if let Some(mut session) = self.session.take() {
            session.shared.signal_stop(true);
            if let Some(cap) = session.capture_worker.take() {
                let _ = cap.join();
            }
            if let Some(enc) = session.encode_worker.take() {
                let _ = enc.join();
            }
            let _ = fs::remove_file(&session.temp_path);
        }
        if self.transition_on_drop {
            let mut guard = self.inner.lock();
            if matches!(*guard, ControllerState::Finalizing) {
                *guard = ControllerState::Idle;
            }
        }
        self.transition_on_drop = false;
        trim_process_memory();
    }
}

impl Drop for RecordingJoinHandle {
    fn drop(&mut self) {
        if let Some(mut session) = self.session.take() {
            session.shared.signal_stop(true);
            if let Some(cap) = session.capture_worker.take() {
                let _ = cap.join();
            }
            if let Some(enc) = session.encode_worker.take() {
                let _ = enc.join();
            }
            let _ = fs::remove_file(&session.temp_path);
        }
        if self.transition_on_drop {
            let mut guard = self.inner.lock();
            if matches!(*guard, ControllerState::Finalizing) {
                *guard = ControllerState::Idle;
            }
            drop(guard);
            trim_process_memory();
        }
    }
}

/// Thread-safe controller managing a single screen recording lifecycle via a typed FSM.
pub struct RecorderController {
    inner: Arc<Mutex<ControllerState>>,
}

impl Default for RecorderController {
    fn default() -> Self {
        Self::new()
    }
}

impl RecorderController {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(ControllerState::Idle)),
        }
    }

    pub fn phase(&self) -> RecordingPhase {
        let guard = self.inner.lock();
        match &*guard {
            ControllerState::Idle => RecordingPhase::Idle,
            ControllerState::Starting { .. } => RecordingPhase::Starting,
            ControllerState::Active(s) => {
                if s.shared.paused.load(Ordering::SeqCst) {
                    RecordingPhase::Paused
                } else {
                    RecordingPhase::Recording
                }
            }
            ControllerState::Finalizing => RecordingPhase::Finalizing,
            ControllerState::Saving => RecordingPhase::Saving,
        }
    }

    pub fn is_active(&self) -> bool {
        matches!(*self.inner.lock(), ControllerState::Active(_))
    }

    pub fn is_busy(&self) -> bool {
        !matches!(*self.inner.lock(), ControllerState::Idle)
    }

    pub fn is_paused(&self) -> bool {
        let guard = self.inner.lock();
        match &*guard {
            ControllerState::Active(s) => s.shared.paused.load(Ordering::SeqCst),
            _ => false,
        }
    }

    pub fn elapsed_ms(&self) -> u64 {
        let guard = self.inner.lock();
        match &*guard {
            ControllerState::Active(s) => s.shared.elapsed_ms.load(Ordering::Relaxed),
            _ => 0,
        }
    }

    pub fn frame_count(&self) -> u64 {
        let guard = self.inner.lock();
        match &*guard {
            ControllerState::Active(s) => s.shared.frame_count.load(Ordering::Relaxed),
            _ => 0,
        }
    }

    pub fn dropped_frames(&self) -> u64 {
        let guard = self.inner.lock();
        match &*guard {
            ControllerState::Active(s) => s.shared.dropped_frames.load(Ordering::Relaxed),
            _ => 0,
        }
    }

    pub fn toggle_pause(&self) -> bool {
        let guard = self.inner.lock();
        if let ControllerState::Active(session) = &*guard {
            session.shared.toggle_pause()
        } else {
            false
        }
    }

    pub fn set_paused(&self, paused: bool) -> bool {
        let guard = self.inner.lock();
        if let ControllerState::Active(session) = &*guard {
            session.shared.set_paused(paused);
            paused
        } else {
            false
        }
    }

    /// Atomically reserves the controller in `Starting` state for async/background startup.
    pub fn begin_starting(&self) -> Result<StartGuard, String> {
        let mut guard = self.inner.lock();
        if !matches!(*guard, ControllerState::Idle) {
            return Err("A screen recording is already in progress.".to_string());
        }
        let cancel_requested = Arc::new(AtomicBool::new(false));
        *guard = ControllerState::Starting {
            cancel_requested: cancel_requested.clone(),
        };
        Ok(StartGuard {
            inner: self.inner.clone(),
            cancel_requested,
            committed: false,
        })
    }

    /// Cancels an in-flight startup if currently in `Starting` state.
    pub fn cancel_starting(&self) -> bool {
        let guard = self.inner.lock();
        if let ControllerState::Starting { cancel_requested } = &*guard {
            cancel_requested.store(true, Ordering::SeqCst);
            true
        } else {
            false
        }
    }

    /// Starts recording the given physical region using a pre-acquired [`StartGuard`].
    pub fn start_with_guard(
        &self,
        guard: StartGuard,
        region: RecordingRegion,
        monitor_origin: (i32, i32),
        fps: RecordingFps,
    ) -> Result<(), String> {
        if guard.is_cancelled() {
            return Err("Recording cancelled during startup.".to_string());
        }
        let aligned = region.aligned()?;
        let (out_w, out_h) = aligned.output_dimensions()?;
        let raw_capturer = create_platform_capturer(aligned, monitor_origin)?;
        let capturer: Box<dyn FrameCapturer> = if raw_capturer.dimensions() != (out_w, out_h) {
            Box::new(ScaledFrameCapturer::new(raw_capturer, out_w, out_h))
        } else {
            raw_capturer
        };
        if guard.is_cancelled() {
            drop(capturer);
            return Err("Recording cancelled during startup.".to_string());
        }
        let temp_path = create_temp_recording_path()?;
        self.start_with_capturer_and_guard(guard, capturer, fps, temp_path)
    }

    /// Starts recording the given physical region synchronously.
    pub fn start(&self, region: RecordingRegion, fps: RecordingFps) -> Result<(), String> {
        let guard = self.begin_starting()?;
        self.start_with_guard(guard, region, (region.x, region.y), fps)
    }

    /// Starts recording with an injected [`FrameCapturer`] (used by production and tests).
    pub fn start_with_capturer<C: FrameCapturer + 'static>(
        &self,
        capturer: C,
        fps: RecordingFps,
        temp_path: PathBuf,
    ) -> Result<(), String> {
        let guard = self.begin_starting()?;
        self.start_with_capturer_and_guard(guard, capturer, fps, temp_path)
    }

    fn start_with_capturer_and_guard<C: FrameCapturer + 'static>(
        &self,
        start_guard: StartGuard,
        capturer: C,
        fps: RecordingFps,
        temp_path: PathBuf,
    ) -> Result<(), String> {
        let (width, height) = capturer.dimensions();
        if width < MIN_RECORDING_DIM
            || height < MIN_RECORDING_DIM
            || width % 2 != 0
            || height % 2 != 0
        {
            return Err(format!(
                "Invalid capture dimensions {}x{} (must be even and >= {}).",
                width, height, MIN_RECORDING_DIM
            ));
        }

        // Pre-open the temporary file before spawning so I/O errors report synchronously.
        let file = File::create(&temp_path)
            .map_err(|e| format!("Failed to create temporary MP4 file: {}", e))?;
        let writer = Mp4Writer::new(
            BufWriter::with_capacity(256 * 1024, file),
            width,
            height,
            VIDEO_TIMESCALE,
        )
        .map_err(|e| {
            let _ = fs::remove_file(&temp_path);
            format!("Failed to initialize MP4 header: {}", e)
        })?;

        let encoder = match build_h264_encoder(width, height, fps) {
            Ok(enc) => enc,
            Err(e) => {
                drop(writer);
                let _ = fs::remove_file(&temp_path);
                return Err(e);
            }
        };

        let shared = Arc::new(SharedSessionState::new());

        // Pre-allocate fixed 3-buffer RGBA pool (bounded memory, zero per-frame allocations).
        let frame_bytes = (width as usize) * (height as usize) * 4;
        let (empty_tx, empty_rx) = mpsc::sync_channel::<Vec<u8>>(FRAME_POOL_SIZE);
        let (full_tx, full_rx) = mpsc::sync_channel::<CapturedVideoFrame>(FRAME_POOL_SIZE - 1);
        for _ in 0..FRAME_POOL_SIZE {
            let _ = empty_tx.send(vec![0u8; frame_bytes]);
        }

        let shared_enc = shared.clone();
        let path_enc = temp_path.clone();
        let encode_worker = thread::Builder::new()
            .name("frem-rec-encode".into())
            .spawn(move || {
                run_encode_loop(
                    width, height, encoder, writer, fps, path_enc, shared_enc, full_rx, empty_tx,
                )
            })
            .map_err(|e| {
                let _ = fs::remove_file(&temp_path);
                format!("Failed to spawn recording encoder thread: {}", e)
            })?;

        let shared_cap = shared.clone();
        let capture_worker = match thread::Builder::new()
            .name("frem-rec-capture".into())
            .spawn(move || {
                run_capture_loop(capturer, fps, shared_cap, empty_rx, full_tx);
            }) {
            Ok(h) => h,
            Err(e) => {
                shared.signal_stop(true);
                let _ = encode_worker.join();
                let _ = fs::remove_file(&temp_path);
                return Err(format!("Failed to spawn recording capture thread: {}", e));
            }
        };

        start_guard.commit(ActiveSession {
            shared,
            capture_worker: Some(capture_worker),
            encode_worker: Some(encode_worker),
            temp_path,
        })
    }

    /// Synchronously transitions `Active -> Finalizing` and returns a join handle.
    pub fn begin_stop(&self) -> Option<RecordingJoinHandle> {
        let session = {
            let mut guard = self.inner.lock();
            if matches!(*guard, ControllerState::Active(_)) {
                match std::mem::replace(&mut *guard, ControllerState::Finalizing) {
                    ControllerState::Active(s) => Some(s),
                    _ => None,
                }
            } else {
                None
            }
        }?;
        session.shared.signal_stop(false);
        Some(RecordingJoinHandle {
            session: Some(session),
            inner: self.inner.clone(),
            transition_on_drop: true,
        })
    }

    /// Stops recording, finalizes the MP4 file, and returns the [`RecordingSummary`].
    pub fn stop(&self) -> Result<RecordingSummary, String> {
        let handle = self
            .begin_stop()
            .ok_or_else(|| "No active recording to stop.".to_string())?;
        handle.finalize()
    }

    /// Cancels the active (or starting) recording and removes its temporary file.
    pub fn cancel(&self) {
        let _ = self.cancel_starting();
        if let Some(handle) = self.begin_stop() {
            handle.cancel();
        }
    }

    /// Returns any fatal background error recorded by the worker threads, if any.
    pub fn take_background_error(&self) -> Option<String> {
        let guard = self.inner.lock();
        if let ControllerState::Active(s) = &*guard {
            s.shared.last_error.lock().take()
        } else {
            None
        }
    }
}

struct CapturedVideoFrame {
    rgba: Vec<u8>,
    delta: Duration,
    timestamp_ms: u64,
    is_first: bool,
}

fn build_h264_encoder(width: u32, height: u32, fps: RecordingFps) -> Result<Encoder, String> {
    let bitrate = recommended_bitrate_bps(width, height, fps);
    let threads = std::thread::available_parallelism()
        .map(|n| n.get().clamp(2, 4) as u16)
        .unwrap_or(2);
    let config = EncoderConfig::new()
        .bitrate(BitRate::from_bps(bitrate))
        .max_frame_rate(FrameRate::from_hz(fps.as_u32() as f32))
        .rate_control_mode(RateControlMode::Quality)
        .usage_type(UsageType::ScreenContentRealTime)
        .complexity(Complexity::Low)
        .num_threads(threads)
        .skip_frames(false)
        .intra_frame_period(IntraFramePeriod::from_num_frames(fps.as_u32() * 2))
        // OpenH264's YUVBuffer::read_rgb converts using BT.601 coefficients; match VUI
        // so players render exact colors without red/green BT.709 matrix shift.
        .vui(VuiConfig::bt601());

    Encoder::with_api_config(OpenH264API::from_source(), config)
        .map_err(|e| format!("Failed to initialize H.264 encoder: {}", e))
}

/// Transparent proportional downscaling wrapper for >4K / 16:10 4K+ / Ultrawide captures.
struct ScaledFrameCapturer<C: FrameCapturer> {
    inner: C,
    dst_w: u32,
    dst_h: u32,
    scratch_src: Vec<u8>,
}

impl<C: FrameCapturer> ScaledFrameCapturer<C> {
    fn new(inner: C, dst_w: u32, dst_h: u32) -> Self {
        let (sw, sh) = inner.dimensions();
        let src_bytes = (sw as usize) * (sh as usize) * 4;
        Self {
            inner,
            dst_w,
            dst_h,
            scratch_src: vec![0u8; src_bytes],
        }
    }
}

impl<C: FrameCapturer> Drop for ScaledFrameCapturer<C> {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.scratch_src.zeroize();
    }
}

impl<C: FrameCapturer> FrameCapturer for ScaledFrameCapturer<C> {
    fn dimensions(&self) -> (u32, u32) {
        (self.dst_w, self.dst_h)
    }

    fn capture_rgba(&mut self, rgba_out: &mut Vec<u8>) -> Result<(), String> {
        let (sw, sh) = self.inner.dimensions();
        self.inner.capture_rgba(&mut self.scratch_src)?;
        crate::geometry::downscale_rgba_bilinear(
            &self.scratch_src,
            sw,
            sh,
            self.dst_w,
            self.dst_h,
            rgba_out,
        );
        Ok(())
    }

    fn set_paused(&mut self, paused: bool) {
        self.inner.set_paused(paused);
    }
}

/// Stage 1: Captures frames at target FPS into pre-allocated pool buffers.
/// Sleeps with 0% CPU on `Condvar` when paused; uses a High-Resolution Waitable Timer on
/// Windows for sub-millisecond 30/60 FPS frame pacing; drops frames instead of growing RAM
/// if the encoder temporarily falls behind.
fn run_capture_loop<C: FrameCapturer>(
    mut capturer: C,
    fps: RecordingFps,
    shared: Arc<SharedSessionState>,
    empty_rx: mpsc::Receiver<Vec<u8>>,
    full_tx: mpsc::SyncSender<CapturedVideoFrame>,
) {
    let frame_interval = fps.frame_interval();
    let mut active_elapsed = Duration::ZERO;
    let mut last_tick = Instant::now();
    let mut next_frame_due = Instant::now();
    let mut captured_count: u64 = 0;
    let mut last_ts_ms: u64 = 0;
    let mut first_capture_failure: Option<Instant> = None;
    let mut spare_buf: Option<Vec<u8>> = None;
    let mut was_paused = false;
    const CAPTURE_RECOVERY_GRACE: Duration = Duration::from_secs(5);

    #[cfg(target_os = "windows")]
    let high_res_timer = crate::windows_platform::HighResWaitableTimer::new();

    while !shared.stop_requested.load(Ordering::SeqCst) {
        if shared.paused.load(Ordering::SeqCst) {
            if !was_paused {
                capturer.set_paused(true);
                was_paused = true;
            }
            let mut mu = shared.pause_mu.lock();
            while shared.paused.load(Ordering::SeqCst)
                && !shared.stop_requested.load(Ordering::SeqCst)
            {
                shared.pause_cv.wait(&mut mu);
            }
            drop(mu);
            if was_paused && !shared.stop_requested.load(Ordering::SeqCst) {
                capturer.set_paused(false);
                was_paused = false;
            }
            let now = Instant::now();
            // Offset `last_tick` by one nominal frame interval so the frame captured right
            // before pause receives a clean 1-frame duration upon resume rather than a ~0ms spike.
            last_tick = now.checked_sub(frame_interval).unwrap_or(now);
            next_frame_due = now;
            continue;
        }

        let now = Instant::now();
        if now < next_frame_due {
            let remaining = next_frame_due - now;
            #[cfg(target_os = "windows")]
            {
                let sleep_for = remaining.min(Duration::from_millis(5));
                if let Some(ref timer) = high_res_timer {
                    timer.sleep(sleep_for);
                } else {
                    let mut mu = shared.pause_mu.lock();
                    let _ = shared.pause_cv.wait_for(&mut mu, sleep_for);
                }
            }
            #[cfg(not(target_os = "windows"))]
            {
                let sleep_for = remaining.min(Duration::from_millis(10));
                let mut mu = shared.pause_mu.lock();
                let _ = shared.pause_cv.wait_for(&mut mu, sleep_for);
            }
            continue;
        }

        // Pull a pre-allocated buffer from our local spare slot or the ring pool without blocking.
        let mut rgba_buf = match spare_buf.take() {
            Some(buf) => buf,
            None => match empty_rx.try_recv() {
                Ok(buf) => buf,
                Err(mpsc::TryRecvError::Empty) => {
                    // Encoder is busy: drop this tick rather than allocating or stalling.
                    shared.dropped_frames.fetch_add(1, Ordering::Relaxed);
                    next_frame_due += frame_interval;
                    let after = Instant::now();
                    if next_frame_due < after {
                        next_frame_due = after;
                    }
                    continue;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    // Encoder exited (error or cancel).
                    break;
                }
            },
        };

        let capture_time = Instant::now();
        match capturer.capture_rgba(&mut rgba_buf) {
            Ok(()) => {
                first_capture_failure = None;
            }
            Err(err) => {
                // On Windows, UAC prompts or brief Win+L lock transitions temporarily cause
                // capture to fail. During the 5s recovery grace window, hold the previous frame
                // naturally by skipping this tick (zero extra 33MB full-frame copy!).
                if captured_count > 0 {
                    let started = *first_capture_failure.get_or_insert(capture_time);
                    if capture_time.saturating_duration_since(started) < CAPTURE_RECOVERY_GRACE {
                        next_frame_due += frame_interval;
                        let after = Instant::now();
                        if next_frame_due < after {
                            next_frame_due = after;
                        }
                        #[cfg(target_os = "windows")]
                        if let Some(ref timer) = high_res_timer {
                            timer.sleep(Duration::from_millis(16));
                        } else {
                            thread::sleep(Duration::from_millis(16));
                        }
                        #[cfg(not(target_os = "windows"))]
                        thread::sleep(Duration::from_millis(16));

                        let mut recovered = false;
                        while !shared.stop_requested.load(Ordering::SeqCst)
                            && !shared.paused.load(Ordering::SeqCst)
                        {
                            let t = Instant::now();
                            if t.saturating_duration_since(started) >= CAPTURE_RECOVERY_GRACE {
                                break;
                            }
                            if capturer.capture_rgba(&mut rgba_buf).is_ok() {
                                first_capture_failure = None;
                                recovered = true;
                                break;
                            }
                            thread::sleep(Duration::from_millis(50));
                        }
                        if !recovered {
                            if !shared.stop_requested.load(Ordering::SeqCst)
                                && !shared.paused.load(Ordering::SeqCst)
                            {
                                shared.record_error(err);
                                break;
                            }
                            // Preserve `rgba_buf` in `spare_buf` when interrupted by pause
                            // so the 3-buffer pool never shrinks!
                            spare_buf = Some(rgba_buf);
                            continue;
                        }
                    } else {
                        shared.record_error(err);
                        break;
                    }
                } else {
                    shared.record_error(err);
                    break;
                }
            }
        }

        let captured_now = Instant::now();
        let is_first = captured_count == 0;
        let delta = if is_first {
            Duration::ZERO
        } else {
            captured_now.saturating_duration_since(last_tick)
        };
        last_tick = captured_now;

        if !is_first {
            active_elapsed += delta;
        }
        let mut ts_ms = active_elapsed.as_millis() as u64;
        if !is_first && ts_ms <= last_ts_ms {
            ts_ms = last_ts_ms + 1;
        }
        last_ts_ms = ts_ms;
        captured_count += 1;
        shared
            .elapsed_ms
            .store(active_elapsed.as_millis() as u64, Ordering::Relaxed);

        let frame = CapturedVideoFrame {
            rgba: rgba_buf,
            delta,
            timestamp_ms: ts_ms,
            is_first,
        };

        if full_tx.send(frame).is_err() {
            // Encoder thread already exited.
            break;
        }

        // Schedule next frame without drift.
        next_frame_due += frame_interval;
        let after = Instant::now();
        if next_frame_due < after {
            next_frame_due = after;
        }
    }

    // Dropping `full_tx` signals EOF to the encoder thread; `capturer` drops here.
}

/// Stage 2: Converts RGBA -> YUV420, encodes H.264, and muxes into MP4 on disk.
#[allow(clippy::too_many_arguments)]
fn run_encode_loop(
    width: u32,
    height: u32,
    mut encoder: Encoder,
    mut muxer: Mp4Writer<BufWriter<File>>,
    fps: RecordingFps,
    temp_path: PathBuf,
    shared: Arc<SharedSessionState>,
    full_rx: mpsc::Receiver<CapturedVideoFrame>,
    empty_tx: mpsc::SyncSender<Vec<u8>>,
) -> Result<RecordingSummary, String> {
    let frame_interval = fps.frame_interval();
    let nominal_ticks = VIDEO_TIMESCALE / fps.as_u32();
    let mut yuv_buf = YUVBuffer::new(width as usize, height as usize);
    let mut frame_index: u64 = 0;
    let mut active_elapsed = Duration::ZERO;
    let mut fatal_encode_error: Option<String> = None;

    while let Ok(frame) = full_rx.recv() {
        if shared.cancel_requested.load(Ordering::SeqCst) {
            break;
        }

        let rgb_slice = RgbaSliceU8::new(&frame.rgba, (width as usize, height as usize));
        yuv_buf.read_rgb(rgb_slice);

        // Immediately recycle RGBA buffer back to the capture pool before encoding!
        let _ = empty_tx.try_send(frame.rgba);

        let bitstream =
            match encoder.encode_at(&yuv_buf, Timestamp::from_millis(frame.timestamp_ms)) {
                Ok(bs) => bs,
                Err(e) => {
                    let msg = format!("H.264 encode failed: {}", e);
                    shared.record_error(msg.clone());
                    fatal_encode_error = Some(msg);
                    shared.signal_stop(false);
                    break;
                }
            };

        let is_keyframe = matches!(bitstream.frame_type(), FrameType::IDR | FrameType::I);
        let mut nal_refs: Vec<&[u8]> = Vec::with_capacity(8);
        let layers: Vec<_> = (0..bitstream.num_layers())
            .filter_map(|l| bitstream.layer(l))
            .collect();
        for layer in &layers {
            for n in 0..layer.nal_count() {
                if let Some(nal) = layer.nal_unit(n) {
                    nal_refs.push(nal);
                }
            }
        }

        if !frame.is_first && frame_index > 0 {
            let prev_duration_ticks =
                ((frame.delta.as_nanos() * u128::from(VIDEO_TIMESCALE)) / 1_000_000_000).clamp(
                    u128::from(nominal_ticks / 2).max(1),
                    u128::from(VIDEO_TIMESCALE * 2),
                ) as u32;
            muxer.set_last_sample_duration(prev_duration_ticks);
        }

        if let Err(e) = muxer.write_sample_nals(&nal_refs, nominal_ticks, is_keyframe) {
            let msg = format!("Failed to write MP4 video frame: {}", e);
            shared.record_error(msg.clone());
            // Stop here, but still finalize the frames written so far below.
            fatal_encode_error = Some(msg);
            shared.signal_stop(false);
            break;
        }

        frame_index += 1;
        if frame_index > 1 {
            active_elapsed += frame.delta;
        }
        shared.frame_count.store(frame_index, Ordering::Relaxed);
    }

    if shared.cancel_requested.load(Ordering::SeqCst) {
        drop(muxer);
        let _ = fs::remove_file(&temp_path);
        return Err("Recording cancelled.".to_string());
    }

    if frame_index == 0 {
        drop(muxer);
        let _ = fs::remove_file(&temp_path);
        let capture_err = shared.last_error.lock().clone();
        return Err(fatal_encode_error
            .or(capture_err)
            .unwrap_or_else(|| "Recording stopped before any video frames were captured.".into()));
    }

    // Finalize all captured frames into a valid MP4 even if a mid-recording error occurred.
    // On a full disk this drops a short tail to make room for the index. If even that fails,
    // keep the raw file: never delete footage the user did not ask to discard.
    let samples_written = muxer.sample_count();
    let finished = muxer.finish_or_salvage().map_err(|e| {
        format!(
            "Failed to finalize MP4 file: {}\n\nUnfinished recording kept at:\n{}",
            e,
            temp_path.display()
        )
    })?;

    let final_duration = if finished.samples < samples_written {
        frame_index = finished.samples as u64;
        Duration::from_millis(finished.duration_ticks * 1000 / u64::from(VIDEO_TIMESCALE))
    } else if active_elapsed.is_zero() {
        frame_interval
    } else {
        active_elapsed
    };

    Ok(RecordingSummary {
        temp_path,
        frame_count: frame_index,
        dropped_frames: shared.dropped_frames.load(Ordering::Relaxed),
        duration: final_duration,
        width,
        height,
        fps,
    })
}

/// Draws a crisp white-with-black-outline cursor arrow onto an RGBA buffer at `(cx, cy)`.
#[cfg(any(target_os = "linux", target_os = "windows", test))]
pub(crate) fn draw_cursor_arrow(rgba: &mut [u8], width: u32, height: u32, cx: i32, cy: i32) {
    // 12x18 classic arrow pointer bitmap: 0 = transparent, 1 = black outline, 2 = white fill
    const CURSOR_W: usize = 12;
    const CURSOR_H: usize = 18;
    const CURSOR: [[u8; CURSOR_W]; CURSOR_H] = [
        [1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        [1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        [1, 2, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        [1, 2, 2, 1, 0, 0, 0, 0, 0, 0, 0, 0],
        [1, 2, 2, 2, 1, 0, 0, 0, 0, 0, 0, 0],
        [1, 2, 2, 2, 2, 1, 0, 0, 0, 0, 0, 0],
        [1, 2, 2, 2, 2, 2, 1, 0, 0, 0, 0, 0],
        [1, 2, 2, 2, 2, 2, 2, 1, 0, 0, 0, 0],
        [1, 2, 2, 2, 2, 2, 2, 2, 1, 0, 0, 0],
        [1, 2, 2, 2, 2, 2, 2, 2, 2, 1, 0, 0],
        [1, 2, 2, 2, 2, 2, 1, 1, 1, 1, 1, 0],
        [1, 2, 2, 1, 2, 2, 1, 0, 0, 0, 0, 0],
        [1, 2, 1, 0, 1, 2, 2, 1, 0, 0, 0, 0],
        [1, 1, 0, 0, 1, 2, 2, 1, 0, 0, 0, 0],
        [1, 0, 0, 0, 0, 1, 2, 2, 1, 0, 0, 0],
        [0, 0, 0, 0, 0, 1, 2, 2, 1, 0, 0, 0],
        [0, 0, 0, 0, 0, 0, 1, 2, 1, 0, 0, 0],
        [0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0],
    ];

    let w = width as i32;
    let h = height as i32;
    for (row_idx, row) in CURSOR.iter().enumerate() {
        let py = cy + row_idx as i32;
        if py < 0 || py >= h {
            continue;
        }
        for (col_idx, &cell) in row.iter().enumerate() {
            if cell == 0 {
                continue;
            }
            let px = cx + col_idx as i32;
            if px < 0 || px >= w {
                continue;
            }
            let idx = ((py as usize) * (width as usize) + (px as usize)) * 4;
            if idx + 3 < rgba.len() {
                if cell == 1 {
                    rgba[idx] = 15;
                    rgba[idx + 1] = 15;
                    rgba[idx + 2] = 15;
                    rgba[idx + 3] = 255;
                } else {
                    rgba[idx] = 255;
                    rgba[idx + 1] = 255;
                    rgba[idx + 2] = 255;
                    rgba[idx + 3] = 255;
                }
            }
        }
    }
}

// ============================================================================
// Platform-specific native region capturers
// ============================================================================

#[cfg(target_os = "linux")]
fn create_platform_capturer(
    region: RecordingRegion,
    monitor_origin: (i32, i32),
) -> Result<Box<dyn FrameCapturer>, String> {
    if crate::linux_desktop::is_wayland_session() {
        let cap = crate::wayland_recorder::WaylandPipeWireCapturer::new(region, monitor_origin)?;
        return Ok(Box::new(cap));
    }
    let cap = linux_x11::X11RegionCapturer::new(region)?;
    Ok(Box::new(cap))
}

#[cfg(target_os = "windows")]
fn create_platform_capturer(
    region: RecordingRegion,
    _monitor_origin: (i32, i32),
) -> Result<Box<dyn FrameCapturer>, String> {
    let cap = crate::windows_capture::HybridWinRegionCapturer::new(region)?;
    Ok(Box::new(cap))
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
fn create_platform_capturer(
    _region: RecordingRegion,
    _monitor_origin: (i32, i32),
) -> Result<Box<dyn FrameCapturer>, String> {
    Err("Screen recording is not yet supported on this operating system.".to_string())
}

impl FrameCapturer for Box<dyn FrameCapturer> {
    fn dimensions(&self) -> (u32, u32) {
        (**self).dimensions()
    }

    fn capture_rgba(&mut self, rgba_out: &mut Vec<u8>) -> Result<(), String> {
        (**self).capture_rgba(rgba_out)
    }

    fn set_paused(&mut self, paused: bool) {
        (**self).set_paused(paused)
    }
}

#[cfg(target_os = "linux")]
mod linux_x11 {
    use super::{draw_cursor_arrow, FrameCapturer, RecordingRegion, MIN_RECORDING_DIM};

    pub struct X11RegionCapturer {
        conn: xcb::Connection,
        root: xcb::x::Window,
        region: RecordingRegion,
    }

    impl X11RegionCapturer {
        pub fn new(region: RecordingRegion) -> Result<Self, String> {
            let (conn, screen_num) = xcb::Connection::connect(None)
                .map_err(|e| format!("Failed to connect to X11 display: {}", e))?;
            let screen = conn
                .get_setup()
                .roots()
                .nth(screen_num as usize)
                .ok_or_else(|| "No X11 root screen found.".to_string())?;
            let root = screen.root();
            let root_w = screen.width_in_pixels() as i32;
            let root_h = screen.height_in_pixels() as i32;

            // Clamp region strictly inside the X11 root drawable to prevent BadMatch errors.
            let clamped_x = region
                .x
                .clamp(0, (root_w - MIN_RECORDING_DIM as i32).max(0));
            let clamped_y = region
                .y
                .clamp(0, (root_h - MIN_RECORDING_DIM as i32).max(0));
            let max_w = (root_w - clamped_x).max(0) as u32;
            let max_h = (root_h - clamped_y).max(0) as u32;
            let clamped = RecordingRegion {
                x: clamped_x,
                y: clamped_y,
                width: region.width.min(max_w),
                height: region.height.min(max_h),
            }
            .aligned()?;

            Ok(Self {
                conn,
                root,
                region: clamped,
            })
        }
    }

    impl FrameCapturer for X11RegionCapturer {
        fn dimensions(&self) -> (u32, u32) {
            (self.region.width, self.region.height)
        }

        fn capture_rgba(&mut self, rgba_out: &mut Vec<u8>) -> Result<(), String> {
            let x = i16::try_from(self.region.x)
                .map_err(|_| "Recording X coordinate out of X11 range.".to_string())?;
            let y = i16::try_from(self.region.y)
                .map_err(|_| "Recording Y coordinate out of X11 range.".to_string())?;
            let w = u16::try_from(self.region.width)
                .map_err(|_| "Recording width out of X11 range.".to_string())?;
            let h = u16::try_from(self.region.height)
                .map_err(|_| "Recording height out of X11 range.".to_string())?;

            let img_cookie = self.conn.send_request(&xcb::x::GetImage {
                format: xcb::x::ImageFormat::ZPixmap,
                drawable: xcb::x::Drawable::Window(self.root),
                x,
                y,
                width: w,
                height: h,
                plane_mask: u32::MAX,
            });
            let ptr_cookie = self
                .conn
                .send_request(&xcb::x::QueryPointer { window: self.root });

            let reply = self
                .conn
                .wait_for_reply(img_cookie)
                .map_err(|e| format!("X11 GetImage failed: {}", e))?;
            let ptr_reply = self.conn.wait_for_reply(ptr_cookie).ok();

            let src = reply.data();
            let expected = (self.region.width as usize) * (self.region.height as usize) * 4;
            if src.len() < expected {
                return Err(format!(
                    "Unexpected X11 image size: got {} bytes, expected {}.",
                    src.len(),
                    expected
                ));
            }
            if rgba_out.len() != expected {
                rgba_out.resize(expected, 255);
            }

            // Convert 32-bit BGRX (X11 ZPixmap) -> RGBA
            let (dst_chunks, _) = rgba_out.as_chunks_mut::<4>();
            let (src_chunks, _) = src[..expected].as_chunks::<4>();
            for (dst_px, src_px) in dst_chunks.iter_mut().zip(src_chunks.iter()) {
                dst_px[0] = src_px[2];
                dst_px[1] = src_px[1];
                dst_px[2] = src_px[0];
                dst_px[3] = 255;
            }

            if let Some(ptr) = ptr_reply {
                let rel_x = (ptr.root_x() as i32) - self.region.x;
                let rel_y = (ptr.root_y() as i32) - self.region.y;
                if rel_x >= -12
                    && rel_y >= -18
                    && rel_x < self.region.width as i32
                    && rel_y < self.region.height as i32
                {
                    draw_cursor_arrow(
                        rgba_out,
                        self.region.width,
                        self.region.height,
                        rel_x,
                        rel_y,
                    );
                }
            }

            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockPatternCapturer {
        w: u32,
        h: u32,
        step: u8,
        paused_calls: Arc<AtomicU64>,
    }

    impl MockPatternCapturer {
        fn new(w: u32, h: u32) -> Self {
            Self {
                w,
                h,
                step: 0,
                paused_calls: Arc::new(AtomicU64::new(0)),
            }
        }
    }

    impl FrameCapturer for MockPatternCapturer {
        fn dimensions(&self) -> (u32, u32) {
            (self.w, self.h)
        }

        fn capture_rgba(&mut self, rgba_out: &mut Vec<u8>) -> Result<(), String> {
            let expected = (self.w as usize) * (self.h as usize) * 4;
            rgba_out.resize(expected, 255);
            let s = self.step;
            let (chunks, _) = rgba_out.as_chunks_mut::<4>();
            for (i, px) in chunks.iter_mut().enumerate() {
                px[0] = (i as u8).wrapping_add(s);
                px[1] = s.wrapping_mul(7);
                px[2] = 180u8.wrapping_sub(s);
                px[3] = 255;
            }
            draw_cursor_arrow(rgba_out, self.w, self.h, 10 + (s as i32), 10);
            self.step = self.step.wrapping_add(1);
            Ok(())
        }

        fn set_paused(&mut self, _paused: bool) {
            self.paused_calls.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn test_recording_region_alignment_and_bounds() {
        let r = RecordingRegion {
            x: 10,
            y: 20,
            width: 301,
            height: 205,
        }
        .aligned()
        .unwrap();
        assert_eq!(r.width, 300);
        assert_eq!(r.height, 204);

        let too_small = RecordingRegion {
            x: 0,
            y: 0,
            width: 10,
            height: 100,
        };
        assert!(too_small.aligned().is_err());

        let huge = RecordingRegion {
            x: 0,
            y: 0,
            width: 5120,
            height: 2880,
        }
        .aligned()
        .unwrap();
        // Aligned preserves full uncropped capture bounds; output_dimensions scales proportionally!
        assert_eq!(huge.width, 5120);
        assert_eq!(huge.height, 2880);
        assert_eq!(huge.output_dimensions().unwrap(), (3840, 2160));

        let laptop_16_10 = RecordingRegion {
            x: 0,
            y: 0,
            width: 3840,
            height: 2400,
        }
        .aligned()
        .unwrap();
        assert_eq!(laptop_16_10.output_dimensions().unwrap(), (3456, 2160));
    }

    #[test]
    fn test_move_temp_recording_unique_prevents_overwrite() {
        let dir = std::env::temp_dir().join(format!("frem_rec_uniq_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let t1 = dir.join("tmp1.mp4");
        let t2 = dir.join("tmp2.mp4");
        fs::write(&t1, b"video1").unwrap();
        fs::write(&t2, b"video2").unwrap();

        let p1 = move_temp_recording_unique_in_dir(&t1, &dir, "Recording_2026.mp4").unwrap();
        let p2 = move_temp_recording_unique_in_dir(&t2, &dir, "Recording_2026.mp4").unwrap();
        assert_ne!(p1, p2);
        assert!(p1.ends_with("Recording_2026.mp4"));
        assert!(p2.ends_with("Recording_2026_1.mp4"));
        assert_eq!(fs::read(&p1).unwrap(), b"video1");
        assert_eq!(fs::read(&p2).unwrap(), b"video2");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_format_duration_ms() {
        assert_eq!(format_duration_ms(0), "00:00");
        assert_eq!(format_duration_ms(5_400), "00:05");
        assert_eq!(format_duration_ms(65_000), "01:05");
        assert_eq!(format_duration_ms(3_661_000), "01:01:01");
    }

    #[test]
    fn test_lifecycle_fsm_raii_guards_prevent_stuck_states() {
        let ctrl = RecorderController::new();
        assert_eq!(ctrl.phase(), RecordingPhase::Idle);
        assert!(!ctrl.is_busy());

        // StartGuard dropped without commit -> must revert to Idle automatically
        {
            let guard = ctrl.begin_starting().unwrap();
            assert_eq!(ctrl.phase(), RecordingPhase::Starting);
            assert!(ctrl.is_busy());
            // Concurrent second start must be rejected
            assert!(ctrl.begin_starting().is_err());
            drop(guard);
        }
        assert_eq!(ctrl.phase(), RecordingPhase::Idle);
        assert!(!ctrl.is_busy());

        // Cancel during starting
        let guard = ctrl.begin_starting().unwrap();
        assert!(ctrl.cancel_starting());
        assert!(guard.is_cancelled());
        drop(guard);
        assert_eq!(ctrl.phase(), RecordingPhase::Idle);
    }

    #[test]
    fn test_end_to_end_openh264_mp4_recording_2stage_pipeline() {
        let tmp = std::env::temp_dir().join(format!("frem_e2e_rec_{}.mp4", std::process::id()));
        let _ = fs::remove_file(&tmp);

        let ctrl = RecorderController::new();
        let cap = MockPatternCapturer::new(160, 120);
        let paused_calls = cap.paused_calls.clone();

        ctrl.start_with_capturer(cap, RecordingFps::Fps30, tmp.clone())
            .unwrap();
        assert!(ctrl.is_active());
        assert_eq!(ctrl.phase(), RecordingPhase::Recording);

        thread::sleep(Duration::from_millis(220));
        assert!(ctrl.toggle_pause());
        assert!(ctrl.is_paused());
        assert_eq!(ctrl.phase(), RecordingPhase::Paused);
        thread::sleep(Duration::from_millis(90));
        assert!(!ctrl.toggle_pause());
        assert_eq!(ctrl.phase(), RecordingPhase::Recording);
        thread::sleep(Duration::from_millis(140));

        let handle = ctrl.begin_stop().unwrap();
        assert_eq!(ctrl.phase(), RecordingPhase::Finalizing);
        assert!(!ctrl.is_active());
        assert!(ctrl.begin_stop().is_none());

        let (summary, saving_guard) = handle.finalize_for_save().unwrap();
        assert_eq!(ctrl.phase(), RecordingPhase::Saving);
        assert!(ctrl.is_busy());
        drop(saving_guard);
        assert_eq!(ctrl.phase(), RecordingPhase::Idle);
        assert!(!ctrl.is_busy());

        assert!(summary.frame_count >= 3);
        assert!(paused_calls.load(Ordering::Relaxed) >= 2);
        assert_eq!(summary.width, 160);
        assert_eq!(summary.height, 120);

        let bytes = fs::read(&summary.temp_path).unwrap();
        assert!(bytes.len() > 200);
        assert_eq!(&bytes[4..8], b"ftyp");
        assert!(bytes.windows(4).any(|w| w == b"moov"));
        assert!(bytes.windows(4).any(|w| w == b"avcC"));

        let _ = fs::remove_file(&summary.temp_path);
    }

    #[test]
    fn test_cancel_removes_temp_file_and_resets_idle() {
        let tmp = std::env::temp_dir().join(format!("frem_cancel_rec_{}.mp4", std::process::id()));
        let _ = fs::remove_file(&tmp);

        let ctrl = RecorderController::new();
        let cap = MockPatternCapturer::new(160, 120);
        ctrl.start_with_capturer(cap, RecordingFps::Fps30, tmp.clone())
            .unwrap();
        thread::sleep(Duration::from_millis(100));

        ctrl.cancel();
        assert_eq!(ctrl.phase(), RecordingPhase::Idle);
        assert!(!tmp.exists());
    }

    struct FlakyPauseCapturer {
        w: u32,
        h: u32,
        fail_active: Arc<AtomicBool>,
        calls: u64,
    }

    impl FrameCapturer for FlakyPauseCapturer {
        fn dimensions(&self) -> (u32, u32) {
            (self.w, self.h)
        }

        fn capture_rgba(&mut self, rgba_out: &mut Vec<u8>) -> Result<(), String> {
            self.calls += 1;
            if self.calls > 1 && self.fail_active.load(Ordering::SeqCst) {
                return Err("simulated transient capture failure".to_string());
            }
            let expected = (self.w as usize) * (self.h as usize) * 4;
            rgba_out.resize(expected, 200);
            Ok(())
        }
    }

    #[test]
    fn test_pause_during_capture_recovery_preserves_all_pool_buffers() {
        let tmp =
            std::env::temp_dir().join(format!("frem_pool_pause_rec_{}.mp4", std::process::id()));
        let _ = fs::remove_file(&tmp);

        let fail_active = Arc::new(AtomicBool::new(false));
        let cap = FlakyPauseCapturer {
            w: 64,
            h: 64,
            fail_active: fail_active.clone(),
            calls: 0,
        };
        let ctrl = RecorderController::new();
        ctrl.start_with_capturer(cap, RecordingFps::Fps30, tmp.clone())
            .unwrap();

        // Wait for initial good frame, then repeat 5x (exceeding FRAME_POOL_SIZE = 3):
        // trigger transient failure -> enter recovery loop -> pause -> clear failure -> resume.
        thread::sleep(Duration::from_millis(60));
        for _ in 0..5 {
            fail_active.store(true, Ordering::SeqCst);
            thread::sleep(Duration::from_millis(45));
            ctrl.set_paused(true);
            thread::sleep(Duration::from_millis(25));
            fail_active.store(false, Ordering::SeqCst);
            ctrl.set_paused(false);
            thread::sleep(Duration::from_millis(45));
        }

        let before = ctrl.frame_count();
        thread::sleep(Duration::from_millis(120));
        let summary = ctrl.stop().unwrap();
        assert!(
            summary.frame_count > before,
            "pool buffers must not leak across recovery+pause cycles (before={}, after={})",
            before,
            summary.frame_count
        );
        let _ = fs::remove_file(&summary.temp_path);
    }
}
