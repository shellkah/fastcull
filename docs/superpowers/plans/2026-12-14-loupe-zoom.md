# Loupe Zoom & Keyboard Navigation Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: the handover prompt names which skill runs this plan, superpowers:subagent-driven-development or superpowers:executing-plans. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Replace the fit↔1:1 jump with smooth, clamped, keyboard-first zoom + pan, a bottom-right mini-map, and zoom that carries across shots without ever showing the wrong photo.

**Architecture:** All zoom math lives in a new pure module `culler/src/zoom.rs` (unit-tested; physical-pixel geometry). The keymap learns a `LoupeZoomed` context. Slint only renders geometry Rust computes and reports pointer events back. The decode glue gains source dimensions, a 2-entry full-res cache keyed by path, and a preload of the next shot.

**Tech Stack:** Rust 2024, Slint 1.17, turbojpeg 0.5 (culler-core).

**Spec:** `docs/superpowers/specs/2026-12-14-zoom-navigation-design.md` (commit aed5b40). Read §3–§5 before starting.

One plan, no split: the UI wiring consumes almost every internal of the pure model, so there is no seam that is usable on its own.

## Global Constraints

- Gates: `cargo fmt --all -- --check` and `cargo clippy --workspace --all-targets -- -D warnings` must pass on every commit.
- Test `culler` with `cargo test -p culler <filter>`, never with `--lib`.
- No `#[cfg(target_os)]` in Rust. Platform differences go on the Slint side.
- `culler-core` stays UI-free. Its only change here is additive (Task 4).
- Zoom is view state only: nothing is written to disk and nothing goes into `.fastcull.json`.
- Values: `STEP = 1.25` · first zoom = `2.0 ×` fit · `MAX_SCALE = 4.0` (400% of source px), floor = fit · pan = `0.1` / `0.5` of the viewport / edge.
- 100% = one *physical* screen pixel per source pixel. Geometry is in physical px; the glue divides by `app.window().scale_factor()` before setting Slint lengths.
- Mini-map: bottom-right, stacked above the `? shortcuts` pill, 14px inset, `Theme.panel-hud`, `Theme.r-md`, border `Theme.border`.
  - Outside the visible region is dimmed `#00000080`; the visible box has a 1.5px white outline; the % label is Mono 10.5 `Theme.text`.
  - Visible only when `zoomed && !focus-mode`.
- Commits use Conventional Commits with scopes `feat(ui)`, `feat(core)`, `docs`, `refactor`.

## Review Focus

1. Navigating while zoomed to a shot with nothing cached → the loupe is cleared, never left on the previous photo. Tested in Task 5 (`interim_clears_when_nothing_cached`).
2. RAW toggle (`r`) while zoomed → the full-res cache never serves the JPEG for the RAW view or vice versa, and the dims are per path. Tested in Task 5 (`full_cache_misses_on_other_path`).
3. Window resize / F11 while zoomed → the centre fraction is kept, the view is re-clamped and no black shows. Tested in Task 1 (`layout_reclamps_on_smaller_viewport`).
4. Tiny image (fit > 400%) or a portrait shot in a landscape window → no NaN and no drift: that axis stays centred and zoom keys are no-ops. Tested in Task 1 (`tiny_image_cannot_zoom`, `narrow_axis_stays_centred`).
5. Holding an arrow on a 45 MP frame → pan must only relayout, never re-decode. Pinned by Task 7's rule (Pan/Drag/Minimap handlers never call `request_current`) and the Task 8 smoke check.

---

### Task 1: Pure zoom model: levels, clamping, layout

**Files:**
- Create: `culler/src/zoom.rs` (+ `mod zoom;` in `culler/src/main.rs`)
- Modify: `culler/src/ui.rs:324-360` (delete the old `ZoomState` and `zoom_tests`; move `target()` here)

**Interfaces:**
- Produces:
  - `zoom::{Size{w,h: f32}, View{scale, cx, cy: f32}, Layout{x, y, w, h, scale, box_x, box_y, box_w, box_h: f32}}`
  - `ZoomState { pub active: bool, remembered: Option<View> }` (Default)
  - `fn fit_scale(photo: Size, vp: Size) -> f32`
  - `fn next_scale(scale: f32, zoom_in: bool, min: f32, max: f32) -> f32`
  - `ZoomState::{effective(&self, photo, vp) -> Option<View>, layout(&self, photo, vp) -> Option<Layout>, toggle(&mut self, photo, vp), exit(&mut self), zoom_step(&mut self, zoom_in: bool, anchor: (f32, f32), photo, vp), target(&self, fit_w, fit_h) -> TargetSize}`
  - `fn label(scale: f32) -> String`
- Meaning of the fields:
  - `cx`/`cy` are the view centre as a fraction of the photo.
  - `Layout.x/y/w/h` is the photo rect in viewport physical px.
  - `box_*` is the visible region as fractions of the photo.
  - The anchor is in viewport px.

- [ ] **Step 1: Write the failing tests** in `zoom.rs` `mod tests`. Use photo 6000×4000 and vp 1600×1000 (fit = 0.25):
  - `first_toggle_is_2x_fit_centred`: `toggle` → `effective == View{scale:0.5, cx:0.5, cy:0.5}`.
  - `toggle_returns_to_remembered`: toggle, zoom_step in, toggle off, toggle on → same View as before toggle off.
  - `steps_are_1_25_and_stop_at_100`: `next_scale(0.9, true, 0.25, 4.0) == 1.0`, `next_scale(1.0, true, ..) == 1.25`, `next_scale(1.1, false, ..) == 1.0`.
  - `zoom_out_to_fit_exits_and_keeps_memory`: at scale 0.3125, zoom_step out → `active == false`; the next toggle → scale 0.3125.
  - `zoom_in_from_fit_enters`: inactive, `zoom_step(true, centre)` → active, scale 0.3125.
  - `zoom_keeps_anchor_fixed`: the photo point under the anchor is the same before and after `zoom_step` (assert within 1e-3).
  - `max_is_400`: repeated zoom_in stops at 4.0.
  - `tiny_image_cannot_zoom`: photo 200×100, vp 1600×1000 → fit 8.0 > 4.0; zoom_step leaves scale at fit and no NaN.
  - `narrow_axis_stays_centred`: photo 4000×6000 at scale 0.2 → `layout.x == (1600 − 800)/2`, and effective `cx == 0.5` even if remembered `cx == 0.9`.
  - `clamps_to_edges`: remembered `cx = 0.0` → effective `cx == half_visible_w` (= 1600/(2·6000·0.5)).
  - `below_fit_shows_fit_stays_active`: remembered scale 0.2 on a photo whose fit is 0.25 → `effective.scale == 0.25`, `active` stays true, remembered unchanged.
  - `layout_reclamps_on_smaller_viewport`: same state, vp 800×500 → `cx` preserved where legal and box inside [0,1].
  - `label_formats`: `label(1.0) == "100%"`, `label(0.3125) == "31%"`.
- [ ] **Step 2: Run** `cargo test -p culler zoom::` → FAIL (module missing).
- [ ] **Step 3: Implement** the Interfaces above in `culler/src/zoom.rs`.
  - Every mutator writes `remembered` from the *effective* (clamped) view plus the change. `layout`/`effective` never write it, which gives spec call 8.
  - Clamp the scale to `[fit, max(MAX_SCALE, fit)]`.
  - Per axis, `half = vp/(2·photo·scale)`. If `half ≥ 0.5`, centre the axis; otherwise clamp `c` to `[half, 1−half]`.
- [ ] **Step 4: Run** `cargo test -p culler zoom::` → PASS. Then `cargo build -p culler` must still compile: `main.rs` now uses `zoom::ZoomState` with `target()`; adapt `toggle` call sites with a temporary `Size` from the current image dims.
- [ ] **Step 5: Commit** `feat(ui): pure zoom model with smooth levels, clamping and layout`.

### Task 2: Pure zoom model: pan, drag, mini-map, double-click

**Files:** Modify `culler/src/zoom.rs`.

**Interfaces:**
- Consumes: Task 1 types.
- Produces:
  - `enum PanDir { Left, Right, Up, Down }`
  - `enum PanAmount { Step, Half, Edge }`
  - `ZoomState::{pan(&mut self, PanDir, PanAmount, photo, vp), drag_by(&mut self, dx: f32, dy: f32, photo, vp), center_on(&mut self, fx: f32, fy: f32, photo, vp), double_click(&mut self, at: (f32, f32), photo, vp)}`
  - All of them are no-ops when `!active`, except `double_click`.

- [ ] **Step 1: Failing tests:**
  - `pan_step_is_tenth_of_viewport`: at scale 0.5 (shown photo 3000 px wide), Right/Step moves `cx` by `160/3000`.
  - `pan_half_is_half_viewport`: Right/Half moves `cx` by `800/3000`.
  - `pan_edge_jumps`: Left/Edge → `cx == half_visible_w`.
  - `pan_at_edge_is_noop`: after Edge, Left/Step leaves the view unchanged.
  - `drag_moves_content_with_pointer`: `drag_by(+300, 0)` → `cx` decreases by `300/3000`.
  - `center_on_minimap_point`: `center_on(0.8, 0.2)` → effective clamped to (≤0.8, ≥0.2) within legal range.
  - `double_click_from_fit_zooms_on_point`: inactive, `double_click` at viewport px over photo fraction (0.25, 0.25) → active, scale = 2×fit, the clicked point is the centre (clamped).
  - `double_click_when_zoomed_exits`.
  - `pan_inactive_is_noop`.
- [ ] **Step 2: Run** `cargo test -p culler zoom::` → FAIL.
- [ ] **Step 3: Implement.** Pan distance in photo fraction = `amount_px / (photo.w · scale)`, where `amount_px` is `0.1·vp.w`, `0.5·vp.w` or (for Edge) the clamp bound.
- [ ] **Step 4: Run** → PASS.
- [ ] **Step 5: Commit** `feat(ui): keyboard pan, drag, mini-map and double-click zoom math`.

### Task 3: Zoom-aware keymap

**Files:** Modify `culler/src/input.rs` (`Key`, `InputContext`, `Action`, `to_key`, `key_to_action`, `key_tests`).

**Interfaces:**
- Consumes: `zoom::{PanDir, PanAmount}`.
- Produces:
  - `Key::{Up, Down}`; `to_key("Up"|"Down")`
  - `InputContext::LoupeZoomed`
  - `Action::{ZoomIn, ZoomOut, Pan(PanDir, PanAmount), ExitZoom}`
  - Derive `Clone, Copy, PartialEq, Eq, Debug` on `PanDir`/`PanAmount` so `Action` keeps its derives.

- [ ] **Step 1: Failing tests** (`key_tests`, with `const ZOOMED: InputContext = InputContext::LoupeZoomed`):
  - `arrows_pan_when_zoomed`: Left/Right/Up/Down with no mods → `Pan(dir, Step)`; with shift → `Half`; with control → `Edge` (control must beat the existing Ctrl-only early return).
  - `arrows_navigate_when_not_zoomed`: Left/Right with LOUPE → Prev/Next (unchanged); Up/Down → None.
  - `space_backspace_tab_navigate_while_zoomed`: → Next/Prev/NextUnvisited.
  - `zoom_keys`: `+`, `=` → ZoomIn and `-`, `_` → ZoomOut in both contexts, *with shift = true* too.
  - `esc_exits_zoom_only_when_zoomed`: ZOOMED → ExitZoom; LOUPE → None.
  - `tier_and_command_keys_work_while_zoomed`: `1`, `x`, `z`, `r`, `t`, `a`, Ctrl+S give the same actions as in LOUPE.
  - `modal_contexts_stay_inert`: TagEntry/ApplyDialog/Help still → None for arrows and `+`.
- [ ] **Step 2: Run** `cargo test -p culler key_tests` → FAIL.
- [ ] **Step 3: Implement.** Gate on `matches!(ctx, Loupe | LoupeZoomed)`. In LoupeZoomed, the arrows are mapped first, before the `mods.control` branch. Everything else falls through to the Loupe map.
- [ ] **Step 4: Run** → PASS (all existing `key_tests` still green).
- [ ] **Step 5: Commit** `feat(ui): zoom-aware keymap — arrows pan while zoomed, +/− zoom, Esc exits`.

### Task 4: Source dimensions from the decoder

**Files:**
- Modify `culler-core/src/decode.rs` (additive).
- Modify `culler/src/pipeline.rs` (`DecodeResult`, worker).

**Interfaces:**
- Produces:
  - `culler_core::decode::decode_with_source_dims(path: &Path, target: TargetSize) -> Result<(DecodedImage, (u32, u32)), DecodeError>`. The dims are the oriented full-resolution size. Existing `decode` becomes a thin wrapper that drops the dims.
  - `DecodeResult { req, target, image, path: PathBuf, source_dims: Option<(u32, u32)> }`. `source_dims` is `None` for the EXIF-thumbnail fast path and for placeholders.

- [ ] **Step 1: Failing tests** (`culler-core` decode tests):
  - `source_dims_are_full_res_even_for_fit`: `decode_with_source_dims(orientation_6.jpg, Fit(64,64))` → dims == full decode's `(w, h)`.
  - `source_dims_follow_orientation`: for that fixture, dims are portrait (h > w) although it is stored landscape.
- [ ] **Step 2: Run** `cargo test -p culler-core source_dims` → FAIL.
- [ ] **Step 3: Implement.** Use a private `header_dims(jpeg) -> Result<(u32, u32), DecodeError>` via turbojpeg `read_header`, and swap for orientation 5–8. The worker calls `decode_with_source_dims` and fills `path` and `source_dims`.
- [ ] **Step 4: Run** `cargo test --workspace` → PASS.
- [ ] **Step 5: Commit** `feat(core): report a decode's full-resolution source dimensions`.

### Task 5: Full-res cache, preload choice, paint rules (pure)

**Files:** Modify `culler/src/pipeline.rs` (replace `FullSlot`; add the tests).

**Interfaces:**
- Produces:
  - `FullCache::{new(cap: usize), get(&self, index, path: &Path) -> Option<Arc<DecodedImage>>, put(&mut self, index, path: PathBuf, img), retain_only(&mut self, keep: &[usize])}`, with cap 2 and oldest-out eviction.
  - `enum Interim { Full, Fit, Clear }`; `fn interim(full_cached: bool, fit_cached: bool) -> Interim`.
  - `struct Delivery<'a> { index: usize, path: &'a Path, full: bool, fresh: bool }`.
  - `struct Shown<'a> { index: usize, path: &'a Path, zoomed: bool, showing_full: bool }`.
  - `fn should_paint(d: &Delivery, now: &Shown) -> bool`.

- [ ] **Step 1: Failing tests:**
  - `full_cache_misses_on_other_path`: put (3, a.jpg) → get(3, a.raf) is None.
  - `full_cache_evicts_oldest_at_cap`.
  - `retain_only_drops_others`.
  - `interim_prefers_full_then_fit`.
  - `interim_clears_when_nothing_cached`.
  - `full_paints_for_current_path_even_if_generation_old`: an in-flight preload landing after navigation still paints, so nothing is decoded twice.
  - `full_never_paints_when_not_zoomed_or_other_index_or_path`.
  - `fit_paints_when_fresh_unless_full_already_shown`.
  - `stale_fit_never_paints` (preserves I2).
- [ ] **Step 2: Run** `cargo test -p culler pipeline` → FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** → PASS.
- [ ] **Step 5: Commit** `feat(ui): two-frame full-res cache, interim choice and paint rules`.

### Task 6: Slint loupe, mini-map and key forwarding

**Files:** Modify:
- `culler/ui/loupe.slint` (rewrite)
- `culler/ui/hud.slint` (add `HudMiniMap`)
- `culler/ui/app.slint`

**Interfaces:**
- Produces these `AppWindow` members, used by Task 7:
  - `in property <bool> zoomed`
  - `in property <length> zoom-x, zoom-y, zoom-w, zoom-h`
  - `in property <float> mm-box-x, mm-box-y, mm-box-w, mm-box-h`
  - `in property <string> zoom-label`
  - `in property <image> minimap-image`
  - `out property <length> stage-w, stage-h`
  - `callback viewport-changed()`
  - `callback loupe-drag(length, length)` (delta since the last move)
  - `callback loupe-wheel(length, length, length)` (delta-y, x, y)
  - `callback loupe-double-click(length, length)`
  - `callback minimap-pick(float, float)` (photo fractions)
  - `callback key-pressed(string, bool, bool) -> bool` (text, ctrl-or-meta, shift)
- Removes `pan-x`/`pan-y`.

- [ ] **Step 1: Loupe.**
  - One fit Image (`visible: !zoomed`, `contain`) and one zoomed Image (`x/y/width/height` from the props, `image-fit: fill`).
  - The TouchArea reports drag deltas, `scroll-event` (returns accept), and `double-clicked` at the mouse position.
  - Bind width/height to the stage as today.
  - `changed width/height => viewport-changed()`.
- [ ] **Step 2: `HudMiniMap`.**
  - 168 px on the long side, with the photo's aspect from `minimap-image`.
  - Four dim rects around the box, the white box and the % label.
  - A TouchArea on top: press and move → `minimap-pick(mouse-x/width, mouse-y/height)`.
  - Place it after `HudHelpHint` in `app.slint` so it paints and hits above the loupe.
- [ ] **Step 3: Key forwarding.**
  - Add `Key.UpArrow`/`Key.DownArrow` → "Up"/"Down".
  - Pass `event.modifiers.control || event.modifiers.meta` and `event.modifiers.shift` in every branch.
- [ ] **Step 4: Run** `cargo build -p culler`. Expected: it compiles once the main.rs call sites are minimally adapted (`on_key_pressed(|text, ctrl, _shift| …)`, and the new callbacks registered as no-ops). Task 7 fills them in.
- [ ] **Step 5: Commit** `feat(ui): scalable loupe, mini-map panel and shift/arrow key forwarding`.

### Task 7: Glue — wire zoom into main.rs

**Files:** Modify:
- `culler/src/main.rs` (state, `request_current`, delivery hop, key dispatch, new callbacks, filmstrip/filter navigation)
- `culler/src/ui.rs` (add `apply_zoom_layout`)

**Interfaces:**
- Consumes: Tasks 1–6.
- Produces: `ui::apply_zoom_layout(app: &AppWindow, z: &ZoomState, dims: Option<(u32, u32)>, sf: f32)`.
  - It reads `stage-w/h` and sets `zoomed` (= `active && dims known`), `zoom-*`, `mm-box-*` and `zoom-label`.
  - It divides by `sf`.

- [ ] **Step 1: State.**
  - `zoom: Rc<RefCell<zoom::ZoomState>>`.
  - `dims: Rc<RefCell<HashMap<PathBuf, (u32, u32)>>>`, filled on every delivery with `Some` dims.
  - `full: Arc<Mutex<FullCache>>` (cap 2).
  - `last_forward: Cell<bool>` (default true), set on each navigation.
- [ ] **Step 2: `request_current` while zoomed.**
  - Pick from `interim(..)`: paint the Full, paint the Fit, or set `slint::Image::default()` (Clear).
  - Enqueue Full for cur unless it is cached.
  - Also enqueue Fit for cur if it isn't cached (it gives the interim image and the mini-map).
  - Preload: enqueue Full for `step_filtered(&s, filter, last_forward)` unless it is cached.
  - Then call `full.retain_only(&[cur, preload])`.
  - Set `minimap-image` from the fit LRU (falling back to whatever is painted).
- [ ] **Step 3: Delivery hop.** Build `Delivery`/`Shown` and paint only when `should_paint`. Cache unconditionally: Full → `FullCache`, other targets → LRU. Record dims, then `apply_zoom_layout`.
- [ ] **Step 4: Dispatch.**
  - Compute `ctx = LoupeZoomed` when `zoom.active`. Build `Modifiers{control, shift}`.
  - `ToggleZoom`/`ZoomIn`/`ZoomOut`/`ExitZoom`: mutate, then call `request_current()` only when `active` flipped.
  - `Pan`: mutate, then relayout only.
  - `ZoomIn`/`ZoomOut` anchor at the viewport centre.
- [ ] **Step 5: Callbacks.**
  - drag → `drag_by` (× sf)
  - wheel → accumulate `delta-y`; each `WHEEL_PX_PER_STEP = 40.0` logical px = one `zoom_step` anchored at the pointer (tune in the smoke test)
  - double-click → `double_click`
  - minimap-pick → `center_on`
  - viewport-changed → relayout
  - Of these, only an active flip calls `request_current`. Pan, drag and minimap only relayout (Review Focus 5).
- [ ] **Step 6: Run** `cargo test --workspace`, fmt and clippy → all pass.
- [ ] **Step 7: Commit** `feat(ui): wire smooth zoom, keyboard pan, mini-map and full-res preload`.

### Task 8: Docs, key sheet, smoke test

**Files:** Modify:
- `culler/ui/keysheet.slint`
- `README.md` (key table, feature line)
- `docs/specs/2026-07-08-fastcull-design.md` (§9 key table, the §12 full-res slot note, the Status line → rev 6 entry)
- `docs/design/DESIGN.md` (§4 1b: the mini-map bullet)

- [ ] **Step 1: Update the key sheet**: `Z` "zoom in/out (level + spot persist)", `+ −` "zoom", `← → ↑ ↓` "pan when zoomed (shift ×5, ctrl edge)", `esc` "leave zoom". Then update the README and the spec rows to match.
- [ ] **Step 2: Smoke test** with `cargo run -p culler -- <folder>`. Use a burst of ≥24 MP shots plus a portrait and a RAW+JPEG pair, and check:
  - first `Z` centred at 2× fit
  - `+`/`−` pass through 100%
  - the arrows plus Shift and Ctrl
  - Space while zoomed: soft then sharp, never the previous photo
  - `r` while zoomed
  - resize and F11
  - Enter hides the mini-map
  - mini-map click/drag
  - wheel, double-click
  - holding an arrow stays smooth
- [ ] **Step 3: Run** all four CI gates → pass.
- [ ] **Step 4: Commit** `docs: zoom keys, mini-map and full-res preload in spec, design and README`.

---

## Where to focus

1. **Task 4 touches `culler-core/src/decode.rs`.** Zoom ships first and alone. The true-RAW feature starts after it merges, and must extend `decode_with_source_dims` so a demosaiced RAW reports its real sensor size.
2. **Task 5 `should_paint`.** It deliberately lets an *old-generation* Full paint when it matches the current index and path while zoomed, so a preload isn't decoded twice. That is a carve-out from today's I2 freshness rule.
3. **Wheel tuning.** `WHEEL_PX_PER_STEP = 40.0` is a guess: trackpads send many small deltas. Tune it in the Task 8 smoke test.
4. **macOS.** ⌘+arrow as "edge" relies on Slint's `meta` flag. CI can't exercise it, so it needs a manual check on a Mac.
5. **Where the plan lives.** This plan sits in a scratchpad. Once approved I'll copy it to `docs/superpowers/plans/2026-12-14-loupe-zoom.md` and commit it, so the worktree session can read it.

## Handover

Recommended mode: `superpowers:subagent-driven-development`. The pure-model tasks (1–5) have crisp interfaces and benefit from a fresh reviewer each, and this is how earlier FastCull phases were built.

Execute part 1 of 1 of the implementation plan at `docs/superpowers/plans/2026-12-14-loupe-zoom.md` (spec: `docs/superpowers/specs/2026-12-14-zoom-navigation-design.md`).

- **Skill:** use `superpowers:subagent-driven-development`.
- **Why this mode:** five pure, well-bounded logic tasks precede the UI wiring, and a per-task reviewer catches geometry mistakes before the glue depends on them.
- **Workspace:** set up the workspace as the skill says, branching from `misc-improvements` (it holds the spec commit). Zoom is the only feature in flight; true-RAW support waits until it merges.
