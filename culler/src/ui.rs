//! UI glue: pure view-model helpers + Slint model population. Wired by main (Task 11).

use crate::input::{Filter, passes};
use crate::pipeline::{
    CacheKey, FIT_BOX, PREFETCH_N, Source, Want, layout_source, prefetch_set, to_slint_image,
};
use crate::zoom::{self, ZoomState};
use culler_core::decode::{DecodedImage, TargetSize};
use culler_core::model::{Decision, Session, Shot};
use slint::{ModelRc, VecModel};
use std::path::{Path, PathBuf};
use std::rc::Rc;

/// The RAW's extension, lower-case; `"raw"` when it has none.
pub fn raw_ext(shot: &Shot) -> String {
    shot.raw
        .as_deref()
        .and_then(|r| r.extension())
        .and_then(|e| e.to_str())
        .unwrap_or("raw")
        .to_ascii_lowercase()
}

/// True if the shot's RAW sibling is one rawler reads, so `r` can develop it.
fn raw_supported(shot: &Shot) -> bool {
    shot.raw.is_some() && culler_core::raw::preview_supported(&raw_ext(shot))
}

/// What to decode for `shot`, and which of its images that is. `Developed` (the
/// RAW) when RAW mode is on, the RAW is one rawler reads and its develop hasn't
/// failed; otherwise `Camera`: the JPEG, else the RAW's embedded preview.
pub fn request_for(shot: &Shot, show_raw: bool, develop_failed: bool) -> (&Path, Source) {
    match shot.raw.as_deref() {
        Some(raw) if show_raw && !develop_failed && raw_supported(shot) => (raw, Source::Developed),
        _ => (shot.display_path(), Source::Camera),
    }
}

/// What `wants` needs to know besides the session. The two `cached` probes are
/// the decode caches; `failed` the shots whose develop has failed.
pub struct WantCtx<'a> {
    pub show_raw: bool,
    pub zoomed: bool,
    /// The shot whose full-res frame zoom preloads, while zoomed.
    pub preload: Option<usize>,
    pub failed: &'a dyn Fn(usize) -> bool,
    pub fit_cached: &'a dyn Fn(CacheKey) -> bool,
    pub full_cached: &'a dyn Fn(CacheKey) -> bool,
}

/// The decodes `request_current` asks for, in priority order: the current shot
/// (a develop only when missing, as there is no thumbnail interim for it and
/// re-developing costs lane time; a camera decode always, its cache entry may be
/// a 160 px EXIF thumbnail), then zoom's full-res frames, then the prefetch window.
pub fn wants(session: &Session, ctx: &WantCtx) -> Vec<Want> {
    let mut out = Vec::new();
    if session.shots.is_empty() {
        return out;
    }
    let cur = session.current.min(session.shots.len() - 1);
    let route = |index: usize| {
        let (path, source) = request_for(&session.shots[index], ctx.show_raw, (ctx.failed)(index));
        let fallback = (source == Source::Developed).then(|| {
            request_for(&session.shots[index], false, false)
                .0
                .to_path_buf()
        });
        (CacheKey { index, source }, path.to_path_buf(), fallback)
    };
    let fit = TargetSize::Fit(FIT_BOX.0, FIT_BOX.1);
    let want =
        |(key, path, fallback): (CacheKey, PathBuf, Option<PathBuf>), target, thumb_first| Want {
            key,
            path,
            target,
            thumb_first,
            fallback,
        };
    let (cur_key, cur_path, cur_fallback) = route(cur);
    if ctx.zoomed {
        if !(ctx.fit_cached)(cur_key) {
            out.push(want(
                (cur_key, cur_path.clone(), cur_fallback.clone()),
                fit,
                false,
            ));
        }
        if !(ctx.full_cached)(cur_key) {
            out.push(want(
                (cur_key, cur_path, cur_fallback),
                TargetSize::Full,
                false,
            ));
        }
        if let Some(p) = ctx.preload {
            let (key, path, fallback) = route(p);
            if !(ctx.full_cached)(key) {
                out.push(want((key, path, fallback), TargetSize::Full, false));
            }
        }
    } else if cur_key.source == Source::Camera || !(ctx.fit_cached)(cur_key) {
        out.push(want((cur_key, cur_path, cur_fallback), fit, false));
    }
    for idx in prefetch_set(cur, PREFETCH_N, session.shots.len()) {
        let (key, path, fallback) = route(idx);
        if idx != cur && !(ctx.fit_cached)(key) {
            out.push(want((key, path, fallback), fit, true));
        }
    }
    out
}

/// The shots whose develop failed this session (indices, so one folder only), and
/// which of them the user has been told about. A failed shot routes to `Camera`
/// from then on, so a broken file is never developed on every navigation.
#[derive(Default)]
pub struct DevelopFailures {
    /// index -> whether the toast has been shown.
    told: std::collections::HashMap<usize, bool>,
}

impl DevelopFailures {
    /// Remember that `index` failed to develop. Idempotent: keeps the told flag.
    pub fn record(&mut self, index: usize) {
        self.told.entry(index).or_insert(false);
    }

    pub fn failed(&self, index: usize) -> bool {
        self.told.contains_key(&index)
    }

    /// The "can't develop" toast, the first time it is asked for a failed shot
    /// while RAW mode is on. With RAW mode off there is nothing to say and the
    /// toast is kept for later.
    pub fn take_toast(&mut self, index: usize, shot: &Shot, show_raw: bool) -> Option<String> {
        let told = self.told.get_mut(&index)?;
        if *told || !show_raw {
            return None;
        }
        *told = true;
        Some(format!("can't develop this RAW (.{})", raw_ext(shot)))
    }
}

/// The outcome of pressing `r` on `shot`, given the RAW-mode flag BEFORE the press.
pub struct RawKeyOutcome {
    /// Whether the caller should flip the sticky RAW-mode flag.
    pub flip: bool,
    /// The transient toast to show (always non-empty).
    pub toast: String,
}

/// Decide what pressing `r` on `shot` does. The mode is global and sticky, so it
/// flips whenever the shot has a RAW rawler reads; the toast says what the
/// loupe will show for THIS shot.
pub fn on_raw_key(shot: &Shot, show_raw_before: bool, develop_failed: bool) -> RawKeyOutcome {
    let (flip, toast) = if shot.raw.is_none() {
        (false, "no RAW for this shot".to_string())
    } else if !raw_supported(shot) {
        (
            false,
            format!("RAW preview unsupported (.{})", raw_ext(shot)),
        )
    } else if show_raw_before {
        let back = if shot.jpeg.is_some() {
            "showing JPEG"
        } else {
            "showing camera preview"
        };
        (true, back.to_string())
    } else if develop_failed {
        (true, format!("can't develop this RAW (.{})", raw_ext(shot)))
    } else {
        (true, "showing RAW".to_string())
    };
    RawKeyOutcome { flip, toast }
}

/// Filmstrip color bucket: 0 rest/grey, 1 keep/green, 2 pick/blue, 3 best/gold, 4 reject/red.
pub fn tier_color_code(d: &Decision) -> i32 {
    match d.tier {
        None => 0,
        Some(culler_core::model::Tier::Keep) => 1,
        Some(culler_core::model::Tier::Pick) => 2,
        Some(culler_core::model::Tier::Best) => 3,
        Some(culler_core::model::Tier::Reject) => 4,
    }
}

/// Unvisited residual shots render dimmer so progress is visible at a glance (§9).
pub fn dim_flag(d: &Decision) -> bool {
    d.tier.is_none() && !d.visited
}

/// Virtualized filmstrip window: indices (respecting `filter`) within `buffer` of current,
/// plus the offset of the current index inside that returned slice.
pub fn build_filmstrip_window(
    session: &Session,
    filter: Filter,
    buffer: usize,
) -> (Vec<usize>, usize) {
    let n = session.shots.len();
    if n == 0 {
        return (Vec::new(), 0);
    }
    // Collect all passing indices (cheap: it's a Vec walk, only the built VecModel is windowed).
    let passing: Vec<usize> = (0..n)
        .filter(|&i| passes(filter, session.decision(i)))
        .collect();
    if passing.is_empty() {
        return (Vec::new(), 0);
    }
    // Locate current (or nearest passing) in the passing list.
    let cur_pos = passing
        .iter()
        .position(|&i| i >= session.current)
        .unwrap_or(passing.len() - 1);
    let lo = cur_pos.saturating_sub(buffer);
    let hi = (cur_pos + buffer + 1).min(passing.len());
    let indices: Vec<usize> = passing[lo..hi].to_vec();
    let cur_off = cur_pos - lo;
    (indices, cur_off)
}

/// Rebuild the filmstrip VecModel to hold only the current window (virtualization).
/// `thumb_for` provides an already-decoded thumbnail per shot index (grey placeholder if
/// absent). It is `&mut dyn FnMut` (not `&dyn Fn`) so Task 11's caller closure can mutably
/// borrow an LRU cache while producing each thumbnail.
pub fn refresh_filmstrip(
    app: &crate::AppWindow,
    session: &Session,
    filter: Filter,
    buffer: usize,
    thumb_for: &mut dyn FnMut(usize) -> slint::Image,
) {
    let (indices, cur_off) = build_filmstrip_window(session, filter, buffer);
    let mut items: Vec<crate::FilmstripItem> = Vec::with_capacity(indices.len());
    for i in indices {
        let d = session.decision(i);
        items.push(crate::FilmstripItem {
            thumb: thumb_for(i),
            color_code: tier_color_code(d),
            dim: dim_flag(d),
        });
    }
    let model = Rc::new(VecModel::from(items));
    app.set_film_items(ModelRc::from(model));
    app.set_film_current(cur_off as i32);
}

/// Number of luma-histogram bars in the bottom-left HUD panel (DESIGN §4 1b).
pub const HISTOGRAM_BINS: usize = 30;

/// Marshal a decoded image (fit or full-res) onto the loupe (called from the
/// event loop). Returns the `slint::Image` it set, so the caller can hand the
/// same texture to the mini-map without a second conversion.
pub fn set_loupe(app: &crate::AppWindow, img: &DecodedImage) -> slint::Image {
    let image = to_slint_image(img);
    app.set_current_image(image.clone());
    // Luma histogram (DESIGN §4 1b): recomputed from the same decoded buffer
    // we're displaying, so it always tracks the shot on screen. Cheap —
    // `luma_histogram` samples at most ~200k px — and set_loupe fires only for
    // the current shot (fresh delivery or cached repaint), not for prefetched
    // neighbors. Pushed as normalized [0,1] bar heights the .slint scales.
    let hist = culler_core::histogram::luma_histogram(img, HISTOGRAM_BINS);
    app.set_histogram(ModelRc::from(Rc::new(VecModel::from(hist))));
    image
}

/// Blank the loupe while nothing of the current shot is decoded yet, and its
/// histogram with it so the previous photo's doesn't linger under the blank.
pub fn clear_loupe(app: &crate::AppWindow) {
    app.set_current_image(slint::Image::default());
    app.set_histogram(ModelRc::default());
}

/// The zoomed photo's placement in Slint's logical px (`x/y/w/h`), the
/// mini-map's visible box (photo fractions) and the zoom readout.
#[derive(Clone, Debug, PartialEq)]
pub struct ZoomGeometry {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub box_x: f32,
    pub box_y: f32,
    pub box_w: f32,
    pub box_h: f32,
    pub label: String,
}

/// Where the zoomed photo goes for a `stage` of logical size `(w, h)` at
/// display scale factor `sf`, or `None` when the loupe must show the fit view
/// instead: zoom is off, the shot's source size `dims` is not known yet, or the
/// stage has no size. The zoom model works in physical px (so `100%` is one
/// screen pixel per photo pixel); this converts its layout back to logical px.
pub fn zoom_geometry(
    z: &ZoomState,
    dims: Option<(u32, u32)>,
    stage: (f32, f32),
    sf: f32,
) -> Option<ZoomGeometry> {
    if !z.active || !sf.is_finite() || sf <= 0.0 {
        return None;
    }
    let (pw, ph) = dims?;
    let photo = zoom::Size {
        w: pw as f32,
        h: ph as f32,
    };
    let vp = zoom::Size {
        w: stage.0 * sf,
        h: stage.1 * sf,
    };
    let l = z.layout(photo, vp)?;
    Some(ZoomGeometry {
        x: l.x / sf,
        y: l.y / sf,
        w: l.w / sf,
        h: l.h / sf,
        box_x: l.box_x,
        box_y: l.box_y,
        box_w: l.box_w,
        box_h: l.box_h,
        label: zoom::label(l.scale),
    })
}

/// Push the zoom view onto the loupe and mini-map. Reads the stage size live
/// (Slint's `changed` handlers don't fire at init, so it is never cached).
/// `zoomed` is true only while zoom is on AND the shot's source size is known;
/// otherwise the loupe shows the fit view (geometry left as it was, unused).
pub fn apply_zoom_layout(app: &crate::AppWindow, z: &ZoomState, dims: Option<(u32, u32)>, sf: f32) {
    let stage = (app.get_stage_w(), app.get_stage_h());
    match zoom_geometry(z, dims, stage, sf) {
        Some(g) => {
            app.set_zoom_x(g.x);
            app.set_zoom_y(g.y);
            app.set_zoom_w(g.w);
            app.set_zoom_h(g.h);
            app.set_mm_box_x(g.box_x);
            app.set_mm_box_y(g.box_y);
            app.set_mm_box_w(g.box_w);
            app.set_mm_box_h(g.box_h);
            app.set_zoom_label(g.label.into());
            app.set_zoomed(true);
        }
        None => app.set_zoomed(false),
    }
}

/// Autocomplete rows for the tag entry (DESIGN §4 2f). Given the global
/// tag→count list (`Session::tag_counts`, already count-desc), returns rows
/// matching `prefix` (case-insensitive), or **all** tags when `prefix` is empty
/// ("show all by default"). Tags already committed earlier in the same entry
/// (`exclude`) and an exact-prefix match are dropped. Each row is
/// `(matched-prefix, remainder, count)` so the popup can bold the prefix and
/// right-align the count; the show-all case yields an empty prefix. Capped for a
/// tidy popup.
pub fn suggest_tags_counted(
    counts: &[(String, usize)],
    prefix: &str,
    exclude: &[String],
) -> Vec<(String, String, i32)> {
    let p = prefix.trim().to_lowercase();
    let plen = prefix.trim().chars().count();
    counts
        .iter()
        .filter(|(t, _)| {
            if exclude.iter().any(|e| e.eq_ignore_ascii_case(t)) {
                return false;
            }
            if p.is_empty() {
                true
            } else {
                let lt = t.to_lowercase();
                lt.starts_with(&p) && lt != p
            }
        })
        .take(8)
        .map(|(t, c)| {
            let pre: String = t.chars().take(plen).collect();
            let rest: String = t.chars().skip(plen).collect();
            (pre, rest, *c as i32)
        })
        .collect()
}

/// Split tag-entry text into (the segment currently being typed, the tags
/// already committed before it). The last comma-separated field is the live
/// segment feeding the autocomplete; earlier non-empty fields are tags already
/// entered (excluded from suggestions).
pub fn tag_segments(text: &str) -> (String, Vec<String>) {
    let mut parts: Vec<&str> = text.split(',').collect();
    let last = parts.pop().unwrap_or("").trim().to_string();
    let exclude: Vec<String> = parts
        .iter()
        .map(|p| p.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    (last, exclude)
}

/// Pre-rendered HUD strings (DESIGN.md §4 screen 1b: top-left filename/RAW/position,
/// top-right counts pill/tier badge, bottom-left tags/filter/progress).
pub struct HudText {
    pub tier: String,
    pub tags: String,
    pub counts: String,
    pub progress: String,
    pub filter_label: String,
    /// Current shot's display (jpeg) file name, lossy-decoded. Empty for an empty session.
    pub filename: String,
    /// Whether the current shot has a RAW sibling (drives the top-left RAW badge).
    pub has_raw: bool,
    /// Whether the current shot has NO JPEG (drives the amber "RAW ONLY" badge).
    pub raw_only: bool,
    /// Whether the image on screen is the developed RAW (drives the accent badge).
    pub showing_raw: bool,
    /// Whether the developed RAW is wanted but not on screen yet (drives the dim `RAW…` badge).
    pub raw_pending: bool,
    /// "{current+1}/{len}", 1-based for display; "0/0" when the session has no shots.
    pub position: String,
    /// EXIF line "1/250s · ƒ2.8 · ISO 400 · 85mm" (DESIGN §4 1b); empty when the
    /// current shot carries no exposure EXIF.
    pub exif: String,
}

/// `wanted`: the source the current shot is routed to; `painted`: the source
/// of the image on screen when it is this shot's (`None` otherwise). The HUD
/// names the image on screen (`layout_source`), not the mode: after `r` it
/// keeps the old file's name and a pending badge until the new image paints.
pub fn hud_text(
    session: &Session,
    filter: Filter,
    wanted: Source,
    painted: Option<Source>,
) -> HudText {
    let d = session.decision(session.current);
    let tier = match d.tier {
        None => "Rest".to_string(),
        Some(culler_core::model::Tier::Keep) => "Keep".to_string(),
        Some(culler_core::model::Tier::Pick) => "Pick".to_string(),
        Some(culler_core::model::Tier::Best) => "Best".to_string(),
        Some(culler_core::model::Tier::Reject) => "Reject".to_string(),
    };
    let c = session.counts();
    let counts = format!(
        "reject {}  rest {}  keep {}  pick {}  best {}",
        c.rejected, c.rest, c.keep, c.picks, c.bests
    );
    let progress = format!("seen {}/{}", session.visited_count(), session.shots.len());
    let filter_label = match filter {
        Filter::All => "filter: All",
        Filter::Keep => "filter: >=Keep",
        Filter::Pick => "filter: >=Pick",
        Filter::Best => "filter: >=Best",
        Filter::Rejects => "filter: Rejects",
    }
    .to_string();
    let current_shot = session.shots.get(session.current);
    let (filename, has_raw, raw_only, showing_raw, raw_pending) = match current_shot {
        Some(s) => {
            let hud_source = layout_source(wanted, painted);
            let (shown, _) = request_for(s, hud_source == Source::Developed, false);
            let filename = shown
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            (
                filename,
                s.raw.is_some(),
                s.is_raw_only(),
                painted == Some(Source::Developed),
                wanted == Source::Developed && painted != Some(Source::Developed),
            )
        }
        None => (String::new(), false, false, false, false),
    };
    let position = if session.shots.is_empty() {
        "0/0".to_string()
    } else {
        format!("{}/{}", session.current + 1, session.shots.len())
    };
    let exif = current_shot
        .and_then(|s| s.exif.as_ref())
        .map(|e| e.hud_line())
        .unwrap_or_default();
    HudText {
        tier,
        tags: d.tags.join(", "),
        counts,
        progress,
        filter_label,
        filename,
        has_raw,
        raw_only,
        showing_raw,
        raw_pending,
        position,
        exif,
    }
}

#[cfg(test)]
mod hud_tests {
    use super::*;
    use crate::input::Filter;
    use culler_core::model::{CaptureTime, Decision, Session, Shot, Tier};

    fn mk(tiers: &[Option<Tier>]) -> Session {
        let mut shots = Vec::new();
        let mut decisions = std::collections::HashMap::new();
        for (i, t) in tiers.iter().enumerate() {
            let stem = format!("IMG_{i:04}");
            shots.push(Shot {
                stem: stem.clone(),
                jpeg: Some(format!("/s/{stem}.JPG").into()),
                raw: None,
                sidecar: None,
                capture: CaptureTime::default(),
                exif: None,
            });
            decisions.insert(
                stem,
                Decision {
                    tier: *t,
                    tags: vec![],
                    visited: t.is_some(),
                },
            );
        }
        Session {
            source_dir: "/s".into(),
            shots,
            decisions,
            current: 0,
            pending_apply: None,
            undo: Vec::new(),
        }
    }

    #[test]
    fn suggest_tags_counted_filters_shows_all_and_splits_prefix() {
        let counts = vec![
            ("sky".to_string(), 142usize),
            ("skyline".to_string(), 12),
            ("sea".to_string(), 30),
            ("Sunset".to_string(), 7),
        ];
        // prefix filter (case-insensitive), each row split into (prefix, rest, count)
        assert_eq!(
            suggest_tags_counted(&counts, "sk", &[]),
            vec![
                ("sk".to_string(), "y".to_string(), 142),
                ("sk".to_string(), "yline".to_string(), 12),
            ]
        );
        // case-insensitive match preserves the tag's own casing in the split
        assert_eq!(
            suggest_tags_counted(&counts, "su", &[]),
            vec![("Su".to_string(), "nset".to_string(), 7)]
        );
        // empty prefix -> ALL tags in the given (count-desc) order, nothing bolded
        let all = suggest_tags_counted(&counts, "", &[]);
        assert_eq!(all.len(), 4);
        assert_eq!(all[0], ("".to_string(), "sky".to_string(), 142));
        // exact-prefix match is not re-suggested; excluded tags are dropped
        assert!(
            suggest_tags_counted(&counts, "sky", &[])
                .iter()
                .all(|(p, r, _)| format!("{p}{r}") != "sky")
        );
        assert!(
            suggest_tags_counted(&counts, "", &["sky".to_string()])
                .iter()
                .all(|(p, r, _)| format!("{p}{r}") != "sky")
        );
    }

    #[test]
    fn tag_segments_splits_current_from_committed() {
        // typing the first tag: no committed tags yet
        assert_eq!(tag_segments("sk"), ("sk".to_string(), vec![]));
        // trailing comma+space -> empty live segment (show-all), one committed
        assert_eq!(
            tag_segments("street, "),
            ("".to_string(), vec!["street".to_string()])
        );
        // mid-typing a later tag
        assert_eq!(
            tag_segments("street, maria, mar"),
            (
                "mar".to_string(),
                vec!["street".to_string(), "maria".to_string()]
            )
        );
        assert_eq!(tag_segments(""), ("".to_string(), vec![]));
    }

    #[test]
    fn hud_text_reports_tier_counts_and_progress() {
        let s = mk(&[Some(Tier::Keep), Some(Tier::Reject), None]);
        let h = hud_text(&s, Filter::All, Source::Camera, None);
        assert_eq!(h.tier, "Keep"); // current @0
        assert!(h.counts.contains("keep 1"));
        assert!(h.counts.contains("reject 1"));
        assert!(h.progress.contains("seen 2/3")); // two tiered => visited
        assert_eq!(h.filter_label, "filter: All");
        assert_eq!(h.filename, "IMG_0000.JPG");
        assert!(!h.has_raw);
        assert_eq!(h.position, "1/3");
    }

    #[test]
    fn hud_text_shows_rest_for_undecided_current() {
        let mut s = mk(&[None, None]);
        s.current = 0;
        let h = hud_text(&s, Filter::Keep, Source::Camera, None);
        assert_eq!(h.tier, "Rest");
        assert_eq!(h.filter_label, "filter: >=Keep");
    }

    #[test]
    fn hud_text_empty_session_is_safe() {
        let s = Session {
            source_dir: "/s".into(),
            shots: Vec::new(),
            decisions: std::collections::HashMap::new(),
            current: 0,
            pending_apply: None,
            undo: Vec::new(),
        };
        let h = hud_text(&s, Filter::All, Source::Camera, None);
        assert_eq!(h.position, "0/0");
        assert_eq!(h.tier, "Rest");
    }
}

#[cfg(test)]
mod raw_source_tests {
    use super::*;
    use crate::pipeline::test_keys::*;
    use culler_core::model::{CaptureTime, Shot};
    use std::collections::HashSet;

    fn shot(jpeg: Option<&str>, raw: Option<&str>) -> Shot {
        Shot {
            stem: "S".into(),
            jpeg: jpeg.map(Into::into),
            raw: raw.map(Into::into),
            sidecar: None,
            capture: CaptureTime::default(),
            exif: None,
        }
    }

    /// The shots both matrices read.
    struct Shots {
        pair: Shot,
        raf: Shot,
        orf: Shot,
        jpg: Shot,
        odd: Shot,
    }

    fn shots() -> Shots {
        Shots {
            pair: shot(Some("/s/S.JPG"), Some("/s/S.RAF")),
            raf: shot(None, Some("/s/S.RAF")),
            orf: shot(None, Some("/s/S.ORF")), // no rawler camera preview: placeholder until r
            jpg: shot(Some("/s/S.JPG"), None),
            odd: shot(Some("/s/S.JPG"), Some("/s/S.XYZ")), // a RAW rawler doesn't read
        }
    }

    #[test]
    fn request_for_matrix() {
        let Shots {
            pair,
            raf,
            orf,
            jpg,
            odd,
        } = shots();
        let cases = [
            // (shot, show_raw, develop_failed) -> (path, source)
            (&pair, false, false, "/s/S.JPG", C),
            (&pair, true, false, "/s/S.RAF", D),
            (&pair, true, true, "/s/S.JPG", C),
            (&raf, false, false, "/s/S.RAF", C),
            (&raf, true, false, "/s/S.RAF", D),
            (&raf, true, true, "/s/S.RAF", C),
            (&orf, false, false, "/s/S.ORF", C),
            (&orf, true, false, "/s/S.ORF", D),
            (&jpg, false, false, "/s/S.JPG", C),
            (&jpg, true, false, "/s/S.JPG", C),
            (&odd, true, false, "/s/S.JPG", C),
        ];
        for (s, raw, failed, path, source) in cases {
            assert_eq!(
                request_for(s, raw, failed),
                (Path::new(path), source),
                "{s:?} raw={raw} failed={failed}"
            );
        }
    }

    #[test]
    fn on_raw_key_matrix() {
        let Shots {
            pair,
            raf,
            jpg,
            odd,
            ..
        } = shots();
        let nef = shot(Some("/s/S.JPG"), Some("/s/S.NEF"));
        // (shot, show_raw_before, develop_failed) -> (flip, toast)
        let cases = [
            (&pair, false, false, true, "showing RAW"),
            (&pair, true, false, true, "showing JPEG"),
            (&raf, false, false, true, "showing RAW"),
            (&raf, true, false, true, "showing camera preview"),
            (&jpg, false, false, false, "no RAW for this shot"),
            (&jpg, true, false, false, "no RAW for this shot"),
            (&odd, false, false, false, "RAW preview unsupported (.xyz)"),
            (&nef, false, true, true, "can't develop this RAW (.nef)"),
            (&raf, false, true, true, "can't develop this RAW (.raf)"),
            (&nef, true, true, true, "showing JPEG"),
            (&raf, true, true, true, "showing camera preview"),
        ];
        for (s, before, failed, flip, toast) in cases {
            let o = on_raw_key(s, before, failed);
            assert_eq!(
                (o.flip, o.toast.as_str()),
                (flip, toast),
                "{s:?} before={before} failed={failed}"
            );
        }
    }

    fn session_of(shots: Vec<Shot>, current: usize) -> Session {
        Session {
            source_dir: "/s".into(),
            shots,
            decisions: std::collections::HashMap::new(),
            current,
            pending_apply: None,
            undo: Vec::new(),
        }
    }

    fn one_shot_session(s: Shot) -> Session {
        session_of(vec![s], 0)
    }

    #[test]
    fn hud_text_reports_raw_state_and_shown_filename() {
        // RAF-only, RAW mode off: the camera preview, filename still the .RAF.
        let raf = || one_shot_session(shot(None, Some("/s/DSCF1.RAF")));
        let h = hud_text(&raf(), Filter::All, C, Some(C));
        assert!(h.has_raw && h.raw_only && !h.showing_raw);
        assert_eq!(h.filename, "DSCF1.RAF");
        // RAF-only, RAW mode on: developed.
        let h = hud_text(&raf(), Filter::All, D, Some(D));
        assert!(h.has_raw && h.raw_only && h.showing_raw);
        assert_eq!(h.filename, "DSCF1.RAF");
        // Pair, prefer JPEG: showing JPEG, filename the .JPG.
        let hp = hud_text(
            &one_shot_session(shot(Some("/s/DSCF2.JPG"), Some("/s/DSCF2.RAF"))),
            Filter::All,
            C,
            Some(C),
        );
        assert!(hp.has_raw && !hp.raw_only && !hp.showing_raw);
        assert_eq!(hp.filename, "DSCF2.JPG");
        // Same pair, prefer RAW: showing RAW, filename the .RAF.
        let hr = hud_text(
            &one_shot_session(shot(Some("/s/DSCF2.JPG"), Some("/s/DSCF2.RAF"))),
            Filter::All,
            D,
            Some(D),
        );
        assert!(hr.showing_raw);
        assert_eq!(hr.filename, "DSCF2.RAF");
    }

    #[test]
    fn hud_pending_then_accent() {
        let s = one_shot_session(shot(Some("/s/DSCF2.JPG"), Some("/s/DSCF2.RAF")));
        let h = hud_text(&s, Filter::All, D, Some(C)); // r pressed, develop on its way
        assert!(h.raw_pending && !h.showing_raw);
        assert_eq!(h.filename, "DSCF2.JPG");
        let h = hud_text(&s, Filter::All, D, Some(D)); // the develop painted
        assert!(!h.raw_pending && h.showing_raw);
        assert_eq!(h.filename, "DSCF2.RAF");
        // RAW-only: the amber flag stays in every state.
        let r = one_shot_session(shot(None, Some("/s/IMG_1.CR3")));
        let h = hud_text(&r, Filter::All, D, Some(C));
        assert!(h.raw_only && h.raw_pending && !h.showing_raw);
        assert!(hud_text(&r, Filter::All, D, Some(D)).showing_raw);
        assert!(!hud_text(&r, Filter::All, C, Some(C)).raw_pending);
    }

    #[test]
    fn filename_follows_painted_source() {
        let s = one_shot_session(shot(Some("/s/DSCF2.JPG"), Some("/s/DSCF2.RAF")));
        // r back to the JPEG: the develop stays up until the JPEG paints.
        let h = hud_text(&s, Filter::All, C, Some(D));
        assert_eq!(h.filename, "DSCF2.RAF");
        assert!(h.showing_raw && !h.raw_pending);
        // Nothing of this shot up yet (just landed): name the file on its way.
        assert_eq!(hud_text(&s, Filter::All, D, None).filename, "DSCF2.RAF");
        assert!(hud_text(&s, Filter::All, D, None).raw_pending);
        assert_eq!(hud_text(&s, Filter::All, C, None).filename, "DSCF2.JPG");
    }

    const F: TargetSize = TargetSize::Fit(1600, 1000);
    const FULL: TargetSize = TargetSize::Full;

    /// The expected `Want` for shot `index` at `source`, decoding `path`.
    fn want(
        index: usize,
        source: Source,
        path: &str,
        target: TargetSize,
        thumb_first: bool,
    ) -> Want {
        Want {
            key: k(index, source),
            path: path.into(),
            target,
            thumb_first,
            fallback: None,
        }
    }

    /// A `Developed` want: `want` plus the camera image it falls back to.
    fn want_d(
        index: usize,
        path: &str,
        fallback: &str,
        target: TargetSize,
        thumb_first: bool,
    ) -> Want {
        Want {
            fallback: Some(fallback.into()),
            ..want(index, D, path, target, thumb_first)
        }
    }

    /// `wants` over `session` with nothing failed and `fit` / `full` cached.
    fn run(
        session: &Session,
        show_raw: bool,
        zoomed: bool,
        preload: Option<usize>,
        fit: &[CacheKey],
        full: &[CacheKey],
    ) -> Vec<Want> {
        let fit: HashSet<_> = fit.iter().copied().collect();
        let full: HashSet<_> = full.iter().copied().collect();
        wants(
            session,
            &WantCtx {
                show_raw,
                zoomed,
                preload,
                failed: &|_| false,
                fit_cached: &|key| fit.contains(&key),
                full_cached: &|key| full.contains(&key),
            },
        )
    }

    fn pairs(n: usize) -> Session {
        session_of(
            (0..n)
                .map(|i| shot(Some(&format!("/s/{i}.JPG")), Some(&format!("/s/{i}.RAF"))))
                .collect(),
            0,
        )
    }

    #[test]
    fn fallback_toast_once_per_shot() {
        let nef = shot(Some("/s/S.JPG"), Some("/s/S.NEF"));
        let mut f = DevelopFailures::default();
        assert_eq!(f.take_toast(2, &nef, true), None); // not failed
        f.record(2);
        assert!(f.failed(2) && !f.failed(3));
        assert_eq!(
            f.take_toast(2, &nef, true).as_deref(),
            Some("can't develop this RAW (.nef)")
        );
        assert_eq!(f.take_toast(2, &nef, true), None); // once per shot
        f.record(2);
        assert_eq!(f.take_toast(2, &nef, true), None); // re-recording doesn't re-arm it
        f.record(4);
        assert_eq!(f.take_toast(4, &nef, false), None); // RAW mode off: nothing to say, not used up
        assert!(f.take_toast(4, &nef, true).is_some());
    }

    #[test]
    fn failed_shot_routes_to_camera_and_develops_carry_a_fallback() {
        let s = session_of(
            vec![
                shot(Some("/s/0.JPG"), Some("/s/0.RAF")),
                shot(None, Some("/s/1.RAF")),
                shot(Some("/s/2.JPG"), Some("/s/2.RAF")),
            ],
            0,
        );
        let got = wants(
            &s,
            &WantCtx {
                show_raw: true,
                zoomed: false,
                preload: None,
                failed: &|i| i == 2,
                fit_cached: &|_| false,
                full_cached: &|_| false,
            },
        );
        let fb = |w: &Want| (w.key, w.path.clone(), w.fallback.clone());
        let by = |i: usize| got.iter().find(|w| w.key.index == i).map(fb);
        assert_eq!(
            by(0),
            Some((k(0, D), "/s/0.RAF".into(), Some("/s/0.JPG".into())))
        );
        assert_eq!(
            by(1),
            Some((k(1, D), "/s/1.RAF".into(), Some("/s/1.RAF".into())))
        );
        assert_eq!(by(2), Some((k(2, C), "/s/2.JPG".into(), None)));
    }

    #[test]
    fn jpeg_mode_requests_are_unchanged() {
        let mut s = pairs(4);
        s.current = 1;
        // Unzoomed, nothing cached.
        assert_eq!(
            run(&s, false, false, None, &[], &[]),
            vec![
                want(1, C, "/s/1.JPG", F, false),
                want(2, C, "/s/2.JPG", F, true),
                want(0, C, "/s/0.JPG", F, true),
                want(3, C, "/s/3.JPG", F, true),
            ]
        );
        // The current shot is re-requested even when cached: its LRU entry may
        // be a 160 px EXIF thumbnail.
        assert_eq!(
            run(&s, false, false, None, &[k(1, C), k(2, C)], &[]),
            vec![
                want(1, C, "/s/1.JPG", F, false),
                want(0, C, "/s/0.JPG", F, true),
                want(3, C, "/s/3.JPG", F, true),
            ]
        );
        // Zoomed with the next shot preloading.
        assert_eq!(
            run(&s, false, true, Some(2), &[], &[]),
            vec![
                want(1, C, "/s/1.JPG", F, false),
                want(1, C, "/s/1.JPG", FULL, false),
                want(2, C, "/s/2.JPG", FULL, false),
                want(2, C, "/s/2.JPG", F, true),
                want(0, C, "/s/0.JPG", F, true),
                want(3, C, "/s/3.JPG", F, true),
            ]
        );
    }

    #[test]
    fn prefetch_uses_request_for() {
        // [pair0, jpg1, raf2, pair3, pair4]
        let raf_only = |i: usize| shot(None, Some(&format!("/s/{i}.RAF")));
        let pair = |i: usize| shot(Some(&format!("/s/{i}.JPG")), Some(&format!("/s/{i}.RAF")));
        let s = session_of(
            vec![
                pair(0),
                shot(Some("/s/1.JPG"), None),
                raf_only(2),
                pair(3),
                pair(4),
            ],
            0,
        );
        let all_raw = vec![
            want_d(0, "/s/0.RAF", "/s/0.JPG", F, false),
            want(1, C, "/s/1.JPG", F, true),
            want_d(2, "/s/2.RAF", "/s/2.RAF", F, true),
            want_d(3, "/s/3.RAF", "/s/3.JPG", F, true),
            want_d(4, "/s/4.RAF", "/s/4.JPG", F, true),
        ];
        assert_eq!(run(&s, true, false, None, &[], &[]), all_raw);
        // A camera fit never satisfies a develop.
        assert_eq!(run(&s, true, false, None, &[k(3, C)], &[]), all_raw);
        // A cached develop does.
        let got = run(&s, true, false, None, &[k(3, D)], &[]);
        assert!(got.iter().all(|w| w.key.index != 3));
        assert_eq!(got.len(), 4);
    }

    #[test]
    fn developed_current_is_requested_only_when_missing() {
        let s = pairs(2);
        let got = run(&s, true, false, None, &[k(0, D)], &[]);
        assert!(got.iter().all(|w| w.key.index != 0), "{got:?}");
    }

    #[test]
    fn zoomed_raw_mode_develops_current_and_preload_at_full() {
        let mut s = pairs(3);
        s.shots[2] = shot(Some("/s/2.JPG"), None);
        assert_eq!(
            run(&s, true, true, Some(1), &[], &[]),
            vec![
                want_d(0, "/s/0.RAF", "/s/0.JPG", F, false),
                want_d(0, "/s/0.RAF", "/s/0.JPG", FULL, false),
                want_d(1, "/s/1.RAF", "/s/1.JPG", FULL, false),
                want_d(1, "/s/1.RAF", "/s/1.JPG", F, true),
                want(2, C, "/s/2.JPG", F, true),
            ]
        );
    }

    #[test]
    fn raw_mode_off_never_requests_developed() {
        let Shots {
            pair,
            raf,
            jpg,
            orf,
            ..
        } = shots();
        let nef = shot(Some("/s/S.JPG"), Some("/s/S.NEF"));
        let s = session_of(vec![pair, raf, jpg, orf, nef], 0);
        for current in 0..5 {
            for zoomed in [false, true] {
                for preload in [None, Some((current + 1) % 5)] {
                    let mut s = s.clone();
                    s.current = current;
                    let got = run(&s, false, zoomed, preload, &[], &[]);
                    assert!(
                        got.iter().all(|w| w.key.source == C),
                        "current={current} zoomed={zoomed} preload={preload:?}: {got:?}"
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod zoom_layout_tests {
    use super::*;
    use crate::zoom::Size;

    const DIMS: (u32, u32) = (6000, 4000);
    const PHOTO: Size = Size {
        w: 6000.0,
        h: 4000.0,
    };

    /// Zoom entered on a `vp`-physical-px viewport (first `Z`: 2x fit, centred).
    fn zoomed_on(vp: Size) -> ZoomState {
        let mut z = ZoomState::default();
        z.toggle(PHOTO, vp);
        z
    }

    #[test]
    fn geometry_is_physical_layout_over_scale_factor() {
        // 800x500 logical at sf 2 = 1600x1000 physical: fit 0.25, first Z 0.5.
        let z = zoomed_on(Size {
            w: 1600.0,
            h: 1000.0,
        });
        let g = zoom_geometry(&z, Some(DIMS), (800.0, 500.0), 2.0).unwrap();
        // Photo 3000x2000 physical, centred: x = 800 - 1500, y = 500 - 1000.
        assert_eq!((g.w, g.h), (1500.0, 1000.0));
        assert_eq!((g.x, g.y), (-350.0, -250.0));
        // The box is in photo fractions, independent of the scale factor:
        // 1600 of 3000 px wide, 1000 of 2000 px tall, centred.
        let close = |a: f32, b: f32| (a - b).abs() < 1e-5;
        assert!(close(g.box_w, 1600.0 / 3000.0) && close(g.box_h, 0.5));
        assert!(close(g.box_x, 0.5 - 800.0 / 3000.0) && close(g.box_y, 0.25));
        // % of source pixels per PHYSICAL screen pixel.
        assert_eq!(g.label, "50%");
    }

    #[test]
    fn same_view_at_sf_1_is_the_physical_layout() {
        let z = zoomed_on(Size {
            w: 1600.0,
            h: 1000.0,
        });
        let g = zoom_geometry(&z, Some(DIMS), (1600.0, 1000.0), 1.0).unwrap();
        assert_eq!((g.x, g.y, g.w, g.h), (-700.0, -500.0, 3000.0, 2000.0));
        assert_eq!(g.label, "50%");
    }

    #[test]
    fn fit_view_when_off_unknown_or_unsized() {
        let vp = Size {
            w: 1600.0,
            h: 1000.0,
        };
        assert_eq!(
            zoom_geometry(&ZoomState::default(), Some(DIMS), (800.0, 500.0), 2.0),
            None
        );
        let z = zoomed_on(vp);
        // R6: zoom stays on, but nothing to lay out until the dims land.
        assert_eq!(zoom_geometry(&z, None, (800.0, 500.0), 2.0), None);
        assert_eq!(zoom_geometry(&z, Some((0, 0)), (800.0, 500.0), 2.0), None);
        assert_eq!(zoom_geometry(&z, Some(DIMS), (0.0, 0.0), 2.0), None);
        assert_eq!(zoom_geometry(&z, Some(DIMS), (800.0, 500.0), 0.0), None);
    }
}

#[cfg(test)]
mod color_tests {
    use super::*;
    use crate::input::Filter;
    use culler_core::model::{CaptureTime, Decision, Session, Shot, Tier};

    #[test]
    fn tier_color_code_maps_every_tier() {
        assert_eq!(tier_color_code(&Decision::default()), 0); // rest/grey
        assert_eq!(
            tier_color_code(&Decision {
                tier: Some(Tier::Keep),
                ..Default::default()
            }),
            1
        );
        assert_eq!(
            tier_color_code(&Decision {
                tier: Some(Tier::Pick),
                ..Default::default()
            }),
            2
        );
        assert_eq!(
            tier_color_code(&Decision {
                tier: Some(Tier::Best),
                ..Default::default()
            }),
            3
        );
        assert_eq!(
            tier_color_code(&Decision {
                tier: Some(Tier::Reject),
                ..Default::default()
            }),
            4
        );
    }

    #[test]
    fn only_unvisited_rest_is_dim() {
        assert!(dim_flag(&Decision {
            tier: None,
            visited: false,
            ..Default::default()
        }));
        assert!(!dim_flag(&Decision {
            tier: None,
            visited: true,
            ..Default::default()
        }));
        assert!(!dim_flag(&Decision {
            tier: Some(Tier::Keep),
            visited: false,
            ..Default::default()
        }));
    }

    fn mk(n: usize) -> Session {
        let mut shots = Vec::new();
        let mut decisions = std::collections::HashMap::new();
        for i in 0..n {
            let stem = format!("IMG_{i:04}");
            shots.push(Shot {
                stem: stem.clone(),
                jpeg: Some(format!("/s/{stem}.JPG").into()),
                raw: None,
                sidecar: None,
                capture: CaptureTime::default(),
                exif: None,
            });
            decisions.insert(stem, Decision::default());
        }
        Session {
            source_dir: "/s".into(),
            shots,
            decisions,
            current: 0,
            pending_apply: None,
            undo: Vec::new(),
        }
    }

    #[test]
    fn filmstrip_window_is_buffered_and_reports_current_offset() {
        let mut s = mk(100);
        s.current = 50;
        let (indices, cur_off) = build_filmstrip_window(&s, Filter::All, 5);
        assert_eq!(indices, vec![45, 46, 47, 48, 49, 50, 51, 52, 53, 54, 55]);
        assert_eq!(indices[cur_off], 50);
    }

    #[test]
    fn filmstrip_window_clamps_at_edges() {
        let mut s = mk(4);
        s.current = 0;
        let (indices, cur_off) = build_filmstrip_window(&s, Filter::All, 5);
        assert_eq!(indices, vec![0, 1, 2, 3]);
        assert_eq!(cur_off, 0);
    }

    #[test]
    fn filmstrip_window_respects_filter() {
        // Only even indices are Keep; a >=Keep filter keeps only those in the window.
        let mut s = mk(10);
        for i in (0..10).step_by(2) {
            let stem = format!("IMG_{i:04}");
            s.decisions.get_mut(&stem).unwrap().tier = Some(Tier::Keep);
        }
        s.current = 4;
        let (indices, cur_off) = build_filmstrip_window(&s, Filter::Keep, 5);
        assert_eq!(indices, vec![0, 2, 4, 6, 8]);
        assert_eq!(indices[cur_off], 4);
    }
}
