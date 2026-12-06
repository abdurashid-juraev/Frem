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
}
