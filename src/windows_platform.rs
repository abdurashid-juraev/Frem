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
        CloseHandle, LocalFree, BOOL, HANDLE, HWND, INVALID_HANDLE_VALUE, LPARAM, LRESULT, RECT,
        WPARAM,
    };
    use windows_sys::Win32::Graphics::Gdi::{
        BeginPaint, CreateSolidBrush, DeleteObject, EndPaint, FillRect, InvalidateRect,
        PAINTSTRUCT,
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
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect,
        GetForegroundWindow, GetMessageW, GetWindowLongPtrW, GetWindowThreadProcessId, LoadCursorW,
        PostMessageW, PostQuitMessage, RegisterClassW, SetCursor, SetForegroundWindow,
        SetLayeredWindowAttributes, SetWindowDisplayAffinity, SetWindowLongPtrW, SetWindowPos,
        ShowWindow, TranslateMessage, GWL_EXSTYLE, GWLP_USERDATA, HWND_MESSAGE, HWND_TOPMOST,
        IDC_ARROW, LWA_ALPHA, MA_NOACTIVATE, MSG, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE,
        SWP_NOSIZE, SWP_NOZORDER, SW_SHOWNORMAL, SW_SHOWNOACTIVATE, WDA_EXCLUDEFROMCAPTURE,
        WM_APP, WM_ERASEBKGND, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_MBUTTONDOWN,
        WM_MOUSEACTIVATE, WM_PAINT, WM_RBUTTONDBLCLK, WM_RBUTTONDOWN, WM_SETCURSOR,
        WM_XBUTTONDOWN, WNDCLASSW, WS_EX_APPWINDOW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
        WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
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

    // =========================================================================
    // Native Win32 4-Strip Recording Curtain + 4-Strip Outer Border
    // =========================================================================

    const WM_CURTAIN_SET_STATE: u32 = WM_APP + 1;
    const WM_CURTAIN_SYNC_ZORDER: u32 = WM_APP + 2;
    const WM_CURTAIN_SHUTDOWN: u32 = WM_APP + 3;

    const CURTAIN_STATE_RECORDING: u8 = 0;
    const CURTAIN_STATE_PAUSED: u8 = 1;
    const CURTAIN_STATE_FINALIZING: u8 = 2;

    const COLORREF_BLACK: u32 = 0x0000_0000;
    const COLORREF_BORDER_RECORDING: u32 = 0x0044_44EF; // #ef4444
    const COLORREF_BORDER_PAUSED: u32 = 0x000B_9EF5; // #f59e0b
    const COLORREF_BORDER_FINALIZING: u32 = 0x008B_7464; // #64748b

    struct WinCurtainThreadState {
        curtain_hwnds: Vec<HWND>,
        border_hwnds: Vec<HWND>,
        bar_hwnd: Option<HWND>,
    }

    fn state_visuals(state: u8) -> (u8, bool, u32) {
        match state {
            CURTAIN_STATE_PAUSED => (0x40, true, COLORREF_BORDER_PAUSED),
            CURTAIN_STATE_FINALIZING => (0x55, true, COLORREF_BORDER_FINALIZING),
            _ => (0x99, false, COLORREF_BORDER_RECORDING),
        }
    }

    unsafe extern "system" fn curtain_strip_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
            WM_SETCURSOR => {
                let cursor = LoadCursorW(std::ptr::null_mut(), IDC_ARROW);
                if !cursor.is_null() {
                    SetCursor(cursor);
                }
                1
            }
            WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_LBUTTONDBLCLK
            | WM_RBUTTONDBLCLK | WM_XBUTTONDOWN => 0,
            WM_ERASEBKGND => {
                let hdc = wparam as windows_sys::Win32::Graphics::Gdi::HDC;
                let mut rc: RECT = std::mem::zeroed();
                if GetClientRect(hwnd, &mut rc) != 0 {
                    let color = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as u32;
                    let brush = CreateSolidBrush(color);
                    if !brush.is_null() {
                        FillRect(hdc, &rc, brush);
                        DeleteObject(brush as _);
                    }
                }
                1
            }
            WM_PAINT => {
                let mut ps: PAINTSTRUCT = std::mem::zeroed();
                let hdc = BeginPaint(hwnd, &mut ps);
                if !hdc.is_null() {
                    let color = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as u32;
                    let brush = CreateSolidBrush(color);
                    if !brush.is_null() {
                        FillRect(hdc, &ps.rcPaint, brush);
                        DeleteObject(brush as _);
                    }
                    EndPaint(hwnd, &ps);
                }
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    unsafe extern "system" fn curtain_ctrl_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let state_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WinCurtainThreadState;
        match msg {
            WM_CURTAIN_SET_STATE => {
                if !state_ptr.is_null() {
                    let st = &mut *state_ptr;
                    let (alpha, click_through, border_color) = state_visuals(wparam as u8);
                    let insert_after = st.bar_hwnd.unwrap_or(HWND_TOPMOST);

                    for &ch in &st.curtain_hwnds {
                        let ex = GetWindowLongPtrW(ch, GWL_EXSTYLE);
                        let new_ex = if click_through {
                            ex | (WS_EX_TRANSPARENT as isize)
                        } else {
                            ex & !(WS_EX_TRANSPARENT as isize)
                        };
                        if new_ex != ex {
                            SetWindowLongPtrW(ch, GWL_EXSTYLE, new_ex);
                        }
                        let _ = SetLayeredWindowAttributes(ch, 0, alpha, LWA_ALPHA);
                        SetWindowPos(
                            ch,
                            insert_after,
                            0,
                            0,
                            0,
                            0,
                            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                        );
                    }

                    for &bh in &st.border_hwnds {
                        SetWindowLongPtrW(bh, GWLP_USERDATA, border_color as isize);
                        let _ = InvalidateRect(bh, std::ptr::null(), 1);
                        SetWindowPos(
                            bh,
                            insert_after,
                            0,
                            0,
                            0,
                            0,
                            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                        );
                    }
                }
                0
            }
            WM_CURTAIN_SYNC_ZORDER => {
                if !state_ptr.is_null() && wparam != 0 {
                    let st = &mut *state_ptr;
                    let bar_hwnd = wparam as HWND;
                    st.bar_hwnd = Some(bar_hwnd);
                    SetWindowPos(
                        bar_hwnd,
                        HWND_TOPMOST,
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                    );
                    for &bh in &st.border_hwnds {
                        SetWindowPos(
                            bh,
                            bar_hwnd,
                            0,
                            0,
                            0,
                            0,
                            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                        );
                    }
                    for &ch in &st.curtain_hwnds {
                        SetWindowPos(
                            ch,
                            bar_hwnd,
                            0,
                            0,
                            0,
                            0,
                            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                        );
                    }
                }
                0
            }
            WM_CURTAIN_SHUTDOWN => {
                if !state_ptr.is_null() {
                    let st = &mut *state_ptr;
                    for ch in st.curtain_hwnds.drain(..) {
                        let _ = DestroyWindow(ch);
                    }
                    for bh in st.border_hwnds.drain(..) {
                        let _ = DestroyWindow(bh);
                    }
                }
                let _ = DestroyWindow(hwnd);
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    /// RAII handle for the native Win32 4-strip dimmed recording curtain + 4-strip outer border.
    /// Runs on a dedicated lightweight Win32 message-loop thread with 0 MB bitmap RAM and 0 GPU
    /// context; Windows automatically destroys all HWNDs if the process exits or crashes.
    pub struct WinRecordingCurtain {
        ctrl_hwnd: usize,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl WinRecordingCurtain {
        pub fn spawn(
            monitor_x: i32,
            monitor_y: i32,
            curtain_rects: Vec<(i32, i32, u32, u32)>,
            border_rects: Vec<(i32, i32, u32, u32)>,
            dim_outside: bool,
        ) -> Option<Self> {
            if (!dim_outside || curtain_rects.is_empty()) && border_rects.is_empty() {
                return None;
            }

            let (tx, rx) = std::sync::mpsc::sync_channel::<Option<usize>>(1);
            let thread = std::thread::Builder::new()
                .name("localshot-win-curtain".into())
                .spawn(move || {
                    let strip_class = encode_wide_null("LocalShotRecordingCurtainStrip");
                    let ctrl_class = encode_wide_null("LocalShotRecordingCurtainCtrl");

                    unsafe {
                        let strip_wc = WNDCLASSW {
                            style: 0,
                            lpfnWndProc: Some(curtain_strip_wnd_proc),
                            cbClsExtra: 0,
                            cbWndExtra: 0,
                            hInstance: std::ptr::null_mut(),
                            hIcon: std::ptr::null_mut(),
                            hCursor: std::ptr::null_mut(),
                            hbrBackground: std::ptr::null_mut(),
                            lpszMenuName: std::ptr::null(),
                            lpszClassName: strip_class.as_ptr(),
                        };
                        let _ = RegisterClassW(&strip_wc);

                        let ctrl_wc = WNDCLASSW {
                            style: 0,
                            lpfnWndProc: Some(curtain_ctrl_wnd_proc),
                            cbClsExtra: 0,
                            cbWndExtra: 0,
                            hInstance: std::ptr::null_mut(),
                            hIcon: std::ptr::null_mut(),
                            hCursor: std::ptr::null_mut(),
                            hbrBackground: std::ptr::null_mut(),
                            lpszMenuName: std::ptr::null(),
                            lpszClassName: ctrl_class.as_ptr(),
                        };
                        let _ = RegisterClassW(&ctrl_wc);

                        let ctrl_hwnd = CreateWindowExW(
                            0,
                            ctrl_class.as_ptr(),
                            ctrl_class.as_ptr(),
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
                        if ctrl_hwnd.is_null() {
                            let _ = tx.send(None);
                            return;
                        }

                        let mut state = Box::new(WinCurtainThreadState {
                            curtain_hwnds: Vec::with_capacity(4),
                            border_hwnds: Vec::with_capacity(4),
                            bar_hwnd: None,
                        });

                        if dim_outside {
                            let ex_curtain = WS_EX_LAYERED
                                | WS_EX_TOOLWINDOW
                                | WS_EX_NOACTIVATE
                                | WS_EX_TOPMOST;
                            for (rx, ry, rw, rh) in curtain_rects {
                                if rw == 0 || rh == 0 {
                                    continue;
                                }
                                let h = CreateWindowExW(
                                    ex_curtain,
                                    strip_class.as_ptr(),
                                    std::ptr::null(),
                                    WS_POPUP,
                                    monitor_x.saturating_add(rx),
                                    monitor_y.saturating_add(ry),
                                    rw as i32,
                                    rh as i32,
                                    std::ptr::null_mut(),
                                    std::ptr::null_mut(),
                                    std::ptr::null_mut(),
                                    std::ptr::null(),
                                );
                                if !h.is_null() {
                                    SetWindowLongPtrW(h, GWLP_USERDATA, COLORREF_BLACK as isize);
                                    let _ = SetLayeredWindowAttributes(h, 0, 0x99, LWA_ALPHA);
                                    let _ = SetWindowDisplayAffinity(h, WDA_EXCLUDEFROMCAPTURE);
                                    ShowWindow(h, SW_SHOWNOACTIVATE);
                                    state.curtain_hwnds.push(h);
                                }
                            }
                        }

                        let ex_border = WS_EX_LAYERED
                            | WS_EX_TOOLWINDOW
                            | WS_EX_NOACTIVATE
                            | WS_EX_TOPMOST
                            | WS_EX_TRANSPARENT;
                        for (bx, by, bw, bh) in border_rects {
                            if bw == 0 || bh == 0 {
                                continue;
                            }
                            let h = CreateWindowExW(
                                ex_border,
                                strip_class.as_ptr(),
                                std::ptr::null(),
                                WS_POPUP,
                                monitor_x.saturating_add(bx),
                                monitor_y.saturating_add(by),
                                bw as i32,
                                bh as i32,
                                std::ptr::null_mut(),
                                std::ptr::null_mut(),
                                std::ptr::null_mut(),
                                std::ptr::null(),
                            );
                            if !h.is_null() {
                                SetWindowLongPtrW(
                                    h,
                                    GWLP_USERDATA,
                                    COLORREF_BORDER_RECORDING as isize,
                                );
                                let _ = SetLayeredWindowAttributes(h, 0, 0xFF, LWA_ALPHA);
                                let _ = SetWindowDisplayAffinity(h, WDA_EXCLUDEFROMCAPTURE);
                                ShowWindow(h, SW_SHOWNOACTIVATE);
                                state.border_hwnds.push(h);
                            }
                        }

                        if state.curtain_hwnds.is_empty() && state.border_hwnds.is_empty() {
                            let _ = DestroyWindow(ctrl_hwnd);
                            let _ = tx.send(None);
                            return;
                        }

                        let state_raw = Box::into_raw(state);
                        SetWindowLongPtrW(ctrl_hwnd, GWLP_USERDATA, state_raw as isize);
                        let _ = tx.send(Some(ctrl_hwnd as usize));

                        let mut msg: MSG = std::mem::zeroed();
                        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                            TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }

                        let _ = Box::from_raw(state_raw);
                    }
                })
                .ok()?;

            match rx.recv_timeout(std::time::Duration::from_secs(2)) {
                Ok(Some(ctrl_hwnd)) => Some(Self {
                    ctrl_hwnd,
                    thread: Some(thread),
                }),
                _ => {
                    let _ = thread.join();
                    None
                }
            }
        }

        pub fn set_state_code(&self, state_code: u8) {
            if self.ctrl_hwnd != 0 {
                unsafe {
                    let _ = PostMessageW(
                        self.ctrl_hwnd as HWND,
                        WM_CURTAIN_SET_STATE,
                        state_code as WPARAM,
                        0,
                    );
                }
            }
        }

        pub fn sync_below_slint_bar(&self, bar_window: &slint::Window) {
            if self.ctrl_hwnd == 0 {
                return;
            }
            if let Some(bar_hwnd) = hwnd_from_slint_window(bar_window) {
                unsafe {
                    let _ = PostMessageW(
                        self.ctrl_hwnd as HWND,
                        WM_CURTAIN_SYNC_ZORDER,
                        bar_hwnd as WPARAM,
                        0,
                    );
                }
            }
        }
    }

    impl Drop for WinRecordingCurtain {
        fn drop(&mut self) {
            if self.ctrl_hwnd != 0 {
                unsafe {
                    let _ = PostMessageW(self.ctrl_hwnd as HWND, WM_CURTAIN_SHUTDOWN, 0, 0);
                }
                self.ctrl_hwnd = 0;
            }
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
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
