//! Cross-platform recording curtain & decoupled outer frame overlay.
//!
//! Renders a translucent dimmed outer curtain + crisp `2px` outer border strictly outside
//! the recorded region on the active monitor so the recorded area stands out clearly:
//! - **Recording**: Dimmed (`#00000099`), crisp red outer border (`#ef4444`), outer clicks
//!   silently blocked without stealing keyboard focus; interior hole is 100% live & clickable.
//! - **Paused**: Softened dim (`#00000040`), amber outer border (`#f59e0b`), outer curtain
//!   becomes click-through so the user can freely switch apps/windows while paused.
//! - **Finalizing**: Slate border (`#64748b`), click-through until recording finishes saving.
//! - **Dim disabled (`dim_outside = false`)**: Only the `2px` outer border is shown (always
//!   click-through), controlled via the Tray menu setting *"Dim Outside While Recording"*.
//!
//! Backends:
//! - **Windows**: Native Win32 4-strip layered curtain + 4-strip opaque border (`0 MB` bitmap
//!   RAM, `0` GPU context, exact physical pixels, stacked below Slint `RecordingBar`).
//! - **Linux X11**: Native XCB 32-bit ARGB + `XShape` curtain (`BOUNDING` + `INPUT` split)
//!   alongside Slint `RecordingBar`.
//! - **Linux Wayland** (auto-cascade):
//!   1. Tier 1 — Native `wlr-layer-shell` (`Layer::Top` curtain + `Layer::Overlay` control bar)
//!      for KDE Plasma 6, Sway, Hyprland, COSMIC, and wlroots compositors.
//!   2. Tier 2 — XWayland `XShape` ARGB curtain + stacked XWayland control bar for GNOME
//!      Wayland (Mutter) when `DISPLAY` is available.
//!   3. Tier 3 — Graceful fallback (`None`), letting `main.rs` show the standalone Slint
//!      `RecordingBar`.

use crate::geometry;
use ab_glyph::{point, Font, FontRef, PxScale, ScaleFont};
use std::sync::{Arc, OnceLock};
use tiny_skia::{FillRule, LineCap, Paint, PathBuilder, Pixmap, Stroke, Transform};

pub const BAR_WIDTH: u32 = 316;
pub const BAR_HEIGHT: u32 = 46;
pub const OUTER_BORDER_PX: u32 = 2;

const EMBEDDED_FONT_BYTES: &[u8] = include_bytes!("../assets/fonts/DejaVuSans.ttf");

/// Visual and input state of the recording curtain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CurtainVisualState {
    Recording,
    Paused,
    ConfirmCancel,
    Finalizing,
}

impl CurtainVisualState {
    #[inline]
    pub const fn as_u8(self) -> u8 {
        match self {
            Self::Recording => 0,
            Self::Paused | Self::ConfirmCancel => 1,
            Self::Finalizing => 2,
        }
    }

    #[inline]
    pub const fn dim_alpha(self) -> u8 {
        match self {
            Self::Recording => 0x99,                    // ~60%
            Self::Paused | Self::ConfirmCancel => 0x40, // ~25%
            Self::Finalizing => 0x55,                   // ~33%
        }
    }

    #[inline]
    pub const fn border_rgb(self) -> (u8, u8, u8) {
        match self {
            Self::Recording => (0xEF, 0x44, 0x44), // #ef4444
            Self::Paused | Self::ConfirmCancel => (0xF5, 0x9E, 0x0B), // #f59e0b
            Self::Finalizing => (0x64, 0x74, 0x8B), // #64748b
        }
    }

    #[inline]
    pub const fn blocks_outside_clicks(self) -> bool {
        matches!(self, Self::Recording)
    }

    #[inline]
    pub const fn dim_argb32_premul(self) -> u32 {
        (self.dim_alpha() as u32) << 24
    }

    #[inline]
    pub const fn border_argb32(self) -> u32 {
        let (r, g, b) = self.border_rgb();
        0xFF00_0000 | ((r as u32) << 16) | ((g as u32) << 8) | (b as u32)
    }
}

/// Active monitor bounds and inner recording hole (relative to monitor origin).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CurtainGeometry {
    pub monitor_x: i32,
    pub monitor_y: i32,
    pub monitor_w: u32,
    pub monitor_h: u32,
    pub hole_x: i32,
    pub hole_y: i32,
    pub hole_w: u32,
    pub hole_h: u32,
}

/// Callbacks invoked by backends that host their own native control bar (Wayland Tier 1 / Tier 2).
#[derive(Clone)]
pub struct RecordingBarCallbacks {
    pub on_pause: Arc<dyn Fn() + Send + Sync>,
    pub on_stop: Arc<dyn Fn() + Send + Sync>,
    pub on_cancel: Arc<dyn Fn() + Send + Sync>,
    pub on_confirm_discard: Arc<dyn Fn() + Send + Sync>,
    pub on_confirm_back: Arc<dyn Fn() + Send + Sync>,
}

/// Interactive regions inside the `316×46` native recording control bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BarButton {
    None,
    DragArea,
    Pause,
    Stop,
    Cancel,
    ConfirmSave,
    ConfirmDelete,
    ConfirmBack,
}

/// Pure hit-testing for the `316×46` native recording control bar in normal recording/paused mode.
pub fn hit_test_bar_button(x: f32, y: f32) -> BarButton {
    hit_test_bar_button_for_state(x, y, CurtainVisualState::Recording)
}

/// Pure state-aware hit-testing for the `316×46` native recording control bar.
pub fn hit_test_bar_button_for_state(x: f32, y: f32, state: CurtainVisualState) -> BarButton {
    if !(0.0..=BAR_WIDTH as f32).contains(&x) || !(0.0..=BAR_HEIGHT as f32).contains(&y) {
        return BarButton::None;
    }
    if state == CurtainVisualState::ConfirmCancel {
        if (8.0..=38.0).contains(&y) {
            if (112.0..=170.0).contains(&x) {
                return BarButton::ConfirmSave;
            }
            if (176.0..=240.0).contains(&x) {
                return BarButton::ConfirmDelete;
            }
            if (246.0..=308.0).contains(&x) {
                return BarButton::ConfirmBack;
            }
        }
        return if x < 106.0 {
            BarButton::DragArea
        } else {
            BarButton::None
        };
    }
    if (8.0..=38.0).contains(&y) {
        if (174.0..=208.0).contains(&x) {
            return BarButton::Pause;
        }
        if (214.0..=274.0).contains(&x) {
            return BarButton::Stop;
        }
        if (280.0..=308.0).contains(&x) {
            return BarButton::Cancel;
        }
    }
    if x < 166.0 {
        BarButton::DragArea
    } else {
        BarButton::None
    }
}

fn bar_font() -> Option<&'static FontRef<'static>> {
    static FONT: OnceLock<Option<FontRef<'static>>> = OnceLock::new();
    FONT.get_or_init(|| FontRef::try_from_slice(EMBEDDED_FONT_BYTES).ok())
        .as_ref()
}

fn rounded_rect_path(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<tiny_skia::Path> {
    let r = r.min(w * 0.5).min(h * 0.5).max(0.0);
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.quad_to(x + w, y, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.quad_to(x + w, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.quad_to(x, y + h, x, y + h - r);
    pb.line_to(x, y + r);
    pb.quad_to(x, y, x + r, y);
    pb.close();
    pb.finish()
}

fn draw_text_on_pixmap(
    pixmap: &mut Pixmap,
    text: &str,
    x: f32,
    baseline_y: f32,
    px_size: f32,
    rgba: [u8; 4],
) {
    let Some(font) = bar_font() else {
        return;
    };
    let scale = PxScale::from(px_size);
    let scaled = font.as_scaled(scale);
    let pw = pixmap.width() as i32;
    let ph = pixmap.height() as i32;
    let data = pixmap.data_mut();

    let mut pen_x = x;
    let mut prev: Option<ab_glyph::GlyphId> = None;
    for ch in text.chars() {
        let gid = font.glyph_id(ch);
        if let Some(p) = prev {
            pen_x += scaled.kern(p, gid);
        }
        prev = Some(gid);
        let glyph = gid.with_scale_and_position(scale, point(pen_x, baseline_y));
        if let Some(outlined) = font.outline_glyph(glyph) {
            let bounds = outlined.px_bounds();
            let ox = bounds.min.x.floor() as i32;
            let oy = bounds.min.y.floor() as i32;
            outlined.draw(|gx, gy, cov| {
                let px = ox + gx as i32;
                let py = oy + gy as i32;
                if px < 0 || py < 0 || px >= pw || py >= ph {
                    return;
                }
                let src_a = (cov * f32::from(rgba[3]) / 255.0).clamp(0.0, 1.0);
                if src_a <= 0.001 {
                    return;
                }
                let idx = ((py as usize) * (pw as usize) + (px as usize)) * 4;
                // Pixmap stores premultiplied RGBA
                let inv_a = 1.0 - src_a;
                let sr = f32::from(rgba[0]) * src_a;
                let sg = f32::from(rgba[1]) * src_a;
                let sb = f32::from(rgba[2]) * src_a;
                data[idx] = (sr + f32::from(data[idx]) * inv_a).clamp(0.0, 255.0) as u8;
                data[idx + 1] = (sg + f32::from(data[idx + 1]) * inv_a).clamp(0.0, 255.0) as u8;
                data[idx + 2] = (sb + f32::from(data[idx + 2]) * inv_a).clamp(0.0, 255.0) as u8;
                data[idx + 3] =
                    (src_a * 255.0 + f32::from(data[idx + 3]) * inv_a).clamp(0.0, 255.0) as u8;
            });
        }
        pen_x += scaled.h_advance(gid);
    }
}

fn measure_text_width(text: &str, px_size: f32) -> f32 {
    let Some(font) = bar_font() else {
        return text.len() as f32 * px_size * 0.55;
    };
    let scaled = font.as_scaled(PxScale::from(px_size));
    let mut w = 0.0_f32;
    let mut prev = None;
    for ch in text.chars() {
        let gid = font.glyph_id(ch);
        if let Some(p) = prev {
            w += scaled.kern(p, gid);
        }
        prev = Some(gid);
        w += scaled.h_advance(gid);
    }
    w
}

/// Renders the sleek `316×46` Frem recording control bar into a premultiplied BGRA8888
/// pixel buffer (`BAR_WIDTH * BAR_HEIGHT * 4` bytes) suitable for both Wayland `WL_SHM`
/// (`ARGB8888`) and X11/XWayland 32-bit `ZPixmap`.
pub fn render_recording_bar_bgra(
    elapsed: &str,
    fps_text: &str,
    state: CurtainVisualState,
    hover: BarButton,
    pressed: BarButton,
    out_bgra: &mut Vec<u8>,
) {
    let expected = (BAR_WIDTH as usize) * (BAR_HEIGHT as usize) * 4;
    if out_bgra.len() != expected {
        out_bgra.resize(expected, 0);
    }
    let Some(mut pixmap) = Pixmap::new(BAR_WIDTH, BAR_HEIGHT) else {
        return;
    };

    let (br, bg, bb) = state.border_rgb();
    let is_finalizing = state == CurtainVisualState::Finalizing;
    let is_paused = state == CurtainVisualState::Paused;

    // 1. Pill background + outer border
    if let Some(bg_path) = rounded_rect_path(
        1.0,
        1.0,
        BAR_WIDTH as f32 - 2.0,
        BAR_HEIGHT as f32 - 2.0,
        10.0,
    ) {
        let mut paint = Paint::default();
        paint.set_color_rgba8(0x14, 0x18, 0x21, 0xF5);
        paint.anti_alias = true;
        pixmap.fill_path(
            &bg_path,
            &paint,
            FillRule::Winding,
            Transform::identity(),
            None,
        );

        let mut border_paint = Paint::default();
        border_paint.set_color_rgba8(br, bg, bb, 0xFF);
        border_paint.anti_alias = true;
        let stroke = Stroke {
            width: 1.5,
            ..Stroke::default()
        };
        pixmap.stroke_path(
            &bg_path,
            &border_paint,
            &stroke,
            Transform::identity(),
            None,
        );
    }

    // 2. Inline Confirm Cancel layout: ● Cancel?  [Save] [Delete] [Back]
    if state == CurtainVisualState::ConfirmCancel {
        if let Some(dot_path) = PathBuilder::from_circle(16.0, 23.0, 4.5) {
            let mut paint = Paint::default();
            paint.set_color_rgba8(0xF5, 0x9E, 0x0B, 0xFF);
            paint.anti_alias = true;
            pixmap.fill_path(
                &dot_path,
                &paint,
                FillRule::Winding,
                Transform::identity(),
                None,
            );
        }
        draw_text_on_pixmap(
            &mut pixmap,
            "Cancel?",
            27.0,
            28.0,
            13.0,
            [0xFB, 0xBF, 0x24, 0xFF],
        );

        // Save button (112..170, 8..38)
        if let Some(p) = rounded_rect_path(112.0, 8.0, 58.0, 30.0, 6.0) {
            let mut paint = Paint::default();
            let col = if pressed == BarButton::ConfirmSave {
                (0x04, 0x78, 0x57, 0xFF)
            } else if hover == BarButton::ConfirmSave {
                (0x05, 0x96, 0x69, 0xFF)
            } else {
                (0x10, 0xB9, 0x81, 0xFF)
            };
            paint.set_color_rgba8(col.0, col.1, col.2, col.3);
            paint.anti_alias = true;
            pixmap.fill_path(&p, &paint, FillRule::Winding, Transform::identity(), None);
        }
        let save_tw = measure_text_width("Save", 12.0);
        draw_text_on_pixmap(
            &mut pixmap,
            "Save",
            112.0 + (58.0 - save_tw) * 0.5,
            27.5,
            12.0,
            [0xFF, 0xFF, 0xFF, 0xFF],
        );

        // Delete button (176..240, 8..38)
        if let Some(p) = rounded_rect_path(176.0, 8.0, 64.0, 30.0, 6.0) {
            let mut paint = Paint::default();
            let col = if pressed == BarButton::ConfirmDelete {
                (0xB9, 0x1C, 0x1C, 0xFF)
            } else if hover == BarButton::ConfirmDelete {
                (0xDC, 0x26, 0x26, 0xFF)
            } else {
                (0xEF, 0x44, 0x44, 0xFF)
            };
            paint.set_color_rgba8(col.0, col.1, col.2, col.3);
            paint.anti_alias = true;
            pixmap.fill_path(&p, &paint, FillRule::Winding, Transform::identity(), None);
        }
        let del_tw = measure_text_width("Delete", 12.0);
        draw_text_on_pixmap(
            &mut pixmap,
            "Delete",
            176.0 + (64.0 - del_tw) * 0.5,
            27.5,
            12.0,
            [0xFF, 0xFF, 0xFF, 0xFF],
        );

        // Back button (246..308, 8..38)
        if let Some(p) = rounded_rect_path(246.0, 8.0, 62.0, 30.0, 6.0) {
            let mut paint = Paint::default();
            let col = if pressed == BarButton::ConfirmBack {
                (0x47, 0x55, 0x69, 0xFF)
            } else if hover == BarButton::ConfirmBack {
                (0x33, 0x41, 0x55, 0xFF)
            } else {
                (0x1E, 0x29, 0x3B, 0xFF)
            };
            paint.set_color_rgba8(col.0, col.1, col.2, col.3);
            paint.anti_alias = true;
            pixmap.fill_path(&p, &paint, FillRule::Winding, Transform::identity(), None);

            let mut bp = Paint::default();
            bp.set_color_rgba8(0x47, 0x55, 0x69, 0xFF);
            bp.anti_alias = true;
            pixmap.stroke_path(
                &p,
                &bp,
                &Stroke {
                    width: 1.0,
                    ..Stroke::default()
                },
                Transform::identity(),
                None,
            );
        }
        let back_tw = measure_text_width("Back", 12.0);
        draw_text_on_pixmap(
            &mut pixmap,
            "Back",
            246.0 + (62.0 - back_tw) * 0.5,
            27.5,
            12.0,
            [0xE2, 0xE8, 0xF0, 0xFF],
        );

        let src = pixmap.data();
        for (dst_px, src_px) in out_bgra
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(src.as_chunks::<4>().0.iter())
        {
            dst_px[0] = src_px[2];
            dst_px[1] = src_px[1];
            dst_px[2] = src_px[0];
            dst_px[3] = src_px[3];
        }
        return;
    }

    // 2. Status dot (x=17, y=23, r=5)
    if let Some(dot_path) = PathBuilder::from_circle(17.0, 23.0, 5.0) {
        let mut paint = Paint::default();
        if is_finalizing {
            paint.set_color_rgba8(0x94, 0xA3, 0xB8, 0xFF);
        } else {
            paint.set_color_rgba8(br, bg, bb, 0xFF);
        }
        paint.anti_alias = true;
        pixmap.fill_path(
            &dot_path,
            &paint,
            FillRule::Winding,
            Transform::identity(),
            None,
        );
    }

    // 3. Elapsed time / Saving... text
    let label = if is_finalizing { "Saving..." } else { elapsed };
    draw_text_on_pixmap(
        &mut pixmap,
        label,
        30.0,
        28.0,
        14.5,
        [0xF8, 0xFA, 0xFC, 0xFF],
    );

    // 4. FPS badge pill
    let fps_w = (measure_text_width(fps_text, 10.5) + 12.0).clamp(42.0, 62.0);
    let fps_x = 96.0;
    if let Some(fps_path) = rounded_rect_path(fps_x, 13.0, fps_w, 20.0, 4.0) {
        let mut paint = Paint::default();
        paint.set_color_rgba8(0x1E, 0x29, 0x3B, 0xFF);
        paint.anti_alias = true;
        pixmap.fill_path(
            &fps_path,
            &paint,
            FillRule::Winding,
            Transform::identity(),
            None,
        );
        let mut bp = Paint::default();
        bp.set_color_rgba8(0x33, 0x41, 0x55, 0xFF);
        bp.anti_alias = true;
        pixmap.stroke_path(
            &fps_path,
            &bp,
            &Stroke {
                width: 1.0,
                ..Stroke::default()
            },
            Transform::identity(),
            None,
        );
    }
    let tw = measure_text_width(fps_text, 10.5);
    draw_text_on_pixmap(
        &mut pixmap,
        fps_text,
        fps_x + (fps_w - tw) * 0.5,
        26.5,
        10.5,
        [0x94, 0xA3, 0xB8, 0xFF],
    );

    // 5. Pause / Resume button (174..208, 8..38)
    if let Some(p_path) = rounded_rect_path(174.0, 8.0, 34.0, 30.0, 6.0) {
        let mut paint = Paint::default();
        let bg_col = if is_finalizing {
            (0x1E, 0x29, 0x3B, 0x88)
        } else if pressed == BarButton::Pause {
            (0x47, 0x55, 0x69, 0xFF)
        } else if hover == BarButton::Pause {
            (0x33, 0x41, 0x55, 0xFF)
        } else {
            (0x1E, 0x29, 0x3B, 0xFF)
        };
        paint.set_color_rgba8(bg_col.0, bg_col.1, bg_col.2, bg_col.3);
        paint.anti_alias = true;
        pixmap.fill_path(
            &p_path,
            &paint,
            FillRule::Winding,
            Transform::identity(),
            None,
        );

        let mut bp = Paint::default();
        if is_paused {
            bp.set_color_rgba8(0xF5, 0x9E, 0x0B, 0xFF);
        } else {
            bp.set_color_rgba8(0x47, 0x55, 0x69, 0xFF);
        }
        bp.anti_alias = true;
        pixmap.stroke_path(
            &p_path,
            &bp,
            &Stroke {
                width: 1.0,
                ..Stroke::default()
            },
            Transform::identity(),
            None,
        );
    }

    // Vector Pause / Play glyph inside Pause button
    {
        let mut gp = Paint::default();
        if is_finalizing {
            gp.set_color_rgba8(0x64, 0x74, 0x8B, 0xFF);
        } else if is_paused {
            gp.set_color_rgba8(0xFB, 0xBF, 0x24, 0xFF);
        } else {
            gp.set_color_rgba8(0xE2, 0xE8, 0xF0, 0xFF);
        }
        gp.anti_alias = true;
        if is_paused {
            let mut pb = PathBuilder::new();
            pb.move_to(187.5, 17.5);
            pb.line_to(197.0, 23.0);
            pb.line_to(187.5, 28.5);
            pb.close();
            if let Some(tri) = pb.finish() {
                pixmap.fill_path(&tri, &gp, FillRule::Winding, Transform::identity(), None);
            }
        } else {
            if let Some(r1) = rounded_rect_path(186.5, 17.5, 3.2, 11.0, 1.0) {
                pixmap.fill_path(&r1, &gp, FillRule::Winding, Transform::identity(), None);
            }
            if let Some(r2) = rounded_rect_path(192.3, 17.5, 3.2, 11.0, 1.0) {
                pixmap.fill_path(&r2, &gp, FillRule::Winding, Transform::identity(), None);
            }
        }
    }

    // 6. Stop button (214..274, 8..38)
    if let Some(s_path) = rounded_rect_path(214.0, 8.0, 60.0, 30.0, 6.0) {
        let mut paint = Paint::default();
        let bg_col = if is_finalizing {
            (0x7F, 0x1D, 0x1D, 0xFF)
        } else if pressed == BarButton::Stop {
            (0xB9, 0x1C, 0x1C, 0xFF)
        } else if hover == BarButton::Stop {
            (0xDC, 0x26, 0x26, 0xFF)
        } else {
            (0xEF, 0x44, 0x44, 0xFF)
        };
        paint.set_color_rgba8(bg_col.0, bg_col.1, bg_col.2, bg_col.3);
        paint.anti_alias = true;
        pixmap.fill_path(
            &s_path,
            &paint,
            FillRule::Winding,
            Transform::identity(),
            None,
        );
    }
    let stop_lbl = if is_finalizing { "..." } else { "Stop" };
    let stop_tw = measure_text_width(stop_lbl, 12.5);
    draw_text_on_pixmap(
        &mut pixmap,
        stop_lbl,
        214.0 + (60.0 - stop_tw) * 0.5,
        27.5,
        12.5,
        [0xFF, 0xFF, 0xFF, 0xFF],
    );

    // 7. Cancel button (280..308, 8..38)
    if !is_finalizing && (hover == BarButton::Cancel || pressed == BarButton::Cancel) {
        if let Some(c_path) = rounded_rect_path(280.0, 8.0, 28.0, 30.0, 6.0) {
            let mut paint = Paint::default();
            let a = if pressed == BarButton::Cancel {
                0x55
            } else {
                0x33
            };
            paint.set_color_rgba8(0xEF, 0x44, 0x44, a);
            paint.anti_alias = true;
            pixmap.fill_path(
                &c_path,
                &paint,
                FillRule::Winding,
                Transform::identity(),
                None,
            );
        }
    }
    {
        let mut xp = Paint::default();
        if is_finalizing {
            xp.set_color_rgba8(0x47, 0x55, 0x69, 0xFF);
        } else if hover == BarButton::Cancel {
            xp.set_color_rgba8(0xF8, 0x71, 0x71, 0xFF);
        } else {
            xp.set_color_rgba8(0x94, 0xA3, 0xB8, 0xFF);
        }
        xp.anti_alias = true;
        let stroke = Stroke {
            width: 1.8,
            line_cap: LineCap::Round,
            ..Stroke::default()
        };
        let mut pb = PathBuilder::new();
        pb.move_to(289.5, 18.5);
        pb.line_to(298.5, 27.5);
        pb.move_to(298.5, 18.5);
        pb.line_to(289.5, 27.5);
        if let Some(cross) = pb.finish() {
            pixmap.stroke_path(&cross, &xp, &stroke, Transform::identity(), None);
        }
    }

    // Convert premultiplied RGBA -> premultiplied BGRA
    let src = pixmap.data();
    for (dst_px, src_px) in out_bgra
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(src.as_chunks::<4>().0.iter())
    {
        dst_px[0] = src_px[2];
        dst_px[1] = src_px[1];
        dst_px[2] = src_px[0];
        dst_px[3] = src_px[3];
    }
}

/// Unified RAII handle to the active platform recording curtain.
pub struct RecordingCurtain {
    inner: CurtainInner,
}

enum CurtainInner {
    #[cfg(target_os = "windows")]
    Windows(crate::windows_platform::WinRecordingCurtain),
    #[cfg(target_os = "linux")]
    LinuxWaylandLayerShell(linux_wl::WaylandLayerShellCurtain),
    #[cfg(target_os = "linux")]
    LinuxX11(linux_x11::X11RecordingCurtain),
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    Unsupported,
}

impl RecordingCurtain {
    /// Spawns the best available native recording curtain for the current platform and session.
    /// Returns `None` if the selected area covers 100% of the monitor (no outside region) or
    /// if no overlay backend is available (e.g., pure Wayland GNOME without XWayland).
    pub fn spawn(
        geom: CurtainGeometry,
        dim_outside: bool,
        fps: u32,
        callbacks: Option<RecordingBarCallbacks>,
    ) -> Option<Self> {
        let curtain_rects = geometry::compute_cutout_curtain_rects(
            geom.monitor_w,
            geom.monitor_h,
            geom.hole_x,
            geom.hole_y,
            geom.hole_w,
            geom.hole_h,
        );
        let border_rects = geometry::compute_outer_border_rects(
            geom.monitor_w,
            geom.monitor_h,
            geom.hole_x,
            geom.hole_y,
            geom.hole_w,
            geom.hole_h,
            OUTER_BORDER_PX,
        );
        if (!dim_outside || curtain_rects.is_empty()) && border_rects.is_empty() {
            return None;
        }

        #[cfg(target_os = "windows")]
        {
            let _ = (fps, callbacks);
            let win = crate::windows_platform::WinRecordingCurtain::spawn(
                geom.monitor_x,
                geom.monitor_y,
                curtain_rects,
                border_rects,
                dim_outside,
            )?;
            Some(Self {
                inner: CurtainInner::Windows(win),
            })
        }

        #[cfg(target_os = "linux")]
        {
            let is_wayland = crate::linux_desktop::is_wayland_session();
            if is_wayland {
                // Tier 1: Native wlr-layer-shell (KDE Plasma 6, Sway, Hyprland, COSMIC, wlroots)
                if let Some(cb) = callbacks.clone() {
                    if let Some(wl) =
                        linux_wl::WaylandLayerShellCurtain::spawn(geom, dim_outside, fps, cb)
                    {
                        return Some(Self {
                            inner: CurtainInner::LinuxWaylandLayerShell(wl),
                        });
                    }
                }
                // Tier 2: GNOME Wayland (Mutter) XWayland XShape ARGB curtain + stacked control bar
                if let Some(x11) =
                    linux_x11::X11RecordingCurtain::spawn(geom, dim_outside, fps, true, callbacks)
                {
                    return Some(Self {
                        inner: CurtainInner::LinuxX11(x11),
                    });
                }
                // Tier 3: Pure Wayland without layer-shell or XWayland -> standalone RecordingBar
                None
            } else {
                // Native Linux X11: decoupled XShape ARGB curtain alongside Slint RecordingBar
                if let Some(x11) =
                    linux_x11::X11RecordingCurtain::spawn(geom, dim_outside, fps, false, None)
                {
                    return Some(Self {
                        inner: CurtainInner::LinuxX11(x11),
                    });
                }
                None
            }
        }

        #[cfg(not(any(target_os = "windows", target_os = "linux")))]
        {
            let _ = (fps, callbacks);
            None
        }
    }

    /// Returns `true` if this backend renders and manages its own always-on-top control bar
    /// (Wayland `wlr-layer-shell` Tier 1 and GNOME XWayland Tier 2), so `main.rs` should NOT
    /// spawn a duplicate Slint `RecordingBar`.
    pub fn owns_control_bar(&self) -> bool {
        match &self.inner {
            #[cfg(target_os = "windows")]
            CurtainInner::Windows(_) => false,
            #[cfg(target_os = "linux")]
            CurtainInner::LinuxWaylandLayerShell(_) => true,
            #[cfg(target_os = "linux")]
            CurtainInner::LinuxX11(x11) => x11.owns_control_bar(),
            #[cfg(not(any(target_os = "windows", target_os = "linux")))]
            CurtainInner::Unsupported => false,
        }
    }

    /// Updates visual + input state (`Recording` / `Paused` / `Finalizing`).
    pub fn set_state(&self, state: CurtainVisualState) {
        match &self.inner {
            #[cfg(target_os = "windows")]
            CurtainInner::Windows(w) => w.set_state_code(state.as_u8()),
            #[cfg(target_os = "linux")]
            CurtainInner::LinuxWaylandLayerShell(wl) => wl.set_state(state),
            #[cfg(target_os = "linux")]
            CurtainInner::LinuxX11(x11) => x11.set_state(state),
            #[cfg(not(any(target_os = "windows", target_os = "linux")))]
            CurtainInner::Unsupported => {}
        }
    }

    /// Updates the elapsed timer string on backends that own their native control bar.
    pub fn set_elapsed(&self, elapsed: &str) {
        #[cfg(not(target_os = "linux"))]
        let _ = elapsed;
        match &self.inner {
            #[cfg(target_os = "windows")]
            CurtainInner::Windows(_) => {}
            #[cfg(target_os = "linux")]
            CurtainInner::LinuxWaylandLayerShell(wl) => wl.set_elapsed(elapsed),
            #[cfg(target_os = "linux")]
            CurtainInner::LinuxX11(x11) => x11.set_elapsed(elapsed),
            #[cfg(not(any(target_os = "windows", target_os = "linux")))]
            CurtainInner::Unsupported => {}
        }
    }

    /// Ensures the curtain stays strictly below the floating Slint `RecordingBar` in Z-order.
    pub fn sync_below_bar_window(&self, bar_window: &slint::Window) {
        match &self.inner {
            #[cfg(target_os = "windows")]
            CurtainInner::Windows(w) => w.sync_below_slint_bar(bar_window),
            #[cfg(target_os = "linux")]
            CurtainInner::LinuxWaylandLayerShell(_) | CurtainInner::LinuxX11(_) => {
                let _ = bar_window;
            }
            #[cfg(not(any(target_os = "windows", target_os = "linux")))]
            CurtainInner::Unsupported => {
                let _ = bar_window;
            }
        }
    }
}

// =============================================================================
// Linux Backend 1: Native Wayland `wlr-layer-shell` (KDE/Sway/Hyprland/wlroots)
// =============================================================================
#[cfg(target_os = "linux")]
mod linux_wl {
    use super::*;
    use parking_lot::Mutex;
    use std::fs::{File, OpenOptions};
    use std::io::{Seek, SeekFrom, Write};
    use std::os::fd::{AsFd, AsRawFd};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::time::{Duration, Instant};
    use wayland_client::protocol::{
        wl_buffer, wl_compositor, wl_output, wl_pointer, wl_region, wl_registry, wl_seat, wl_shm,
        wl_shm_pool, wl_surface,
    };
    use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum};
    use wayland_protocols_wlr::layer_shell::v1::client::{
        zwlr_layer_shell_v1, zwlr_layer_surface_v1,
    };

    const BTN_LEFT: u32 = 0x110;
    static SHM_SEQ: AtomicU64 = AtomicU64::new(1);

    #[repr(C)]
    struct PollFd {
        fd: i32,
        events: i16,
        revents: i16,
    }
    const POLLIN: i16 = 0x0001;

    extern "C" {
        fn poll(fds: *mut PollFd, nfds: u64, timeout: i32) -> i32;
    }

    struct SharedWlControl {
        state: CurtainVisualState,
        elapsed: String,
        curtain_dirty: bool,
        bar_dirty: bool,
    }

    pub struct WaylandLayerShellCurtain {
        shared: Arc<Mutex<SharedWlControl>>,
        quit: Arc<AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl WaylandLayerShellCurtain {
        pub fn spawn(
            geom: CurtainGeometry,
            dim_outside: bool,
            fps: u32,
            callbacks: RecordingBarCallbacks,
        ) -> Option<Self> {
            let shared = Arc::new(Mutex::new(SharedWlControl {
                state: CurtainVisualState::Recording,
                elapsed: "00:00".to_string(),
                curtain_dirty: false,
                bar_dirty: false,
            }));
            let quit = Arc::new(AtomicBool::new(false));
            let shared_bg = shared.clone();
            let quit_bg = quit.clone();
            let (tx, rx) = std::sync::mpsc::sync_channel::<bool>(1);

            let thread = std::thread::Builder::new()
                .name("frem-wl-curtain".into())
                .spawn(move || {
                    run_layer_shell_thread(
                        geom,
                        dim_outside,
                        fps,
                        callbacks,
                        shared_bg,
                        quit_bg,
                        tx,
                    );
                })
                .ok()?;

            match rx.recv_timeout(Duration::from_secs(2)) {
                Ok(true) => Some(Self {
                    shared,
                    quit,
                    thread: Some(thread),
                }),
                _ => {
                    quit.store(true, Ordering::SeqCst);
                    let _ = thread.join();
                    None
                }
            }
        }

        pub fn set_state(&self, state: CurtainVisualState) {
            let mut guard = self.shared.lock();
            if guard.state != state {
                guard.state = state;
                guard.curtain_dirty = true;
                guard.bar_dirty = true;
            }
        }

        pub fn set_elapsed(&self, elapsed: &str) {
            let mut guard = self.shared.lock();
            if guard.elapsed != elapsed {
                guard.elapsed.clear();
                guard.elapsed.push_str(elapsed);
                guard.bar_dirty = true;
            }
        }
    }

    impl Drop for WaylandLayerShellCurtain {
        fn drop(&mut self) {
            self.quit.store(true, Ordering::SeqCst);
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
            }
        }
    }

    fn create_shm_file(size: usize) -> Option<File> {
        let pid = std::process::id();
        let base_dirs = [std::path::PathBuf::from("/dev/shm"), std::env::temp_dir()];
        for dir in base_dirs {
            if !dir.is_dir() {
                continue;
            }
            for _ in 0..16 {
                let seq = SHM_SEQ.fetch_add(1, Ordering::Relaxed);
                let path = dir.join(format!("frem_wl_shm_{}_{}", pid, seq));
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

    struct ShmBufferHolder {
        _file: File,
        pool: wl_shm_pool::WlShmPool,
        buffer: wl_buffer::WlBuffer,
    }

    impl Drop for ShmBufferHolder {
        fn drop(&mut self) {
            self.buffer.destroy();
            self.pool.destroy();
        }
    }

    fn upload_bgra_shm(
        shm: &wl_shm::WlShm,
        qh: &QueueHandle<WlState>,
        width: u32,
        height: u32,
        bgra: &[u8],
    ) -> Option<ShmBufferHolder> {
        if width == 0 || height == 0 || bgra.len() < (width as usize) * (height as usize) * 4 {
            return None;
        }
        let byte_len = (width as usize) * (height as usize) * 4;
        let mut file = create_shm_file(byte_len)?;
        file.seek(SeekFrom::Start(0)).ok()?;
        file.write_all(&bgra[..byte_len]).ok()?;
        let pool = shm.create_pool(file.as_fd(), byte_len as i32, qh, ());
        let buffer = pool.create_buffer(
            0,
            width as i32,
            height as i32,
            (width * 4) as i32,
            wl_shm::Format::Argb8888,
            qh,
            (),
        );
        Some(ShmBufferHolder {
            _file: file,
            pool,
            buffer,
        })
    }

    struct WlOutputEntry {
        output: wl_output::WlOutput,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    }

    struct WlState {
        compositor: Option<wl_compositor::WlCompositor>,
        shm: Option<wl_shm::WlShm>,
        layer_shell: Option<zwlr_layer_shell_v1::ZwlrLayerShellV1>,
        seat: Option<wl_seat::WlSeat>,
        pointer: Option<wl_pointer::WlPointer>,
        outputs: Vec<WlOutputEntry>,

        curtain_surface: Option<wl_surface::WlSurface>,
        curtain_layer: Option<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1>,
        curtain_configured: bool,
        curtain_w: u32,
        curtain_h: u32,
        curtain_buf: Option<ShmBufferHolder>,

        bar_surface: Option<wl_surface::WlSurface>,
        bar_layer: Option<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1>,
        bar_configured: bool,
        bar_buf: Option<ShmBufferHolder>,

        pointer_on_bar: bool,
        pointer_x: f32,
        pointer_y: f32,
        hover_btn: BarButton,
        pressed_btn: BarButton,
        bar_needs_redraw: bool,

        callbacks: RecordingBarCallbacks,
        visual_state: CurtainVisualState,
        closed: bool,
    }

    impl Dispatch<wl_registry::WlRegistry, ()> for WlState {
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
                    "wl_compositor" if state.compositor.is_none() => {
                        state.compositor =
                            Some(registry.bind::<wl_compositor::WlCompositor, _, _>(
                                name,
                                version.min(4),
                                qh,
                                (),
                            ));
                    }
                    "wl_shm" if state.shm.is_none() => {
                        state.shm = Some(registry.bind::<wl_shm::WlShm, _, _>(name, 1, qh, ()));
                    }
                    "zwlr_layer_shell_v1" if state.layer_shell.is_none() => {
                        state.layer_shell = Some(
                            registry.bind::<zwlr_layer_shell_v1::ZwlrLayerShellV1, _, _>(
                                name,
                                version.min(4),
                                qh,
                                (),
                            ),
                        );
                    }
                    "wl_seat" if state.seat.is_none() => {
                        state.seat = Some(registry.bind::<wl_seat::WlSeat, _, _>(
                            name,
                            version.min(5),
                            qh,
                            (),
                        ));
                    }
                    "wl_output" => {
                        let idx = state.outputs.len();
                        let out = registry.bind::<wl_output::WlOutput, _, _>(
                            name,
                            version.min(4),
                            qh,
                            idx,
                        );
                        state.outputs.push(WlOutputEntry {
                            output: out,
                            x: 0,
                            y: 0,
                            width: 0,
                            height: 0,
                        });
                    }
                    _ => {}
                }
            }
        }
    }

    impl Dispatch<wl_compositor::WlCompositor, ()> for WlState {
        fn event(
            _: &mut Self,
            _: &wl_compositor::WlCompositor,
            _: wl_compositor::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    impl Dispatch<wl_shm::WlShm, ()> for WlState {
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

    impl Dispatch<wl_shm_pool::WlShmPool, ()> for WlState {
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

    impl Dispatch<wl_buffer::WlBuffer, ()> for WlState {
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

    impl Dispatch<wl_surface::WlSurface, ()> for WlState {
        fn event(
            _: &mut Self,
            _: &wl_surface::WlSurface,
            _: wl_surface::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    impl Dispatch<wl_region::WlRegion, ()> for WlState {
        fn event(
            _: &mut Self,
            _: &wl_region::WlRegion,
            _: wl_region::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    impl Dispatch<wl_output::WlOutput, usize> for WlState {
        fn event(
            state: &mut Self,
            _: &wl_output::WlOutput,
            event: wl_output::Event,
            idx: &usize,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            let Some(entry) = state.outputs.get_mut(*idx) else {
                return;
            };
            match event {
                wl_output::Event::Geometry { x, y, .. } => {
                    entry.x = x;
                    entry.y = y;
                }
                wl_output::Event::Mode {
                    flags,
                    width,
                    height,
                    ..
                } => {
                    if let WEnum::Value(mode_flags) = flags {
                        if mode_flags.contains(wl_output::Mode::Current) {
                            entry.width = width;
                            entry.height = height;
                        }
                    } else if entry.width == 0 {
                        entry.width = width;
                        entry.height = height;
                    }
                }
                _ => {}
            }
        }
    }

    impl Dispatch<zwlr_layer_shell_v1::ZwlrLayerShellV1, ()> for WlState {
        fn event(
            _: &mut Self,
            _: &zwlr_layer_shell_v1::ZwlrLayerShellV1,
            _: zwlr_layer_shell_v1::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, u8> for WlState {
        fn event(
            state: &mut Self,
            layer_surf: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
            event: zwlr_layer_surface_v1::Event,
            role: &u8,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match event {
                zwlr_layer_surface_v1::Event::Configure {
                    serial,
                    width,
                    height,
                } => {
                    layer_surf.ack_configure(serial);
                    if *role == 0 {
                        if width > 0 && height > 0 {
                            state.curtain_w = width;
                            state.curtain_h = height;
                        }
                        state.curtain_configured = true;
                    } else {
                        state.bar_configured = true;
                    }
                }
                zwlr_layer_surface_v1::Event::Closed => {
                    state.closed = true;
                }
                _ => {}
            }
        }
    }

    impl Dispatch<wl_seat::WlSeat, ()> for WlState {
        fn event(
            state: &mut Self,
            seat: &wl_seat::WlSeat,
            event: wl_seat::Event,
            _: &(),
            _: &Connection,
            qh: &QueueHandle<Self>,
        ) {
            if let wl_seat::Event::Capabilities {
                capabilities: WEnum::Value(caps),
            } = event
            {
                if caps.contains(wl_seat::Capability::Pointer) && state.pointer.is_none() {
                    state.pointer = Some(seat.get_pointer(qh, ()));
                }
            }
        }
    }

    impl Dispatch<wl_pointer::WlPointer, ()> for WlState {
        fn event(
            state: &mut Self,
            _: &wl_pointer::WlPointer,
            event: wl_pointer::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match event {
                wl_pointer::Event::Enter {
                    surface,
                    surface_x,
                    surface_y,
                    ..
                } => {
                    let is_bar = state
                        .bar_surface
                        .as_ref()
                        .is_some_and(|b| b.id() == surface.id());
                    state.pointer_on_bar = is_bar;
                    if is_bar {
                        state.pointer_x = surface_x as f32;
                        state.pointer_y = surface_y as f32;
                        let h = hit_test_bar_button_for_state(
                            state.pointer_x,
                            state.pointer_y,
                            state.visual_state,
                        );
                        if h != state.hover_btn {
                            state.hover_btn = h;
                            state.bar_needs_redraw = true;
                        }
                    }
                }
                wl_pointer::Event::Leave { .. } => {
                    state.pointer_on_bar = false;
                    if state.hover_btn != BarButton::None || state.pressed_btn != BarButton::None {
                        state.hover_btn = BarButton::None;
                        state.pressed_btn = BarButton::None;
                        state.bar_needs_redraw = true;
                    }
                }
                wl_pointer::Event::Motion {
                    surface_x,
                    surface_y,
                    ..
                } => {
                    if state.pointer_on_bar {
                        state.pointer_x = surface_x as f32;
                        state.pointer_y = surface_y as f32;
                        let h = hit_test_bar_button_for_state(
                            state.pointer_x,
                            state.pointer_y,
                            state.visual_state,
                        );
                        if h != state.hover_btn {
                            state.hover_btn = h;
                            state.bar_needs_redraw = true;
                        }
                    }
                }
                wl_pointer::Event::Button {
                    button,
                    state: btn_state,
                    ..
                } => {
                    if !state.pointer_on_bar
                        || button != BTN_LEFT
                        || state.visual_state == CurtainVisualState::Finalizing
                    {
                        return;
                    }
                    match btn_state {
                        WEnum::Value(wl_pointer::ButtonState::Pressed) => {
                            let hit = hit_test_bar_button_for_state(
                                state.pointer_x,
                                state.pointer_y,
                                state.visual_state,
                            );
                            state.pressed_btn = hit;
                            state.bar_needs_redraw = true;
                        }
                        WEnum::Value(wl_pointer::ButtonState::Released) => {
                            let hit = hit_test_bar_button_for_state(
                                state.pointer_x,
                                state.pointer_y,
                                state.visual_state,
                            );
                            let activated = if hit == state.pressed_btn {
                                hit
                            } else {
                                BarButton::None
                            };
                            state.pressed_btn = BarButton::None;
                            state.bar_needs_redraw = true;
                            match activated {
                                BarButton::Pause => (state.callbacks.on_pause)(),
                                BarButton::Stop | BarButton::ConfirmSave => {
                                    (state.callbacks.on_stop)()
                                }
                                BarButton::Cancel => (state.callbacks.on_cancel)(),
                                BarButton::ConfirmDelete => (state.callbacks.on_confirm_discard)(),
                                BarButton::ConfirmBack => (state.callbacks.on_confirm_back)(),
                                _ => {}
                            }
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn fill_bgra_rect(
        buf: &mut [u8],
        stride_px: usize,
        buf_h: usize,
        rx: i32,
        ry: i32,
        rw: u32,
        rh: u32,
        argb: u32,
    ) {
        let x0 = rx.max(0) as usize;
        let y0 = ry.max(0) as usize;
        let x1 = (rx.saturating_add(rw as i32).max(0) as usize).min(stride_px);
        let y1 = (ry.saturating_add(rh as i32).max(0) as usize).min(buf_h);
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        let px = [
            (argb & 0xFF) as u8,
            ((argb >> 8) & 0xFF) as u8,
            ((argb >> 16) & 0xFF) as u8,
            ((argb >> 24) & 0xFF) as u8,
        ];
        for y in y0..y1 {
            let row = y * stride_px * 4;
            for x in x0..x1 {
                let idx = row + x * 4;
                buf[idx..idx + 4].copy_from_slice(&px);
            }
        }
    }

    fn draw_curtain_surface(
        wl: &mut WlState,
        qh: &QueueHandle<WlState>,
        curtain_rects: &[(i32, i32, u32, u32)],
        border_rects: &[(i32, i32, u32, u32)],
        dim_outside: bool,
        visual: CurtainVisualState,
    ) {
        let (Some(compositor), Some(shm), Some(surface)) =
            (&wl.compositor, &wl.shm, &wl.curtain_surface)
        else {
            return;
        };
        let w = wl.curtain_w;
        let h = wl.curtain_h;
        if w == 0 || h == 0 {
            return;
        }

        let mut bgra = vec![0u8; (w as usize) * (h as usize) * 4];
        if dim_outside {
            let dim_col = visual.dim_argb32_premul();
            for &(rx, ry, rw, rh) in curtain_rects {
                fill_bgra_rect(&mut bgra, w as usize, h as usize, rx, ry, rw, rh, dim_col);
            }
        }
        let border_col = visual.border_argb32();
        for &(bx, by, bw, bh) in border_rects {
            fill_bgra_rect(
                &mut bgra, w as usize, h as usize, bx, by, bw, bh, border_col,
            );
        }

        let region = compositor.create_region(qh, ());
        if dim_outside && visual.blocks_outside_clicks() {
            for &(rx, ry, rw, rh) in curtain_rects {
                region.add(rx, ry, rw as i32, rh as i32);
            }
        }
        surface.set_input_region(Some(&region));
        region.destroy();

        if let Some(holder) = upload_bgra_shm(shm, qh, w, h, &bgra) {
            surface.attach(Some(&holder.buffer), 0, 0);
            surface.damage_buffer(0, 0, w as i32, h as i32);
            surface.commit();
            wl.curtain_buf = Some(holder);
        }
    }

    fn draw_bar_surface(
        wl: &mut WlState,
        qh: &QueueHandle<WlState>,
        elapsed: &str,
        fps_text: &str,
        visual: CurtainVisualState,
        bar_bgra: &mut Vec<u8>,
    ) {
        let (Some(shm), Some(surface)) = (&wl.shm, &wl.bar_surface) else {
            return;
        };
        render_recording_bar_bgra(
            elapsed,
            fps_text,
            visual,
            wl.hover_btn,
            wl.pressed_btn,
            bar_bgra,
        );
        if let Some(holder) = upload_bgra_shm(shm, qh, BAR_WIDTH, BAR_HEIGHT, bar_bgra) {
            surface.attach(Some(&holder.buffer), 0, 0);
            surface.damage_buffer(0, 0, BAR_WIDTH as i32, BAR_HEIGHT as i32);
            surface.commit();
            wl.bar_buf = Some(holder);
        }
    }

    fn run_layer_shell_thread(
        geom: CurtainGeometry,
        dim_outside: bool,
        fps: u32,
        callbacks: RecordingBarCallbacks,
        shared: Arc<Mutex<SharedWlControl>>,
        quit: Arc<AtomicBool>,
        ready_tx: std::sync::mpsc::SyncSender<bool>,
    ) {
        let Ok(conn) = Connection::connect_to_env() else {
            let _ = ready_tx.send(false);
            return;
        };
        let mut event_queue: EventQueue<WlState> = conn.new_event_queue();
        let qh = event_queue.handle();
        let display = conn.display();
        let _registry = display.get_registry(&qh, ());

        let mut wl = WlState {
            compositor: None,
            shm: None,
            layer_shell: None,
            seat: None,
            pointer: None,
            outputs: Vec::new(),
            curtain_surface: None,
            curtain_layer: None,
            curtain_configured: false,
            curtain_w: geom.monitor_w,
            curtain_h: geom.monitor_h,
            curtain_buf: None,
            bar_surface: None,
            bar_layer: None,
            bar_configured: false,
            bar_buf: None,
            pointer_on_bar: false,
            pointer_x: 0.0,
            pointer_y: 0.0,
            hover_btn: BarButton::None,
            pressed_btn: BarButton::None,
            bar_needs_redraw: false,
            callbacks,
            visual_state: CurtainVisualState::Recording,
            closed: false,
        };

        if event_queue.roundtrip(&mut wl).is_err() {
            let _ = ready_tx.send(false);
            return;
        }
        // Second roundtrip to obtain seat capabilities (wl_pointer)
        let _ = event_queue.roundtrip(&mut wl);

        let (Some(compositor), Some(layer_shell)) = (wl.compositor.clone(), wl.layer_shell.clone())
        else {
            let _ = ready_tx.send(false);
            return;
        };
        if wl.shm.is_none() {
            let _ = ready_tx.send(false);
            return;
        }

        // Match target wl_output on multi-monitor setups so both curtain and control bar
        // map onto the recorded monitor rather than whichever output currently has focus.
        let target_output: Option<wl_output::WlOutput> = if wl.outputs.len() > 1 {
            wl.outputs
                .iter()
                .find(|o| o.x == geom.monitor_x && o.y == geom.monitor_y)
                .or_else(|| {
                    let cx = geom.monitor_x.saturating_add((geom.monitor_w / 2) as i32);
                    let cy = geom.monitor_y.saturating_add((geom.monitor_h / 2) as i32);
                    wl.outputs.iter().find(|o| {
                        o.width > 0
                            && o.height > 0
                            && cx >= o.x
                            && cy >= o.y
                            && cx < o.x.saturating_add(o.width)
                            && cy < o.y.saturating_add(o.height)
                    })
                })
                .map(|o| o.output.clone())
        } else {
            wl.outputs.first().map(|o| o.output.clone())
        };

        // 1. Create Layer::Top fullscreen curtain surface
        let curtain_surf = compositor.create_surface(&qh, ());
        let curtain_layer = layer_shell.get_layer_surface(
            &curtain_surf,
            target_output.as_ref(),
            zwlr_layer_shell_v1::Layer::Top,
            "frem-recording-curtain".to_string(),
            &qh,
            0u8,
        );
        curtain_layer.set_anchor(
            zwlr_layer_surface_v1::Anchor::Top
                | zwlr_layer_surface_v1::Anchor::Bottom
                | zwlr_layer_surface_v1::Anchor::Left
                | zwlr_layer_surface_v1::Anchor::Right,
        );
        curtain_layer.set_exclusive_zone(-1);
        curtain_layer
            .set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::None);
        curtain_surf.commit();
        wl.curtain_surface = Some(curtain_surf);
        wl.curtain_layer = Some(curtain_layer);

        // Wait up to 600ms for initial curtain configure
        let deadline = Instant::now() + Duration::from_millis(600);
        while !wl.curtain_configured && !wl.closed && Instant::now() < deadline {
            if event_queue.roundtrip(&mut wl).is_err() {
                break;
            }
        }
        if !wl.curtain_configured || wl.closed {
            let _ = ready_tx.send(false);
            return;
        }

        let (sh_x, sh_y, sh_w, sh_h) = geometry::scale_hole_to_surface_bounds(
            geom.monitor_w,
            geom.monitor_h,
            wl.curtain_w,
            wl.curtain_h,
            geom.hole_x,
            geom.hole_y,
            geom.hole_w,
            geom.hole_h,
        );
        let curtain_rects = geometry::compute_cutout_curtain_rects(
            wl.curtain_w,
            wl.curtain_h,
            sh_x,
            sh_y,
            sh_w,
            sh_h,
        );
        let border_rects = geometry::compute_outer_border_rects(
            wl.curtain_w,
            wl.curtain_h,
            sh_x,
            sh_y,
            sh_w,
            sh_h,
            OUTER_BORDER_PX,
        );
        if (!dim_outside || curtain_rects.is_empty()) && border_rects.is_empty() {
            let _ = ready_tx.send(false);
            return;
        }

        // 2. Create Layer::Overlay control bar positioned strictly outside the hole when possible
        let (bar_x, bar_y) = geometry::compute_recording_bar_position(
            0,
            0,
            wl.curtain_w,
            wl.curtain_h,
            sh_x,
            sh_y,
            sh_w,
            sh_h,
            BAR_WIDTH,
            BAR_HEIGHT,
            12,
        );
        let bar_surf = compositor.create_surface(&qh, ());
        let bar_layer = layer_shell.get_layer_surface(
            &bar_surf,
            target_output.as_ref(),
            zwlr_layer_shell_v1::Layer::Overlay,
            "frem-recording-bar".to_string(),
            &qh,
            1u8,
        );
        bar_layer.set_size(BAR_WIDTH, BAR_HEIGHT);
        bar_layer
            .set_anchor(zwlr_layer_surface_v1::Anchor::Top | zwlr_layer_surface_v1::Anchor::Left);
        bar_layer.set_exclusive_zone(-1);
        bar_layer.set_margin(bar_y, 0, 0, bar_x);
        bar_layer.set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::None);
        bar_surf.commit();
        wl.bar_surface = Some(bar_surf);
        wl.bar_layer = Some(bar_layer);

        let bar_deadline = Instant::now() + Duration::from_millis(400);
        while !wl.bar_configured && !wl.closed && Instant::now() < bar_deadline {
            if event_queue.roundtrip(&mut wl).is_err() {
                break;
            }
        }

        let fps_text = format!("{} FPS", fps);
        let mut bar_bgra = Vec::new();
        draw_curtain_surface(
            &mut wl,
            &qh,
            &curtain_rects,
            &border_rects,
            dim_outside,
            CurtainVisualState::Recording,
        );
        draw_bar_surface(
            &mut wl,
            &qh,
            "00:00",
            &fps_text,
            CurtainVisualState::Recording,
            &mut bar_bgra,
        );
        let _ = conn.flush();
        let _ = ready_tx.send(true);

        // Lightweight event loop (0% idle CPU via poll with 30ms timeout)
        while !quit.load(Ordering::Relaxed) && !wl.closed {
            let (curtain_dirty, bar_dirty, visual, elapsed) = {
                let mut g = shared.lock();
                let cd = g.curtain_dirty;
                let bd = g.bar_dirty;
                g.curtain_dirty = false;
                g.bar_dirty = false;
                (cd, bd, g.state, g.elapsed.clone())
            };
            wl.visual_state = visual;
            if curtain_dirty {
                draw_curtain_surface(
                    &mut wl,
                    &qh,
                    &curtain_rects,
                    &border_rects,
                    dim_outside,
                    visual,
                );
            }
            if bar_dirty || wl.bar_needs_redraw {
                wl.bar_needs_redraw = false;
                draw_bar_surface(&mut wl, &qh, &elapsed, &fps_text, visual, &mut bar_bgra);
            }
            let _ = conn.flush();

            if event_queue.dispatch_pending(&mut wl).is_err() {
                break;
            }
            if let Some(guard) = conn.prepare_read() {
                let mut pfd = PollFd {
                    fd: guard.connection_fd().as_raw_fd(),
                    events: POLLIN,
                    revents: 0,
                };
                let pr = unsafe { poll(&mut pfd as *mut PollFd, 1, 30) };
                if pr > 0 {
                    if guard.read().is_err() {
                        break;
                    }
                    if event_queue.dispatch_pending(&mut wl).is_err() {
                        break;
                    }
                } else {
                    drop(guard);
                }
            }
        }

        // Explicit Wayland resource teardown
        if let Some(layer) = wl.bar_layer.take() {
            layer.destroy();
        }
        if let Some(surf) = wl.bar_surface.take() {
            surf.destroy();
        }
        if let Some(layer) = wl.curtain_layer.take() {
            layer.destroy();
        }
        if let Some(surf) = wl.curtain_surface.take() {
            surf.destroy();
        }
        wl.bar_buf = None;
        wl.curtain_buf = None;
        let _ = conn.flush();
    }
}

// =============================================================================
// Linux Backend 2: Native XCB 32-bit ARGB + XShape Curtain (X11 + GNOME XWayland)
// =============================================================================
#[cfg(target_os = "linux")]
mod linux_x11 {
    use super::*;
    use crate::linux_desktop;
    use parking_lot::Mutex;
    use std::os::fd::AsRawFd;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;
    use xcb::x;

    #[repr(C)]
    struct PollFd {
        fd: i32,
        events: i16,
        revents: i16,
    }
    const POLLIN: i16 = 0x0001;

    extern "C" {
        fn poll(fds: *mut PollFd, nfds: u64, timeout: i32) -> i32;
    }

    struct SharedX11Control {
        state: CurtainVisualState,
        elapsed: String,
        curtain_dirty: bool,
        bar_dirty: bool,
    }

    pub struct X11RecordingCurtain {
        own_bar: bool,
        shared: Arc<Mutex<SharedX11Control>>,
        quit: Arc<AtomicBool>,
        wakeup_win: u32,
        wakeup_atom: u32,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl X11RecordingCurtain {
        pub fn spawn(
            geom: CurtainGeometry,
            dim_outside: bool,
            fps: u32,
            own_bar: bool,
            callbacks: Option<RecordingBarCallbacks>,
        ) -> Option<Self> {
            let shared = Arc::new(Mutex::new(SharedX11Control {
                state: CurtainVisualState::Recording,
                elapsed: "00:00".to_string(),
                curtain_dirty: false,
                bar_dirty: false,
            }));
            let quit = Arc::new(AtomicBool::new(false));
            let shared_bg = shared.clone();
            let quit_bg = quit.clone();
            let (tx, rx) = std::sync::mpsc::sync_channel::<Option<(u32, u32, bool)>>(1);

            let thread = std::thread::Builder::new()
                .name("frem-x11-curtain".into())
                .spawn(move || {
                    run_x11_curtain_thread(
                        geom,
                        dim_outside,
                        fps,
                        own_bar,
                        callbacks,
                        shared_bg,
                        quit_bg,
                        tx,
                    );
                })
                .ok()?;

            match rx.recv_timeout(Duration::from_secs(2)) {
                Ok(Some((wakeup_win, wakeup_atom, bar_created))) => Some(Self {
                    own_bar: bar_created,
                    shared,
                    quit,
                    wakeup_win,
                    wakeup_atom,
                    thread: Some(thread),
                }),
                _ => {
                    quit.store(true, Ordering::SeqCst);
                    let _ = thread.join();
                    None
                }
            }
        }

        pub fn owns_control_bar(&self) -> bool {
            self.own_bar
        }

        fn wake(&self) {
            if self.wakeup_win == 0 || self.wakeup_atom == 0 {
                return;
            }
            if let Ok((conn, _)) = xcb::Connection::connect(None) {
                let win: x::Window = xcb::XidNew::new(self.wakeup_win);
                let atom: x::Atom = xcb::XidNew::new(self.wakeup_atom);
                let ev = x::ClientMessageEvent::new(
                    win,
                    atom,
                    x::ClientMessageData::Data32([1, 0, 0, 0, 0]),
                );
                let _ = conn.send_request(&x::SendEvent {
                    propagate: false,
                    destination: x::SendEventDest::Window(win),
                    event_mask: x::EventMask::empty(),
                    event: &ev,
                });
                let _ = conn.flush();
            }
        }

        pub fn set_state(&self, state: CurtainVisualState) {
            {
                let mut g = self.shared.lock();
                if g.state == state {
                    return;
                }
                g.state = state;
                g.curtain_dirty = true;
                g.bar_dirty = true;
            }
            self.wake();
        }

        pub fn set_elapsed(&self, elapsed: &str) {
            if !self.own_bar {
                return;
            }
            {
                let mut g = self.shared.lock();
                if g.elapsed == elapsed {
                    return;
                }
                g.elapsed.clear();
                g.elapsed.push_str(elapsed);
                g.bar_dirty = true;
            }
            self.wake();
        }
    }

    impl Drop for X11RecordingCurtain {
        fn drop(&mut self) {
            self.quit.store(true, Ordering::SeqCst);
            self.wake();
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
            }
        }
    }

    fn find_argb32_visual(screen: &x::Screen) -> Option<x::Visualid> {
        for depth in screen.allowed_depths() {
            if depth.depth() == 32 {
                for vis in depth.visuals() {
                    if vis.class() == x::VisualClass::TrueColor {
                        return Some(vis.visual_id());
                    }
                }
            }
        }
        None
    }

    fn intern_atom(conn: &xcb::Connection, name: &[u8]) -> Option<x::Atom> {
        let cookie = conn.send_request(&x::InternAtom {
            only_if_exists: false,
            name,
        });
        conn.wait_for_reply(cookie).ok().map(|r| r.atom())
    }

    fn apply_ewmh_hints(
        conn: &xcb::Connection,
        root: x::Window,
        win: x::Window,
        non_focusable: bool,
    ) {
        // Motif borderless hints: flags = MWM_HINTS_DECORATIONS (2), decorations = 0
        if let Some(atom_motif) = intern_atom(conn, b"_MOTIF_WM_HINTS") {
            let motif: [u32; 5] = [2, 0, 0, 0, 0];
            let _ = conn.send_request(&x::ChangeProperty {
                mode: x::PropMode::Replace,
                window: win,
                property: atom_motif,
                r#type: atom_motif,
                data: &motif,
            });
        }

        // WM_HINTS: InputHint (1) = 0 so clicking the dimmed curtain never steals focus
        if non_focusable {
            let wm_hints: [u32; 9] = [1, 0, 0, 0, 0, 0, 0, 0, 0];
            let _ = conn.send_request(&x::ChangeProperty {
                mode: x::PropMode::Replace,
                window: win,
                property: x::ATOM_WM_HINTS,
                r#type: x::ATOM_WM_HINTS,
                data: &wm_hints,
            });
        }

        if let (Some(atom_type), Some(atom_utility)) = (
            intern_atom(conn, b"_NET_WM_WINDOW_TYPE"),
            intern_atom(conn, b"_NET_WM_WINDOW_TYPE_UTILITY"),
        ) {
            let _ = conn.send_request(&x::ChangeProperty {
                mode: x::PropMode::Replace,
                window: win,
                property: atom_type,
                r#type: x::ATOM_ATOM,
                data: &[atom_utility],
            });
        }

        if let (Some(atom_state), Some(atom_above), Some(atom_skip_tb), Some(atom_skip_pg)) = (
            intern_atom(conn, b"_NET_WM_STATE"),
            intern_atom(conn, b"_NET_WM_STATE_ABOVE"),
            intern_atom(conn, b"_NET_WM_STATE_SKIP_TASKBAR"),
            intern_atom(conn, b"_NET_WM_STATE_SKIP_PAGER"),
        ) {
            let states = [atom_above, atom_skip_tb, atom_skip_pg];
            let _ = conn.send_request(&x::ChangeProperty {
                mode: x::PropMode::Replace,
                window: win,
                property: atom_state,
                r#type: x::ATOM_ATOM,
                data: &states,
            });

            const NET_WM_STATE_ADD: u32 = 1;
            let ev = x::ClientMessageEvent::new(
                win,
                atom_state,
                x::ClientMessageData::Data32([
                    NET_WM_STATE_ADD,
                    xcb::Xid::resource_id(&atom_above),
                    xcb::Xid::resource_id(&atom_skip_tb),
                    1,
                    0,
                ]),
            );
            let _ = conn.send_request(&x::SendEvent {
                propagate: false,
                destination: x::SendEventDest::Window(root),
                event_mask: x::EventMask::SUBSTRUCTURE_NOTIFY | x::EventMask::SUBSTRUCTURE_REDIRECT,
                event: &ev,
            });
        }
    }

    fn to_x_rects(rects: &[(i32, i32, u32, u32)]) -> Vec<x::Rectangle> {
        rects
            .iter()
            .filter_map(|&(rx, ry, rw, rh)| {
                Some(x::Rectangle {
                    x: i16::try_from(rx).ok()?,
                    y: i16::try_from(ry).ok()?,
                    width: u16::try_from(rw).ok()?,
                    height: u16::try_from(rh).ok()?,
                })
            })
            .collect()
    }

    #[allow(clippy::too_many_arguments)]
    fn redraw_curtain_x11(
        conn: &xcb::Connection,
        win: x::Window,
        gc: x::Gcontext,
        curtain_rects: &[(i32, i32, u32, u32)],
        border_rects: &[(i32, i32, u32, u32)],
        dim_outside: bool,
        has_argb32: bool,
        visual: CurtainVisualState,
    ) {
        let effective_dim = dim_outside && has_argb32;
        if effective_dim && !curtain_rects.is_empty() {
            let dim_px = visual.dim_argb32_premul();
            let _ = conn.send_request(&x::ChangeGc {
                gc,
                value_list: &[x::Gc::Foreground(dim_px)],
            });
            let xr = to_x_rects(curtain_rects);
            let _ = conn.send_request(&x::PolyFillRectangle {
                drawable: x::Drawable::Window(win),
                gc,
                rectangles: &xr,
            });
        }

        if !border_rects.is_empty() {
            let border_px = if has_argb32 {
                visual.border_argb32()
            } else {
                visual.border_argb32() & 0x00FF_FFFF
            };
            let _ = conn.send_request(&x::ChangeGc {
                gc,
                value_list: &[x::Gc::Foreground(border_px)],
            });
            let br = to_x_rects(border_rects);
            let _ = conn.send_request(&x::PolyFillRectangle {
                drawable: x::Drawable::Window(win),
                gc,
                rectangles: &br,
            });
        }

        let bounding = if effective_dim {
            curtain_rects
        } else {
            border_rects
        };
        let input: &[(i32, i32, u32, u32)] = if effective_dim && visual.blocks_outside_clicks() {
            curtain_rects
        } else {
            &[]
        };
        let _ = linux_desktop::apply_x11_window_shape_split(conn, win, bounding, input);
        let _ = conn.flush();
    }

    #[allow(clippy::too_many_arguments)]
    fn redraw_bar_x11(
        conn: &xcb::Connection,
        bar_win: x::Window,
        bar_gc: x::Gcontext,
        depth: u8,
        elapsed: &str,
        fps_text: &str,
        visual: CurtainVisualState,
        hover: BarButton,
        pressed: BarButton,
        bar_bgra: &mut Vec<u8>,
    ) {
        render_recording_bar_bgra(elapsed, fps_text, visual, hover, pressed, bar_bgra);
        let _ = conn.send_request(&x::PutImage {
            format: x::ImageFormat::ZPixmap,
            drawable: x::Drawable::Window(bar_win),
            gc: bar_gc,
            width: BAR_WIDTH as u16,
            height: BAR_HEIGHT as u16,
            dst_x: 0,
            dst_y: 0,
            left_pad: 0,
            depth,
            data: bar_bgra,
        });
        let _ = conn.flush();
    }

    #[allow(clippy::too_many_arguments)]
    fn run_x11_curtain_thread(
        geom: CurtainGeometry,
        dim_outside: bool,
        fps: u32,
        own_bar: bool,
        callbacks: Option<RecordingBarCallbacks>,
        shared: Arc<Mutex<SharedX11Control>>,
        quit: Arc<AtomicBool>,
        ready_tx: std::sync::mpsc::SyncSender<Option<(u32, u32, bool)>>,
    ) {
        let Ok((conn, screen_num)) = xcb::Connection::connect(None) else {
            let _ = ready_tx.send(None);
            return;
        };
        let setup = conn.get_setup();
        let Some(screen) = setup.roots().nth(screen_num as usize) else {
            let _ = ready_tx.send(None);
            return;
        };
        let root = screen.root();
        let root_w = u32::from(screen.width_in_pixels());
        let root_h = u32::from(screen.height_in_pixels());

        // The XWayland root spans every monitor, so place the curtain on the captured one only.
        let xwayland_monitor = if own_bar {
            let monitors: Vec<_> = crate::capture::x11_monitors(&conn, root)
                .iter()
                .map(|m| (m.x, m.y, m.width, m.height))
                .collect();
            geometry::match_x11_monitor(&monitors, geom.monitor_x, geom.monitor_y, geom.monitor_w)
                .or((root_w > 0 && root_h > 0).then_some((0, 0, root_w, root_h)))
        } else {
            None
        };

        let (win_x, win_y, win_w, win_h, hole_x, hole_y, hole_w, hole_h) =
            if let Some((mon_x, mon_y, mon_w, mon_h)) = xwayland_monitor {
                // Under XWayland with HiDPI scaling, monitor dimensions may be logical while the
                // screenshot coordinates were physical: scale conservatively outward.
                let (hx, hy, hw, hh) = geometry::scale_hole_to_surface_bounds(
                    geom.monitor_w,
                    geom.monitor_h,
                    mon_w,
                    mon_h,
                    geom.hole_x,
                    geom.hole_y,
                    geom.hole_w,
                    geom.hole_h,
                );
                (mon_x, mon_y, mon_w, mon_h, hx, hy, hw, hh)
            } else {
                (
                    geom.monitor_x,
                    geom.monitor_y,
                    geom.monitor_w,
                    geom.monitor_h,
                    geom.hole_x,
                    geom.hole_y,
                    geom.hole_w,
                    geom.hole_h,
                )
            };

        let curtain_rects =
            geometry::compute_cutout_curtain_rects(win_w, win_h, hole_x, hole_y, hole_w, hole_h);
        let border_rects = geometry::compute_outer_border_rects(
            win_w,
            win_h,
            hole_x,
            hole_y,
            hole_w,
            hole_h,
            OUTER_BORDER_PX,
        );
        if (!dim_outside || curtain_rects.is_empty()) && border_rects.is_empty() {
            let _ = ready_tx.send(None);
            return;
        }

        let argb32_vis = find_argb32_visual(screen);
        let has_argb32 = argb32_vis.is_some();
        let (depth, visual_id, colormap_opt) = if let Some(vis) = argb32_vis {
            let cmap: x::Colormap = conn.generate_id();
            let _ = conn.send_request(&x::CreateColormap {
                alloc: x::ColormapAlloc::None,
                mid: cmap,
                window: root,
                visual: vis,
            });
            (32u8, vis, Some(cmap))
        } else {
            (screen.root_depth(), screen.root_visual(), None)
        };

        let curtain_win: x::Window = conn.generate_id();
        let mut cw_list = vec![
            x::Cw::BackPixel(0),
            x::Cw::BorderPixel(0),
            x::Cw::EventMask(x::EventMask::EXPOSURE | x::EventMask::STRUCTURE_NOTIFY),
        ];
        if let Some(cmap) = colormap_opt {
            cw_list.push(x::Cw::Colormap(cmap));
        }

        let create_cookie = conn.send_request_checked(&x::CreateWindow {
            depth,
            wid: curtain_win,
            parent: root,
            x: win_x.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
            y: win_y.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
            width: win_w.min(u16::MAX as u32) as u16,
            height: win_h.min(u16::MAX as u32) as u16,
            border_width: 0,
            class: x::WindowClass::InputOutput,
            visual: visual_id,
            value_list: &cw_list,
        });
        if conn.check_request(create_cookie).is_err() {
            if let Some(cmap) = colormap_opt {
                let _ = conn.send_request(&x::FreeColormap { cmap });
            }
            let _ = ready_tx.send(None);
            return;
        }

        let curtain_gc: x::Gcontext = conn.generate_id();
        let _ = conn.send_request(&x::CreateGc {
            cid: curtain_gc,
            drawable: x::Drawable::Window(curtain_win),
            value_list: &[x::Gc::GraphicsExposures(false)],
        });

        apply_ewmh_hints(&conn, root, curtain_win, true);

        // Apply initial XShape BEFORE mapping so the hole is never obscured even for 1 frame
        let effective_dim = dim_outside && has_argb32;
        let init_bounding = if effective_dim {
            curtain_rects.as_slice()
        } else {
            border_rects.as_slice()
        };
        let init_input = if effective_dim {
            curtain_rects.as_slice()
        } else {
            &[]
        };
        if !linux_desktop::apply_x11_window_shape_split(
            &conn,
            curtain_win,
            init_bounding,
            init_input,
        ) {
            let _ = conn.send_request(&x::FreeGc { gc: curtain_gc });
            let _ = conn.send_request(&x::DestroyWindow {
                window: curtain_win,
            });
            if let Some(cmap) = colormap_opt {
                let _ = conn.send_request(&x::FreeColormap { cmap });
            }
            let _ = ready_tx.send(None);
            return;
        }

        let _ = conn.send_request(&x::MapWindow {
            window: curtain_win,
        });
        let _ = conn.send_request(&x::ConfigureWindow {
            window: curtain_win,
            value_list: &[
                x::ConfigWindow::X(win_x),
                x::ConfigWindow::Y(win_y),
                x::ConfigWindow::Width(win_w),
                x::ConfigWindow::Height(win_h),
            ],
        });

        // Optional native XCB control bar (used on GNOME Wayland Tier 2 so it stacks ABOVE
        // the XWayland curtain and sits outside the recording hole)
        let mut bar_win_opt: Option<(x::Window, x::Gcontext, i32, i32)> = None;
        if own_bar && has_argb32 {
            let (bx, by) = geometry::compute_recording_bar_position(
                win_x,
                win_y,
                win_w,
                win_h,
                win_x + hole_x,
                win_y + hole_y,
                hole_w,
                hole_h,
                BAR_WIDTH,
                BAR_HEIGHT,
                12,
            );
            let bar_win: x::Window = conn.generate_id();
            let mut bar_cw = vec![
                x::Cw::BackPixel(0),
                x::Cw::BorderPixel(0),
                x::Cw::EventMask(
                    x::EventMask::EXPOSURE
                        | x::EventMask::BUTTON_PRESS
                        | x::EventMask::BUTTON_RELEASE
                        | x::EventMask::POINTER_MOTION
                        | x::EventMask::LEAVE_WINDOW,
                ),
            ];
            if let Some(cmap) = colormap_opt {
                bar_cw.push(x::Cw::Colormap(cmap));
            }
            let bar_cookie = conn.send_request_checked(&x::CreateWindow {
                depth,
                wid: bar_win,
                parent: root,
                x: bx.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
                y: by.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
                width: BAR_WIDTH as u16,
                height: BAR_HEIGHT as u16,
                border_width: 0,
                class: x::WindowClass::InputOutput,
                visual: visual_id,
                value_list: &bar_cw,
            });
            if conn.check_request(bar_cookie).is_ok() {
                let bar_gc: x::Gcontext = conn.generate_id();
                let _ = conn.send_request(&x::CreateGc {
                    cid: bar_gc,
                    drawable: x::Drawable::Window(bar_win),
                    value_list: &[x::Gc::GraphicsExposures(false)],
                });
                apply_ewmh_hints(&conn, root, bar_win, false);
                let _ = conn.send_request(&x::MapWindow { window: bar_win });
                let _ = conn.send_request(&x::ConfigureWindow {
                    window: bar_win,
                    value_list: &[
                        x::ConfigWindow::X(bx),
                        x::ConfigWindow::Y(by),
                        x::ConfigWindow::StackMode(x::StackMode::Above),
                    ],
                });
                bar_win_opt = Some((bar_win, bar_gc, bx, by));
            }
        }

        let Some(wakeup_atom) = intern_atom(&conn, b"FREM_CURTAIN_WAKE") else {
            let _ = ready_tx.send(None);
            return;
        };

        let fps_text = format!("{} FPS", fps);
        let mut bar_bgra = Vec::new();
        let mut hover_btn = BarButton::None;
        let mut pressed_btn = BarButton::None;
        let mut drag_start: Option<(i16, i16, i32, i32)> = None;

        redraw_curtain_x11(
            &conn,
            curtain_win,
            curtain_gc,
            &curtain_rects,
            &border_rects,
            dim_outside,
            has_argb32,
            CurtainVisualState::Recording,
        );
        if let Some((bw, bgc, _, _)) = bar_win_opt {
            redraw_bar_x11(
                &conn,
                bw,
                bgc,
                depth,
                "00:00",
                &fps_text,
                CurtainVisualState::Recording,
                hover_btn,
                pressed_btn,
                &mut bar_bgra,
            );
        }

        let _ = ready_tx.send(Some((
            xcb::Xid::resource_id(&curtain_win),
            xcb::Xid::resource_id(&wakeup_atom),
            bar_win_opt.is_some(),
        )));

        let mut last_visual = CurtainVisualState::Recording;

        while !quit.load(Ordering::Relaxed) {
            let mut need_curtain_draw = false;
            let mut need_bar_draw = false;

            // Non-blocking poll on XCB fd (30ms timeout) so Drop/state updates NEVER hang
            // even if the X server drops a wakeup ClientMessage.
            let mut pfd = PollFd {
                fd: conn.as_raw_fd(),
                events: POLLIN,
                revents: 0,
            };
            let _ = unsafe { poll(&mut pfd as *mut PollFd, 1, 30) };
            if quit.load(Ordering::Relaxed) {
                break;
            }

            loop {
                match conn.poll_for_event() {
                    Ok(Some(event)) => match event {
                        xcb::Event::X(x::Event::Expose(ev)) => {
                            if ev.window() == curtain_win {
                                need_curtain_draw = true;
                            } else if bar_win_opt.is_some_and(|(bw, _, _, _)| ev.window() == bw) {
                                need_bar_draw = true;
                            }
                        }
                        xcb::Event::X(x::Event::ClientMessage(ev)) => {
                            if ev.r#type() == wakeup_atom {
                                // State / elapsed / quit checked below
                            }
                        }
                        xcb::Event::X(x::Event::MotionNotify(ev)) => {
                            if let Some((bw, _, ref mut bx, ref mut by)) = bar_win_opt {
                                if ev.event() == bw {
                                    // Safety: if Button1 is no longer held, clear any stale drag state
                                    // (e.g. if another window stole pointer release).
                                    if drag_start.is_some()
                                        && !ev.state().contains(x::KeyButMask::BUTTON1)
                                    {
                                        drag_start = None;
                                    }
                                    if let Some((rx0, ry0, wx0, wy0)) = drag_start {
                                        let nx = wx0 + (ev.root_x() - rx0) as i32;
                                        let ny = wy0 + (ev.root_y() - ry0) as i32;
                                        *bx = nx;
                                        *by = ny;
                                        let _ = conn.send_request(&x::ConfigureWindow {
                                            window: bw,
                                            value_list: &[
                                                x::ConfigWindow::X(nx),
                                                x::ConfigWindow::Y(ny),
                                                x::ConfigWindow::StackMode(x::StackMode::Above),
                                            ],
                                        });
                                        let _ = conn.flush();
                                    } else {
                                        let cur_state = shared.lock().state;
                                        let h = hit_test_bar_button_for_state(
                                            ev.event_x() as f32,
                                            ev.event_y() as f32,
                                            cur_state,
                                        );
                                        if h != hover_btn {
                                            hover_btn = h;
                                            need_bar_draw = true;
                                        }
                                    }
                                }
                            }
                        }
                        xcb::Event::X(x::Event::LeaveNotify(ev)) => {
                            if bar_win_opt.is_some_and(|(bw, _, _, _)| ev.event() == bw)
                                && drag_start.is_none()
                                && (hover_btn != BarButton::None || pressed_btn != BarButton::None)
                            {
                                hover_btn = BarButton::None;
                                pressed_btn = BarButton::None;
                                need_bar_draw = true;
                            }
                        }
                        xcb::Event::X(x::Event::ButtonPress(ev)) => {
                            if let Some((bw, _, bx, by)) = bar_win_opt {
                                if ev.event() == bw && ev.detail() == 1 {
                                    let cur_state = shared.lock().state;
                                    let hit = hit_test_bar_button_for_state(
                                        ev.event_x() as f32,
                                        ev.event_y() as f32,
                                        cur_state,
                                    );
                                    if hit == BarButton::DragArea {
                                        drag_start = Some((ev.root_x(), ev.root_y(), bx, by));
                                    } else if cur_state != CurtainVisualState::Finalizing {
                                        pressed_btn = hit;
                                        need_bar_draw = true;
                                    }
                                }
                            }
                        }
                        xcb::Event::X(x::Event::ButtonRelease(ev)) => {
                            if let Some((bw, _, _, _)) = bar_win_opt {
                                if ev.event() == bw && ev.detail() == 1 {
                                    if drag_start.take().is_some() {
                                        continue;
                                    }
                                    let cur_state = shared.lock().state;
                                    let hit = hit_test_bar_button_for_state(
                                        ev.event_x() as f32,
                                        ev.event_y() as f32,
                                        cur_state,
                                    );
                                    let activated = if hit == pressed_btn
                                        && cur_state != CurtainVisualState::Finalizing
                                    {
                                        hit
                                    } else {
                                        BarButton::None
                                    };
                                    pressed_btn = BarButton::None;
                                    need_bar_draw = true;
                                    if let Some(ref cb) = callbacks {
                                        match activated {
                                            BarButton::Pause => (cb.on_pause)(),
                                            BarButton::Stop | BarButton::ConfirmSave => {
                                                (cb.on_stop)()
                                            }
                                            BarButton::Cancel => (cb.on_cancel)(),
                                            BarButton::ConfirmDelete => (cb.on_confirm_discard)(),
                                            BarButton::ConfirmBack => (cb.on_confirm_back)(),
                                            _ => {}
                                        }
                                    }
                                }
                            }
                        }
                        _ => {}
                    },
                    Ok(None) => break,
                    Err(_) => {
                        quit.store(true, Ordering::Relaxed);
                        break;
                    }
                }
            }

            if quit.load(Ordering::Relaxed) {
                break;
            }

            let (cd, bd, visual, elapsed) = {
                let mut g = shared.lock();
                let cd = g.curtain_dirty;
                let bd = g.bar_dirty;
                g.curtain_dirty = false;
                g.bar_dirty = false;
                (cd, bd, g.state, g.elapsed.clone())
            };
            if visual != last_visual {
                last_visual = visual;
                hover_btn = BarButton::None;
                pressed_btn = BarButton::None;
                drag_start = None;
            }

            if need_curtain_draw || cd {
                redraw_curtain_x11(
                    &conn,
                    curtain_win,
                    curtain_gc,
                    &curtain_rects,
                    &border_rects,
                    dim_outside,
                    has_argb32,
                    visual,
                );
                if let Some((bw, _, _, _)) = bar_win_opt {
                    let _ = conn.send_request(&x::ConfigureWindow {
                        window: bw,
                        value_list: &[x::ConfigWindow::StackMode(x::StackMode::Above)],
                    });
                    let _ = conn.flush();
                }
            }
            if (need_bar_draw || bd) && bar_win_opt.is_some() {
                if let Some((bw, bgc, _, _)) = bar_win_opt {
                    redraw_bar_x11(
                        &conn,
                        bw,
                        bgc,
                        depth,
                        &elapsed,
                        &fps_text,
                        visual,
                        hover_btn,
                        pressed_btn,
                        &mut bar_bgra,
                    );
                }
            }
        }

        if let Some((bw, bgc, _, _)) = bar_win_opt {
            let _ = conn.send_request(&x::FreeGc { gc: bgc });
            let _ = conn.send_request(&x::DestroyWindow { window: bw });
        }
        let _ = conn.send_request(&x::FreeGc { gc: curtain_gc });
        let _ = conn.send_request(&x::DestroyWindow {
            window: curtain_win,
        });
        if let Some(cmap) = colormap_opt {
            let _ = conn.send_request(&x::FreeColormap { cmap });
        }
        let _ = conn.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_curtain_visual_state_properties() {
        assert!(CurtainVisualState::Recording.blocks_outside_clicks());
        assert!(!CurtainVisualState::Paused.blocks_outside_clicks());
        assert!(!CurtainVisualState::Finalizing.blocks_outside_clicks());

        assert!(CurtainVisualState::Recording.dim_alpha() > CurtainVisualState::Paused.dim_alpha());
        assert_eq!(
            CurtainVisualState::Recording.border_rgb(),
            (0xEF, 0x44, 0x44)
        );
        assert_eq!(CurtainVisualState::Paused.border_rgb(), (0xF5, 0x9E, 0x0B));
        assert_eq!(
            CurtainVisualState::Finalizing.border_rgb(),
            (0x64, 0x74, 0x8B)
        );
    }

    #[test]
    fn test_hit_test_bar_button_regions() {
        assert_eq!(hit_test_bar_button(-1.0, 20.0), BarButton::None);
        assert_eq!(hit_test_bar_button(50.0, 23.0), BarButton::DragArea);
        assert_eq!(hit_test_bar_button(190.0, 23.0), BarButton::Pause);
        assert_eq!(hit_test_bar_button(244.0, 23.0), BarButton::Stop);
        assert_eq!(hit_test_bar_button(294.0, 23.0), BarButton::Cancel);
        assert_eq!(hit_test_bar_button(315.0, 23.0), BarButton::None);

        // ConfirmCancel state regions
        assert_eq!(
            hit_test_bar_button_for_state(40.0, 23.0, CurtainVisualState::ConfirmCancel),
            BarButton::DragArea
        );
        assert_eq!(
            hit_test_bar_button_for_state(140.0, 23.0, CurtainVisualState::ConfirmCancel),
            BarButton::ConfirmSave
        );
        assert_eq!(
            hit_test_bar_button_for_state(205.0, 23.0, CurtainVisualState::ConfirmCancel),
            BarButton::ConfirmDelete
        );
        assert_eq!(
            hit_test_bar_button_for_state(275.0, 23.0, CurtainVisualState::ConfirmCancel),
            BarButton::ConfirmBack
        );
    }

    #[test]
    fn test_render_recording_bar_bgra_outputs_valid_buffer() {
        let mut buf = Vec::new();
        for st in [
            CurtainVisualState::Recording,
            CurtainVisualState::Paused,
            CurtainVisualState::ConfirmCancel,
            CurtainVisualState::Finalizing,
        ] {
            render_recording_bar_bgra(
                "01:23",
                "30 FPS",
                st,
                BarButton::Stop,
                BarButton::None,
                &mut buf,
            );
            assert_eq!(buf.len(), (BAR_WIDTH * BAR_HEIGHT * 4) as usize);
            let center_idx = ((BAR_HEIGHT as usize / 2) * (BAR_WIDTH as usize) + 50) * 4;
            assert!(buf[center_idx + 3] > 200);
            assert_eq!(buf[3], 0);
        }
    }
}
