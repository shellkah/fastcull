//! Pure loupe zoom model: smooth zoom levels, edge clamping and layout.
//!
//! No Slint types here so it stays unit-testable. The view is stored as a
//! scale (screen px per photo px) plus a centre as a fraction of the photo;
//! everything derived from it (`effective`, `layout`) is re-clamped against the
//! *current* photo and viewport and never written back, so a transient resize
//! or a smaller photo does not lose the remembered view.

use culler_core::decode::TargetSize;

/// Hard upper bound on zoom (400%); raised to `fit` for tiny photos.
pub const MAX_SCALE: f32 = 4.0;
/// Multiplicative step per zoom key press.
const STEP: f32 = 1.25;
const EPS: f32 = 1e-4;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Size {
    pub w: f32,
    pub h: f32,
}

/// Zoom `scale` with the view centre `cx`/`cy` as fractions of the photo.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct View {
    pub scale: f32,
    pub cx: f32,
    pub cy: f32,
}

/// `x/y/w/h`: photo rect in viewport physical px. `box_*`: visible region as
/// fractions of the photo (the mini-map's viewport box).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Layout {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub scale: f32,
    pub box_x: f32,
    pub box_y: f32,
    pub box_w: f32,
    pub box_h: f32,
}

/// Sticky loupe zoom. `remembered` survives zoom-out-to-fit so `Z` can return
/// to the previous level, and survives navigation (carry-over is inherent).
#[derive(Clone, Copy, Debug, Default)]
pub struct ZoomState {
    pub active: bool,
    remembered: Option<View>,
}

fn valid(s: Size) -> bool {
    s.w.is_finite() && s.h.is_finite() && s.w > 0.0 && s.h > 0.0
}

/// Scale at which the whole photo fits the viewport.
pub fn fit_scale(photo: Size, vp: Size) -> f32 {
    (vp.w / photo.w).min(vp.h / photo.h)
}

/// Next zoom level: x1.25 steps, but never skipping over 100%, clamped to
/// `[min, max]`.
pub fn next_scale(scale: f32, zoom_in: bool, min: f32, max: f32) -> f32 {
    let raw = if zoom_in {
        let n = scale * STEP;
        if scale < 1.0 - EPS && n > 1.0 { 1.0 } else { n }
    } else {
        let n = scale / STEP;
        if scale > 1.0 + EPS && n < 1.0 { 1.0 } else { n }
    };
    raw.clamp(min, max.max(min))
}

/// Per-axis centre clamp: centre the axis if it fits, else keep it in bounds.
fn clamp_axis(c: f32, photo: f32, vp: f32, scale: f32) -> f32 {
    let half = vp / (2.0 * photo * scale);
    if half >= 0.5 {
        0.5
    } else {
        c.clamp(half, 1.0 - half)
    }
}

/// Clamp a raw view against this photo and viewport.
fn clamp_view(v: View, photo: Size, vp: Size) -> View {
    let fit = fit_scale(photo, vp);
    let scale = v.scale.clamp(fit, MAX_SCALE.max(fit));
    View {
        scale,
        cx: clamp_axis(v.cx, photo.w, vp.w, scale),
        cy: clamp_axis(v.cy, photo.h, vp.h, scale),
    }
}

impl ZoomState {
    /// The clamped view for this photo/viewport; never writes `remembered`.
    /// `None` if either size has a zero or non-finite dimension.
    pub fn effective(&self, photo: Size, vp: Size) -> Option<View> {
        if !valid(photo) || !valid(vp) {
            return None;
        }
        let fit = fit_scale(photo, vp);
        let raw = self.remembered.unwrap_or(View {
            scale: fit,
            cx: 0.5,
            cy: 0.5,
        });
        Some(clamp_view(raw, photo, vp))
    }

    /// Placement of the photo in the viewport plus the visible-region box.
    pub fn layout(&self, photo: Size, vp: Size) -> Option<Layout> {
        let v = self.effective(photo, vp)?;
        let (w, h) = (photo.w * v.scale, photo.h * v.scale);
        let (hw, hh) = ((vp.w / w / 2.0).min(0.5), (vp.h / h / 2.0).min(0.5));
        Some(Layout {
            x: vp.w / 2.0 - v.cx * w,
            y: vp.h / 2.0 - v.cy * h,
            w,
            h,
            scale: v.scale,
            box_x: v.cx - hw,
            box_y: v.cy - hh,
            box_w: 2.0 * hw,
            box_h: 2.0 * hh,
        })
    }

    /// `Z`: leave zoom, or enter it at the remembered view (first time: 2x fit
    /// centred). Leaving keeps `remembered` as the last zoom change wrote it.
    pub fn toggle(&mut self, photo: Size, vp: Size) {
        if self.active {
            self.active = false;
            return;
        }
        if !valid(photo) || !valid(vp) {
            return;
        }
        let fit = fit_scale(photo, vp);
        let raw = self.remembered.unwrap_or(View {
            scale: 2.0 * fit,
            cx: 0.5,
            cy: 0.5,
        });
        self.remembered = Some(clamp_view(raw, photo, vp));
        self.active = true;
    }

    /// Leave zoom without touching the remembered view.
    pub fn exit(&mut self) {
        self.active = false;
    }

    /// One zoom step about `anchor` (viewport px), keeping the photo point
    /// under it fixed. Reaching fit on the way out deactivates without
    /// overwriting `remembered`, so `Z` returns to the pre-zoom-out level.
    pub fn zoom_step(&mut self, zoom_in: bool, anchor: (f32, f32), photo: Size, vp: Size) {
        if !valid(photo) || !valid(vp) {
            return;
        }
        let fit = fit_scale(photo, vp);
        if !self.active && !zoom_in {
            return;
        }
        let cur = if self.active {
            // `active` implies remembered was written; fall back to fit anyway.
            self.effective(photo, vp)
        } else {
            Some(View {
                scale: fit,
                cx: 0.5,
                cy: 0.5,
            })
        };
        let Some(cur) = cur else { return };
        let next = next_scale(cur.scale, zoom_in, fit, MAX_SCALE.max(fit));
        if next <= fit + EPS {
            // Out to fit exits; a tiny photo (fit above the cap) cannot zoom in.
            if !zoom_in {
                self.active = false;
            }
            return;
        }
        // Photo point under the anchor, then solve the new centre that keeps it.
        let (w, h) = (photo.w * cur.scale, photo.h * cur.scale);
        let px = (anchor.0 - (vp.w / 2.0 - cur.cx * w)) / w;
        let py = (anchor.1 - (vp.h / 2.0 - cur.cy * h)) / h;
        let raw = View {
            scale: next,
            cx: px - (anchor.0 - vp.w / 2.0) / (photo.w * next),
            cy: py - (anchor.1 - vp.h / 2.0) / (photo.h * next),
        };
        self.remembered = Some(clamp_view(raw, photo, vp));
        self.active = true;
    }

    /// Which decode target the loupe needs right now.
    pub fn target(&self, fit_w: u32, fit_h: u32) -> TargetSize {
        if self.active {
            TargetSize::Full // bypasses the LRU cache (dedicated slot)
        } else {
            TargetSize::Fit(fit_w, fit_h)
        }
    }
}

/// Zoom readout, e.g. `100%`.
pub fn label(scale: f32) -> String {
    format!("{}%", (scale * 100.0).round() as i32)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PHOTO: Size = Size {
        w: 6000.0,
        h: 4000.0,
    };
    const VP: Size = Size {
        w: 1600.0,
        h: 1000.0,
    };
    const CENTRE: (f32, f32) = (800.0, 500.0);

    fn active_at(scale: f32, cx: f32, cy: f32) -> ZoomState {
        ZoomState {
            active: true,
            remembered: Some(View { scale, cx, cy }),
        }
    }

    #[test]
    fn first_toggle_is_2x_fit_centred() {
        let mut z = ZoomState::default();
        z.toggle(PHOTO, VP);
        assert!(z.active);
        assert_eq!(
            z.effective(PHOTO, VP),
            Some(View {
                scale: 0.5,
                cx: 0.5,
                cy: 0.5
            })
        );
    }

    #[test]
    fn toggle_returns_to_remembered() {
        let mut z = ZoomState::default();
        z.toggle(PHOTO, VP);
        z.zoom_step(true, (500.0, 300.0), PHOTO, VP);
        let before = z.effective(PHOTO, VP);
        z.toggle(PHOTO, VP);
        assert!(!z.active);
        z.toggle(PHOTO, VP);
        assert!(z.active);
        assert_eq!(z.effective(PHOTO, VP), before);
    }

    #[test]
    fn steps_are_1_25_and_stop_at_100() {
        assert_eq!(next_scale(0.9, true, 0.25, 4.0), 1.0);
        assert_eq!(next_scale(1.0, true, 0.25, 4.0), 1.25);
        assert_eq!(next_scale(1.1, false, 0.25, 4.0), 1.0);
    }

    #[test]
    fn zoom_out_to_fit_exits_and_keeps_memory() {
        let mut z = active_at(0.3125, 0.5, 0.5);
        z.zoom_step(false, CENTRE, PHOTO, VP);
        assert!(!z.active);
        z.toggle(PHOTO, VP);
        assert_eq!(z.effective(PHOTO, VP).unwrap().scale, 0.3125);
    }

    #[test]
    fn zoom_in_from_fit_enters() {
        let mut z = ZoomState::default();
        z.zoom_step(true, CENTRE, PHOTO, VP);
        assert!(z.active);
        assert_eq!(z.effective(PHOTO, VP).unwrap().scale, 0.3125);
    }

    #[test]
    fn zoom_keeps_anchor_fixed() {
        let mut z = active_at(0.5, 0.5, 0.5);
        let anchor = (900.0, 520.0);
        let l0 = z.layout(PHOTO, VP).unwrap();
        let p0 = ((anchor.0 - l0.x) / l0.w, (anchor.1 - l0.y) / l0.h);
        z.zoom_step(true, anchor, PHOTO, VP);
        let l1 = z.layout(PHOTO, VP).unwrap();
        assert!(l1.scale > l0.scale);
        let p1 = ((anchor.0 - l1.x) / l1.w, (anchor.1 - l1.y) / l1.h);
        assert!((p0.0 - p1.0).abs() < 1e-3 && (p0.1 - p1.1).abs() < 1e-3);
    }

    #[test]
    fn max_is_400() {
        let mut z = ZoomState::default();
        for _ in 0..40 {
            z.zoom_step(true, CENTRE, PHOTO, VP);
        }
        assert_eq!(z.effective(PHOTO, VP).unwrap().scale, 4.0);
    }

    #[test]
    fn tiny_image_cannot_zoom() {
        let photo = Size { w: 200.0, h: 100.0 };
        let mut z = ZoomState::default();
        z.zoom_step(true, CENTRE, photo, VP);
        let v = z.effective(photo, VP).unwrap();
        assert_eq!(v.scale, fit_scale(photo, VP));
        assert!(v.cx.is_finite() && v.cy.is_finite());
    }

    #[test]
    fn narrow_axis_stays_centred() {
        let photo = Size {
            w: 4000.0,
            h: 6000.0,
        };
        let z = active_at(0.2, 0.9, 0.5);
        let l = z.layout(photo, VP).unwrap();
        assert_eq!(l.x, (1600.0 - 800.0) / 2.0);
        assert_eq!(z.effective(photo, VP).unwrap().cx, 0.5);
    }

    #[test]
    fn clamps_to_edges() {
        let z = active_at(0.5, 0.0, 0.5);
        let half_w = 1600.0 / (2.0 * 6000.0 * 0.5);
        assert!((z.effective(PHOTO, VP).unwrap().cx - half_w).abs() < 1e-6);
    }

    #[test]
    fn below_fit_shows_fit_stays_active() {
        let z = active_at(0.2, 0.3, 0.3);
        assert_eq!(z.effective(PHOTO, VP).unwrap().scale, 0.25);
        assert!(z.active);
        assert_eq!(z.remembered.unwrap().scale, 0.2);
    }

    #[test]
    fn layout_reclamps_on_smaller_viewport() {
        let z = active_at(0.5, 0.3, 0.5);
        let small = Size { w: 800.0, h: 500.0 };
        let l = z.layout(PHOTO, small).unwrap();
        let v = z.effective(PHOTO, small).unwrap();
        assert_eq!(v.cx, 0.3); // legal at this size, so preserved
        assert!(l.box_x >= 0.0 && l.box_x + l.box_w <= 1.0 + 1e-6);
        assert!(l.box_y >= 0.0 && l.box_y + l.box_h <= 1.0 + 1e-6);
    }

    #[test]
    fn zero_sizes_give_none() {
        let z = ZoomState::default();
        assert!(z.layout(Size { w: 0.0, h: 10.0 }, VP).is_none());
        assert!(z.effective(PHOTO, Size { w: 0.0, h: 0.0 }).is_none());
    }

    #[test]
    fn label_formats() {
        assert_eq!(label(1.0), "100%");
        assert_eq!(label(0.3125), "31%");
    }
}
