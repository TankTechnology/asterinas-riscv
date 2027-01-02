// SPDX-License-Identifier: MPL-2.0

//! Fixed-mode EIC7700 scanout address contract, kept independent of MMIO.

use core::ops::Range;

const DC_ADDRESS_ALIGNMENT: usize = 64;
const DC_PITCH_ALIGNMENT: usize = 128;
// DC8000 `CURSOR_CONFIG`: `FORMAT_A8R8G8B8 (2) | DISPLAY0 (4)`.
const CURSOR_FORMAT_ARGB8888_DISPLAY0: u32 = 0x6;

/// Encodes `(CURSOR_LOCATION, CURSOR_CONFIG)` for DC8000's hardware cursor.
///
/// Linux DRM legacy cursor coordinates `(x, y)` represent the top-left corner
/// of the cursor sprite on the CRTC (Xorg already subtracts the cursor hotspot
/// before invoking `drmModeMoveCursor`). DC8000 `CURSOR_LOCATION` accepts
/// unsigned coordinates and shifts the sprite via `CURSOR_CONFIG`'s hardware
/// hotspot fields when `x <= 0` or `y <= 0`. Returns `None` when the sprite is
/// completely outside the active mode.
pub(super) fn encode_dc_cursor_registers(
    x: i32,
    y: i32,
    size: u32,
    mode_width: u32,
    mode_height: u32,
) -> Option<(u32, u32)> {
    let size_code: u32 = match size {
        32 => 0,
        64 => 1,
        _ => return None,
    };
    let size_i32 = size as i32;
    let width_i32 = i32::try_from(mode_width).ok()?;
    let height_i32 = i32::try_from(mode_height).ok()?;
    if x >= width_i32 || y >= height_i32 || x <= -size_i32 || y <= -size_i32 {
        return None;
    }

    let (hw_x, hw_hot_x) = if x > 0 {
        (x as u16, 0u16)
    } else {
        (0u16, (-x) as u16)
    };
    let (hw_y, hw_hot_y) = if y > 0 {
        (y as u16, 0u16)
    } else {
        (0u16, (-y) as u16)
    };

    let location = u32::from(hw_x) | (u32::from(hw_y) << 16);
    let config = ((u32::from(hw_hot_x) & 0xff) << 16)
        | ((u32::from(hw_hot_y) & 0xff) << 8)
        | (size_code << 5)
        | CURSOR_FORMAT_ARGB8888_DISPLAY0;
    Some((location, config))
}

pub(super) fn checked_scanout_span(
    address: usize,
    object_size: usize,
    width: u32,
    height: u32,
    pitch: usize,
    mode_width: u32,
    mode_height: u32,
) -> Option<Range<usize>> {
    if width == 0
        || height == 0
        || (width, height) != (mode_width, mode_height)
        || !address.is_multiple_of(DC_ADDRESS_ALIGNMENT)
        || !pitch.is_multiple_of(DC_PITCH_ALIGNMENT)
        || pitch != (width as usize).checked_mul(4)?
    {
        return None;
    }
    let size = pitch.checked_mul(height as usize)?;
    let end = address.checked_add(size)?;
    if size > object_size || u32::try_from(address).is_err() || u32::try_from(end - 1).is_err() {
        return None;
    }
    Some(address..end)
}

pub(super) fn is_wide_damage(pixels: u32, width: u32) -> bool {
    pixels >= width / 8 * 7
}

/// Selects columns for a validated, nonempty clip on a fixed XRGB8888 mode.
/// One EIC7700 FLUSH64 covers 16 pixels. The checked pitch is a multiple
/// of 128 bytes and the base is line aligned, so rounding stays on the row.
pub(super) fn damage_columns(x: Range<u32>, width: u32, exact: bool) -> Range<u32> {
    if !is_wide_damage(x.end - x.start, width) {
        return x;
    }
    if !exact {
        return 0..width;
    }
    const LINE_PIXELS: u32 = 64 / 4;
    (x.start / LINE_PIXELS * LINE_PIXELS)..(x.end.div_ceil(LINE_PIXELS) * LINE_PIXELS)
}

#[cfg(any(test, ktest))]
mod tests {
    #[cfg(ktest)]
    use ostd::prelude::ktest;

    use super::*;

    #[cfg_attr(test, test)]
    #[cfg_attr(ktest, ktest)]
    fn restricts_wide_damage_to_intersecting_cache_lines() {
        assert_eq!(damage_columns(120..1800, 1920, false), 0..1920);
        assert_eq!(damage_columns(120..1800, 1920, true), 112..1808);
        for exact in [false, true] {
            assert_eq!(damage_columns(0..1920, 1920, exact), 0..1920);
            assert_eq!(damage_columns(23..1702, 1920, exact), 23..1702);
        }
        // Compare every clip on a small aligned mode to a pixel oracle.
        for left in 0..64 {
            for right in left + 1..=64 {
                let cols = damage_columns(left..right, 64, true);
                assert!(cols.start <= left && right <= cols.end && cols.end <= 64);
                for line in (0..64).step_by(16) {
                    let dirty = left < line + 16 && right > line;
                    assert_eq!(cols.start < line + 16 && cols.end > line, dirty);
                }
            }
        }
    }

    #[cfg_attr(test, test)]
    #[cfg_attr(ktest, ktest)]
    fn accepts_the_megrez_mode_and_contiguous_dma_span() {
        assert_eq!(
            checked_scanout_span(0xf800_0000, 8_294_400, 1920, 1080, 7680, 1920, 1080),
            Some(0xf800_0000..0xf87e_9000)
        );
    }

    #[cfg_attr(test, test)]
    #[cfg_attr(ktest, ktest)]
    fn rejects_bad_mode_stride_extent_and_address() {
        assert!(
            checked_scanout_span(0xf800_0000, 8_294_400, 1280, 1080, 7680, 1920, 1080).is_none()
        );
        assert!(
            checked_scanout_span(0xf800_0000, 8_294_400, 1920, 1080, 5120, 1920, 1080).is_none()
        );
        assert!(
            checked_scanout_span(0xf800_0000, 8_294_399, 1920, 1080, 7680, 1920, 1080).is_none()
        );
        assert!(
            checked_scanout_span(0xffff_ffc0, 8_294_400, 1920, 1080, 7680, 1920, 1080).is_none()
        );
        assert!(
            checked_scanout_span(0xf800_0004, 8_294_400, 1920, 1080, 7680, 1920, 1080).is_none()
        );
    }

    #[cfg_attr(test, test)]
    #[cfg_attr(ktest, ktest)]
    fn encodes_dc8000_hardware_cursor_location_and_edge_clipping() {
        // Interior 64x64 cursor at (300, 400): size_code=1 -> (1 << 5) | 6 = 0x26.
        assert_eq!(
            encode_dc_cursor_registers(300, 400, 64, 1920, 1080),
            Some((300 | (400 << 16), 0x26))
        );
        // Interior 32x32 cursor at (10, 20): size_code=0 -> 0x06.
        assert_eq!(
            encode_dc_cursor_registers(10, 20, 32, 1920, 1080),
            Some((10 | (20 << 16), 0x06))
        );
        // Negative top-left edge (-9, -5): clamped to (0, 0) with hw_hot=(9, 5).
        assert_eq!(
            encode_dc_cursor_registers(-9, -5, 64, 1920, 1080),
            Some((0, (9 << 16) | (5 << 8) | 0x26))
        );
        // Completely off-screen on all four sides returns None (hide plane).
        assert_eq!(encode_dc_cursor_registers(1920, 100, 64, 1920, 1080), None);
        assert_eq!(encode_dc_cursor_registers(100, 1080, 64, 1920, 1080), None);
        assert_eq!(encode_dc_cursor_registers(-64, 100, 64, 1920, 1080), None);
        assert_eq!(encode_dc_cursor_registers(100, -64, 64, 1920, 1080), None);
    }
}
