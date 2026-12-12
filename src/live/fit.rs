//! Pure geometry for the live output: output size and letterboxing.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

/// Scale `w×h` down to fit `max_w×max_h`, keeping the aspect ratio, never
/// upscaling, rounding down to even numbers, at least 2×2.
pub fn output_size(w: u32, h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    let (w, h) = match scaled(w, h, w.min(max_w), h.min(max_h)) {
        Some(r) => (r.w, r.h),
        None => (0, 0),
    };
    ((w & !1).max(2), (h & !1).max(2))
}

/// Largest `w x h` with the aspect ratio of the source that fits into the box.
fn scaled(src_w: u32, src_h: u32, box_w: u32, box_h: u32) -> Option<Rect> {
    if src_w == 0 || src_h == 0 {
        return None;
    }
    let (sw, sh, bw, bh) = (src_w as u64, src_h as u64, box_w as u64, box_h as u64);
    let (w, h) = if sw * bh > sh * bw {
        (bw, sh * bw / sw)
    } else {
        (sw * bh / sh, bh)
    };
    Some(Rect {
        x: 0,
        y: 0,
        w: w as u32,
        h: h as u32,
    })
}

/// Centered rectangle of `src` letterboxed into `out`. `None` for an empty source.
/// Width, height and offsets are even so NV12 chroma lines up with the bars.
pub fn fit(src_w: u32, src_h: u32, out_w: u32, out_h: u32) -> Option<Rect> {
    let r = scaled(src_w, src_h, out_w, out_h)?;
    let w = (r.w & !1).clamp(2.min(out_w), out_w);
    let h = (r.h & !1).clamp(2.min(out_h), out_h);
    Some(Rect {
        x: ((out_w - w) / 2) & !1,
        y: ((out_h - h) / 2) & !1,
        w,
        h,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_size_caps_and_keeps_aspect() {
        assert_eq!(output_size(2560, 1440, 1920, 1080), (1920, 1080));
        assert_eq!(output_size(1000, 1000, 1920, 1080), (1000, 1000));
        assert_eq!(output_size(3001, 1001, 1920, 1080), (1920, 640));
        assert_eq!(output_size(1279, 719, 1280, 720), (1278, 718));
    }

    #[test]
    fn fit_letterboxes_into_fixed_output() {
        assert_eq!(
            fit(800, 600, 1920, 1080),
            Some(Rect {
                x: 240,
                y: 0,
                w: 1440,
                h: 1080
            })
        );
        assert_eq!(
            fit(1920, 540, 1920, 1080),
            Some(Rect {
                x: 0,
                y: 270,
                w: 1920,
                h: 540
            })
        );
    }

    #[test]
    fn fit_rejects_empty_source() {
        assert_eq!(fit(0, 600, 1920, 1080), None);
        assert_eq!(fit(800, 0, 1920, 1080), None);
    }
}
