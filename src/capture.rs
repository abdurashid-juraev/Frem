use image::RgbaImage;
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};
use std::error::Error;
use xcap::Monitor;

/// Safe conservative GPU texture dimension floor across VMs, RDP, and older GPUs.
pub const MAX_SAFE_TEXTURE_DIM: u32 = 4096;

#[allow(dead_code)]
pub struct CapturedFrame {
    pub raw_image: RgbaImage,
    pub slint_image: Option<Image>,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// Abstract screen capturing service for SOLID Dependency Inversion & testability
pub trait ScreenCapturer {
    fn capture(&self) -> Result<CapturedFrame, Box<dyn Error>>;
}

pub struct HardwareScreenCapturer;

impl ScreenCapturer for HardwareScreenCapturer {
    fn capture(&self) -> Result<CapturedFrame, Box<dyn Error>> {
        capture_screen()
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

/// `Send`-safe raw capture result (without UI-thread `slint::Image`) for background-thread capture.
pub struct RawCapturedFrame {
    pub raw_image: RgbaImage,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// Captures the monitor under the cursor (falling back to primary or first available monitor)
/// as a `Send`-safe raw RGBA buffer + monitor bounds, without creating any UI-thread `slint::Image`.
pub fn capture_raw_screen() -> Result<RawCapturedFrame, Box<dyn Error>> {
    let monitors = Monitor::all()?;
    if monitors.is_empty() {
        return Err("No monitor detected on system for screen capture".into());
    }

    // Try monitor under the cursor first; fallback to primary monitor; then first available
    let cursor_pos = get_cursor_pos();
    let monitor = cursor_pos
        .and_then(|(cx, cy)| Monitor::from_point(cx, cy).ok())
        .or_else(|| monitors.iter().find(|m| m.is_primary()).cloned())
        .or_else(|| monitors.first().cloned())
        .ok_or("Failed to select active monitor")?;

    let x = monitor.x();
    let y = monitor.y();
    let raw_image = monitor.capture_image()?;
    if is_all_black_frame(&raw_image) {
        #[cfg(target_os = "windows")]
        let msg = "Captured frame is completely black (possible DRM/protected content, UAC secure desktop, or exclusive fullscreen window).";
        #[cfg(not(target_os = "windows"))]
        let msg = "Captured frame is completely black (possible Xwayland or protected/DRM content restriction). On Wayland, run LocalShot natively without Xwayland and grant screen-sharing permission.";
        return Err(msg.into());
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
pub fn capture_screen() -> Result<CapturedFrame, Box<dyn Error>> {
    Ok(frame_from_raw(capture_raw_screen()?))
}

/// Detects an all-black frame (every pixel has R=0, G=0, B=0), which commonly
/// indicates Xwayland capture failure or DRM/protected content on Wayland.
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
    fn test_is_all_black_frame() {
        let empty = RgbaImage::new(0, 0);
        assert!(!is_all_black_frame(&empty));

        let black = RgbaImage::from_pixel(4, 4, Rgba([0, 0, 0, 255]));
        assert!(is_all_black_frame(&black));

        let mut almost_black = RgbaImage::from_pixel(4, 4, Rgba([0, 0, 0, 255]));
        almost_black.put_pixel(3, 2, Rgba([0, 1, 0, 255]));
        assert!(!is_all_black_frame(&almost_black));
    }
}
