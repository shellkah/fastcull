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

/// True when `a` and `b` place the photo identically on screen, to well under
/// a pixel (`photo` px times scale gives the on-screen distance), so float
/// noise in the clamp never reads as a move.
fn same_view(a: View, b: View, photo: Size) -> bool {
    const PX: f32 = 0.01;
    (a.scale - b.scale).abs() <= EPS * a.scale.max(b.scale)
        && ((a.cx - b.cx) * photo.w * a.scale).abs() < PX
        && ((a.cy - b.cy) * photo.h * a.scale).abs() < PX
}

/// Keyboard pan direction.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PanDir {
    Left,
    Right,
    Up,
    Down,
}

/// Keyboard pan distance: a tenth or half of the viewport, or to the edge.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PanAmount {
    Step,
    Half,
    Edge,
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
    /// centred, at most 400%). Entering never rewrites a remembered view — this
    /// photo's clamp of it is only what `effective` shows (spec §4 call 8).
    pub fn toggle(&mut self, photo: Size, vp: Size) {
        if self.active {
            self.active = false;
            return;
        }
        if !valid(photo) || !valid(vp) {
            return;
        }
        if self.remembered.is_none() {
            // Capped, so a tiny photo (fit above 400%) can't seed a level
            // above the cap for the photos after it.
            let fit = fit_scale(photo, vp);
            self.remembered = Some(View {
                scale: (2.0 * fit).min(MAX_SCALE),
                cx: 0.5,
                cy: 0.5,
            });
        }
        self.active = true;
    }

    /// Record a pointer/key move from `cur` (the effective view) to `raw`.
    /// A move that clamps back onto `cur` — an arrow at the edge, or any move
    /// on a photo shown below its remembered level — changes nothing on
    /// screen, so it leaves the remembered level and spot alone (spec §4
    /// calls 5, 8, 10).
    fn commit_move(&mut self, cur: View, raw: View, photo: Size, vp: Size) {
        let next = clamp_view(raw, photo, vp);
        if !same_view(next, cur, photo) {
            self.remembered = Some(next);
        }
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

    /// Keyboard pan. Moves the clamped view by a viewport fraction (or to the
    /// edge) and writes it back; a no-op when not zoomed or when the view
    /// can't move that way.
    pub fn pan(&mut self, dir: PanDir, amount: PanAmount, photo: Size, vp: Size) {
        if !self.active {
            return;
        }
        let Some(cur) = self.effective(photo, vp) else {
            return;
        };
        let frac = match amount {
            PanAmount::Step => 0.1,
            PanAmount::Half => 0.5,
            PanAmount::Edge => 0.0,
        };
        let horiz = matches!(dir, PanDir::Left | PanDir::Right);
        let forward = matches!(dir, PanDir::Right | PanDir::Down);
        let mut raw = cur;
        let (c, photo_len, vp_len) = if horiz {
            (&mut raw.cx, photo.w, vp.w)
        } else {
            (&mut raw.cy, photo.h, vp.h)
        };
        if amount == PanAmount::Edge {
            // Beyond either bound; the clamp lands exactly on it.
            *c = if forward { 1.0 } else { 0.0 };
        } else {
            let d = frac * vp_len / (photo_len * cur.scale);
            *c += if forward { d } else { -d };
        }
        self.commit_move(cur, raw, photo, vp);
    }

    /// Pointer drag by `(dx, dy)` viewport px: the content follows the pointer.
    pub fn drag_by(&mut self, dx: f32, dy: f32, photo: Size, vp: Size) {
        if !self.active {
            return;
        }
        let Some(cur) = self.effective(photo, vp) else {
            return;
        };
        let raw = View {
            scale: cur.scale,
            cx: cur.cx - dx / (photo.w * cur.scale),
            cy: cur.cy - dy / (photo.h * cur.scale),
        };
        self.commit_move(cur, raw, photo, vp);
    }

    /// Mini-map click/drag: centre the view on photo fraction `(fx, fy)`.
    pub fn center_on(&mut self, fx: f32, fy: f32, photo: Size, vp: Size) {
        if !self.active {
            return;
        }
        let Some(cur) = self.effective(photo, vp) else {
            return;
        };
        let raw = View {
            scale: cur.scale,
            cx: fx,
            cy: fy,
        };
        self.commit_move(cur, raw, photo, vp);
    }

    /// Double-click: leave zoom if zoomed; else enter it (remembered scale, or
    /// 2x fit) centred on the photo point under `at` (viewport px, fit layout).
    pub fn double_click(&mut self, at: (f32, f32), photo: Size, vp: Size) {
        if self.active {
            self.exit();
            return;
        }
        if !valid(photo) || !valid(vp) {
            return;
        }
        let fit = fit_scale(photo, vp);
        let (w, h) = (photo.w * fit, photo.h * fit);
        let fx = ((at.0 - (vp.w - w) / 2.0) / w).clamp(0.0, 1.0);
        let fy = ((at.1 - (vp.h - h) / 2.0) / h).clamp(0.0, 1.0);
        let scale = self.remembered.map_or(2.0 * fit, |v| v.scale);
        let raw = View {
            scale,
            cx: fx,
            cy: fy,
        };
        let v = clamp_view(raw, photo, vp);
        // The clamp lifts a tiny photo's level to its fit (above 400%); never
        // remember more than the cap, as in `toggle`.
        self.remembered = Some(View {
            scale: v.scale.min(MAX_SCALE),
            ..v
        });
        self.active = true;
    }

    /// Which decode target the loupe needs right now.
    pub fn target(&self, fit_w: u32, fit_h: u32) -> TargetSize {
        if self.active {
            TargetSize::Full // bypasses the fit LRU (cached in `pipeline::FullCache`)
        } else {
            TargetSize::Fit(fit_w, fit_h)
        }
    }
}

/// Zoom readout, e.g. `100%`.
pub fn label(scale: f32) -> String {
    format!("{}%", (scale * 100.0).round() as i32)
}

/// Logical px of wheel travel per zoom step: one mouse-wheel notch, which
/// Slint's winit backend delivers as 60 logical px (`LineDelta * 60`), so each
/// notch is exactly one step (spec §3.1, R7). Touchpads send smaller pixel
/// deltas that accumulate to the same.
pub const WHEEL_PX_PER_STEP: f32 = 60.0;
/// Most zoom steps one wheel event may produce (fit to 400% is ~13).
const MAX_WHEEL_STEPS: f32 = 32.0;

/// Fold one wheel `delta` (logical px; positive = wheel turned away from the
/// user = zoom in) into the running accumulator `acc`. Returns the zoom steps
/// to apply (positive = in) and the new accumulator. A reversal drops the
/// leftover travel of the old direction, so the first notch back responds.
pub fn wheel_steps(acc: f32, delta: f32) -> (i32, f32) {
    if !delta.is_finite() || delta == 0.0 {
        return (0, acc);
    }
    let base = if acc * delta < 0.0 { 0.0 } else { acc };
    let total = base + delta;
    let raw = (total / WHEEL_PX_PER_STEP).trunc();
    let steps = raw.clamp(-MAX_WHEEL_STEPS, MAX_WHEEL_STEPS);
    let rest = if steps == raw {
        total - steps * WHEEL_PX_PER_STEP
    } else {
        0.0
    };
    (steps as i32, rest)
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

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-5
    }

    #[test]
    fn pan_step_is_tenth_of_viewport() {
        let mut z = active_at(0.5, 0.5, 0.5);
        z.pan(PanDir::Right, PanAmount::Step, PHOTO, VP);
        assert!(close(
            z.effective(PHOTO, VP).unwrap().cx,
            0.5 + 160.0 / 3000.0
        ));
    }

    #[test]
    fn pan_half_is_half_viewport() {
        let mut z = active_at(0.5, 0.3, 0.5);
        z.pan(PanDir::Right, PanAmount::Half, PHOTO, VP);
        assert!(close(
            z.effective(PHOTO, VP).unwrap().cx,
            0.3 + 800.0 / 3000.0
        ));
    }

    #[test]
    fn pan_vertical_uses_viewport_height() {
        let mut z = active_at(0.5, 0.5, 0.5);
        z.pan(PanDir::Down, PanAmount::Step, PHOTO, VP);
        assert!(close(
            z.effective(PHOTO, VP).unwrap().cy,
            0.5 + 100.0 / 2000.0
        ));
    }

    #[test]
    fn pan_edge_jumps() {
        let mut z = active_at(0.5, 0.5, 0.5);
        z.pan(PanDir::Left, PanAmount::Edge, PHOTO, VP);
        let half_w = 1600.0 / (2.0 * 3000.0);
        assert!(close(z.effective(PHOTO, VP).unwrap().cx, half_w));
        z.pan(PanDir::Right, PanAmount::Edge, PHOTO, VP);
        assert!(close(z.effective(PHOTO, VP).unwrap().cx, 1.0 - half_w));
    }

    #[test]
    fn pan_at_edge_is_noop() {
        let mut z = active_at(0.5, 0.5, 0.5);
        z.pan(PanDir::Left, PanAmount::Edge, PHOTO, VP);
        let before = z.effective(PHOTO, VP);
        z.pan(PanDir::Left, PanAmount::Step, PHOTO, VP);
        assert_eq!(z.effective(PHOTO, VP), before);
    }

    #[test]
    fn drag_moves_content_with_pointer() {
        let mut z = active_at(0.5, 0.5, 0.5);
        z.drag_by(300.0, 0.0, PHOTO, VP);
        let v = z.effective(PHOTO, VP).unwrap();
        assert!(close(v.cx, 0.5 - 300.0 / 3000.0));
        assert_eq!(v.cy, 0.5);
    }

    #[test]
    fn center_on_minimap_point() {
        let mut z = active_at(0.5, 0.5, 0.5);
        z.center_on(0.8, 0.2, PHOTO, VP);
        let v = z.effective(PHOTO, VP).unwrap();
        // Legal centre range at 0.5: cx in [0.2667, 0.7333], cy in [0.25, 0.75].
        assert!(close(v.cx, 1.0 - 1600.0 / 6000.0));
        assert!(close(v.cy, 0.25));
    }

    #[test]
    fn double_click_from_fit_zooms_on_point() {
        let mut z = ZoomState::default();
        // At fit (0.25) the photo is 1500x1000 at x=50, y=0; fraction (0.25, 0.25).
        z.double_click((50.0 + 375.0, 250.0), PHOTO, VP);
        assert!(z.active);
        let v = z.effective(PHOTO, VP).unwrap();
        assert_eq!(v.scale, 0.5);
        assert!(close(v.cx, 1600.0 / 6000.0)); // 0.25 clamped to the left bound
        assert!(close(v.cy, 0.25));
    }

    #[test]
    fn double_click_outside_photo_clamps_fraction() {
        let mut z = ZoomState::default();
        z.double_click((0.0, 0.0), PHOTO, VP);
        let v = z.effective(PHOTO, VP).unwrap();
        assert!(close(v.cx, 1600.0 / 6000.0));
        assert!(close(v.cy, 0.25));
    }

    #[test]
    fn double_click_uses_remembered_scale() {
        let mut z = active_at(1.0, 0.5, 0.5);
        z.exit();
        z.double_click(CENTRE, PHOTO, VP);
        assert!(z.active);
        assert_eq!(z.effective(PHOTO, VP).unwrap().scale, 1.0);
    }

    #[test]
    fn double_click_when_zoomed_exits() {
        let mut z = active_at(0.5, 0.4, 0.5);
        z.double_click(CENTRE, PHOTO, VP);
        assert!(!z.active);
        assert_eq!(z.remembered.unwrap().cx, 0.4);
    }

    /// One mouse-wheel notch as Slint delivers it (`LineDelta * 60`).
    const NOTCH: f32 = 60.0;

    #[test]
    fn one_notch_is_one_step() {
        // Away from the user zooms in, towards zooms out; nothing left over.
        assert_eq!(wheel_steps(0.0, NOTCH), (1, 0.0));
        assert_eq!(wheel_steps(0.0, -NOTCH), (-1, 0.0));
        assert_eq!(WHEEL_PX_PER_STEP, NOTCH);
    }

    #[test]
    fn wheel_accumulates_to_whole_steps() {
        // Half a step: nothing yet, travel kept.
        assert_eq!(wheel_steps(0.0, 30.0), (0, 30.0));
        // The other half completes it.
        assert_eq!(wheel_steps(30.0, 30.0), (1, 0.0));
        // A big touchpad delta: whole steps, remainder banked.
        assert_eq!(wheel_steps(0.0, 150.0), (2, 30.0));
    }

    #[test]
    fn wheel_reversal_drops_old_travel() {
        // 30 px banked towards zoom-in, then a notch back: one step out at once.
        assert_eq!(wheel_steps(30.0, -NOTCH), (-1, 0.0));
        assert_eq!(wheel_steps(-30.0, 10.0), (0, 10.0));
    }

    #[test]
    fn wheel_ignores_junk_and_caps_steps() {
        assert_eq!(wheel_steps(12.0, 0.0), (0, 12.0));
        assert_eq!(wheel_steps(12.0, f32::NAN), (0, 12.0));
        assert_eq!(wheel_steps(12.0, f32::INFINITY), (0, 12.0));
        assert_eq!(wheel_steps(0.0, 1.0e9), (32, 0.0));
        assert_eq!(wheel_steps(0.0, -1.0e9), (-32, 0.0));
    }

    #[test]
    fn pan_inactive_is_noop() {
        let mut z = ZoomState::default();
        z.pan(PanDir::Right, PanAmount::Half, PHOTO, VP);
        z.drag_by(50.0, 50.0, PHOTO, VP);
        z.center_on(0.9, 0.9, PHOTO, VP);
        assert!(!z.active);
        assert!(z.remembered.is_none());
    }

    /// 2000x3000 portrait: at 0.5 it is 1000 px wide in the 1600 px viewport,
    /// so its horizontal axis is centred and cannot pan.
    const PORTRAIT: Size = Size {
        w: 2000.0,
        h: 3000.0,
    };

    fn remembered(z: &ZoomState) -> View {
        z.remembered.expect("remembered view")
    }

    #[test]
    fn below_fit_moves_keep_memory() {
        // Spec §4 call 10: the carried 0.2 is below this photo's fit (0.25),
        // so it shows at fit; arrows, drag and the mini-map do nothing here
        // and must leave the remembered level and spot alone.
        let mut z = active_at(0.2, 0.3, 0.3);
        let before = remembered(&z);
        for dir in [PanDir::Left, PanDir::Right, PanDir::Up, PanDir::Down] {
            for amount in [PanAmount::Step, PanAmount::Half, PanAmount::Edge] {
                z.pan(dir, amount, PHOTO, VP);
            }
        }
        z.drag_by(300.0, -200.0, PHOTO, VP);
        z.center_on(0.9, 0.1, PHOTO, VP);
        assert_eq!(remembered(&z), before);
        assert_eq!(
            z.effective(PHOTO, VP),
            Some(View {
                scale: 0.25,
                cx: 0.5,
                cy: 0.5
            })
        );
    }

    #[test]
    fn edge_noop_keeps_memory() {
        // Spec §4 call 5: carried cx 0.95 clamps to 0.7333 here; moving
        // further right changes nothing, so the carried 0.95 survives.
        let mut z = active_at(0.5, 0.95, 0.5);
        let before = remembered(&z);
        z.pan(PanDir::Right, PanAmount::Step, PHOTO, VP);
        z.pan(PanDir::Right, PanAmount::Edge, PHOTO, VP);
        z.drag_by(-300.0, 0.0, PHOTO, VP); // content left = view right
        z.center_on(1.0, 0.5, PHOTO, VP);
        assert_eq!(remembered(&z), before);
        // A real move still writes the (clamped) view it lands on.
        z.pan(PanDir::Left, PanAmount::Step, PHOTO, VP);
        let v = remembered(&z);
        assert!(close(v.cx, 1.0 - 1600.0 / 6000.0 - 160.0 / 3000.0));
    }

    #[test]
    fn toggle_on_portrait_keeps_remembered_spot() {
        // Z must not bake this photo's clamp (cx 0.5) into the memory.
        let mut z = active_at(0.5, 0.7, 0.4);
        z.exit();
        z.toggle(PORTRAIT, VP);
        assert!(z.active);
        assert_eq!(z.effective(PORTRAIT, VP).unwrap().cx, 0.5);
        assert_eq!(
            remembered(&z),
            View {
                scale: 0.5,
                cx: 0.7,
                cy: 0.4
            }
        );
    }

    #[test]
    fn flip_round_trip_keeps_spot() {
        // Spec §4 call 8: A -> B -> A, pressing arrows on B that can't move
        // its centred axis, lands back on A's spot.
        let mut z = active_at(0.5, 0.7, 0.4);
        let on_a = z.effective(PHOTO, VP);
        z.pan(PanDir::Left, PanAmount::Step, PORTRAIT, VP);
        z.pan(PanDir::Right, PanAmount::Half, PORTRAIT, VP);
        assert_eq!(z.effective(PHOTO, VP), on_a);
    }

    #[test]
    fn tiny_image_first_toggle_seeds_at_most_max() {
        // Fit is 8.0 here: 2x fit would remember 1600%.
        let tiny = Size { w: 200.0, h: 100.0 };
        let mut z = ZoomState::default();
        z.toggle(tiny, VP);
        assert!(z.active);
        assert!(remembered(&z).scale <= MAX_SCALE);
        assert_eq!(z.effective(tiny, VP).unwrap().scale, 8.0); // shown at fit
    }

    #[test]
    fn tiny_image_double_click_remembers_at_most_max() {
        let tiny = Size { w: 200.0, h: 100.0 };
        let mut z = ZoomState::default();
        z.double_click(CENTRE, tiny, VP);
        assert!(z.active);
        assert!(remembered(&z).scale <= MAX_SCALE);
    }

    #[test]
    fn zoom_step_lands_on_100_both_ways() {
        // Spec §4 call 11, through the model rather than `next_scale`.
        let scale = |z: &ZoomState| z.effective(PHOTO, VP).unwrap().scale;
        let mut z = active_at(0.9, 0.5, 0.5);
        z.zoom_step(true, CENTRE, PHOTO, VP);
        assert_eq!(scale(&z), 1.0);
        z.zoom_step(true, CENTRE, PHOTO, VP);
        assert_eq!(scale(&z), 1.25);
        let mut z = active_at(1.1, 0.5, 0.5);
        z.zoom_step(false, CENTRE, PHOTO, VP);
        assert_eq!(scale(&z), 1.0);
        z.zoom_step(false, CENTRE, PHOTO, VP);
        assert_eq!(scale(&z), 0.8);
    }
}
