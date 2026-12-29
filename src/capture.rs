use image::RgbaImage;
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};
use std::error::Error;
use std::fmt;

/// Safe conservative GPU texture dimension floor across VMs, RDP, and older GPUs.
pub const MAX_SAFE_TEXTURE_DIM: u32 = 4096;

/// Typed screen capture errors so callers can cleanly distinguish intentional user
/// cancellation, recoverable transient races, permission blocks, and backend failures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureError {
    /// User explicitly canceled a system capture or permission dialog.
    /// Callers must NOT retry and must NOT display an error dialog.
    Canceled,
    /// OS or desktop portal denied screen capture permission.
    PermissionDenied(String),
    /// Frame was blocked by DRM/protected content, UAC secure desktop, or XWayland isolation.
    ProtectedOrBlackFrame(String),
    /// Recoverable transient failure (hotkey grab race, display mode switch, DXGI access lost, D-Bus busy).
    Transient(String),
    /// The desktop portal did not answer in time. Not retried: the next attempt would hang too.
    TimedOut(String),
    /// No supported backend or monitor was available on this system.
    BackendUnavailable(String),
}

impl CaptureError {
    /// Returns `true` if the user explicitly canceled capture.
    pub fn is_canceled(&self) -> bool {
        matches!(self, Self::Canceled)
    }

    /// Returns `true` only for transient failures where an automatic retry with backoff helps.
    pub fn is_retryable(&self) -> bool {
        matches!(self, Self::Transient(_))
    }

    /// Formats a clear, actionable user-facing error message.
    pub fn user_message(&self) -> String {
        match self {
            Self::Canceled => "Screen capture was canceled.".to_string(),
            Self::TimedOut(detail) => format!(
                "The desktop did not answer the screen capture request.\n{}\n\nTip: Try again, or restart `xdg-desktop-portal` if this keeps happening.",
                detail
            ),
            Self::PermissionDenied(detail) => {
                #[cfg(target_os = "linux")]
                {
                    format!(
                        "Screen capture permission was denied.\n{}\n\nTip: On GNOME/KDE Wayland, allow Frem in your desktop screenshot / screen-sharing settings (or reset portal permissions with `flatpak permission-reset` / system settings).",
                        detail
                    )
                }
                #[cfg(target_os = "windows")]
                {
                    format!(
                        "Screen capture permission was denied.\n{}\n\nTip: Check Windows privacy/security settings or avoid capturing elevated/UAC windows from a non-elevated session.",
                        detail
                    )
                }
                #[cfg(not(any(target_os = "linux", target_os = "windows")))]
                {
                    format!("Screen capture permission was denied.\n{}", detail)
                }
            }
            Self::ProtectedOrBlackFrame(detail) => {
                #[cfg(target_os = "windows")]
                {
                    format!(
                        "Captured frame is completely black (possible DRM/protected content, UAC secure desktop, or exclusive fullscreen restriction).\n{}",
                        detail
                    )
                }
                #[cfg(target_os = "linux")]
                {
                    format!(
                        "Captured frame is completely black (possible XWayland isolation or DRM/protected content).\n{}",
                        detail
                    )
                }
                #[cfg(not(any(target_os = "linux", target_os = "windows")))]
                {
                    format!("Captured frame is completely black.\n{}", detail)
                }
            }
            Self::Transient(detail) => {
                format!(
                    "Screen capture failed due to a temporary display or portal state.\n{}\n\nPlease try again.",
                    detail
                )
            }
            Self::BackendUnavailable(detail) => {
                format!("No working screen capture backend succeeded.\n{}", detail)
            }
        }
    }
}

impl fmt::Display for CaptureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Canceled => write!(f, "Capture canceled by user"),
            Self::PermissionDenied(msg) => write!(f, "Permission denied: {}", msg),
            Self::ProtectedOrBlackFrame(msg) => write!(f, "Protected or black frame: {}", msg),
            Self::Transient(msg) => write!(f, "Transient capture error: {}", msg),
            Self::TimedOut(msg) => write!(f, "Capture timed out: {}", msg),
            Self::BackendUnavailable(msg) => write!(f, "Capture backend unavailable: {}", msg),
        }
    }
}

impl Error for CaptureError {}

#[allow(dead_code)]
pub struct CapturedFrame {
    pub raw_image: RgbaImage,
    pub slint_image: Option<Image>,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// Abstract screen capturing service for SOLID Dependency Inversion & testability.
pub trait ScreenCapturer {
    fn capture(&self) -> Result<CapturedFrame, Box<dyn Error>>;
}

pub struct HardwareScreenCapturer;

impl ScreenCapturer for HardwareScreenCapturer {
    fn capture(&self) -> Result<CapturedFrame, Box<dyn Error>> {
        capture_screen().map_err(|e| Box::new(e) as Box<dyn Error>)
    }
}

/// Queries the physical desktop coordinates (x, y) of the mouse cursor.
/// Returns None if querying the cursor fails (e.g. running in headless CI or Wayland restricted sandbox).
pub fn get_cursor_pos() -> Option<(i32, i32)> {
    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::Foundation::POINT;
        use windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos;
        let mut pt = POINT { x: 0, y: 0 };
        if unsafe { GetCursorPos(&mut pt) } != 0 {
            Some((pt.x, pt.y))
        } else {
            None
        }
    }

    #[cfg(target_os = "linux")]
    {
        let (conn, screen_num) = xcb::Connection::connect(None).ok()?;
        let setup = conn.get_setup();
        let screen = setup.roots().nth(screen_num as usize)?;
        let cookie = conn.send_request(&xcb::x::QueryPointer {
            window: screen.root(),
        });
        let reply = conn.wait_for_reply(cookie).ok()?;
        Some((reply.root_x() as i32, reply.root_y() as i32))
    }

    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        None
    }
}

/// Monitor bounds in physical X11 root-window pixels, as reported by RandR.
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct X11Monitor {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub is_primary: bool,
    pub output_ids: Vec<u32>,
}

/// Picks the monitor under the cursor, then the primary one, then the first one.
#[cfg(any(target_os = "linux", test))]
fn pick_x11_monitor(monitors: &[X11Monitor], cursor: Option<(i32, i32)>) -> Option<&X11Monitor> {
    cursor
        .and_then(|(cx, cy)| {
            monitors.iter().find(|m| {
                cx >= m.x
                    && cy >= m.y
                    && cx < m.x.saturating_add(m.width as i32)
                    && cy < m.y.saturating_add(m.height as i32)
            })
        })
        .or_else(|| monitors.iter().find(|m| m.is_primary))
        .or_else(|| monitors.first())
}

/// Returns the active monitor on an X11 session in physical pixels.
///
/// `xcap::Monitor` divides its geometry by the `Xft.dpi` scale factor, whereas the cursor
/// position, window placement and region capture all use physical root coordinates. Mixing
/// the two records only part of the screen on HiDPI desktops, so RandR is queried directly.
#[cfg(target_os = "linux")]
pub(crate) fn active_x11_monitor() -> Option<X11Monitor> {
    let (conn, screen_num) = xcb::Connection::connect(None).ok()?;
    let root = conn.get_setup().roots().nth(screen_num as usize)?.root();
    pick_x11_monitor(&x11_monitors(&conn, root), get_cursor_pos()).cloned()
}

/// Lists the connected monitors of an X11 (or XWayland) root window in root pixels.
#[cfg(target_os = "linux")]
pub(crate) fn x11_monitors(conn: &xcb::Connection, root: xcb::x::Window) -> Vec<X11Monitor> {
    use xcb::{randr, Xid};

    let cookie = conn.send_request(&randr::GetMonitors {
        window: root,
        get_active: true,
    });
    let Ok(reply) = conn.wait_for_reply(cookie) else {
        return Vec::new();
    };
    reply
        .monitors()
        .filter(|m| m.width() > 0 && m.height() > 0)
        .map(|m| X11Monitor {
            x: i32::from(m.x()),
            y: i32::from(m.y()),
            width: u32::from(m.width()),
            height: u32::from(m.height()),
            is_primary: m.primary(),
            output_ids: m.outputs().iter().map(|o| o.resource_id()).collect(),
        })
        .collect()
}

/// `Send`-safe raw capture result (without UI-thread `slint::Image`) for background-thread capture.
pub struct RawCapturedFrame {
    pub raw_image: RgbaImage,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// Safely crops `img` to `(rel_x, rel_y, width, height)` clamped within the image bounds.
/// Returns `None` if the requested rectangle does not overlap `img` or is empty.
pub fn crop_image_clamped(
    img: &RgbaImage,
    rel_x: i32,
    rel_y: i32,
    width: u32,
    height: u32,
) -> Option<RgbaImage> {
    let (img_w, img_h) = img.dimensions();
    if img_w == 0 || img_h == 0 || width == 0 || height == 0 {
        return None;
    }
    let x0 = rel_x.max(0) as u32;
    let y0 = rel_y.max(0) as u32;
    if x0 >= img_w || y0 >= img_h {
        return None;
    }
    let x1 = (rel_x.saturating_add(width as i32)).clamp(0, img_w as i32) as u32;
    let y1 = (rel_y.saturating_add(height as i32)).clamp(0, img_h as i32) as u32;
    let crop_w = x1.saturating_sub(x0);
    let crop_h = y1.saturating_sub(y0);
    if crop_w == 0 || crop_h == 0 {
        return None;
    }
    if x0 == 0 && y0 == 0 && crop_w == img_w && crop_h == img_h {
        return Some(img.clone());
    }
    Some(image::imageops::crop_imm(img, x0, y0, crop_w, crop_h).to_image())
}

/// Captures the monitor under the cursor (falling back to primary or first available monitor)
/// as a `Send`-safe raw RGBA buffer + monitor bounds, without creating any UI-thread `slint::Image`.
///
/// Platform backends:
/// - **Linux Wayland:** Native 3-tier hybrid (`wlr-screencopy` -> `ashpd` Screenshot portal -> `ScreenCast` + PipeWire).
/// - **Linux X11:** `xcap` / XCB capture with typed error mapping.
/// - **Windows:** Native 2-tier hybrid (Hardened Win32 GDI `SRCCOPY|CAPTUREBLT` -> DXGI Desktop Duplication fallback).
pub fn capture_raw_screen() -> Result<RawCapturedFrame, CaptureError> {
    #[cfg(target_os = "linux")]
    {
        if crate::linux_desktop::is_wayland_session() {
            crate::wayland_capture::capture_wayland_screen()
        } else {
            capture_xcap_screen()
        }
    }

    #[cfg(target_os = "windows")]
    {
        crate::windows_capture::capture_windows_still_screen()
    }

    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        capture_xcap_screen()
    }
}

/// X11 / generic monitor capture via `xcap`.
#[cfg(not(target_os = "windows"))]
fn capture_xcap_screen() -> Result<RawCapturedFrame, CaptureError> {
    use xcap::Monitor;

    let monitors = Monitor::all().map_err(|e| {
        CaptureError::BackendUnavailable(format!("Monitor enumeration failed: {}", e))
    })?;
    if monitors.is_empty() {
        return Err(CaptureError::BackendUnavailable(
            "No monitor detected on system for screen capture.".to_string(),
        ));
    }

    // Select the monitor in physical pixels and look up its xcap handle by RandR output id.
    #[cfg(target_os = "linux")]
    let physical = active_x11_monitor().and_then(|p| {
        let handle = monitors.iter().find(|m| p.output_ids.contains(&m.id()))?;
        Some((handle.clone(), p.x, p.y))
    });
    #[cfg(not(target_os = "linux"))]
    let physical: Option<(Monitor, i32, i32)> = None;

    // Try monitor under the cursor first; fallback to primary monitor; then first available
    let cursor_pos = get_cursor_pos();
    let monitor = physical
        .as_ref()
        .map(|(handle, _, _)| handle.clone())
        .or_else(|| cursor_pos.and_then(|(cx, cy)| Monitor::from_point(cx, cy).ok()))
        .or_else(|| monitors.iter().find(|m| m.is_primary()).cloned())
        .or_else(|| monitors.first().cloned())
        .ok_or_else(|| {
            CaptureError::BackendUnavailable("Failed to select active monitor.".to_string())
        })?;

    let (x, y) = physical
        .map(|(_, px, py)| (px, py))
        .unwrap_or_else(|| (monitor.x(), monitor.y()));
    let raw_image = monitor
        .capture_image()
        .map_err(|e| CaptureError::Transient(format!("X11 monitor capture failed: {}", e)))?;

    if is_all_black_frame(&raw_image) {
        return Err(CaptureError::ProtectedOrBlackFrame(
            "X11 capture returned a completely black frame (possible XWayland isolation or DRM content)."
                .to_string(),
        ));
    }

    let (width, height) = raw_image.dimensions();
    Ok(RawCapturedFrame {
        raw_image,
        x,
        y,
        width,
        height,
    })
}

/// Converts a raw captured frame into a UI-ready [`CapturedFrame`] on the Slint UI thread.
pub fn frame_from_raw(raw: RawCapturedFrame) -> CapturedFrame {
    let slint_image = if raw.width <= MAX_SAFE_TEXTURE_DIM && raw.height <= MAX_SAFE_TEXTURE_DIM {
        Some(rgba_to_slint_image(&raw.raw_image))
    } else {
        None
    };
    CapturedFrame {
        raw_image: raw.raw_image,
        slint_image,
        x: raw.x,
        y: raw.y,
        width: raw.width,
        height: raw.height,
    }
}

/// Captures the monitor under the cursor (falling back to primary or first available monitor).
/// Handles negative monitor origins (monitors positioned left of or above primary).
pub fn capture_screen() -> Result<CapturedFrame, CaptureError> {
    Ok(frame_from_raw(capture_raw_screen()?))
}

/// Detects an all-black frame (every pixel has R=0, G=0, B=0), which commonly
/// indicates XWayland capture failure, GDI exclusive-fullscreen failure, or DRM/protected content.
pub fn is_all_black_frame(img: &RgbaImage) -> bool {
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return false;
    }
    img.pixels().all(|p| p[0] == 0 && p[1] == 0 && p[2] == 0)
}

/// Converts an in-memory image::RgbaImage directly into slint::Image without disk I/O.
/// Uses fast SIMD memcpy via make_mut_bytes().
pub fn rgba_to_slint_image(rgba: &RgbaImage) -> Image {
    let (width, height) = rgba.dimensions();
    let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(width, height);
    buffer.make_mut_bytes().copy_from_slice(rgba.as_raw());
    Image::from_rgba8(buffer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    #[test]
    fn test_pick_x11_monitor_uses_physical_coordinates() {
        // Two 4K monitors on a 2x (Xft.dpi = 192) desktop, second one primary.
        let mon = |x: i32, is_primary: bool, id: u32| X11Monitor {
            x,
            y: 0,
            width: 3840,
            height: 2160,
            is_primary,
            output_ids: vec![id],
        };
        let monitors = [mon(0, false, 1), mon(3840, true, 2)];
        let id = |cursor| pick_x11_monitor(&monitors, cursor).map(|m| m.output_ids[0]);

        // (3000, 1500) is on the first monitor; divided-by-scale bounds would miss it.
        assert_eq!(id(Some((3000, 1500))), Some(1));
        assert_eq!(id(Some((3840, 0))), Some(2));
        // Unknown cursor or a cursor in a dead zone falls back to the primary monitor.
        assert_eq!(id(None), Some(2));
        assert_eq!(id(Some((100, 5000))), Some(2));
        assert_eq!(pick_x11_monitor(&[], Some((0, 0))), None);
    }

    #[test]
    fn test_is_all_black_frame() {
        let empty = RgbaImage::new(0, 0);
        assert!(!is_all_black_frame(&empty));

        let black = RgbaImage::from_pixel(4, 4, Rgba([0, 0, 0, 255]));
        assert!(is_all_black_frame(&black));

        let mut almost_black = RgbaImage::from_pixel(4, 4, Rgba([0, 0, 0, 255]));
        almost_black.put_pixel(3, 2, Rgba([0, 1, 0, 255]));
        assert!(!is_all_black_frame(&almost_black));
    }

    #[test]
    fn test_capture_error_classification() {
        assert!(CaptureError::Canceled.is_canceled());
        assert!(!CaptureError::Canceled.is_retryable());

        let transient = CaptureError::Transient("busy".into());
        assert!(!transient.is_canceled());
        assert!(transient.is_retryable());

        let timed_out = CaptureError::TimedOut("portal".into());
        assert!(!timed_out.is_retryable());
        assert!(timed_out.user_message().contains("portal"));

        let denied = CaptureError::PermissionDenied("denied".into());
        assert!(!denied.is_canceled());
        assert!(!denied.is_retryable());

        let black = CaptureError::ProtectedOrBlackFrame("drm".into());
        assert!(!black.is_retryable());

        let unavail = CaptureError::BackendUnavailable("none".into());
        assert!(!unavail.is_retryable());
    }

    #[test]
    fn test_crop_image_clamped() {
        let mut img = RgbaImage::from_pixel(100, 80, Rgba([10, 20, 30, 255]));
        img.put_pixel(50, 40, Rgba([200, 100, 50, 255]));

        // Normal sub-region
        let cropped = crop_image_clamped(&img, 40, 30, 30, 20).expect("valid crop");
        assert_eq!(cropped.dimensions(), (30, 20));
        assert_eq!(*cropped.get_pixel(10, 10), Rgba([200, 100, 50, 255]));

        // Out-of-bounds clamping (e.g. fractional scaling rounding overflow)
        let clamped = crop_image_clamped(&img, 80, 60, 50, 50).expect("clamped crop");
        assert_eq!(clamped.dimensions(), (20, 20));

        // Negative origin clamping
        let neg = crop_image_clamped(&img, -10, -5, 30, 20).expect("neg clamped crop");
        assert_eq!(neg.dimensions(), (20, 15));

        // Completely out of bounds returns None
        assert!(crop_image_clamped(&img, 200, 0, 20, 20).is_none());
        assert!(crop_image_clamped(&img, 0, 0, 0, 20).is_none());
    }
}
