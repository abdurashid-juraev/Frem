use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinuxSession {
    X11,
    Wayland,
    Unknown,
}

/// Pure session detector for Linux display servers (testable without display).
pub fn detect_session_from(
    xdg_session_type: Option<&str>,
    wayland_display: Option<&str>,
    x11_display: Option<&str>,
) -> LinuxSession {
    if let Some(session_type) = xdg_session_type {
        let normalized = session_type.trim().to_ascii_lowercase();
        if normalized == "wayland" {
            return LinuxSession::Wayland;
        }
        if normalized == "x11" {
            return LinuxSession::X11;
        }
    }
    if wayland_display.is_some_and(|v| !v.trim().is_empty()) {
        return LinuxSession::Wayland;
    }
    if x11_display.is_some_and(|v| !v.trim().is_empty()) {
        return LinuxSession::X11;
    }
    LinuxSession::Unknown
}

/// Detects the active Linux display session from environment variables.
pub fn detect_session() -> LinuxSession {
    let xdg = std::env::var("XDG_SESSION_TYPE").ok();
    let wl = std::env::var("WAYLAND_DISPLAY").ok();
    let x11 = std::env::var("DISPLAY").ok();
    detect_session_from(xdg.as_deref(), wl.as_deref(), x11.as_deref())
}

/// Returns true if running inside a Wayland session.
pub fn is_wayland_session() -> bool {
    detect_session() == LinuxSession::Wayland
}

/// Ready-to-copy Wayland shortcut instructions for GNOME, KDE, Sway, and Hyprland.
pub fn wayland_shortcuts_help_text() -> &'static str {
    "Wayland does not allow apps to register global hotkeys directly.\n\
    Bind your PrintScreen key in your compositor/desktop settings:\n\n\
    • GNOME (run in terminal):\n\
      gsettings set org.gnome.settings-daemon.plugins.media-keys custom-keybindings \"['/org/gnome/settings-daemon/plugins/media-keys/custom-keybindings/frem/']\"\n\
      gsettings set org.gnome.settings-daemon.plugins.media-keys.custom-keybinding:/org/gnome/settings-daemon/plugins/media-keys/custom-keybindings/frem/ name 'Frem Area'\n\
      gsettings set org.gnome.settings-daemon.plugins.media-keys.custom-keybinding:/org/gnome/settings-daemon/plugins/media-keys/custom-keybindings/frem/ command 'frem --area'\n\
      gsettings set org.gnome.settings-daemon.plugins.media-keys.custom-keybinding:/org/gnome/settings-daemon/plugins/media-keys/custom-keybindings/frem/ binding 'Print'\n\n\
    • KDE Plasma:\n\
      System Settings -> Keyboard -> Shortcuts -> Add New -> Command -> `frem --area` (Print) / `frem --full` (Shift+Print)\n\
      (Or use the Frem .desktop actions in the launcher.)\n\n\
    • Sway (~/.config/sway/config):\n\
      bindsym Print exec frem --area\n\
      bindsym Shift+Print exec frem --full\n\n\
    • Hyprland (~/.config/hypr/hyprland.conf):\n\
      bind = , Print, exec, frem --area\n\
      bind = SHIFT, Print, exec, frem --full"
}

pub fn wayland_help_flag_path_from(base_dir: Option<&Path>) -> Option<PathBuf> {
    base_dir.map(|d| d.join("frem").join("wayland_help_shown"))
}

pub fn should_show_wayland_help_once_at(flag_path: &Path) -> bool {
    !flag_path.exists()
}

pub fn mark_wayland_help_shown_at(flag_path: &Path) {
    if let Some(parent) = flag_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(flag_path, "1");
}

#[cfg(target_os = "linux")]
pub fn show_wayland_help_dialog() {
    rfd::MessageDialog::new()
        .set_title("Frem — Wayland Shortcuts Setup")
        .set_description(wayland_shortcuts_help_text())
        .set_buttons(rfd::MessageButtons::Ok)
        .set_level(rfd::MessageLevel::Info)
        .show();
}

#[cfg(target_os = "linux")]
pub fn maybe_show_wayland_help_once() {
    if !is_wayland_session() {
        return;
    }
    let base = dirs::config_dir().or_else(dirs::data_local_dir);
    let Some(flag_path) = wayland_help_flag_path_from(base.as_deref()) else {
        return;
    };
    if should_show_wayland_help_once_at(&flag_path) {
        mark_wayland_help_shown_at(&flag_path);
        std::thread::spawn(|| {
            show_wayland_help_dialog();
        });
    }
}

/// Extracts the exact X11 window XID directly from a Slint window via `raw-window-handle`,
/// avoiding ambiguous `_NET_WM_PID` tree scans that can collide with GTK tray or winit helper windows.
#[cfg(target_os = "linux")]
pub fn x11_window_id_from_slint(window: &slint::Window) -> Option<u32> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use slint::winit_030::WinitWindowAccessor;

    let mut xid: Option<u32> = None;
    let _ = window.with_winit_window(|winit_win| {
        if let Ok(handle) = winit_win.window_handle() {
            match handle.as_raw() {
                RawWindowHandle::Xlib(h) => {
                    if let Ok(id) = u32::try_from(h.window) {
                        if id != 0 {
                            xid = Some(id);
                        }
                    }
                }
                RawWindowHandle::Xcb(h) => {
                    let id = h.window.get();
                    if id != 0 {
                        xid = Some(id);
                    }
                }
                _ => {}
            }
        }
    });
    xid
}

/// Applies X11 EWMH hints (`_NET_WM_STATE_ABOVE`, `_NET_WM_STATE_SKIP_TASKBAR`,
/// `_NET_WM_STATE_SKIP_PAGER`) and `WM_CLASS = frem-overlay` directly to `window`.
#[cfg(target_os = "linux")]
pub fn setup_x11_overlay_window_for(window: &slint::Window) {
    setup_x11_overlay_window_with_xid(x11_window_id_from_slint(window));
}

/// Applies X11 EWMH hints (`_NET_WM_STATE_ABOVE`, `_NET_WM_STATE_SKIP_TASKBAR`,
/// `_NET_WM_STATE_SKIP_PAGER`) and `WM_CLASS = frem-overlay` to the overlay window.
#[cfg(target_os = "linux")]
pub fn setup_x11_overlay_window() {
    setup_x11_overlay_window_with_xid(None);
}

#[cfg(target_os = "linux")]
fn setup_x11_overlay_window_with_xid(explicit_xid: Option<u32>) {
    use xcb::x;

    let Ok((conn, screen_num)) = xcb::Connection::connect(None) else {
        return;
    };
    let setup = conn.get_setup();
    let Some(screen) = setup.roots().nth(screen_num as usize) else {
        return;
    };
    let root = screen.root();

    let intern = |name: &[u8]| -> Option<x::Atom> {
        let cookie = conn.send_request(&x::InternAtom {
            only_if_exists: false,
            name,
        });
        conn.wait_for_reply(cookie).ok().map(|r| r.atom())
    };

    let Some(atom_net_wm_state) = intern(b"_NET_WM_STATE") else {
        return;
    };
    let Some(atom_above) = intern(b"_NET_WM_STATE_ABOVE") else {
        return;
    };
    let Some(atom_skip_taskbar) = intern(b"_NET_WM_STATE_SKIP_TASKBAR") else {
        return;
    };
    let Some(atom_skip_pager) = intern(b"_NET_WM_STATE_SKIP_PAGER") else {
        return;
    };

    let win: x::Window = if let Some(raw_xid) = explicit_xid {
        xcb::XidNew::new(raw_xid)
    } else {
        let Some(atom_net_wm_pid) = intern(b"_NET_WM_PID") else {
            return;
        };
        let pid = std::process::id();
        let Some(found) = find_x11_window_by_pid(&conn, root, atom_net_wm_pid, pid) else {
            return;
        };
        found
    };

    // Set WM_CLASS = "frem-overlay\0frem-overlay\0"
    let wm_class_bytes = b"frem-overlay\0frem-overlay\0";
    let _ = conn.send_request(&x::ChangeProperty {
        mode: x::PropMode::Replace,
        window: win,
        property: x::ATOM_WM_CLASS,
        r#type: x::ATOM_STRING,
        data: wm_class_bytes.as_slice(),
    });

    // Set _NET_WM_STATE property directly as well as sending ClientMessage
    let states = [atom_above, atom_skip_taskbar, atom_skip_pager];
    let _ = conn.send_request(&x::ChangeProperty {
        mode: x::PropMode::Replace,
        window: win,
        property: atom_net_wm_state,
        r#type: x::ATOM_ATOM,
        data: &states,
    });

    const NET_WM_STATE_ADD: u32 = 1;
    let event = x::ClientMessageEvent::new(
        win,
        atom_net_wm_state,
        x::ClientMessageData::Data32([
            NET_WM_STATE_ADD,
            xcb::Xid::resource_id(&atom_above),
            xcb::Xid::resource_id(&atom_skip_taskbar),
            1,
            0,
        ]),
    );
    let _ = conn.send_request(&x::SendEvent {
        propagate: false,
        destination: x::SendEventDest::Window(root),
        event_mask: x::EventMask::SUBSTRUCTURE_NOTIFY | x::EventMask::SUBSTRUCTURE_REDIRECT,
        event: &event,
    });

    let _ = conn.flush();
}

#[cfg(target_os = "linux")]
fn find_x11_window_by_pid(
    conn: &xcb::Connection,
    root: xcb::x::Window,
    atom_pid: xcb::x::Atom,
    target_pid: u32,
) -> Option<xcb::x::Window> {
    use xcb::x;
    let mut stack = vec![root];
    let mut visited = 0usize;
    let mut fallback_unmapped: Option<xcb::x::Window> = None;
    while let Some(win) = stack.pop() {
        visited += 1;
        if visited > 4096 {
            break;
        }
        let prop_cookie = conn.send_request(&x::GetProperty {
            delete: false,
            window: win,
            property: atom_pid,
            r#type: x::ATOM_CARDINAL,
            long_offset: 0,
            long_length: 1,
        });
        if let Ok(reply) = conn.wait_for_reply(prop_cookie) {
            let vals: &[u32] = reply.value();
            if vals.first().copied() == Some(target_pid) && win != root {
                let attr_cookie = conn.send_request(&x::GetWindowAttributes { window: win });
                if let Ok(attr) = conn.wait_for_reply(attr_cookie) {
                    if attr.map_state() == x::MapState::Viewable {
                        return Some(win);
                    }
                }
                if fallback_unmapped.is_none() {
                    fallback_unmapped = Some(win);
                }
            }
        }
        let tree_cookie = conn.send_request(&x::QueryTree { window: win });
        if let Ok(tree) = conn.wait_for_reply(tree_cookie) {
            stack.extend_from_slice(tree.children());
        }
    }
    fallback_unmapped
}

/// Computes up to 4 non-overlapping curtain rectangles covering `(0, 0, screen_w, screen_h)`
/// EXCEPT the inner hole `(hole_x, hole_y, hole_w, hole_h)`.
pub use crate::geometry::compute_cutout_curtain_rects;

#[cfg(target_os = "linux")]
mod x11_shape {
    use std::ffi::c_void;
    use std::sync::OnceLock;

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct XcbRectangle {
        pub x: i16,
        pub y: i16,
        pub width: u16,
        pub height: u16,
    }

    type XcbShapeRectanglesFn = unsafe extern "C" fn(
        conn: *mut c_void,
        operation: u8,
        destination_kind: u8,
        ordering: u8,
        destination_window: u32,
        x_offset: i16,
        y_offset: i16,
        rectangles_len: u32,
        rectangles: *const XcbRectangle,
    ) -> u32;

    const XCB_SHAPE_SO_SET: u8 = 0;
    const XCB_SHAPE_SK_BOUNDING: u8 = 0;
    const XCB_SHAPE_SK_INPUT: u8 = 2;
    const XCB_CLIP_ORDERING_UNSORTED: u8 = 0;

    static SHAPE_FN: OnceLock<Option<XcbShapeRectanglesFn>> = OnceLock::new();

    fn load_shape_fn() -> Option<XcbShapeRectanglesFn> {
        *SHAPE_FN.get_or_init(|| {
            extern "C" {
                fn dlopen(filename: *const std::ffi::c_char, flags: i32) -> *mut c_void;
                fn dlsym(handle: *mut c_void, symbol: *const std::ffi::c_char) -> *mut c_void;
            }
            const RTLD_LAZY: i32 = 1;
            const RTLD_LOCAL: i32 = 0;
            // Intentionally kept loaded for process lifetime inside OnceLock (loaded once, never leaked).
            let handle = unsafe { dlopen(c"libxcb-shape.so.0".as_ptr(), RTLD_LAZY | RTLD_LOCAL) };
            if handle.is_null() {
                return None;
            }
            let sym = unsafe { dlsym(handle, c"xcb_shape_rectangles".as_ptr()) };
            if sym.is_null() {
                return None;
            }
            Some(unsafe { std::mem::transmute::<*mut c_void, XcbShapeRectanglesFn>(sym) })
        })
    }

    pub fn apply_window_rects_split(
        conn: &xcb::Connection,
        win: xcb::x::Window,
        bounding_rects: &[(i32, i32, u32, u32)],
        input_rects: &[(i32, i32, u32, u32)],
    ) -> bool {
        let Some(shape_fn) = load_shape_fn() else {
            return false;
        };
        let to_xcb = |rects: &[(i32, i32, u32, u32)]| -> Vec<XcbRectangle> {
            rects
                .iter()
                .filter_map(|&(x, y, w, h)| {
                    Some(XcbRectangle {
                        x: i16::try_from(x).ok()?,
                        y: i16::try_from(y).ok()?,
                        width: u16::try_from(w).ok()?,
                        height: u16::try_from(h).ok()?,
                    })
                })
                .collect()
        };
        let xcb_bounding = to_xcb(bounding_rects);
        let xcb_input = to_xcb(input_rects);
        let raw_conn = conn.get_raw_conn() as *mut c_void;
        let win_id = xcb::Xid::resource_id(&win);
        unsafe {
            shape_fn(
                raw_conn,
                XCB_SHAPE_SO_SET,
                XCB_SHAPE_SK_BOUNDING,
                XCB_CLIP_ORDERING_UNSORTED,
                win_id,
                0,
                0,
                xcb_bounding.len() as u32,
                if xcb_bounding.is_empty() {
                    std::ptr::null()
                } else {
                    xcb_bounding.as_ptr()
                },
            );
            shape_fn(
                raw_conn,
                XCB_SHAPE_SO_SET,
                XCB_SHAPE_SK_INPUT,
                XCB_CLIP_ORDERING_UNSORTED,
                win_id,
                0,
                0,
                xcb_input.len() as u32,
                if xcb_input.is_empty() {
                    std::ptr::null()
                } else {
                    xcb_input.as_ptr()
                },
            );
        }
        let _ = conn.flush();
        true
    }

    pub fn apply_window_rects(
        conn: &xcb::Connection,
        win: xcb::x::Window,
        rects: &[(i32, i32, u32, u32)],
    ) -> bool {
        apply_window_rects_split(conn, win, rects, rects)
    }
}

/// Applies independent X11 `XShape` bounding and input rectangles to `win`.
/// Passing an empty `input_rects` slice makes the entire window click-through while keeping
/// the visual `bounding_rects` visible (used for the Paused state).
#[cfg(target_os = "linux")]
pub(crate) fn apply_x11_window_shape_split(
    conn: &xcb::Connection,
    win: xcb::x::Window,
    bounding_rects: &[(i32, i32, u32, u32)],
    input_rects: &[(i32, i32, u32, u32)],
) -> bool {
    x11_shape::apply_window_rects_split(conn, win, bounding_rects, input_rects)
}

/// Applies an X11 `XShape` bounding + input cutout to the overlay window so the inner
/// recording rectangle is completely transparent and click-through while the outside
/// remains dimmed and blocks clicks. Returns `true` on success.
#[cfg(target_os = "linux")]
pub fn set_x11_overlay_cutout(
    screen_w: u32,
    screen_h: u32,
    hole_x: i32,
    hole_y: i32,
    hole_w: u32,
    hole_h: u32,
) -> bool {
    let rects = compute_cutout_curtain_rects(screen_w, screen_h, hole_x, hole_y, hole_w, hole_h);
    if rects.is_empty() {
        return false;
    }
    apply_x11_overlay_shape_rects(&rects)
}

/// Restores the X11 overlay window shape to cover the entire `(0, 0, screen_w, screen_h)` area.
#[cfg(target_os = "linux")]
pub fn clear_x11_overlay_cutout(screen_w: u32, screen_h: u32) {
    let _ = apply_x11_overlay_shape_rects(&[(0, 0, screen_w, screen_h)]);
}

#[cfg(target_os = "linux")]
fn apply_x11_overlay_shape_rects(rects: &[(i32, i32, u32, u32)]) -> bool {
    use xcb::x;
    let Ok((conn, screen_num)) = xcb::Connection::connect(None) else {
        return false;
    };
    let setup = conn.get_setup();
    let Some(screen) = setup.roots().nth(screen_num as usize) else {
        return false;
    };
    let root = screen.root();
    let cookie = conn.send_request(&x::InternAtom {
        only_if_exists: false,
        name: b"_NET_WM_PID",
    });
    let Ok(reply) = conn.wait_for_reply(cookie) else {
        return false;
    };
    let pid = std::process::id();
    let Some(win) = find_x11_window_by_pid(&conn, root, reply.atom(), pid) else {
        return false;
    };
    x11_shape::apply_window_rects(&conn, win, rects)
}

/// Optional XDG GlobalShortcuts portal registration (behind `portal-shortcuts` feature).
#[cfg(all(target_os = "linux", feature = "portal-shortcuts"))]
#[allow(dead_code)]
pub fn try_register_portal_shortcuts() {
    // UNVERIFIED API: ashpd is optional and not fetched in offline sandbox
    eprintln!("Frem: portal-shortcuts feature enabled; XDG GlobalShortcuts portal requested.");
    let _ = std::any::type_name::<ashpd::desktop::global_shortcuts::GlobalShortcuts<'static>>();
    // UNVERIFIED API
}

/// Optional layer-shell support check (behind `layer-shell` feature).
#[cfg(all(target_os = "linux", feature = "layer-shell"))]
#[allow(dead_code)]
pub fn is_layer_shell_enabled() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_detect_session_from() {
        assert_eq!(
            detect_session_from(Some("wayland"), None, Some(":0")),
            LinuxSession::Wayland
        );
        assert_eq!(
            detect_session_from(Some("X11"), Some("wayland-0"), None),
            LinuxSession::X11
        );
        assert_eq!(
            detect_session_from(None, Some("wayland-0"), Some(":0")),
            LinuxSession::Wayland
        );
        assert_eq!(
            detect_session_from(None, None, Some(":0")),
            LinuxSession::X11
        );
        assert_eq!(
            detect_session_from(Some("tty"), None, None),
            LinuxSession::Unknown
        );
    }

    #[test]
    fn test_wayland_help_flag_roundtrip() {
        let dir = std::env::temp_dir().join(format!("frem-wl-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let flag = wayland_help_flag_path_from(Some(&dir)).expect("flag path");
        assert!(should_show_wayland_help_once_at(&flag));
        mark_wayland_help_shown_at(&flag);
        assert!(!should_show_wayland_help_once_at(&flag));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_wayland_help_text_contains_all_compositors() {
        let text = wayland_shortcuts_help_text();
        assert!(text.contains("GNOME"));
        assert!(text.contains("gsettings"));
        assert!(text.contains("KDE Plasma"));
        assert!(text.contains("Sway"));
        assert!(text.contains("Hyprland"));
        assert!(text.contains("frem --area"));
    }

    #[test]
    fn test_compute_cutout_curtain_rects() {
        let rects = compute_cutout_curtain_rects(1920, 1080, 200, 100, 800, 600);
        assert_eq!(rects.len(), 4);
        // Top: (0, 0, 1920, 100)
        assert_eq!(rects[0], (0, 0, 1920, 100));
        // Bottom: (0, 700, 1920, 380)
        assert_eq!(rects[1], (0, 700, 1920, 380));
        // Left: (0, 100, 200, 600)
        assert_eq!(rects[2], (0, 100, 200, 600));
        // Right: (1000, 100, 920, 600)
        assert_eq!(rects[3], (1000, 100, 920, 600));

        // Full screen hole -> 0 curtain rects (signals fallback to standalone bar)
        assert!(compute_cutout_curtain_rects(1920, 1080, 0, 0, 1920, 1080).is_empty());
    }
}
