use interprocess::local_socket::{
    traits::{ListenerExt as _, Stream as _},
    GenericFilePath, ListenerOptions, Name, Stream as LocalSocketStream, ToFsName,
};
use parking_lot::Mutex;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Debug, PartialEq, Eq)]
pub enum DaemonInitResult {
    PrimaryInstance,
    AlreadyRunningSignaled,
    BindFailed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpcCommand {
    CaptureArea,
    CaptureFull,
    RecordArea,
    RecordFull,
    RecordPause,
    RecordStop,
    RecordCancel,
    Quit,
    Ping,
}

const MAX_IPC_LINE_BYTES: usize = 64;
const IPC_TIMEOUT: Duration = Duration::from_millis(500);
/// Longer than `IPC_TIMEOUT` so a client can outwait one stuck peer ahead of it in the queue.
const IPC_REPLY_TIMEOUT: Duration = Duration::from_millis(1500);
const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_millis(200);
const TRIGGER_DEBOUNCE: Duration = Duration::from_millis(300);
#[cfg(target_os = "windows")]
const TRAY_HIDE_DELAY: Duration = Duration::from_millis(140);

static OVERLAY_ACTIVE: AtomicBool = AtomicBool::new(false);
static RECORDING_ACTIVE: AtomicBool = AtomicBool::new(false);
static RECORDING_FPS: AtomicU32 = AtomicU32::new(30);
static ASK_SAVE_VIDEO_DIALOG: AtomicBool = AtomicBool::new(false);
static DIM_OUTSIDE_WHILE_RECORDING: AtomicBool = AtomicBool::new(true);
static LAST_TRIGGER: Mutex<Option<Instant>> = Mutex::new(None);
static BOUND_UNIX_SOCKET: Mutex<Option<PathBuf>> = Mutex::new(None);

pub fn is_overlay_active() -> bool {
    OVERLAY_ACTIVE.load(Ordering::SeqCst)
}

pub fn set_overlay_active(active: bool) {
    OVERLAY_ACTIVE.store(active, Ordering::SeqCst);
}

pub fn is_recording_active() -> bool {
    RECORDING_ACTIVE.load(Ordering::SeqCst)
}

pub fn set_recording_active(active: bool) {
    RECORDING_ACTIVE.store(active, Ordering::SeqCst);
}

pub fn get_recording_fps() -> crate::recorder::RecordingFps {
    crate::recorder::RecordingFps::from_u32(RECORDING_FPS.load(Ordering::SeqCst))
}

pub fn set_recording_fps(fps: crate::recorder::RecordingFps) {
    RECORDING_FPS.store(fps.as_u32(), Ordering::SeqCst);
    #[cfg(target_os = "windows")]
    windows_impl::sync_fps_menu_checks(fps);
}

pub fn get_ask_save_video_dialog() -> bool {
    ASK_SAVE_VIDEO_DIALOG.load(Ordering::SeqCst)
}

pub fn set_ask_save_video_dialog(ask: bool) {
    ASK_SAVE_VIDEO_DIALOG.store(ask, Ordering::SeqCst);
}

pub fn get_dim_outside_while_recording() -> bool {
    DIM_OUTSIDE_WHILE_RECORDING.load(Ordering::SeqCst)
}

pub fn set_dim_outside_while_recording(enabled: bool) {
    DIM_OUTSIDE_WHILE_RECORDING.store(enabled, Ordering::SeqCst);
}

fn should_accept_trigger_at(last: &mut Option<Instant>, now: Instant, window: Duration) -> bool {
    if let Some(prev) = *last {
        if now.duration_since(prev) < window {
            return false;
        }
    }
    *last = Some(now);
    true
}

fn should_accept_trigger() -> bool {
    let mut guard = LAST_TRIGGER.lock();
    should_accept_trigger_at(&mut guard, Instant::now(), TRIGGER_DEBOUNCE)
}

// Store callbacks as Arc<dyn Fn()> so we can clone the Arc out of the
// lock before calling, preventing calling a callback while holding the lock.
type DaemonCallback = Arc<dyn Fn() + Send + Sync + 'static>;
static CAPTURE_AREA_CALLBACK: Mutex<Option<DaemonCallback>> = Mutex::new(None);
static CAPTURE_FULL_CALLBACK: Mutex<Option<DaemonCallback>> = Mutex::new(None);
static RECORD_AREA_CALLBACK: Mutex<Option<DaemonCallback>> = Mutex::new(None);
static RECORD_FULL_CALLBACK: Mutex<Option<DaemonCallback>> = Mutex::new(None);
static RECORD_PAUSE_CALLBACK: Mutex<Option<DaemonCallback>> = Mutex::new(None);
static RECORD_STOP_CALLBACK: Mutex<Option<DaemonCallback>> = Mutex::new(None);
static RECORD_CANCEL_CALLBACK: Mutex<Option<DaemonCallback>> = Mutex::new(None);
static QUIT_CALLBACK: Mutex<Option<DaemonCallback>> = Mutex::new(None);
static UPDATE_CALLBACK: Mutex<Option<DaemonCallback>> = Mutex::new(None);

pub fn set_capture_callback<F: Fn() + Send + Sync + 'static>(cb: F) {
    *CAPTURE_AREA_CALLBACK.lock() = Some(Arc::new(cb));
}

pub fn set_full_capture_callback<F: Fn() + Send + Sync + 'static>(cb: F) {
    *CAPTURE_FULL_CALLBACK.lock() = Some(Arc::new(cb));
}

pub fn set_record_area_callback<F: Fn() + Send + Sync + 'static>(cb: F) {
    *RECORD_AREA_CALLBACK.lock() = Some(Arc::new(cb));
}

pub fn set_record_full_callback<F: Fn() + Send + Sync + 'static>(cb: F) {
    *RECORD_FULL_CALLBACK.lock() = Some(Arc::new(cb));
}

pub fn set_record_pause_callback<F: Fn() + Send + Sync + 'static>(cb: F) {
    *RECORD_PAUSE_CALLBACK.lock() = Some(Arc::new(cb));
}

pub fn set_record_stop_callback<F: Fn() + Send + Sync + 'static>(cb: F) {
    *RECORD_STOP_CALLBACK.lock() = Some(Arc::new(cb));
}

pub fn set_record_cancel_callback<F: Fn() + Send + Sync + 'static>(cb: F) {
    *RECORD_CANCEL_CALLBACK.lock() = Some(Arc::new(cb));
}

pub fn set_quit_callback<F: Fn() + Send + Sync + 'static>(cb: F) {
    *QUIT_CALLBACK.lock() = Some(Arc::new(cb));
}

#[allow(dead_code)]
pub fn set_update_callback<F: Fn() + Send + Sync + 'static>(cb: F) {
    *UPDATE_CALLBACK.lock() = Some(Arc::new(cb));
}

/// IPC commands received before the UI callbacks are registered.
///
/// The IPC endpoint is bound very early in startup (single-instance check), long before
/// `main` finishes creating the overlay. A client that just spawned the daemon connects in
/// that window, so its command is held here and replayed by [`mark_ready`].
struct DeferredCommands {
    ready: bool,
    pending: Vec<IpcCommand>,
}

const MAX_DEFERRED_COMMANDS: usize = 8;

impl DeferredCommands {
    const fn new() -> Self {
        Self {
            ready: false,
            pending: Vec::new(),
        }
    }

    /// Returns `true` if `cmd` should run now; otherwise it was queued (or dropped as a repeat).
    fn accept(&mut self, cmd: IpcCommand) -> bool {
        if self.ready {
            return true;
        }
        if self.pending.last() != Some(&cmd) && self.pending.len() < MAX_DEFERRED_COMMANDS {
            self.pending.push(cmd);
        }
        false
    }

    fn release(&mut self) -> Vec<IpcCommand> {
        self.ready = true;
        std::mem::take(&mut self.pending)
    }
}

static DEFERRED_COMMANDS: Mutex<DeferredCommands> = Mutex::new(DeferredCommands::new());

fn run_ipc_command(cmd: IpcCommand) {
    match cmd {
        IpcCommand::CaptureArea => trigger_capture(),
        IpcCommand::CaptureFull => trigger_full_capture(),
        IpcCommand::RecordArea => trigger_record_area(),
        IpcCommand::RecordFull => trigger_record_full(),
        IpcCommand::RecordPause => trigger_record_pause(),
        IpcCommand::RecordStop => trigger_record_stop(),
        IpcCommand::RecordCancel => trigger_record_cancel(),
        IpcCommand::Quit => trigger_quit(),
        IpcCommand::Ping => {}
    }
}

fn dispatch_ipc_command(cmd: IpcCommand) {
    if DEFERRED_COMMANDS.lock().accept(cmd) {
        run_ipc_command(cmd);
    }
}

/// Marks startup as complete and replays IPC commands that arrived before the callbacks
/// were registered. Call once, after every `set_*_callback`, right before the event loop.
pub fn mark_ready() {
    let pending = DEFERRED_COMMANDS.lock().release();
    for cmd in pending {
        run_ipc_command(cmd);
    }
}

fn invoke_guarded(cb: Option<DaemonCallback>) {
    if let Some(cb) = cb {
        if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            cb();
        })) {
            let msg = if let Some(s) = payload.downcast_ref::<&str>() {
                *s
            } else if let Some(s) = payload.downcast_ref::<String>() {
                s.as_str()
            } else {
                "unknown panic payload"
            };
            eprintln!("Frem: Recovered from callback panic: {}", msg);
        }
    }
}

pub fn trigger_capture() {
    if !should_accept_trigger() {
        return;
    }
    let cb = CAPTURE_AREA_CALLBACK.lock().clone();
    invoke_guarded(cb);
}

pub fn trigger_full_capture() {
    if !should_accept_trigger() {
        return;
    }
    let cb = CAPTURE_FULL_CALLBACK.lock().clone();
    invoke_guarded(cb);
}

pub fn trigger_record_area() {
    if !should_accept_trigger() {
        return;
    }
    let cb = RECORD_AREA_CALLBACK.lock().clone();
    invoke_guarded(cb);
}

pub fn trigger_record_full() {
    if !should_accept_trigger() {
        return;
    }
    let cb = RECORD_FULL_CALLBACK.lock().clone();
    invoke_guarded(cb);
}

pub fn trigger_record_pause() {
    let cb = RECORD_PAUSE_CALLBACK.lock().clone();
    invoke_guarded(cb);
}

pub fn trigger_record_stop() {
    let cb = RECORD_STOP_CALLBACK.lock().clone();
    invoke_guarded(cb);
}

pub fn trigger_record_cancel() {
    let cb = RECORD_CANCEL_CALLBACK.lock().clone();
    invoke_guarded(cb);
}

#[cfg(any(target_os = "windows", target_os = "linux"))]
fn persist_recording_fps(fps: crate::recorder::RecordingFps) {
    set_recording_fps(fps);
    let _ = crate::config::update_user_config(|cfg| {
        cfg.recording_fps = fps.as_u32();
    });
}

pub fn trigger_quit() {
    let cb = QUIT_CALLBACK.lock().clone();
    invoke_guarded(cb);
}

#[allow(dead_code)]
pub fn trigger_update_check() {
    let cb = UPDATE_CALLBACK.lock().clone();
    if cb.is_some() {
        invoke_guarded(cb);
    } else {
        std::thread::spawn(|| {
            let _ = std::panic::catch_unwind(|| {
                crate::updater::check_for_updates(true);
            });
        });
    }
}

pub fn parse_ipc_command(raw: &str) -> Result<IpcCommand, &'static str> {
    if raw.len() > MAX_IPC_LINE_BYTES {
        return Err("command exceeds 64 bytes");
    }
    let trimmed = raw.trim_end_matches(['\r', '\n']);
    match trimmed {
        "CAPTURE_AREA" => Ok(IpcCommand::CaptureArea),
        "CAPTURE_FULL" => Ok(IpcCommand::CaptureFull),
        "RECORD_AREA" => Ok(IpcCommand::RecordArea),
        "RECORD_FULL" => Ok(IpcCommand::RecordFull),
        "RECORD_PAUSE" => Ok(IpcCommand::RecordPause),
        "RECORD_STOP" => Ok(IpcCommand::RecordStop),
        "RECORD_CANCEL" => Ok(IpcCommand::RecordCancel),
        "QUIT" => Ok(IpcCommand::Quit),
        "PING" => Ok(IpcCommand::Ping),
        _ => Err("unknown command"),
    }
}

impl IpcCommand {
    pub fn as_wire_str(self) -> &'static str {
        match self {
            Self::CaptureArea => "CAPTURE_AREA",
            Self::CaptureFull => "CAPTURE_FULL",
            Self::RecordArea => "RECORD_AREA",
            Self::RecordFull => "RECORD_FULL",
            Self::RecordPause => "RECORD_PAUSE",
            Self::RecordStop => "RECORD_STOP",
            Self::RecordCancel => "RECORD_CANCEL",
            Self::Quit => "QUIT",
            Self::Ping => "PING",
        }
    }
}

#[cfg(unix)]
fn current_uid() -> u32 {
    extern "C" {
        fn getuid() -> u32;
    }
    unsafe { getuid() }
}

#[derive(Debug, Clone)]
pub struct IpcEndpoint {
    pub raw: String,
    pub unix_path: Option<PathBuf>,
    pub verify_tmp_owner: bool,
}

impl IpcEndpoint {
    pub fn to_socket_name(&self) -> std::io::Result<Name<'_>> {
        self.raw.as_str().to_fs_name::<GenericFilePath>()
    }
}

#[cfg(target_os = "windows")]
fn windows_user_identity_and_session() -> (String, Option<String>, u32) {
    if let Some((sid, session_id)) = crate::windows_platform::current_user_sid_and_session() {
        let sanitized_sid: String = sid
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        return (sanitized_sid, Some(sid), session_id);
    }

    let raw_user = std::env::var("USERNAME").unwrap_or_else(|_| "user".to_string());
    let sanitized: String = raw_user
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let user = if sanitized.is_empty() {
        "user".to_string()
    } else {
        sanitized
    };
    (user, None, 0)
}

pub fn default_ipc_endpoint() -> IpcEndpoint {
    #[cfg(target_os = "windows")]
    {
        let (identity, _sid, session_id) = windows_user_identity_and_session();
        IpcEndpoint {
            raw: format!(r"\\.\pipe\frem-{}-{}", identity, session_id),
            unix_path: None,
            verify_tmp_owner: false,
        }
    }

    #[cfg(not(target_os = "windows"))]
    {
        if let Ok(runtime_dir) = std::env::var("XDG_RUNTIME_DIR") {
            let trimmed = runtime_dir.trim();
            if !trimmed.is_empty() {
                let path = PathBuf::from(trimmed).join("frem.sock");
                return IpcEndpoint {
                    raw: path.to_string_lossy().into_owned(),
                    unix_path: Some(path),
                    verify_tmp_owner: false,
                };
            }
        }
        let uid = current_uid();
        let path = PathBuf::from(format!("/tmp/frem-{}.sock", uid));
        IpcEndpoint {
            raw: path.to_string_lossy().into_owned(),
            unix_path: Some(path),
            verify_tmp_owner: true,
        }
    }
}

#[cfg(unix)]
fn ensure_unix_socket_owner(path: &Path, verify_owner: bool) -> std::io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    if !verify_owner || !path.exists() {
        return Ok(());
    }
    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "refusing to use symlinked socket path",
        ));
    }
    let expected_uid = current_uid();
    if meta.uid() != expected_uid {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "socket file is owned by another user",
        ));
    }
    Ok(())
}

#[cfg(not(unix))]
fn ensure_unix_socket_owner(_path: &Path, _verify_owner: bool) -> std::io::Result<()> {
    Ok(())
}

#[cfg(unix)]
fn apply_unix_socket_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn apply_unix_socket_permissions(_path: &Path) {}

/// Waits until a read on `stream` would not block, or `deadline` passes.
///
/// Windows named pipes have no receive timeout, so a peer that connects and stays silent
/// would otherwise block the only IPC thread forever.
#[cfg(target_os = "windows")]
fn wait_readable(stream: &LocalSocketStream, deadline: Instant) -> std::io::Result<()> {
    use std::os::windows::io::{AsHandle, AsRawHandle};
    use windows_sys::Win32::System::Pipes::PeekNamedPipe;

    let LocalSocketStream::NamedPipe(pipe) = stream;
    let handle = pipe.as_handle().as_raw_handle();
    loop {
        let mut available = 0u32;
        // SAFETY: `handle` is a live pipe handle borrowed from `stream`; the buffer pointers
        // are optional and `available` outlives the call.
        let ok = unsafe {
            PeekNamedPipe(
                handle,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                &mut available,
                std::ptr::null_mut(),
            )
        };
        // On failure (peer disconnected) let the actual read report EOF or the error.
        if ok == 0 || available > 0 {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[cfg(not(target_os = "windows"))]
fn wait_readable(stream: &LocalSocketStream, deadline: Instant) -> std::io::Result<()> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(std::io::ErrorKind::TimedOut.into());
    }
    stream.set_recv_timeout(Some(left))
}

/// Reads one line of at most `max_bytes`, spending no more than `timeout` in total.
fn read_line_with_deadline(
    stream: &mut LocalSocketStream,
    max_bytes: usize,
    timeout: Duration,
) -> std::io::Result<String> {
    let deadline = Instant::now() + timeout;
    let mut line = Vec::with_capacity(max_bytes);
    let mut buf = [0u8; 128];
    while line.len() < max_bytes && !line.contains(&b'\n') {
        wait_readable(stream, deadline)?;
        let want = buf.len().min(max_bytes - line.len());
        match stream.read(&mut buf[..want]) {
            Ok(0) => break,
            Ok(n) => line.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    if let Some(end) = line.iter().position(|&b| b == b'\n') {
        line.truncate(end + 1);
    }
    String::from_utf8(line).map_err(|_| std::io::ErrorKind::InvalidData.into())
}

fn read_ipc_line_bounded(stream: &mut LocalSocketStream) -> Result<String, &'static str> {
    let _ = stream.set_send_timeout(Some(IPC_TIMEOUT));
    match read_line_with_deadline(stream, MAX_IPC_LINE_BYTES + 2, IPC_TIMEOUT) {
        Ok(line) if line.is_empty() => Err("empty command"),
        Ok(line) if !line.ends_with('\n') && line.len() > MAX_IPC_LINE_BYTES => {
            Err("command exceeds 64 bytes")
        }
        Ok(line) => Ok(line),
        Err(_) => Err("read error or timeout"),
    }
}

fn handle_ipc_client<F>(mut stream: LocalSocketStream, on_cmd: &F)
where
    F: Fn(IpcCommand) + Send + Sync,
{
    let response = match read_ipc_line_bounded(&mut stream) {
        Ok(line) => match parse_ipc_command(&line) {
            Ok(IpcCommand::Ping) => "OK PONG\n",
            Ok(cmd) => {
                on_cmd(cmd);
                "OK\n"
            }
            Err(_) => "ERR\n",
        },
        Err(_) => "ERR\n",
    };
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

pub fn send_ipc_command_at(endpoint: &IpcEndpoint, cmd: IpcCommand) -> std::io::Result<String> {
    if let Some(path) = &endpoint.unix_path {
        ensure_unix_socket_owner(path, endpoint.verify_tmp_owner)?;
    }
    let name = endpoint.to_socket_name()?;
    let mut stream = LocalSocketStream::connect(name)?;
    let _ = stream.set_send_timeout(Some(IPC_TIMEOUT));

    let msg = format!("{}\n", cmd.as_wire_str());
    stream.write_all(msg.as_bytes())?;
    stream.flush()?;

    let resp = read_line_with_deadline(&mut stream, 128, IPC_REPLY_TIMEOUT).unwrap_or_default();
    Ok(resp.trim().to_string())
}

pub fn send_ipc_command(cmd: IpcCommand) -> std::io::Result<String> {
    send_ipc_command_at(&default_ipc_endpoint(), cmd)
}

pub fn bind_ipc_listener_at<F>(
    endpoint: &IpcEndpoint,
    on_cmd: F,
) -> std::io::Result<std::thread::JoinHandle<()>>
where
    F: Fn(IpcCommand) + Send + Sync + 'static,
{
    if let Some(path) = &endpoint.unix_path {
        ensure_unix_socket_owner(path, endpoint.verify_tmp_owner)?;
        if path.exists() {
            // Detect stale socket: if PING fails, remove stale socket and rebind.
            if send_ipc_command_at(endpoint, IpcCommand::Ping).is_err() {
                let _ = std::fs::remove_file(path);
            } else {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AddrInUse,
                    "daemon already listening on socket",
                ));
            }
        }
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
    }

    let name = endpoint.to_socket_name()?;
    #[cfg_attr(not(target_os = "windows"), allow(unused_mut))]
    let mut opts = ListenerOptions::new().name(name);

    #[cfg(target_os = "windows")]
    {
        use interprocess::os::windows::local_socket::ListenerOptionsExt as _;
        use interprocess::os::windows::security_descriptor::SecurityDescriptor;
        if let Some((sid, _session)) = crate::windows_platform::current_user_sid_and_session() {
            let sddl = crate::windows_platform::build_current_user_pipe_sddl(&sid);
            if let Ok(wide_sddl) = widestring::U16CString::from_str(&sddl) {
                if let Ok(sd) = SecurityDescriptor::deserialize(&wide_sddl) {
                    opts = opts.security_descriptor(sd);
                }
            }
        }
    }

    let listener = opts.create_sync()?;

    if let Some(path) = &endpoint.unix_path {
        apply_unix_socket_permissions(path);
    }

    let handle = std::thread::Builder::new()
        .name("frem-ipc".into())
        .spawn(move || {
            for conn in listener.incoming() {
                match conn {
                    Ok(stream) => {
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            handle_ipc_client(stream, &on_cmd);
                        }));
                    }
                    // Accept errors are per-connection or temporary (peer vanished, out of
                    // handles). Back off briefly, but never stop serving commands.
                    Err(e) => {
                        eprintln!("Frem: IPC accept error: {}", e);
                        std::thread::sleep(ACCEPT_ERROR_BACKOFF);
                    }
                }
            }
        })?;

    Ok(handle)
}

pub fn check_or_signal_existing_instance_at(
    endpoint: &IpcEndpoint,
    cmd: IpcCommand,
) -> DaemonInitResult {
    if send_ipc_command_at(endpoint, cmd).is_ok() {
        return DaemonInitResult::AlreadyRunningSignaled;
    }

    let mut last_err = String::new();
    for attempt in 0..3 {
        match bind_ipc_listener_at(endpoint, dispatch_ipc_command) {
            Ok(_handle) => {
                if let Some(ref unix_path) = endpoint.unix_path {
                    *BOUND_UNIX_SOCKET.lock() = Some(unix_path.clone());
                }
                return DaemonInitResult::PrimaryInstance;
            }
            Err(err) => {
                last_err = err.to_string();
                if send_ipc_command_at(endpoint, cmd).is_ok() {
                    return DaemonInitResult::AlreadyRunningSignaled;
                }
                if attempt < 2 {
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        }
    }

    DaemonInitResult::BindFailed(last_err)
}

pub fn check_or_signal_existing_instance(cmd: IpcCommand) -> DaemonInitResult {
    check_or_signal_existing_instance_at(&default_ipc_endpoint(), cmd)
}

/// Removes the bound Unix domain socket file (if any) during clean daemon shutdown.
pub fn cleanup_ipc_socket() {
    if let Some(path) = BOUND_UNIX_SOCKET.lock().take() {
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(any(target_os = "windows", target_os = "linux", test))]
pub fn generate_tray_icon_rgba(size: u32, light_taskbar: bool) -> Vec<u8> {
    let size = size.max(1);
    let mut rgba = vec![0u8; (size * size * 4) as usize];
    let s = size as f32;

    for y in 0..size {
        for x in 0..size {
            let idx = ((y * size + x) * 4) as usize;
            let nx = (x as f32 + 0.5) / s;
            let ny = (y as f32 + 0.5) / s;
            let dx = nx - 0.5;
            let dy = ny - 0.5;
            let dist = (dx * dx + dy * dy).sqrt();

            let margin = 0.06;
            let radius = 0.22;
            let in_box =
                (margin..=(1.0 - margin)).contains(&nx) && (margin..=(1.0 - margin)).contains(&ny);

            let cx = nx.clamp(margin + radius, 1.0 - margin - radius);
            let cy = ny.clamp(margin + radius, 1.0 - margin - radius);
            let corner_dist = ((nx - cx).powi(2) + (ny - cy).powi(2)).sqrt();

            if in_box && corner_dist <= radius {
                let border = corner_dist > radius - 0.055
                    || nx < margin + 0.045
                    || nx > 1.0 - margin - 0.045
                    || ny < margin + 0.045
                    || ny > 1.0 - margin - 0.045;

                // Obsidian squircle base
                if border {
                    if light_taskbar {
                        rgba[idx] = 15;
                        rgba[idx + 1] = 23;
                        rgba[idx + 2] = 42;
                    } else {
                        rgba[idx] = 59;
                        rgba[idx + 1] = 66;
                        rgba[idx + 2] = 84;
                    }
                    rgba[idx + 3] = 255;
                } else {
                    let t = (nx + ny) * 0.5;
                    let (r0, g0, b0) = if light_taskbar {
                        (30.0, 35.0, 46.0)
                    } else {
                        (25.0, 29.0, 38.0)
                    };
                    let (r1, g1, b1) = (11.0, 13.0, 17.0);
                    rgba[idx] = (r0 * (1.0 - t) + r1 * t) as u8;
                    rgba[idx + 1] = (g0 * (1.0 - t) + g1 * t) as u8;
                    rgba[idx + 2] = (b0 * (1.0 - t) + b1 * t) as u8;
                    rgba[idx + 3] = 255;
                }

                // 4 crisp white viewfinder corners
                let ax = dx.abs();
                let ay = dy.abs();
                let frame_outer = 0.30;
                let frame_thick = 0.085;
                let frame_inner = frame_outer - frame_thick;
                let arm_gap = 0.10;
                let on_h_arm =
                    ay >= frame_inner && ay <= frame_outer && ax >= arm_gap && ax <= frame_outer;
                let on_v_arm =
                    ax >= frame_inner && ax <= frame_outer && ay >= arm_gap && ay <= frame_outer;
                if on_h_arm || on_v_arm {
                    rgba[idx] = 248;
                    rgba[idx + 1] = 250;
                    rgba[idx + 2] = 252;
                    rgba[idx + 3] = 255;
                }

                // Center Coral-Red (#F43F5E / #E11D48) capture / REC dot
                if dist <= 0.145 {
                    if light_taskbar {
                        rgba[idx] = 225;
                        rgba[idx + 1] = 29;
                        rgba[idx + 2] = 72;
                    } else {
                        rgba[idx] = 244;
                        rgba[idx + 1] = 63;
                        rgba[idx + 2] = 94;
                    }
                    rgba[idx + 3] = 255;
                }
            }
        }
    }
    rgba
}

#[cfg(target_os = "linux")]
fn generate_tray_icon() -> Option<tray_icon::Icon> {
    let size = 32u32;
    let rgba = generate_tray_icon_rgba(size, false);
    tray_icon::Icon::from_rgba(rgba, size, size).ok()
}

/// Formats the HKCU Run command value for a given executable path.
/// Always passes `--daemon` so Windows login starts silently in the system tray
/// instead of triggering an immediate screenshot overlay on boot.
#[allow(dead_code)]
pub fn format_autostart_command(exe_path: &Path) -> String {
    format!("\"{}\" --daemon", exe_path.display())
}

/// Selects the tray tooltip text based on which global hotkeys registered successfully.
#[allow(dead_code)]
pub fn tray_tooltip_for_hotkeys(prtscn_ok: bool, ctrl_alt_s_ok: bool) -> &'static str {
    if prtscn_ok {
        "Frem (PrtScn)"
    } else if ctrl_alt_s_ok {
        "Frem (Ctrl+Alt+S)"
    } else {
        "Frem (Tray)"
    }
}

#[cfg(target_os = "windows")]
mod windows_impl {
    use super::*;
    use global_hotkey::{
        hotkey::{Code, HotKey, Modifiers},
        GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState,
    };
    use muda::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};
    use tray_icon::{
        Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
    };
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;

    const AUTOSTART_RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const AUTOSTART_VALUE_NAME: &str = "Frem";
    const PERSONALIZE_SUBKEY: &str =
        r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize";

    pub struct DaemonState {
        pub _hotkey_manager: Option<GlobalHotKeyManager>,
        pub _tray_icon: Option<TrayIcon>,
    }

    struct TrayCheckItems {
        fps_15: CheckMenuItem,
        fps_30: CheckMenuItem,
        fps_60: CheckMenuItem,
        ask_save_video: CheckMenuItem,
        dim_outside: CheckMenuItem,
        autostart: CheckMenuItem,
        auto_update: CheckMenuItem,
    }

    thread_local! {
        static TRAY_CHECK_ITEMS: std::cell::RefCell<Option<TrayCheckItems>> =
            const { std::cell::RefCell::new(None) };
    }

    pub(super) fn sync_fps_menu_checks(fps: crate::recorder::RecordingFps) {
        let _ = slint::invoke_from_event_loop(move || {
            TRAY_CHECK_ITEMS.with(|cell| {
                if let Some(items) = cell.borrow().as_ref() {
                    items
                        .fps_15
                        .set_checked(fps == crate::recorder::RecordingFps::Fps15);
                    items
                        .fps_30
                        .set_checked(fps == crate::recorder::RecordingFps::Fps30);
                    items
                        .fps_60
                        .set_checked(fps == crate::recorder::RecordingFps::Fps60);
                }
            });
        });
    }

    fn windows_tray_icon_size() -> u32 {
        use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSMICON};
        let metric = unsafe { GetSystemMetrics(SM_CXSMICON) };
        if metric > 0 {
            (metric as u32).clamp(16, 64)
        } else {
            32
        }
    }

    fn is_windows_light_taskbar() -> bool {
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        if let Ok(key) = hkcu.open_subkey(PERSONALIZE_SUBKEY) {
            if let Ok(val) = key.get_value::<u32, _>("SystemUsesLightTheme") {
                return val == 1;
            }
        }
        false
    }

    fn load_tray_icon() -> Option<Icon> {
        let size = windows_tray_icon_size();
        let light = is_windows_light_taskbar();
        let rgba = generate_tray_icon_rgba(size, light);
        Icon::from_rgba(rgba, size, size)
            .ok()
            .or_else(|| Icon::from_resource(1, Some((size, size))).ok())
    }

    fn is_autostart_enabled() -> bool {
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let Ok(run_key) = hkcu.open_subkey(AUTOSTART_RUN_SUBKEY) else {
            return false;
        };
        run_key
            .get_value::<String, _>(AUTOSTART_VALUE_NAME)
            .map(|v| !v.trim().is_empty())
            .unwrap_or(false)
    }

    fn set_autostart_enabled(enabled: bool) -> std::io::Result<()> {
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        if enabled {
            let exe = std::env::current_exe()?;
            let (run_key, _) = hkcu.create_subkey(AUTOSTART_RUN_SUBKEY)?;
            run_key.set_value(AUTOSTART_VALUE_NAME, &format_autostart_command(&exe))?;
        } else if let Ok(run_key) =
            hkcu.open_subkey_with_flags(AUTOSTART_RUN_SUBKEY, winreg::enums::KEY_SET_VALUE)
        {
            match run_key.delete_value(AUTOSTART_VALUE_NAME) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn notify_printscreen_conflict_once() {
        let mut already_warned = false;
        let _ = crate::config::update_user_config(|cfg| {
            if cfg.hotkey_conflict_warned {
                already_warned = true;
            } else {
                cfg.hotkey_conflict_warned = true;
            }
        });
        if already_warned {
            return;
        }

        std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(500));
            rfd::MessageDialog::new()
                .set_title("Frem - PrintScreen Hotkey In Use")
                .set_description(
                    "PrintScreen is already registered by another app (such as Windows Snipping Tool or Lightshot).\n\n\
                    Ctrl+Alt+S remains active for taking screenshots.\n\n\
                    Windows 11 hint: To free PrintScreen, open Settings > Accessibility > Keyboard and disable \"Use the Print screen key to open screen capture\".",
                )
                .set_buttons(rfd::MessageButtons::Ok)
                .set_level(rfd::MessageLevel::Info)
                .show();
        });
    }

    pub fn init_daemon() -> DaemonState {
        // Load persisted FPS & video save dialog settings
        let user_cfg = crate::config::load_user_config();
        let initial_fps = crate::recorder::RecordingFps::from_u32(user_cfg.recording_fps);
        set_recording_fps(initial_fps);
        set_ask_save_video_dialog(user_cfg.ask_save_video_dialog);
        set_dim_outside_while_recording(user_cfg.dim_outside_while_recording);

        // Register Global Hotkeys (PrintScreen, Shift+PrintScreen, Ctrl+Alt+S, Ctrl+Alt+R, Ctrl+Alt+P)
        let mut prtscn_ok = false;
        let mut ctrl_alt_s_ok = false;
        let mut full_hotkey_id: Option<u32> = None;
        let mut record_hotkey_id: Option<u32> = None;
        let mut pause_hotkey_id: Option<u32> = None;
        let hotkey_manager = if let Ok(manager) = GlobalHotKeyManager::new() {
            let prtscn = HotKey::new(None, Code::PrintScreen);
            let shift_prtscn = HotKey::new(Some(Modifiers::SHIFT), Code::PrintScreen);
            let ctrl_alt_s = HotKey::new(Some(Modifiers::CONTROL | Modifiers::ALT), Code::KeyS);
            let ctrl_alt_r = HotKey::new(Some(Modifiers::CONTROL | Modifiers::ALT), Code::KeyR);
            let ctrl_alt_p = HotKey::new(Some(Modifiers::CONTROL | Modifiers::ALT), Code::KeyP);
            prtscn_ok = manager.register(prtscn).is_ok();
            ctrl_alt_s_ok = manager.register(ctrl_alt_s).is_ok();
            if manager.register(shift_prtscn).is_ok() {
                full_hotkey_id = Some(shift_prtscn.id());
            } else {
                eprintln!("Frem: Failed to register Shift+PrintScreen hotkey.");
            }
            if manager.register(ctrl_alt_r).is_ok() {
                record_hotkey_id = Some(ctrl_alt_r.id());
            } else {
                eprintln!("Frem: Failed to register Ctrl+Alt+R hotkey.");
            }
            if manager.register(ctrl_alt_p).is_ok() {
                pause_hotkey_id = Some(ctrl_alt_p.id());
            } else {
                eprintln!("Frem: Failed to register Ctrl+Alt+P hotkey.");
            }
            if !prtscn_ok {
                eprintln!("Frem: PrintScreen hotkey is already in use; keeping Ctrl+Alt+S active.");
            }
            if !ctrl_alt_s_ok {
                eprintln!("Frem: Failed to register Ctrl+Alt+S hotkey.");
            }
            Some(manager)
        } else {
            None
        };

        if !prtscn_ok {
            notify_printscreen_conflict_once();
        }

        // Handle hotkey press consistently and ignore key repeat via 300ms debounce + overlay guard.
        GlobalHotKeyEvent::set_event_handler(Some(move |event: GlobalHotKeyEvent| {
            let _ = std::panic::catch_unwind(|| {
                if event.state == HotKeyState::Pressed {
                    if full_hotkey_id == Some(event.id) {
                        trigger_full_capture();
                    } else if record_hotkey_id == Some(event.id) {
                        trigger_record_full();
                    } else if pause_hotkey_id == Some(event.id) {
                        trigger_record_pause();
                    } else {
                        trigger_capture();
                    }
                }
            });
        }));

        // Tray Menu & Icon
        let autostart_initial = is_autostart_enabled();
        let tray_menu = Menu::new();
        let capture_i = MenuItem::new("Take Screenshot (PrtScn)", true, None);
        let full_i = MenuItem::new("Capture Full Screen", true, None);
        let rec_area_i = MenuItem::new("Record Area (MP4)", true, None);
        let rec_full_i = MenuItem::new("Record Full Screen (Ctrl+Alt+R)", true, None);
        let rec_pause_i = MenuItem::new("Pause / Resume Recording (Ctrl+Alt+P)", true, None);
        let rec_stop_i = MenuItem::new("Stop & Save Recording", true, None);
        let rec_cancel_i = MenuItem::new("Cancel Recording", true, None);
        let fps_submenu = Submenu::new("Recording FPS", true);
        let fps_15_i = CheckMenuItem::new(
            "15 FPS",
            true,
            initial_fps == crate::recorder::RecordingFps::Fps15,
            None,
        );
        let fps_30_i = CheckMenuItem::new(
            "30 FPS (Default)",
            true,
            initial_fps == crate::recorder::RecordingFps::Fps30,
            None,
        );
        let fps_60_i = CheckMenuItem::new(
            "60 FPS",
            true,
            initial_fps == crate::recorder::RecordingFps::Fps60,
            None,
        );
        let _ = fps_submenu.append_items(&[&fps_15_i, &fps_30_i, &fps_60_i]);

        let ask_save_video_i = CheckMenuItem::new(
            "Ask Where to Save Videos",
            true,
            user_cfg.ask_save_video_dialog,
            None,
        );
        let dim_outside_i = CheckMenuItem::new(
            "Dim Outside While Recording",
            true,
            user_cfg.dim_outside_while_recording,
            None,
        );
        let autostart_i = CheckMenuItem::new("Start with Windows", true, autostart_initial, None);
        let auto_update_i = CheckMenuItem::new(
            "Auto-check for Updates",
            true,
            user_cfg.auto_update_check,
            None,
        );
        let update_i = MenuItem::new("Check for Updates...", true, None);
        let quit_i = MenuItem::new("Quit Frem", true, None);
        let _ = tray_menu.append_items(&[
            &rec_pause_i,
            &rec_stop_i,
            &rec_cancel_i,
            &PredefinedMenuItem::separator(),
            &capture_i,
            &full_i,
            &PredefinedMenuItem::separator(),
            &rec_area_i,
            &rec_full_i,
            &fps_submenu,
            &dim_outside_i,
            &ask_save_video_i,
            &PredefinedMenuItem::separator(),
            &autostart_i,
            &auto_update_i,
            &PredefinedMenuItem::separator(),
            &update_i,
            &PredefinedMenuItem::separator(),
            &quit_i,
        ]);

        let capture_id = capture_i.id().clone();
        let full_id = full_i.id().clone();
        let rec_area_id = rec_area_i.id().clone();
        let rec_full_id = rec_full_i.id().clone();
        let rec_pause_id = rec_pause_i.id().clone();
        let rec_stop_id = rec_stop_i.id().clone();
        let rec_cancel_id = rec_cancel_i.id().clone();
        let fps_15_id = fps_15_i.id().clone();
        let fps_30_id = fps_30_i.id().clone();
        let fps_60_id = fps_60_i.id().clone();
        let ask_save_video_id = ask_save_video_i.id().clone();
        let dim_outside_id = dim_outside_i.id().clone();
        let autostart_id = autostart_i.id().clone();
        let auto_update_id = auto_update_i.id().clone();
        let update_id = update_i.id().clone();
        let quit_id = quit_i.id().clone();

        let autostart_state = Arc::new(AtomicBool::new(autostart_initial));
        let auto_update_state = Arc::new(AtomicBool::new(user_cfg.auto_update_check));

        TRAY_CHECK_ITEMS.with(|cell| {
            *cell.borrow_mut() = Some(TrayCheckItems {
                fps_15: fps_15_i,
                fps_30: fps_30_i,
                fps_60: fps_60_i,
                ask_save_video: ask_save_video_i,
                dim_outside: dim_outside_i,
                autostart: autostart_i,
                auto_update: auto_update_i,
            });
        });

        MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if event.id == capture_id {
                    std::thread::spawn(|| {
                        std::thread::sleep(TRAY_HIDE_DELAY);
                        trigger_capture();
                    });
                } else if event.id == full_id {
                    std::thread::spawn(|| {
                        std::thread::sleep(TRAY_HIDE_DELAY);
                        trigger_full_capture();
                    });
                } else if event.id == rec_area_id {
                    std::thread::spawn(|| {
                        std::thread::sleep(TRAY_HIDE_DELAY);
                        trigger_record_area();
                    });
                } else if event.id == rec_full_id {
                    std::thread::spawn(|| {
                        std::thread::sleep(TRAY_HIDE_DELAY);
                        trigger_record_full();
                    });
                } else if event.id == rec_pause_id {
                    trigger_record_pause();
                } else if event.id == rec_stop_id {
                    trigger_record_stop();
                } else if event.id == rec_cancel_id {
                    trigger_record_cancel();
                } else if event.id == fps_15_id {
                    persist_recording_fps(crate::recorder::RecordingFps::Fps15);
                    sync_fps_menu_checks(crate::recorder::RecordingFps::Fps15);
                } else if event.id == fps_30_id {
                    persist_recording_fps(crate::recorder::RecordingFps::Fps30);
                    sync_fps_menu_checks(crate::recorder::RecordingFps::Fps30);
                } else if event.id == fps_60_id {
                    persist_recording_fps(crate::recorder::RecordingFps::Fps60);
                    sync_fps_menu_checks(crate::recorder::RecordingFps::Fps60);
                } else if event.id == ask_save_video_id {
                    let want_ask = !get_ask_save_video_dialog();
                    set_ask_save_video_dialog(want_ask);
                    let _ = slint::invoke_from_event_loop(move || {
                        TRAY_CHECK_ITEMS.with(|cell| {
                            if let Some(items) = cell.borrow().as_ref() {
                                items.ask_save_video.set_checked(want_ask);
                            }
                        });
                    });
                    let _ = crate::config::update_user_config(|cfg| {
                        cfg.ask_save_video_dialog = want_ask;
                    });
                } else if event.id == dim_outside_id {
                    let want_dim = !get_dim_outside_while_recording();
                    set_dim_outside_while_recording(want_dim);
                    let _ = slint::invoke_from_event_loop(move || {
                        TRAY_CHECK_ITEMS.with(|cell| {
                            if let Some(items) = cell.borrow().as_ref() {
                                items.dim_outside.set_checked(want_dim);
                            }
                        });
                    });
                    let _ = crate::config::update_user_config(|cfg| {
                        cfg.dim_outside_while_recording = want_dim;
                    });
                } else if event.id == autostart_id {
                    let prev = autostart_state.load(Ordering::SeqCst);
                    let want_enabled = !prev;
                    let checked = if let Err(e) = set_autostart_enabled(want_enabled) {
                        eprintln!("Frem: Failed to update Windows autostart: {}", e);
                        prev
                    } else {
                        autostart_state.store(want_enabled, Ordering::SeqCst);
                        want_enabled
                    };
                    let _ = slint::invoke_from_event_loop(move || {
                        TRAY_CHECK_ITEMS.with(|cell| {
                            if let Some(items) = cell.borrow().as_ref() {
                                items.autostart.set_checked(checked);
                            }
                        });
                    });
                } else if event.id == auto_update_id {
                    let want_enabled = !auto_update_state.load(Ordering::SeqCst);
                    auto_update_state.store(want_enabled, Ordering::SeqCst);
                    let _ = slint::invoke_from_event_loop(move || {
                        TRAY_CHECK_ITEMS.with(|cell| {
                            if let Some(items) = cell.borrow().as_ref() {
                                items.auto_update.set_checked(want_enabled);
                            }
                        });
                    });
                    let _ = crate::config::update_user_config(|cfg| {
                        cfg.auto_update_check = want_enabled;
                    });
                } else if event.id == update_id {
                    trigger_update_check();
                } else if event.id == quit_id {
                    trigger_quit();
                }
            }));
        }));

        TrayIconEvent::set_event_handler(Some(|event: TrayIconEvent| {
            let _ = std::panic::catch_unwind(|| {
                if let TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                } = event
                {
                    trigger_capture();
                }
            });
        }));

        let tooltip = tray_tooltip_for_hotkeys(prtscn_ok, ctrl_alt_s_ok);
        let mut builder = TrayIconBuilder::new()
            .with_menu(Box::new(tray_menu))
            .with_menu_on_left_click(false)
            .with_tooltip(tooltip);
        if let Some(icon) = load_tray_icon() {
            builder = builder.with_icon(icon);
        }
        let tray_icon = builder.build().ok();

        DaemonState {
            _hotkey_manager: hotkey_manager,
            _tray_icon: tray_icon,
        }
    }
}

#[cfg(target_os = "windows")]
pub use windows_impl::*;

#[cfg(target_os = "linux")]
mod linux_impl {
    use super::*;
    use crate::linux_desktop::{self, LinuxSession};
    use global_hotkey::{
        hotkey::{Code, HotKey, Modifiers},
        GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState,
    };
    use muda::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};
    use std::sync::mpsc;
    use tray_icon::TrayIconBuilder;

    pub struct DaemonState {
        pub _hotkey_manager: Option<GlobalHotKeyManager>,
    }

    #[derive(Debug, Clone, Copy)]
    enum TrayAction {
        CaptureArea,
        CaptureFull,
        RecordArea,
        RecordFull,
        RecordPause,
        RecordStop,
        RecordCancel,
        SetFps(crate::recorder::RecordingFps),
        ToggleAskSaveVideo,
        ToggleDimOutside,
        ToggleAutoUpdate,
        WaylandHelp,
        CheckUpdates,
        Quit,
    }

    fn spawn_linux_tray_thread(initial_auto_update: bool) {
        let (tx, rx) = mpsc::channel::<TrayAction>();
        let auto_update_state = Arc::new(AtomicBool::new(initial_auto_update));
        let auto_update_dispatch = auto_update_state.clone();

        let _ = std::thread::Builder::new()
            .name("frem-tray-dispatch".into())
            .spawn(move || {
                while let Ok(action) = rx.recv() {
                    match action {
                        TrayAction::CaptureArea => {
                            std::thread::sleep(std::time::Duration::from_millis(140));
                            trigger_capture();
                        }
                        TrayAction::CaptureFull => {
                            std::thread::sleep(std::time::Duration::from_millis(140));
                            trigger_full_capture();
                        }
                        TrayAction::RecordArea => {
                            std::thread::sleep(std::time::Duration::from_millis(140));
                            trigger_record_area();
                        }
                        TrayAction::RecordFull => {
                            std::thread::sleep(std::time::Duration::from_millis(140));
                            trigger_record_full();
                        }
                        TrayAction::RecordPause => {
                            trigger_record_pause();
                        }
                        TrayAction::RecordStop => {
                            trigger_record_stop();
                        }
                        TrayAction::RecordCancel => {
                            trigger_record_cancel();
                        }
                        TrayAction::SetFps(fps) => {
                            persist_recording_fps(fps);
                        }
                        TrayAction::ToggleAskSaveVideo => {
                            let want_ask = !get_ask_save_video_dialog();
                            set_ask_save_video_dialog(want_ask);
                            let _ = crate::config::update_user_config(|cfg| {
                                cfg.ask_save_video_dialog = want_ask;
                            });
                        }
                        TrayAction::ToggleDimOutside => {
                            let want_dim = !get_dim_outside_while_recording();
                            set_dim_outside_while_recording(want_dim);
                            let _ = crate::config::update_user_config(|cfg| {
                                cfg.dim_outside_while_recording = want_dim;
                            });
                        }
                        TrayAction::ToggleAutoUpdate => {
                            let want_enabled = !auto_update_dispatch.load(Ordering::SeqCst);
                            auto_update_dispatch.store(want_enabled, Ordering::SeqCst);
                            let _ = crate::config::update_user_config(|cfg| {
                                cfg.auto_update_check = want_enabled;
                            });
                        }
                        TrayAction::WaylandHelp => {
                            std::thread::spawn(linux_desktop::show_wayland_help_dialog);
                        }
                        TrayAction::CheckUpdates => {
                            trigger_update_check();
                        }
                        TrayAction::Quit => {
                            trigger_quit();
                        }
                    }
                }
            });

        let _ = std::thread::Builder::new()
            .name("frem-gtk-tray".into())
            .spawn(move || {
                if let Err(e) = gtk::init() {
                    eprintln!(
                        "Frem: GTK initialization failed ({}); continuing without tray icon.",
                        e
                    );
                    return;
                }

                let is_wayland = linux_desktop::is_wayland_session();
                let updater_enabled = !crate::updater::is_updater_disabled();
                let initial_fps = get_recording_fps();

                let tray_menu = Menu::new();
                let capture_i = MenuItem::new("Take Screenshot (PrtScn)", true, None);
                let full_i = MenuItem::new("Capture Full Screen", true, None);
                let rec_area_i = MenuItem::new("Record Area (MP4)", true, None);
                let rec_full_i = MenuItem::new("Record Full Screen (Ctrl+Alt+R)", true, None);
                let rec_pause_i =
                    MenuItem::new("⏸ Pause / Resume Recording (Ctrl+Alt+P)", true, None);
                let rec_stop_i = MenuItem::new("⏹ Stop & Save Recording", true, None);
                let rec_cancel_i = MenuItem::new("✖ Cancel Recording", true, None);
                let fps_submenu = Submenu::new("Recording FPS", true);
                let fps_15_i = CheckMenuItem::new(
                    "15 FPS",
                    true,
                    initial_fps == crate::recorder::RecordingFps::Fps15,
                    None,
                );
                let fps_30_i = CheckMenuItem::new(
                    "30 FPS (Default)",
                    true,
                    initial_fps == crate::recorder::RecordingFps::Fps30,
                    None,
                );
                let fps_60_i = CheckMenuItem::new(
                    "60 FPS",
                    true,
                    initial_fps == crate::recorder::RecordingFps::Fps60,
                    None,
                );
                let _ = fps_submenu.append_items(&[&fps_15_i, &fps_30_i, &fps_60_i]);
                let dim_outside_i = CheckMenuItem::new(
                    "Dim Outside While Recording",
                    true,
                    get_dim_outside_while_recording(),
                    None,
                );
                let ask_save_video_i = CheckMenuItem::new(
                    "Ask Where to Save Videos",
                    true,
                    get_ask_save_video_dialog(),
                    None,
                );

                let wayland_help_i = if is_wayland {
                    Some(MenuItem::new("Wayland Shortcuts Help...", true, None))
                } else {
                    None
                };
                let auto_update_i = if updater_enabled {
                    Some(CheckMenuItem::new(
                        "Auto-check for Updates",
                        true,
                        auto_update_state.load(Ordering::SeqCst),
                        None,
                    ))
                } else {
                    None
                };
                let update_i = if updater_enabled {
                    Some(MenuItem::new("Check for Updates...", true, None))
                } else {
                    None
                };
                let quit_i = MenuItem::new("Quit Frem", true, None);

                let _ = tray_menu.append(&rec_pause_i);
                let _ = tray_menu.append(&rec_stop_i);
                let _ = tray_menu.append(&rec_cancel_i);
                let _ = tray_menu.append(&PredefinedMenuItem::separator());
                let _ = tray_menu.append(&capture_i);
                let _ = tray_menu.append(&full_i);
                let _ = tray_menu.append(&PredefinedMenuItem::separator());
                let _ = tray_menu.append(&rec_area_i);
                let _ = tray_menu.append(&rec_full_i);
                let _ = tray_menu.append(&fps_submenu);
                let _ = tray_menu.append(&dim_outside_i);
                let _ = tray_menu.append(&ask_save_video_i);
                if let Some(ref item) = wayland_help_i {
                    let _ = tray_menu.append(&PredefinedMenuItem::separator());
                    let _ = tray_menu.append(item);
                }
                if updater_enabled {
                    let _ = tray_menu.append(&PredefinedMenuItem::separator());
                    if let Some(ref auto_item) = auto_update_i {
                        let _ = tray_menu.append(auto_item);
                    }
                    if let Some(ref item) = update_i {
                        let _ = tray_menu.append(item);
                    }
                }
                let _ = tray_menu.append(&PredefinedMenuItem::separator());
                let _ = tray_menu.append(&quit_i);

                let capture_id = capture_i.id().clone();
                let full_id = full_i.id().clone();
                let rec_area_id = rec_area_i.id().clone();
                let rec_full_id = rec_full_i.id().clone();
                let rec_pause_id = rec_pause_i.id().clone();
                let rec_stop_id = rec_stop_i.id().clone();
                let rec_cancel_id = rec_cancel_i.id().clone();
                let fps_15_id = fps_15_i.id().clone();
                let fps_30_id = fps_30_i.id().clone();
                let fps_60_id = fps_60_i.id().clone();
                let dim_outside_id = dim_outside_i.id().clone();
                let ask_save_video_id = ask_save_video_i.id().clone();
                let wayland_help_id = wayland_help_i.as_ref().map(|i| i.id().clone());
                let auto_update_id = auto_update_i.as_ref().map(|i| i.id().clone());
                let update_id = update_i.as_ref().map(|i| i.id().clone());
                let quit_id = quit_i.id().clone();

                // Keep radio-style FPS checkmarks in sync with both tray clicks and OverlayWindow FPS pills.
                let fps_menu_dirty = Arc::new(AtomicBool::new(false));
                let fps_menu_dirty_sync = fps_menu_dirty.clone();
                let fps_15_sync = fps_15_i.clone();
                let fps_30_sync = fps_30_i.clone();
                let fps_60_sync = fps_60_i.clone();
                let synced_fps = std::cell::Cell::new(initial_fps);
                gtk::glib::timeout_add_local(std::time::Duration::from_millis(100), move || {
                    let cur = get_recording_fps();
                    if cur != synced_fps.get() || fps_menu_dirty_sync.swap(false, Ordering::Relaxed)
                    {
                        synced_fps.set(cur);
                        fps_15_sync.set_checked(cur == crate::recorder::RecordingFps::Fps15);
                        fps_30_sync.set_checked(cur == crate::recorder::RecordingFps::Fps30);
                        fps_60_sync.set_checked(cur == crate::recorder::RecordingFps::Fps60);
                    }
                    gtk::glib::ControlFlow::Continue
                });

                MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        if event.id == capture_id {
                            let _ = tx.send(TrayAction::CaptureArea);
                        } else if event.id == full_id {
                            let _ = tx.send(TrayAction::CaptureFull);
                        } else if event.id == rec_area_id {
                            let _ = tx.send(TrayAction::RecordArea);
                        } else if event.id == rec_full_id {
                            let _ = tx.send(TrayAction::RecordFull);
                        } else if event.id == rec_pause_id {
                            let _ = tx.send(TrayAction::RecordPause);
                        } else if event.id == rec_stop_id {
                            let _ = tx.send(TrayAction::RecordStop);
                        } else if event.id == rec_cancel_id {
                            let _ = tx.send(TrayAction::RecordCancel);
                        } else if event.id == fps_15_id {
                            fps_menu_dirty.store(true, Ordering::Relaxed);
                            let _ =
                                tx.send(TrayAction::SetFps(crate::recorder::RecordingFps::Fps15));
                        } else if event.id == fps_30_id {
                            fps_menu_dirty.store(true, Ordering::Relaxed);
                            let _ =
                                tx.send(TrayAction::SetFps(crate::recorder::RecordingFps::Fps30));
                        } else if event.id == fps_60_id {
                            fps_menu_dirty.store(true, Ordering::Relaxed);
                            let _ =
                                tx.send(TrayAction::SetFps(crate::recorder::RecordingFps::Fps60));
                        } else if event.id == dim_outside_id {
                            let _ = tx.send(TrayAction::ToggleDimOutside);
                        } else if event.id == ask_save_video_id {
                            let _ = tx.send(TrayAction::ToggleAskSaveVideo);
                        } else if auto_update_id.as_ref() == Some(&event.id) {
                            let _ = tx.send(TrayAction::ToggleAutoUpdate);
                        } else if wayland_help_id.as_ref() == Some(&event.id) {
                            let _ = tx.send(TrayAction::WaylandHelp);
                        } else if update_id.as_ref() == Some(&event.id) {
                            let _ = tx.send(TrayAction::CheckUpdates);
                        } else if event.id == quit_id {
                            let _ = tx.send(TrayAction::Quit);
                        }
                    }));
                }));

                let tooltip = if is_wayland { "Frem" } else { "Frem (PrtScn)" };
                let mut builder = TrayIconBuilder::new()
                    .with_menu(Box::new(tray_menu))
                    .with_tooltip(tooltip);
                if let Some(icon) = generate_tray_icon() {
                    builder = builder.with_icon(icon);
                }

                match builder.build() {
                    Ok(_tray_icon) => {
                        gtk::main();
                    }
                    Err(e) => {
                        eprintln!(
                            "Frem: Tray icon unavailable ({}); continuing without tray.",
                            e
                        );
                    }
                }
            });
    }

    pub fn init_daemon() -> DaemonState {
        let user_cfg = crate::config::load_user_config();
        set_recording_fps(crate::recorder::RecordingFps::from_u32(
            user_cfg.recording_fps,
        ));
        set_ask_save_video_dialog(user_cfg.ask_save_video_dialog);
        set_dim_outside_while_recording(user_cfg.dim_outside_while_recording);

        let session = linux_desktop::detect_session();
        let hotkey_manager = if session == LinuxSession::X11 {
            match GlobalHotKeyManager::new() {
                Ok(manager) => {
                    let prtscn = HotKey::new(None, Code::PrintScreen);
                    let ctrl_alt_s =
                        HotKey::new(Some(Modifiers::CONTROL | Modifiers::ALT), Code::KeyS);
                    let ctrl_alt_r =
                        HotKey::new(Some(Modifiers::CONTROL | Modifiers::ALT), Code::KeyR);
                    let ctrl_alt_p =
                        HotKey::new(Some(Modifiers::CONTROL | Modifiers::ALT), Code::KeyP);
                    let shift_prtscn = HotKey::new(Some(Modifiers::SHIFT), Code::PrintScreen);
                    let full_id = shift_prtscn.id();
                    let record_id = ctrl_alt_r.id();
                    let pause_id = ctrl_alt_p.id();

                    if let Err(e) = manager.register(prtscn) {
                        eprintln!("Frem: Failed to register PrintScreen hotkey: {}", e);
                    }
                    if let Err(e) = manager.register(ctrl_alt_s) {
                        eprintln!("Frem: Failed to register Ctrl+Alt+S hotkey: {}", e);
                    }
                    if let Err(e) = manager.register(ctrl_alt_r) {
                        eprintln!("Frem: Failed to register Ctrl+Alt+R hotkey: {}", e);
                    }
                    if let Err(e) = manager.register(ctrl_alt_p) {
                        eprintln!("Frem: Failed to register Ctrl+Alt+P hotkey: {}", e);
                    }
                    if let Err(e) = manager.register(shift_prtscn) {
                        eprintln!("Frem: Failed to register Shift+PrintScreen hotkey: {}", e);
                    }

                    GlobalHotKeyEvent::set_event_handler(Some(move |event: GlobalHotKeyEvent| {
                        let _ = std::panic::catch_unwind(|| {
                            if event.state == HotKeyState::Pressed {
                                if event.id == full_id {
                                    trigger_full_capture();
                                } else if event.id == record_id {
                                    trigger_record_full();
                                } else if event.id == pause_id {
                                    trigger_record_pause();
                                } else {
                                    trigger_capture();
                                }
                            }
                        });
                    }));
                    Some(manager)
                }
                Err(e) => {
                    eprintln!(
                        "Frem: X11 global hotkeys unavailable ({}); use CLI or tray.",
                        e
                    );
                    None
                }
            }
        } else {
            if session == LinuxSession::Wayland {
                #[cfg(feature = "portal-shortcuts")]
                linux_desktop::try_register_portal_shortcuts();
                linux_desktop::maybe_show_wayland_help_once();
            }
            None
        };

        spawn_linux_tray_thread(user_cfg.auto_update_check);

        DaemonState {
            _hotkey_manager: hotkey_manager,
        }
    }
}

#[cfg(target_os = "linux")]
pub use linux_impl::*;

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
mod non_windows_impl {
    pub struct DaemonState;

    pub fn init_daemon() -> DaemonState {
        DaemonState
    }
}

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
pub use non_windows_impl::*;

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::sync::mpsc;

    fn unique_test_endpoint(tag: &str) -> IpcEndpoint {
        let pid = std::process::id();
        #[cfg(target_os = "windows")]
        {
            IpcEndpoint {
                raw: format!(r"\\.\pipe\frem-test-{}-{}", tag, pid),
                unix_path: None,
                verify_tmp_owner: false,
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            let path = std::env::temp_dir().join(format!("frem_test_{}_{}.sock", tag, pid));
            IpcEndpoint {
                raw: path.to_string_lossy().into_owned(),
                unix_path: Some(path),
                verify_tmp_owner: true,
            }
        }
    }

    #[test]
    fn test_parse_ipc_command_valid_and_invalid() {
        assert_eq!(
            parse_ipc_command("CAPTURE_AREA\n"),
            Ok(IpcCommand::CaptureArea)
        );
        assert_eq!(
            parse_ipc_command("CAPTURE_FULL\r\n"),
            Ok(IpcCommand::CaptureFull)
        );
        assert_eq!(parse_ipc_command("QUIT"), Ok(IpcCommand::Quit));
        assert_eq!(parse_ipc_command("PING\n"), Ok(IpcCommand::Ping));
        assert_eq!(
            parse_ipc_command("RECORD_PAUSE\n"),
            Ok(IpcCommand::RecordPause)
        );
        assert_eq!(
            parse_ipc_command("RECORD_STOP\n"),
            Ok(IpcCommand::RecordStop)
        );
        assert_eq!(
            parse_ipc_command("RECORD_CANCEL\n"),
            Ok(IpcCommand::RecordCancel)
        );

        assert!(parse_ipc_command("").is_err());
        assert!(parse_ipc_command("SNAP").is_err());
        assert!(parse_ipc_command("UNKNOWN_CMD\n").is_err());
        let too_long = "A".repeat(65);
        assert!(parse_ipc_command(&too_long).is_err());
    }

    #[test]
    fn test_commands_before_ready_are_deferred_then_released_in_order() {
        let mut deferred = DeferredCommands::new();
        assert!(!deferred.accept(IpcCommand::CaptureArea));
        // Client retries must not queue the same capture twice.
        assert!(!deferred.accept(IpcCommand::CaptureArea));
        assert!(!deferred.accept(IpcCommand::Quit));
        assert_eq!(
            deferred.release(),
            vec![IpcCommand::CaptureArea, IpcCommand::Quit]
        );
        assert!(deferred.accept(IpcCommand::CaptureFull));
        assert!(deferred.release().is_empty());
    }

    #[test]
    fn test_silent_client_does_not_block_other_commands() {
        let endpoint = unique_test_endpoint("silent");
        let _listener = bind_ipc_listener_at(&endpoint, |_| {}).expect("bind");
        let silent = LocalSocketStream::connect(endpoint.to_socket_name().expect("name"))
            .expect("silent client connects");

        let (tx, rx) = std::sync::mpsc::channel();
        let ep = endpoint.clone();
        std::thread::spawn(move || {
            let _ = tx.send(send_ipc_command_at(&ep, IpcCommand::Ping).ok());
        });
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(8)),
            Ok(Some("OK PONG".to_string()))
        );
        drop(silent);
    }

    #[test]
    fn test_trigger_debounce() {
        let mut last = None;
        let t0 = Instant::now();
        assert!(should_accept_trigger_at(&mut last, t0, TRIGGER_DEBOUNCE));
        assert!(!should_accept_trigger_at(
            &mut last,
            t0 + Duration::from_millis(100),
            TRIGGER_DEBOUNCE
        ));
        assert!(should_accept_trigger_at(
            &mut last,
            t0 + Duration::from_millis(350),
            TRIGGER_DEBOUNCE
        ));
    }

    #[test]
    fn test_ipc_two_instances_and_bad_input() {
        let ep = unique_test_endpoint("two_inst");
        if let Some(p) = &ep.unix_path {
            let _ = std::fs::remove_file(p);
        }

        let (tx, rx) = mpsc::channel();
        let _handle = bind_ipc_listener_at(&ep, move |cmd| {
            let _ = tx.send(cmd);
        })
        .expect("bind test listener");

        assert_eq!(
            send_ipc_command_at(&ep, IpcCommand::Ping).expect("ping"),
            "OK PONG"
        );
        assert_eq!(
            send_ipc_command_at(&ep, IpcCommand::CaptureArea).expect("capture area"),
            "OK"
        );
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(1)).expect("recv area"),
            IpcCommand::CaptureArea
        );
        assert_eq!(
            send_ipc_command_at(&ep, IpcCommand::CaptureFull).expect("capture full"),
            "OK"
        );
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(1)).expect("recv full"),
            IpcCommand::CaptureFull
        );

        // Raw bad input must be rejected with ERR
        let name = ep.to_socket_name().expect("name");
        let mut stream = LocalSocketStream::connect(name).expect("connect raw");
        stream.write_all(b"BAD_COMMAND\n").expect("write bad");
        stream.flush().expect("flush");
        let mut resp = String::new();
        BufReader::new(stream)
            .read_line(&mut resp)
            .expect("read resp");
        assert_eq!(resp.trim(), "ERR");

        if let Some(p) = &ep.unix_path {
            let _ = std::fs::remove_file(p);
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_ipc_stale_socket_rebind() {
        let ep = unique_test_endpoint("stale");
        let path = ep.unix_path.as_ref().expect("unix path");
        let _ = std::fs::remove_file(path);

        // Create a stale socket file (ordinary dead file or unbound listener)
        std::fs::write(path, b"").expect("create stale file");
        assert!(path.exists());

        let _handle = bind_ipc_listener_at(&ep, |_| {}).expect("should remove stale and rebind");
        assert_eq!(
            send_ipc_command_at(&ep, IpcCommand::Ping).expect("ping after rebind"),
            "OK PONG"
        );

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn test_tray_icon_sizes_and_theme_variants() {
        for size in [16u32, 20, 24, 32] {
            let dark = generate_tray_icon_rgba(size, false);
            let light = generate_tray_icon_rgba(size, true);
            assert_eq!(dark.len(), (size * size * 4) as usize);
            assert_eq!(light.len(), (size * size * 4) as usize);
            assert_ne!(dark, light);
            assert!(dark.iter().any(|&b| b != 0));
            assert!(light.iter().any(|&b| b != 0));
        }
    }

    #[test]
    fn test_autostart_command_and_hotkey_tooltip() {
        assert_eq!(
            format_autostart_command(Path::new(r"C:\Program Files\Frem\frem.exe")),
            "\"C:\\Program Files\\Frem\\frem.exe\" --daemon"
        );
        assert_eq!(tray_tooltip_for_hotkeys(true, true), "Frem (PrtScn)");
        assert_eq!(tray_tooltip_for_hotkeys(false, true), "Frem (Ctrl+Alt+S)");
        assert_eq!(tray_tooltip_for_hotkeys(false, false), "Frem (Tray)");
    }

    #[cfg(unix)]
    #[test]
    fn test_ipc_bind_failure_does_not_claim_primary_instance() {
        let dir = std::env::temp_dir().join(format!("frem_bad_sock_dir_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let bad_ep = IpcEndpoint {
            raw: dir.to_string_lossy().into_owned(),
            unix_path: Some(dir.clone()),
            verify_tmp_owner: false,
        };
        let res = check_or_signal_existing_instance_at(&bad_ep, IpcCommand::Ping);
        assert!(
            matches!(res, DaemonInitResult::BindFailed(_)),
            "expected BindFailed instead of socketless zombie PrimaryInstance, got {:?}",
            res
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
