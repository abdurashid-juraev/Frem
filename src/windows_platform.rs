//! Centralized Windows platform integration (Win32 window styles, raw HWND extraction,
//! DLL search-order hardening, Named Pipe SID/SDDL security, High-Resolution Waitable Timer,
//! safe ShellExecuteW URL launching, and zero-overhead native Tray Balloon notifications).

/// Builds a restrictive Windows SDDL string for the LocalShot IPC Named Pipe:
/// - `D:P`: Protected DACL (blocks inherited permissive ACEs).
/// - `(A;;GA;;;{user_sid})`: Grants Generic All strictly to the current user's SID.
/// - `S:(ML;;NW;;;ME)`: Mandatory Integrity Label requiring Medium Integrity or higher
///   (blocks Low-Integrity / AppContainer / sandboxed processes even under the same user).
pub fn build_current_user_pipe_sddl(user_sid: &str) -> String {
    format!("D:P(A;;GA;;;{})S:(ML;;NW;;;ME)", user_sid.trim())
}

/// Validates that a URL is safe to pass to the OS browser launcher (strictly HTTPS,
/// no control characters, whitespace, or quotes).
pub fn is_safe_browser_url(url: &str) -> bool {
    let trimmed = url.trim();
    if !trimmed.starts_with("https://") || trimmed.len() <= "https://".len() {
        return false;
    }
    !trimmed
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>'))
}

#[cfg(target_os = "windows")]
mod win_impl {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use slint::winit_030::WinitWindowAccessor;
    use std::ffi::c_void;
    use std::time::Duration;
    use windows_sys::Win32::Foundation::{
        CloseHandle, LocalFree, BOOL, HANDLE, HWND, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER};
    use windows_sys::Win32::System::LibraryLoader::{
        SetDefaultDllDirectories, LOAD_LIBRARY_SEARCH_SYSTEM32,
    };
    use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    use windows_sys::Win32::System::Threading::{
        AttachThreadInput, CreateWaitableTimerExW, GetCurrentProcess, GetCurrentProcessId,
        GetCurrentThreadId, OpenProcessToken, SetWaitableTimer, WaitForSingleObject,
        CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, INFINITE,
    };
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::SetFocus;
    use windows_sys::Win32::UI::Shell::{
        ShellExecuteW, Shell_NotifyIconW, NIF_INFO, NIIF_INFO, NIIF_NOSOUND, NIM_ADD, NIM_DELETE,
        NIM_MODIFY, NOTIFYICONDATAW, NOTIFYICONDATAW_0,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, GetForegroundWindow, GetWindowLongPtrW,
        GetWindowThreadProcessId, RegisterClassW, SetForegroundWindow, SetWindowDisplayAffinity,
        SetWindowLongPtrW, SetWindowPos, GWL_EXSTYLE, HWND_MESSAGE, HWND_TOPMOST, SWP_FRAMECHANGED,
        SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SW_SHOWNORMAL,
        WDA_EXCLUDEFROMCAPTURE, WNDCLASSW, WS_EX_APPWINDOW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
        WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT,
    };

    const TIMER_ALL_ACCESS: u32 = 0x001F_0003;

    fn encode_wide_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn copy_wide_truncated(dst: &mut [u16], src: &str) {
        if dst.is_empty() {
            return;
        }
        dst.fill(0);
        let max_chars = dst.len() - 1;
        for (i, unit) in src.encode_utf16().take(max_chars).enumerate() {
            dst[i] = unit;
        }
    }

    /// Restricts Win32 DLL loading to `System32` only to mitigate DLL side-loading/planting.
    pub fn harden_dll_search_order() {
        unsafe {
            let _ = SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32);
        }
    }

    /// Extracts the exact Win32 `HWND` directly from a Slint window via `raw-window-handle`.
    /// Eliminates fragile `EnumThreadWindows` + window-title string matching.
    pub fn hwnd_from_slint_window(window: &slint::Window) -> Option<HWND> {
        let mut found: Option<HWND> = None;
        let _ = window.with_winit_window(|winit_win| {
            if let Ok(handle) = winit_win.window_handle() {
                if let RawWindowHandle::Win32(win32) = handle.as_raw() {
                    found = Some(win32.hwnd.get() as HWND);
                }
            }
        });
        found
    }

    /// Configures the screenshot/selection overlay window as a tool window (hidden from taskbar
    /// and Alt+Tab) and reliably brings keyboard focus to it.
    pub fn setup_overlay_window(window: &slint::Window) {
        let Some(hwnd) = hwnd_from_slint_window(window) else {
            return;
        };

        unsafe {
            let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            let new_style = (ex_style | (WS_EX_TOOLWINDOW as isize)) & !(WS_EX_APPWINDOW as isize);
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, new_style);
            SetWindowPos(
                hwnd,
                std::ptr::null_mut(),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED,
            );

            let thread_id = GetCurrentThreadId();
            let foreground_hwnd = GetForegroundWindow();
            let foreground_thread = GetWindowThreadProcessId(foreground_hwnd, std::ptr::null_mut());

            if foreground_thread != 0 && foreground_thread != thread_id {
                AttachThreadInput(thread_id, foreground_thread, 1);
                SetForegroundWindow(hwnd);
                SetFocus(hwnd);
                AttachThreadInput(thread_id, foreground_thread, 0);
            } else {
                SetForegroundWindow(hwnd);
                SetFocus(hwnd);
            }
        }
    }

    /// Configures the floating `RecordingBar` as a tool window excluded from screen capture
    /// (`WDA_EXCLUDEFROMCAPTURE` on Win10 2004+). Returns `true` if capture exclusion succeeded.
    pub fn setup_recording_bar_window(window: &slint::Window) -> bool {
        let Some(hwnd) = hwnd_from_slint_window(window) else {
            return false;
        };

        unsafe {
            let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            let new_style = (ex_style | (WS_EX_TOOLWINDOW as isize)) & !(WS_EX_APPWINDOW as isize);
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, new_style);
            SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_FRAMECHANGED,
            );
            SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) != 0
        }
    }

    /// Configures a click-through, non-activating border indicator window around the recording
    /// region so users can freely click all windows on screen while recording, and hides the
    /// indicator itself from screen capture via `WDA_EXCLUDEFROMCAPTURE`.
    pub fn setup_recording_border_window(window: &slint::Window) -> bool {
        let Some(hwnd) = hwnd_from_slint_window(window) else {
            return false;
        };

        unsafe {
            let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            let flags =
                (WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT | WS_EX_LAYERED | WS_EX_NOACTIVATE) as isize;
            let new_style = (ex_style | flags) & !(WS_EX_APPWINDOW as isize);
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, new_style);
            SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
            SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) != 0
        }
    }

    /// Opens an HTTPS URL using native Win32 `ShellExecuteW` without invoking `cmd.exe`,
    /// completely eliminating shell metacharacter command injection.
    pub fn open_https_url_safe(url: &str) -> Result<(), String> {
        if !super::is_safe_browser_url(url) {
            return Err("Refusing to open non-HTTPS or malformed URL.".to_string());
        }
        let op = encode_wide_null("open");
        let target = encode_wide_null(url.trim());
        let res = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                op.as_ptr(),
                target.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        if (res as isize) <= 32 {
            Err(format!("ShellExecuteW failed with code {}", res as isize))
        } else {
            Ok(())
        }
    }

    /// Queries the current process token's authentic User SID string (e.g. `S-1-5-21-...`)
    /// and Terminal Services session ID without trusting environment variables like `USERNAME`.
    pub fn current_user_sid_and_session() -> Option<(String, u32)> {
        unsafe {
            let mut session_id: u32 = 0;
            let pid = GetCurrentProcessId();
            let _ = ProcessIdToSessionId(pid, &mut session_id);

            let mut token: HANDLE = std::ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0
                || token.is_null()
            {
                return None;
            }

            let mut needed: u32 = 0;
            let _ = GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut needed);
            if needed == 0 {
                CloseHandle(token);
                return None;
            }

            let mut buf = vec![0u8; needed as usize];
            let ok = GetTokenInformation(
                token,
                TokenUser,
                buf.as_mut_ptr() as *mut c_void,
                needed,
                &mut needed,
            );
            CloseHandle(token);
            if ok == 0 {
                return None;
            }

            let token_user = &*(buf.as_ptr() as *const TOKEN_USER);
            let mut wide_sid: *mut u16 = std::ptr::null_mut();
            if ConvertSidToStringSidW(token_user.User.Sid, &mut wide_sid) == 0 || wide_sid.is_null()
            {
                return None;
            }

            let mut len = 0usize;
            while *wide_sid.add(len) != 0 {
                len += 1;
            }
            let sid_str = String::from_utf16_lossy(std::slice::from_raw_parts(wide_sid, len));
            LocalFree(wide_sid as *mut c_void);

            if sid_str.is_empty() {
                None
            } else {
                Some((sid_str, session_id))
            }
        }
    }

    /// Displays a zero-overhead native Windows Tray Balloon notification via `Shell_NotifyIconW`
    /// (`NIF_INFO`), requiring no PowerShell subprocess, no AUMID registration, and ~0 MB RAM.
    pub fn show_balloon_notification(title: &str, message: &str) {
        let title = title.to_string();
        let message = message.to_string();
        std::thread::spawn(move || {
            let class_name = encode_wide_null("LocalShotNotifyBalloonWnd");
            unsafe {
                let wc = WNDCLASSW {
                    style: 0,
                    lpfnWndProc: Some(DefWindowProcW),
                    cbClsExtra: 0,
                    cbWndExtra: 0,
                    hInstance: std::ptr::null_mut(),
                    hIcon: std::ptr::null_mut(),
                    hCursor: std::ptr::null_mut(),
                    hbrBackground: std::ptr::null_mut(),
                    lpszMenuName: std::ptr::null(),
                    lpszClassName: class_name.as_ptr(),
                };
                let _ = RegisterClassW(&wc);

                let hwnd = CreateWindowExW(
                    0,
                    class_name.as_ptr(),
                    class_name.as_ptr(),
                    0,
                    0,
                    0,
                    0,
                    0,
                    HWND_MESSAGE,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null(),
                );
                if hwnd.is_null() {
                    return;
                }

                let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
                nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
                nid.hWnd = hwnd;
                nid.uID = 0x4C53_0001;
                nid.uFlags = NIF_INFO;
                nid.dwInfoFlags = NIIF_INFO | NIIF_NOSOUND;
                nid.Anonymous = NOTIFYICONDATAW_0 { uTimeout: 4000 };
                copy_wide_truncated(&mut nid.szInfoTitle, &title);
                copy_wide_truncated(&mut nid.szInfo, &message);

                if Shell_NotifyIconW(NIM_ADD, &nid) != 0 {
                    let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
                    std::thread::sleep(Duration::from_secs(5));
                    let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
                }
                let _ = DestroyWindow(hwnd);
            }
        });
    }

    /// RAII wrapper around Windows 10 1803+ `CREATE_WAITABLE_TIMER_HIGH_RESOLUTION`.
    /// Achieves sub-millisecond sleep accuracy for rock-solid 30/60 FPS recording pacing
    /// instead of Windows' default 15.625 ms timer tick granularity.
    pub struct HighResWaitableTimer {
        handle: HANDLE,
    }

    unsafe impl Send for HighResWaitableTimer {}

    impl HighResWaitableTimer {
        pub fn new() -> Option<Self> {
            let handle = unsafe {
                CreateWaitableTimerExW(
                    std::ptr::null(),
                    std::ptr::null(),
                    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                    TIMER_ALL_ACCESS,
                )
            };
            if handle.is_null() || handle == INVALID_HANDLE_VALUE {
                None
            } else {
                Some(Self { handle })
            }
        }

        pub fn sleep(&self, dur: Duration) {
            if dur.is_zero() {
                return;
            }
            // Relative due time in negative 100-nanosecond intervals.
            let ticks_100ns = (dur.as_nanos() / 100).max(1) as i64;
            let due_time: i64 = -ticks_100ns;
            let ok: BOOL =
                unsafe { SetWaitableTimer(self.handle, &due_time, 0, None, std::ptr::null(), 0) };
            if ok != 0 {
                unsafe {
                    let _ = WaitForSingleObject(self.handle, INFINITE);
                }
            } else {
                std::thread::sleep(dur);
            }
        }
    }

    impl Drop for HighResWaitableTimer {
        fn drop(&mut self) {
            if !self.handle.is_null() && self.handle != INVALID_HANDLE_VALUE {
                unsafe {
                    CloseHandle(self.handle);
                }
            }
        }
    }
}

#[cfg(target_os = "windows")]
pub use win_impl::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_build_current_user_pipe_sddl() {
        assert_eq!(
            build_current_user_pipe_sddl("S-1-5-21-1234-5678-1001"),
            "D:P(A;;GA;;;S-1-5-21-1234-5678-1001)S:(ML;;NW;;;ME)"
        );
    }

    #[test]
    fn test_is_safe_browser_url() {
        assert!(is_safe_browser_url(
            "https://github.com/abdurashid-juraev/Localshot/releases/tag/v0.1.9"
        ));
        assert!(!is_safe_browser_url("http://github.com/test"));
        assert!(!is_safe_browser_url("https://github.com/a & calc.exe"));
        assert!(!is_safe_browser_url("https://github.com/a\"b"));
        assert!(!is_safe_browser_url("https://"));
    }
}
