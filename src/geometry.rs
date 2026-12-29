//! Platform-independent geometry, DPI tolerance, cutout curtain, and proportional downscaling utilities.

/// Computes up to 4 non-overlapping curtain rectangles covering `(0, 0, screen_w, screen_h)`
/// EXCEPT the inner hole `(hole_x, hole_y, hole_w, hole_h)`.
pub fn compute_cutout_curtain_rects(
    screen_w: u32,
    screen_h: u32,
    hole_x: i32,
    hole_y: i32,
    hole_w: u32,
    hole_h: u32,
) -> Vec<(i32, i32, u32, u32)> {
    let sw = screen_w as i32;
    let sh = screen_h as i32;
    if sw <= 0 || sh <= 0 {
        return Vec::new();
    }
    let hx0 = hole_x.clamp(0, sw);
    let hy0 = hole_y.clamp(0, sh);
    let hx1 = hole_x.saturating_add(hole_w as i32).clamp(0, sw);
    let hy1 = hole_y.saturating_add(hole_h as i32).clamp(0, sh);
    if hx1 <= hx0 || hy1 <= hy0 {
        return vec![(0, 0, screen_w, screen_h)];
    }

    let mut rects = Vec::with_capacity(4);
    // Top strip
    if hy0 > 0 {
        rects.push((0, 0, screen_w, hy0 as u32));
    }
    // Bottom strip
    if hy1 < sh {
        rects.push((0, hy1, screen_w, (sh - hy1) as u32));
    }
    // Left strip (between top and bottom)
    if hx0 > 0 {
        rects.push((0, hy0, hx0 as u32, (hy1 - hy0) as u32));
    }
    // Right strip (between top and bottom)
    if hx1 < sw {
        rects.push((hx1, hy0, (sw - hx1) as u32, (hy1 - hy0) as u32));
    }
    rects
}

/// Computes up to 4 non-overlapping outer border rectangles of thickness `border_px`
/// positioned **strictly outside** `(hole_x, hole_y, hole_w, hole_h)` and clamped to
/// `(0, 0, screen_w, screen_h)`.
///
/// Guarantees:
/// - Zero overlap with `[hole_x, hole_x + hole_w) × [hole_y, hole_y + hole_h)` so the
///   border can NEVER bleed into the recorded video frame.
/// - Every returned rectangle is strictly contained within `(0, 0, screen_w, screen_h)` and
///   within the union of [`compute_cutout_curtain_rects`].
pub fn compute_outer_border_rects(
    screen_w: u32,
    screen_h: u32,
    hole_x: i32,
    hole_y: i32,
    hole_w: u32,
    hole_h: u32,
    border_px: u32,
) -> Vec<(i32, i32, u32, u32)> {
    let sw = screen_w as i32;
    let sh = screen_h as i32;
    let b = border_px as i32;
    if sw <= 0 || sh <= 0 || b <= 0 || hole_w == 0 || hole_h == 0 {
        return Vec::new();
    }

    let hx0 = hole_x.clamp(0, sw);
    let hy0 = hole_y.clamp(0, sh);
    let hx1 = hole_x.saturating_add(hole_w as i32).clamp(0, sw);
    let hy1 = hole_y.saturating_add(hole_h as i32).clamp(0, sh);
    if hx1 <= hx0 || hy1 <= hy0 {
        return Vec::new();
    }

    let ox0 = hx0.saturating_sub(b).clamp(0, sw);
    let oy0 = hy0.saturating_sub(b).clamp(0, sh);
    let ox1 = hx1.saturating_add(b).clamp(0, sw);
    let oy1 = hy1.saturating_add(b).clamp(0, sh);

    let mut rects = Vec::with_capacity(4);
    // Top border strip (spans outer left..outer right, strictly above hy0)
    if oy0 < hy0 && ox1 > ox0 {
        rects.push((ox0, oy0, (ox1 - ox0) as u32, (hy0 - oy0) as u32));
    }
    // Bottom border strip (spans outer left..outer right, strictly below hy1)
    if hy1 < oy1 && ox1 > ox0 {
        rects.push((ox0, hy1, (ox1 - ox0) as u32, (oy1 - hy1) as u32));
    }
    // Left border strip (spans hy0..hy1, strictly left of hx0)
    if ox0 < hx0 && hy1 > hy0 {
        rects.push((ox0, hy0, (hx0 - ox0) as u32, (hy1 - hy0) as u32));
    }
    // Right border strip (spans hy0..hy1, strictly right of hx1)
    if hx1 < ox1 && hy1 > hy0 {
        rects.push((hx1, hy0, (ox1 - hx1) as u32, (hy1 - hy0) as u32));
    }
    rects
}

/// Maps a hole rectangle `(hole_x, hole_y, hole_w, hole_h)` from a source monitor pixel
/// coordinate space `(src_w, src_h)` to a target overlay surface coordinate space
/// `(dst_w, dst_h)` (e.g., logical Wayland output or scaled XWayland root).
///
/// Rounds **outward** (`floor` on top-left, `ceil` on bottom-right) so fractional DPI
/// scaling NEVER shrinks the cutout hole into the recorded region.
#[allow(clippy::too_many_arguments)]
pub fn scale_hole_to_surface_bounds(
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    hole_x: i32,
    hole_y: i32,
    hole_w: u32,
    hole_h: u32,
) -> (i32, i32, u32, u32) {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return (0, 0, 0, 0);
    }
    if src_w == dst_w && src_h == dst_h {
        let dw = dst_w as i32;
        let dh = dst_h as i32;
        let x0 = hole_x.clamp(0, dw);
        let y0 = hole_y.clamp(0, dh);
        let x1 = hole_x.saturating_add(hole_w as i32).clamp(x0, dw);
        let y1 = hole_y.saturating_add(hole_h as i32).clamp(y0, dh);
        return (x0, y0, (x1 - x0) as u32, (y1 - y0) as u32);
    }

    let sx = f64::from(dst_w) / f64::from(src_w);
    let sy = f64::from(dst_h) / f64::from(src_h);
    let dw = dst_w as i32;
    let dh = dst_h as i32;

    let x0 = ((f64::from(hole_x) * sx).floor() as i32).clamp(0, dw);
    let y0 = ((f64::from(hole_y) * sy).floor() as i32).clamp(0, dh);
    let x1 = ((f64::from(hole_x.saturating_add(hole_w as i32)) * sx).ceil() as i32).clamp(x0, dw);
    let y1 = ((f64::from(hole_y.saturating_add(hole_h as i32)) * sy).ceil() as i32).clamp(y0, dh);
    (x0, y0, (x1 - x0) as u32, (y1 - y0) as u32)
}

/// Finds the X11 monitor `(x, y, w, h)` that shows the captured monitor at
/// `(captured_x, captured_y)` with physical width `captured_w`.
///
/// XWayland may expose monitors in logical or physical pixels, so the origin is compared both
/// directly and scaled by the ratio of the two widths; the closest monitor wins.
pub fn match_x11_monitor(
    monitors: &[(i32, i32, u32, u32)],
    captured_x: i32,
    captured_y: i32,
    captured_w: u32,
) -> Option<(i32, i32, u32, u32)> {
    let distance = |&(mx, my, mw, _): &(i32, i32, u32, u32)| -> f64 {
        let ratio = f64::from(mw) / f64::from(captured_w.max(1));
        [1.0, ratio]
            .iter()
            .map(|s| {
                (f64::from(mx) - f64::from(captured_x) * s).abs()
                    + (f64::from(my) - f64::from(captured_y) * s).abs()
            })
            .fold(f64::INFINITY, f64::min)
    };
    monitors
        .iter()
        .min_by(|a, b| distance(a).total_cmp(&distance(b)))
        .copied()
}

/// Computes the optimal screen position `(bar_x, bar_y)` for a floating recording control bar
/// of size `(bar_w, bar_h)` relative to a monitor `(screen_x, screen_y, screen_w, screen_h)`
/// and a recording hole `(hole_x, hole_y, hole_w, hole_h)` (in global coordinates).
///
/// Priority:
/// 1. Below the hole (centered horizontally, strictly outside the hole)
/// 2. Above the hole (centered horizontally, strictly outside the hole)
/// 3. Right of the hole (vertically aligned, strictly outside the hole)
/// 4. Left of the hole (vertically aligned, strictly outside the hole)
/// 5. Fallback for near-fullscreen selections: top-right corner inside the monitor.
#[allow(clippy::too_many_arguments)]
pub fn compute_recording_bar_position(
    screen_x: i32,
    screen_y: i32,
    screen_w: u32,
    screen_h: u32,
    hole_x: i32,
    hole_y: i32,
    hole_w: u32,
    hole_h: u32,
    bar_w: u32,
    bar_h: u32,
    margin: i32,
) -> (i32, i32) {
    let sx0 = screen_x;
    let sy0 = screen_y;
    let sx1 = screen_x.saturating_add(screen_w as i32);
    let sy1 = screen_y.saturating_add(screen_h as i32);
    let bw = bar_w as i32;
    let bh = bar_h as i32;
    let m = margin.max(4);

    let max_x = (sx1 - bw - m).max(sx0);
    let max_y = (sy1 - bh - m).max(sy0);
    let min_x = (sx0 + m).min(max_x);
    let min_y = (sy0 + m).min(max_y);

    let hx0 = hole_x;
    let hy0 = hole_y;
    let hx1 = hole_x.saturating_add(hole_w as i32);
    let hy1 = hole_y.saturating_add(hole_h as i32);

    let centered_x = (hx0 + ((hole_w as i32) - bw) / 2).clamp(min_x, max_x);
    let centered_y = (hy0 + ((hole_h as i32) - bh) / 2).clamp(min_y, max_y);

    // 1. Below hole
    if hy1 + m + bh <= sy1 {
        return (centered_x, hy1 + m);
    }
    // 2. Above hole
    if hy0 - m - bh >= sy0 {
        return (centered_x, hy0 - m - bh);
    }
    // 3. Right of hole
    if hx1 + m + bw <= sx1 {
        return (hx1 + m, centered_y);
    }
    // 4. Left of hole
    if hx0 - m - bw >= sx0 {
        return (hx0 - m - bw, centered_y);
    }
    // 5. Fallback: top-right corner of the monitor
    (max_x, min_y)
}

/// Computes DPI-scaled physical pixel hit-test tolerance from a logical pixel radius.
#[inline]
pub fn dpi_scaled_tolerance(logical_px: f32, scale: f32) -> i32 {
    let s = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    (logical_px * s).round().max(4.0) as i32
}

/// Computes proportional even output dimensions `(dst_w, dst_h)` that fit strictly within
/// `(max_long, max_short)` (landscape) or `(max_short, max_long)` (portrait) without cropping.
///
/// Guarantees:
/// - Both dimensions are even (`% 2 == 0`) and `>= min_dim`.
/// - Preserves aspect ratio when downscaling >4K / 16:10 4K+ (`3840x2400`) / 5K / Ultrawide regions.
/// - Returns `(src_w & !1, src_h & !1)` unchanged when already within limits.
pub fn compute_proportional_recording_dims(
    src_w: u32,
    src_h: u32,
    min_dim: u32,
    max_long: u32,
    max_short: u32,
) -> Option<(u32, u32)> {
    let aligned_w = src_w & !1;
    let aligned_h = src_h & !1;
    if aligned_w < min_dim || aligned_h < min_dim {
        return None;
    }

    let (limit_w, limit_h) = if aligned_w >= aligned_h {
        (max_long & !1, max_short & !1)
    } else {
        (max_short & !1, max_long & !1)
    };

    if aligned_w <= limit_w && aligned_h <= limit_h {
        return Some((aligned_w, aligned_h));
    }

    let scale_w = f64::from(limit_w) / f64::from(aligned_w);
    let scale_h = f64::from(limit_h) / f64::from(aligned_h);
    let scale = scale_w.min(scale_h);

    let dst_w = ((f64::from(aligned_w) * scale).floor() as u32 & !1).clamp(min_dim & !1, limit_w);
    let dst_h = ((f64::from(aligned_h) * scale).floor() as u32 & !1).clamp(min_dim & !1, limit_h);

    Some((dst_w, dst_h))
}

/// Fast fixed-point bilinear downscaler from straight RGBA `(src_w, src_h)` to `(dst_w, dst_h)`.
/// Reuses `dst`'s allocation so per-frame heap allocations stay zero during >4K recording.
pub fn downscale_rgba_bilinear(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    dst: &mut Vec<u8>,
) {
    let expected_src = (src_w as usize) * (src_h as usize) * 4;
    let expected_dst = (dst_w as usize) * (dst_h as usize) * 4;
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 || src.len() < expected_src {
        return;
    }
    if dst.len() != expected_dst {
        dst.resize(expected_dst, 255);
    }
    if src_w == dst_w && src_h == dst_h {
        dst.copy_from_slice(&src[..expected_src]);
        return;
    }

    let sw = src_w as usize;
    let sh = src_h as usize;
    let dw = dst_w as usize;
    let dh = dst_h as usize;

    // 16.16 fixed-point step ratios
    let x_step = (((sw as u64) << 16) / (dw as u64)).max(1);
    let y_step = (((sh as u64) << 16) / (dh as u64)).max(1);

    let max_sx = sw - 1;
    let max_sy = sh - 1;

    for dy in 0..dh {
        let fy = (dy as u64) * y_step;
        let sy0 = ((fy >> 16) as usize).min(max_sy);
        let sy1 = (sy0 + 1).min(max_sy);
        let wy1 = ((fy >> 8) & 0xFF) as u32;
        let wy0 = 256 - wy1;

        let row0 = sy0 * sw * 4;
        let row1 = sy1 * sw * 4;
        let dst_row = dy * dw * 4;

        for dx in 0..dw {
            let fx = (dx as u64) * x_step;
            let sx0 = ((fx >> 16) as usize).min(max_sx);
            let sx1 = (sx0 + 1).min(max_sx);
            let wx1 = ((fx >> 8) & 0xFF) as u32;
            let wx0 = 256 - wx1;

            let i00 = row0 + sx0 * 4;
            let i10 = row0 + sx1 * 4;
            let i01 = row1 + sx0 * 4;
            let i11 = row1 + sx1 * 4;

            let w00 = wx0 * wy0;
            let w10 = wx1 * wy0;
            let w01 = wx0 * wy1;
            let w11 = wx1 * wy1;

            let di = dst_row + dx * 4;
            dst[di] = ((u32::from(src[i00]) * w00
                + u32::from(src[i10]) * w10
                + u32::from(src[i01]) * w01
                + u32::from(src[i11]) * w11
                + 32768)
                >> 16) as u8;
            dst[di + 1] = ((u32::from(src[i00 + 1]) * w00
                + u32::from(src[i10 + 1]) * w10
                + u32::from(src[i01 + 1]) * w01
                + u32::from(src[i11 + 1]) * w11
                + 32768)
                >> 16) as u8;
            dst[di + 2] = ((u32::from(src[i00 + 2]) * w00
                + u32::from(src[i10 + 2]) * w10
                + u32::from(src[i01 + 2]) * w01
                + u32::from(src[i11 + 2]) * w11
                + 32768)
                >> 16) as u8;
            dst[di + 3] = 255;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_proportional_recording_dims_preserves_aspect_without_cropping() {
        // Standard 1080p unchanged
        assert_eq!(
            compute_proportional_recording_dims(1920, 1080, 16, 3840, 2160),
            Some((1920, 1080))
        );
        // 16:10 4K+ laptop (3840x2400): must scale proportionally to 3456x2160 instead of cropping height!
        assert_eq!(
            compute_proportional_recording_dims(3840, 2400, 16, 3840, 2160),
            Some((3456, 2160))
        );
        // 5K (5120x2880): scales down cleanly to 3840x2160
        assert_eq!(
            compute_proportional_recording_dims(5120, 2880, 16, 3840, 2160),
            Some((3840, 2160))
        );
        // Super ultrawide (5120x1440): scales proportionally to 3840x1080
        assert_eq!(
            compute_proportional_recording_dims(5120, 1440, 16, 3840, 2160),
            Some((3840, 1080))
        );
        // Portrait 4K+ (2400x3840): scales proportionally to 2160x3456
        assert_eq!(
            compute_proportional_recording_dims(2400, 3840, 16, 3840, 2160),
            Some((2160, 3456))
        );
        // Too small
        assert_eq!(
            compute_proportional_recording_dims(14, 100, 16, 3840, 2160),
            None
        );
    }

    #[test]
    fn test_downscale_rgba_bilinear_solid_and_dimensions() {
        let mut src = vec![0u8; 8 * 4 * 4];
        for px in src.as_chunks_mut::<4>().0 {
            px.copy_from_slice(&[40, 120, 200, 255]);
        }
        let mut dst = Vec::new();
        downscale_rgba_bilinear(&src, 8, 4, 4, 2, &mut dst);
        assert_eq!(dst.len(), 4 * 2 * 4);
        for px in dst.as_chunks::<4>().0 {
            assert_eq!(px, &[40, 120, 200, 255]);
        }
    }

    #[test]
    fn test_dpi_scaled_tolerance() {
        assert_eq!(dpi_scaled_tolerance(8.0, 1.0), 8);
        assert_eq!(dpi_scaled_tolerance(8.0, 1.5), 12);
        assert_eq!(dpi_scaled_tolerance(8.0, 2.0), 16);
        assert_eq!(dpi_scaled_tolerance(8.0, 0.0), 8);
    }

    #[test]
    fn test_compute_outer_border_rects_never_overlap_hole() {
        let hole = (200, 100, 800, 600);
        let borders = compute_outer_border_rects(1920, 1080, hole.0, hole.1, hole.2, hole.3, 2);
        assert_eq!(borders.len(), 4);
        // Top: (198, 98, 804, 2), Bottom: (198, 700, 804, 2), Left: (198, 100, 2, 600), Right: (1000, 100, 2, 600)
        assert_eq!(borders[0], (198, 98, 804, 2));
        assert_eq!(borders[1], (198, 700, 804, 2));
        assert_eq!(borders[2], (198, 100, 2, 600));
        assert_eq!(borders[3], (1000, 100, 2, 600));

        // Verify zero overlap with recording hole
        for &(bx, by, bw, bh) in &borders {
            let overlaps = bx < hole.0 + hole.2 as i32
                && bx + bw as i32 > hole.0
                && by < hole.1 + hole.3 as i32
                && by + bh as i32 > hole.1;
            assert!(
                !overlaps,
                "Border rect {:?} overlapped hole {:?}",
                (bx, by, bw, bh),
                hole
            );
        }

        // Hole touching top-left edge (0, 0): top & left strips omitted, never pushed inside
        let edge_borders = compute_outer_border_rects(1920, 1080, 0, 0, 500, 400, 2);
        assert_eq!(edge_borders.len(), 2);
        assert_eq!(edge_borders[0], (0, 400, 502, 2));
        assert_eq!(edge_borders[1], (500, 0, 2, 400));

        // Full-screen hole -> no outer border strips
        assert!(compute_outer_border_rects(1920, 1080, 0, 0, 1920, 1080, 2).is_empty());
    }

    #[test]
    fn test_match_x11_monitor_on_multi_monitor_desktops() {
        let (left, right) = ((0, 0, 1920, 1080), (1920, 0, 1920, 1080));
        let monitors = [left, right];
        assert_eq!(match_x11_monitor(&monitors, 0, 0, 1920), Some(left));
        assert_eq!(match_x11_monitor(&monitors, 1920, 0, 1920), Some(right));
        // 2x HiDPI: captured in physical pixels, XWayland root in logical pixels.
        assert_eq!(match_x11_monitor(&monitors, 3840, 0, 3840), Some(right));
        assert_eq!(match_x11_monitor(&monitors, 1920, 0, 3840), Some(right));
        assert_eq!(match_x11_monitor(&[], 0, 0, 1920), None);
    }

    #[test]
    fn test_scale_hole_to_surface_bounds_rounds_outward() {
        // Exact 2x downscale
        assert_eq!(
            scale_hole_to_surface_bounds(3840, 2160, 1920, 1080, 200, 100, 800, 600),
            (100, 50, 400, 300)
        );
        // Fractional 1.5x (odd coordinates): top-left floors, bottom-right ceils so hole never shrinks
        let (x, y, w, h) = scale_hole_to_surface_bounds(2880, 1620, 1920, 1080, 101, 101, 301, 201);
        assert!(f64::from(x) <= 101.0 * (1920.0 / 2880.0));
        assert!(f64::from(y) <= 101.0 * (1080.0 / 1620.0));
        assert!(f64::from(x + w as i32) >= (101.0 + 301.0) * (1920.0 / 2880.0));
        assert!(f64::from(y + h as i32) >= (101.0 + 201.0) * (1080.0 / 1620.0));
    }

    #[test]
    fn test_compute_recording_bar_position_priorities() {
        // 1. Fits below hole
        assert_eq!(
            compute_recording_bar_position(0, 0, 1920, 1080, 400, 200, 600, 400, 316, 46, 12),
            (542, 612)
        );
        // 2. Touching bottom -> goes above hole
        assert_eq!(
            compute_recording_bar_position(0, 0, 1920, 1080, 400, 680, 600, 400, 316, 46, 12),
            (542, 622)
        );
        // 3. Full height on left side -> goes right of hole
        assert_eq!(
            compute_recording_bar_position(0, 0, 1920, 1080, 50, 10, 800, 1060, 316, 46, 12),
            (862, 517)
        );
        // 4. Full height on right side -> goes left of hole
        assert_eq!(
            compute_recording_bar_position(0, 0, 1920, 1080, 1000, 10, 900, 1060, 316, 46, 12),
            (672, 517)
        );
        // 5. Near-fullscreen -> top-right corner fallback
        assert_eq!(
            compute_recording_bar_position(0, 0, 1920, 1080, 10, 10, 1900, 1060, 316, 46, 12),
            (1592, 12)
        );
        // Negative monitor coordinates (left secondary monitor)
        assert_eq!(
            compute_recording_bar_position(-1920, 0, 1920, 1080, -1520, 200, 600, 400, 316, 46, 12),
            (-1378, 612)
        );
    }
}
