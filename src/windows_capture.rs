//! Hybrid Windows screen-region capturer:
//! 1. Primary: DXGI Desktop Duplication (`IDXGIOutputDuplication` + GPU-side `CopySubresourceRegion`
//!    crop to staging texture) for smooth 60 FPS, zero cursor flicker, and minimal CPU overhead.
//! 2. Fallback: Thread-safe hardened Win32 GDI capturer (lazy capture-thread `GetDC` initialization
//!    so `ReleaseDC` always runs on the exact same thread — zero GDI handle leaks — plus cached
//!    cursor hotspot lookup and automatic `HDC` re-acquisition after UAC / Win+L / mode switch).

use crate::recorder::{draw_cursor_arrow, FrameCapturer, RecordingRegion};
use std::ffi::c_void;
use windows::core::Interface;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_BOX,
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE,
    D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication,
    DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
};
use windows_sys::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, ReleaseDC,
    SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ,
    SRCCOPY,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DrawIconEx, GetCursorInfo, GetIconInfo, CURSORINFO, CURSOR_SHOWING, DI_NORMAL, HCURSOR,
    ICONINFO,
};
use zeroize::Zeroize;

// ============================================================================
// Hybrid Windows Capturer (DXGI Desktop Duplication -> GDI fallback)
// ============================================================================

enum ActiveBackend {
    Uninitialized,
    Dxgi(Box<DxgiRegionCapturer>),
    Gdi(Box<WinGdiRegionCapturer>),
}

/// Hybrid Windows capturer that initializes lazily on the capture thread (preserving
/// Win32 thread affinity for both D3D11/DXGI and GDI `GetDC`/`ReleaseDC`), tries DXGI
/// Desktop Duplication first, and seamlessly falls back to hardened GDI on VM/RDP/older
/// drivers or multi-monitor spanning regions.
pub struct HybridWinRegionCapturer {
    region: RecordingRegion,
    backend: ActiveBackend,
    dxgi_failures: u32,
}

unsafe impl Send for HybridWinRegionCapturer {}

impl HybridWinRegionCapturer {
    pub fn new(region: RecordingRegion) -> Result<Self, String> {
        Ok(Self {
            region,
            backend: ActiveBackend::Uninitialized,
            dxgi_failures: 0,
        })
    }

    fn ensure_backend(&mut self) -> Result<(), String> {
        if !matches!(self.backend, ActiveBackend::Uninitialized) {
            return Ok(());
        }
        // Try GPU-accelerated DXGI Desktop Duplication first unless it repeatedly failed.
        if self.dxgi_failures < 2 {
            match DxgiRegionCapturer::new(self.region) {
                Ok(dxgi) => {
                    self.backend = ActiveBackend::Dxgi(Box::new(dxgi));
                    return Ok(());
                }
                Err(e) => {
                    eprintln!(
                        "LocalShot: DXGI Desktop Duplication unavailable ({}); using hardened GDI capture.",
                        e
                    );
                }
            }
        }
        let gdi = WinGdiRegionCapturer::new(self.region)?;
        self.backend = ActiveBackend::Gdi(Box::new(gdi));
        Ok(())
    }
}

impl FrameCapturer for HybridWinRegionCapturer {
    fn dimensions(&self) -> (u32, u32) {
        (self.region.width, self.region.height)
    }

    fn capture_rgba(&mut self, rgba_out: &mut Vec<u8>) -> Result<(), String> {
        self.ensure_backend()?;
        match &mut self.backend {
            ActiveBackend::Dxgi(dxgi) => match dxgi.capture_rgba(rgba_out) {
                Ok(()) => Ok(()),
                Err(err) => {
                    self.dxgi_failures += 1;
                    eprintln!(
                        "LocalShot: DXGI capture error ({}); falling back to GDI.",
                        err
                    );
                    self.backend = ActiveBackend::Uninitialized;
                    self.ensure_backend()?;
                    match &mut self.backend {
                        ActiveBackend::Gdi(gdi) => gdi.capture_rgba(rgba_out),
                        ActiveBackend::Dxgi(dxgi_new) => dxgi_new.capture_rgba(rgba_out),
                        ActiveBackend::Uninitialized => Err(err),
                    }
                }
            },
            ActiveBackend::Gdi(gdi) => gdi.capture_rgba(rgba_out),
            ActiveBackend::Uninitialized => {
                Err("Windows capturer failed to initialize.".to_string())
            }
        }
    }
}

// ============================================================================
// Primary Backend: DXGI Desktop Duplication (GPU crop + zero-flicker)
// ============================================================================

struct DxgiRegionCapturer {
    region: RecordingRegion,
    crop_x: u32,
    crop_y: u32,
    _device: ID3D11Device,
    context: ID3D11DeviceContext,
    duplication: IDXGIOutputDuplication,
    staging: ID3D11Texture2D,
    last_frame: Vec<u8>,
    has_frame: bool,
}

impl DxgiRegionCapturer {
    fn new(region: RecordingRegion) -> Result<Self, String> {
        let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }
            .map_err(|e| format!("CreateDXGIFactory1 failed: {}", e))?;

        let req_left = region.x;
        let req_top = region.y;
        let req_right = region.x.saturating_add(region.width as i32);
        let req_bottom = region.y.saturating_add(region.height as i32);

        let mut adapter_idx = 0u32;
        let mut matched: Option<(IDXGIAdapter1, IDXGIOutput1, u32, u32)> = None;

        'outer: while let Ok(adapter) = unsafe { factory.EnumAdapters1(adapter_idx) } {
            adapter_idx += 1;
            let mut output_idx = 0u32;
            while let Ok(output) = unsafe { adapter.EnumOutputs(output_idx) } {
                output_idx += 1;
                let Ok(desc) = (unsafe { output.GetDesc() }) else {
                    continue;
                };
                if !desc.AttachedToDesktop.as_bool() {
                    continue;
                }
                let r = desc.DesktopCoordinates;
                if req_left >= r.left
                    && req_top >= r.top
                    && req_right <= r.right
                    && req_bottom <= r.bottom
                {
                    if let Ok(output1) = output.cast::<IDXGIOutput1>() {
                        let crop_x = (req_left - r.left) as u32;
                        let crop_y = (req_top - r.top) as u32;
                        matched = Some((adapter, output1, crop_x, crop_y));
                        break 'outer;
                    }
                }
            }
        }

        let (adapter, output1, crop_x, crop_y) = matched.ok_or_else(|| {
            "Selected region spans multiple monitors or no matching DXGI output found.".to_string()
        })?;

        let mut device_opt: Option<ID3D11Device> = None;
        let mut context_opt: Option<ID3D11DeviceContext> = None;
        let feature_levels = [D3D_FEATURE_LEVEL_11_0];

        unsafe {
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&feature_levels),
                D3D11_SDK_VERSION,
                Some(&mut device_opt),
                None,
                Some(&mut context_opt),
            )
        }
        .map_err(|e| format!("D3D11CreateDevice failed: {}", e))?;

        let device = device_opt.ok_or_else(|| "D3D11 device was null.".to_string())?;
        let context = context_opt.ok_or_else(|| "D3D11 context was null.".to_string())?;

        let duplication = unsafe { output1.DuplicateOutput(&device) }
            .map_err(|e| format!("DuplicateOutput failed: {}", e))?;

        let staging_desc = D3D11_TEXTURE2D_DESC {
            Width: region.width,
            Height: region.height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };

        let mut staging_opt: Option<ID3D11Texture2D> = None;
        unsafe { device.CreateTexture2D(&staging_desc, None, Some(&mut staging_opt)) }
            .map_err(|e| format!("CreateTexture2D staging failed: {}", e))?;
        let staging = staging_opt.ok_or_else(|| "Staging texture was null.".to_string())?;

        let expected = (region.width as usize) * (region.height as usize) * 4;
        Ok(Self {
            region,
            crop_x,
            crop_y,
            _device: device,
            context,
            duplication,
            staging,
            last_frame: vec![0u8; expected],
            has_frame: false,
        })
    }

    fn overlay_cursor(&self, rgba_out: &mut [u8]) {
        let mut ci = CURSORINFO {
            cbSize: std::mem::size_of::<CURSORINFO>() as u32,
            flags: 0,
            hCursor: std::ptr::null_mut(),
            ptScreenPos: windows_sys::Win32::Foundation::POINT { x: 0, y: 0 },
        };
        if unsafe { GetCursorInfo(&mut ci) } != 0 && (ci.flags & CURSOR_SHOWING) != 0 {
            let rel_x = ci.ptScreenPos.x - self.region.x;
            let rel_y = ci.ptScreenPos.y - self.region.y;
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
    }

    fn capture_rgba(&mut self, rgba_out: &mut Vec<u8>) -> Result<(), String> {
        let expected = (self.region.width as usize) * (self.region.height as usize) * 4;
        if rgba_out.len() != expected {
            rgba_out.resize(expected, 255);
        }

        let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut desktop_res = None;
        let timeout_ms = if self.has_frame { 0 } else { 100 };

        let acquire_res = unsafe {
            self.duplication
                .AcquireNextFrame(timeout_ms, &mut frame_info, &mut desktop_res)
        };

        match acquire_res {
            Ok(()) => {
                let copy_result: Result<(), String> = (|| {
                    let res = desktop_res.ok_or_else(|| {
                        "DXGI AcquireNextFrame returned null resource.".to_string()
                    })?;
                    let tex: ID3D11Texture2D = res
                        .cast()
                        .map_err(|e| format!("Failed casting DXGI resource to Texture2D: {}", e))?;

                    let src_box = D3D11_BOX {
                        left: self.crop_x,
                        top: self.crop_y,
                        front: 0,
                        right: self.crop_x + self.region.width,
                        bottom: self.crop_y + self.region.height,
                        back: 1,
                    };

                    unsafe {
                        self.context.CopySubresourceRegion(
                            &self.staging,
                            0,
                            0,
                            0,
                            0,
                            &tex,
                            0,
                            Some(&src_box),
                        );
                    }

                    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                    unsafe {
                        self.context
                            .Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                    }
                    .map_err(|e| format!("D3D11 staging Map failed: {}", e))?;

                    let row_pitch = mapped.RowPitch as usize;
                    let dst_stride = (self.region.width as usize) * 4;
                    let src_base = mapped.pData as *const u8;

                    for y in 0..self.region.height as usize {
                        let src_row = unsafe {
                            std::slice::from_raw_parts(src_base.add(y * row_pitch), dst_stride)
                        };
                        let dst_row = &mut self.last_frame[y * dst_stride..(y + 1) * dst_stride];
                        let (dst_chunks, _) = dst_row.as_chunks_mut::<4>();
                        let (src_chunks, _) = src_row.as_chunks::<4>();
                        for (d, s) in dst_chunks.iter_mut().zip(src_chunks.iter()) {
                            d[0] = s[2];
                            d[1] = s[1];
                            d[2] = s[0];
                            d[3] = 255;
                        }
                    }

                    unsafe {
                        self.context.Unmap(&self.staging, 0);
                    }
                    self.has_frame = true;
                    Ok(())
                })();

                let _ = unsafe { self.duplication.ReleaseFrame() };
                copy_result?;

                rgba_out.copy_from_slice(&self.last_frame);
                self.overlay_cursor(rgba_out);
                Ok(())
            }
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                if self.has_frame {
                    // Screen did not change: reuse last frame with zero GPU readback!
                    rgba_out.copy_from_slice(&self.last_frame);
                    self.overlay_cursor(rgba_out);
                    Ok(())
                } else {
                    Err("DXGI initial frame timeout.".to_string())
                }
            }
            Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                Err("DXGI_ERROR_ACCESS_LOST (display mode or desktop switch).".to_string())
            }
            Err(e) => Err(format!("DXGI AcquireNextFrame failed: {}", e)),
        }
    }
}

impl Drop for DxgiRegionCapturer {
    fn drop(&mut self) {
        self.last_frame.zeroize();
    }
}

// ============================================================================
// Fallback Backend: Hardened Win32 GDI Capturer (Thread-Local DC + Cursor Cache)
// ============================================================================

struct GdiHandles {
    screen_dc: HDC,
    mem_dc: HDC,
    bitmap: HBITMAP,
    old_obj: HGDIOBJ,
    bits_ptr: *const u8,
}

impl Drop for GdiHandles {
    fn drop(&mut self) {
        unsafe {
            if !self.old_obj.is_null() {
                SelectObject(self.mem_dc, self.old_obj);
            }
            if !self.bitmap.is_null() {
                DeleteObject(self.bitmap);
            }
            if !self.mem_dc.is_null() {
                DeleteDC(self.mem_dc);
            }
            if !self.screen_dc.is_null() {
                ReleaseDC(std::ptr::null_mut(), self.screen_dc);
            }
        }
    }
}

pub struct WinGdiRegionCapturer {
    region: RecordingRegion,
    byte_len: usize,
    handles: Option<GdiHandles>,
    has_good_frame: bool,
    // Cache cursor hotspot to avoid 2x GDI HBITMAP alloc/free per frame at 60 FPS!
    cached_cursor: HCURSOR,
    cached_hot_x: i32,
    cached_hot_y: i32,
}

unsafe impl Send for WinGdiRegionCapturer {}

impl WinGdiRegionCapturer {
    pub fn new(region: RecordingRegion) -> Result<Self, String> {
        let byte_len = (region.width as usize) * (region.height as usize) * 4;
        Ok(Self {
            region,
            byte_len,
            handles: None,
            has_good_frame: false,
            cached_cursor: std::ptr::null_mut(),
            cached_hot_x: 0,
            cached_hot_y: 0,
        })
    }

    /// Allocates GDI DCs and DIBSection strictly on the capture thread so `Drop` calls
    /// `ReleaseDC` on the exact same thread (eliminating cross-thread GDI DC leaks).
    fn ensure_handles(&mut self) -> Result<&GdiHandles, String> {
        if self.handles.is_none() {
            let screen_dc = unsafe { GetDC(std::ptr::null_mut()) };
            if screen_dc.is_null() {
                return Err("Failed to acquire Windows desktop DC.".to_string());
            }

            let mem_dc = unsafe { CreateCompatibleDC(screen_dc) };
            if mem_dc.is_null() {
                unsafe { ReleaseDC(std::ptr::null_mut(), screen_dc) };
                return Err("Failed to create compatible GDI DC.".to_string());
            }

            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: self.region.width as i32,
                    biHeight: -(self.region.height as i32), // top-down DIB
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB,
                    biSizeImage: 0,
                    biXPelsPerMeter: 0,
                    biYPelsPerMeter: 0,
                    biClrUsed: 0,
                    biClrImportant: 0,
                },
                bmiColors: [unsafe { std::mem::zeroed() }],
            };

            let mut bits: *mut c_void = std::ptr::null_mut();
            let bitmap = unsafe {
                CreateDIBSection(
                    mem_dc,
                    &bmi,
                    DIB_RGB_COLORS,
                    &mut bits,
                    std::ptr::null_mut(),
                    0,
                )
            };
            if bitmap.is_null() || bits.is_null() {
                unsafe {
                    DeleteDC(mem_dc);
                    ReleaseDC(std::ptr::null_mut(), screen_dc);
                }
                return Err("Failed to create Windows DIB section.".to_string());
            }

            let old_obj = unsafe { SelectObject(mem_dc, bitmap) };
            self.handles = Some(GdiHandles {
                screen_dc,
                mem_dc,
                bitmap,
                old_obj,
                bits_ptr: bits as *const u8,
            });
        }
        self.handles
            .as_ref()
            .ok_or_else(|| "Windows GDI handles unavailable.".to_string())
    }

    fn copy_dib_to_rgba(&self, bits_ptr: *const u8, rgba_out: &mut Vec<u8>) {
        if rgba_out.len() != self.byte_len {
            rgba_out.resize(self.byte_len, 255);
        }
        let src = unsafe { std::slice::from_raw_parts(bits_ptr, self.byte_len) };
        let (dst_chunks, _) = rgba_out.as_chunks_mut::<4>();
        let (src_chunks, _) = src.as_chunks::<4>();
        for (dst_px, src_px) in dst_chunks.iter_mut().zip(src_chunks.iter()) {
            dst_px[0] = src_px[2];
            dst_px[1] = src_px[1];
            dst_px[2] = src_px[0];
            dst_px[3] = 255;
        }
    }

    fn resolve_cursor_hotspot(&mut self, h_cursor: HCURSOR) -> (i32, i32) {
        if h_cursor == self.cached_cursor {
            return (self.cached_hot_x, self.cached_hot_y);
        }
        let mut ii = ICONINFO {
            fIcon: 0,
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: std::ptr::null_mut(),
            hbmColor: std::ptr::null_mut(),
        };
        if unsafe { GetIconInfo(h_cursor, &mut ii) } != 0 {
            self.cached_cursor = h_cursor;
            self.cached_hot_x = ii.xHotspot as i32;
            self.cached_hot_y = ii.yHotspot as i32;
            unsafe {
                if !ii.hbmMask.is_null() {
                    DeleteObject(ii.hbmMask);
                }
                if !ii.hbmColor.is_null() {
                    DeleteObject(ii.hbmColor);
                }
            }
            (self.cached_hot_x, self.cached_hot_y)
        } else {
            (0, 0)
        }
    }
}

impl FrameCapturer for WinGdiRegionCapturer {
    fn dimensions(&self) -> (u32, u32) {
        (self.region.width, self.region.height)
    }

    fn capture_rgba(&mut self, rgba_out: &mut Vec<u8>) -> Result<(), String> {
        let region_x = self.region.x;
        let region_y = self.region.y;
        let region_w = self.region.width as i32;
        let region_h = self.region.height as i32;

        let mut bitblt_ok = {
            let h = self.ensure_handles()?;
            unsafe {
                BitBlt(
                    h.mem_dc,
                    0,
                    0,
                    region_w,
                    region_h,
                    h.screen_dc,
                    region_x,
                    region_y,
                    SRCCOPY,
                ) != 0
            }
        };

        // If BitBlt failed (e.g. UAC / Win+L / display mode change), re-acquire desktop DC once.
        if !bitblt_ok {
            self.handles = None;
            if let Ok(h) = self.ensure_handles() {
                bitblt_ok = unsafe {
                    BitBlt(
                        h.mem_dc,
                        0,
                        0,
                        region_w,
                        region_h,
                        h.screen_dc,
                        region_x,
                        region_y,
                        SRCCOPY,
                    ) != 0
                };
            }
        }

        if !bitblt_ok {
            // If we already have a previous good frame in DIBSection, return error so capture
            // loop grace timer tracks recovery; otherwise fail immediately.
            return Err("Windows BitBlt screen capture failed.".to_string());
        }

        self.has_good_frame = true;

        // Draw live OS mouse cursor using cached hotspot (zero per-frame GDI HBITMAP churn).
        let mut ci = CURSORINFO {
            cbSize: std::mem::size_of::<CURSORINFO>() as u32,
            flags: 0,
            hCursor: std::ptr::null_mut(),
            ptScreenPos: windows_sys::Win32::Foundation::POINT { x: 0, y: 0 },
        };
        if unsafe { GetCursorInfo(&mut ci) } != 0
            && (ci.flags & CURSOR_SHOWING) != 0
            && !ci.hCursor.is_null()
        {
            let (hot_x, hot_y) = self.resolve_cursor_hotspot(ci.hCursor);
            let draw_x = ci.ptScreenPos.x - self.region.x - hot_x;
            let draw_y = ci.ptScreenPos.y - self.region.y - hot_y;
            if let Some(h) = &self.handles {
                unsafe {
                    let _ = DrawIconEx(
                        h.mem_dc,
                        draw_x,
                        draw_y,
                        ci.hCursor,
                        0,
                        0,
                        0,
                        std::ptr::null_mut(),
                        DI_NORMAL,
                    );
                }
            }
        }

        let bits_ptr = self
            .handles
            .as_ref()
            .ok_or_else(|| "Windows GDI handles unavailable.".to_string())?
            .bits_ptr;
        self.copy_dib_to_rgba(bits_ptr, rgba_out);
        Ok(())
    }
}
