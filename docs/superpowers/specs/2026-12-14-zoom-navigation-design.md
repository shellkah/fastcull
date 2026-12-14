# Loupe zoom: levels, keyboard navigation, mini-map — design

**Date:** 2026-12-14 · **Status:** implemented on `feat/loupe-zoom` · **Touches:** `culler` (loupe, keymap, HUD,
decode glue), docs. `culler-core` only if the builder needs original image dimensions (see §6).

## 1. Why

Today `Z` jumps from the whole photo straight to 1:1 (native pixels). On a 24–45 MP file that is a
~4–8× jump in one step, and the view lands on the photo's **top-left corner** (pan starts at 0,0),
so the user ends up "zoomed way too much somewhere I didn't intend — useless". There is no level
in between, no way to tell where in the frame you are, panning is mouse-drag only and unclamped
(the photo can be dragged off into black), and pan is remembered as a raw pixel offset, so the
"same spot" across shots drifts when the next shot has a different size or orientation.

The job zoom does in a culler: **check focus/sharpness, and compare that same spot across a burst
of near-identical shots** while deciding tiers. It must be keyboard-first like the rest of FastCull.

## 2. Goals · non-goals · anti-goals

**Goals**
- Gentle, controllable zoom with smooth in/out steps.
- Always know where you are: a mini-map with a viewport box, and the zoom %.
- Full keyboard navigation of a zoomed photo, with faster movement on modifiers.
- Zoom level + spot carry over when changing photo, landing on the same part of the frame.
- Flipping through a burst while zoomed never shows the wrong photo.

**Non-goals**
- Camera AF-point detection / "zoom to focus point" (brand-specific maker notes; separate project).
- Side-by-side compare view, synced multi-photo zoom.
- Persisting zoom across app restarts (view state only, never written to disk).

**Anti-goals (a failure even if it "works")**
- Zoom that lands somewhere unexpected, or a jump so large it disorients.
- Arrow keys silently navigating to another photo while the user is trying to pan (e.g. hitting
  the edge and falling through to the next shot).
- The photo dragged/scrolled into black.
- Briefly showing the *previous* photo under the new filename while zoomed.

## 3. Behaviour — decided with the user

### 3.1 Zoom levels (smooth, not fixed steps)
- `Z` toggles between **whole photo (fit)** and **zoomed**.
- **First** `Z` of the run: zoom to **2× the fit scale**, centred on the photo.
- Thereafter `Z` returns to the **last zoom level and spot** used.
- `+` (also `=`, since `+` needs Shift on US layouts) and `−` (also `_`) zoom in/out in small
  steps of ~25% (factor 1.25), **around the centre of the screen**.
- **Mouse wheel** zooms by the same factor per notch, **toward the pointer** (the photo point
  under the pointer stays under the pointer).

### 3.2 Moving around while zoomed
- **All four arrow keys pan** while zoomed.
  - plain arrow: ~**1/10 of the visible screen** in that direction
  - **Shift**+arrow: **half a screen**
  - **Ctrl**+arrow: **jump to that edge** of the photo
  - holding any of them keeps moving (OS key-repeat is enough; animation optional)
- Mouse **drag** still pans.
- Panning is **clamped to the photo's edges**: never any black. If the zoomed photo is smaller than
  the screen on one axis (e.g. a portrait shot in a landscape window), it is centred on that axis
  and panning that axis does nothing.
- **Space / Backspace / Tab** keep navigating next / previous / next-unvisited while zoomed, so a
  burst can be flipped through without leaving zoom. When **not** zoomed, `←`/`→` navigate exactly
  as today; `↑`/`↓` stay unbound.

### 3.3 Switching photos
- Zoom level and spot **carry over** to the next photo (any navigation: Space/Backspace/Tab, tier
  keys' auto-advance, filter snap, filmstrip).
- The spot is stored **relative to the photo** (centre as a fraction of width/height), so the same
  part of the frame is shown even when the next shot differs in size or orientation; it is then
  clamped for that photo.

### 3.4 Mini-map (placement chosen from mockups: option A)
- **Bottom-right**, above the `?` button, inset like the other HUD panels (14px, `panel-hud`,
  radius 6). Visible **only while zoomed**.
- Shows the whole photo in miniature; the area **outside** what's on screen is darkened
  (≈ `rgba(0,0,0,.5)`) and the on-screen area is outlined (white, ~1.5px).
- The **zoom %** (Mono, e.g. `100%`) sits under the thumbnail.
- **Click** on the mini-map centres the view on that point; **drag** on it moves the view.
- Mockup: `.superpowers/brainstorm/*/content/minimap-placement.html` (card A).

### 3.5 Mouse extras
- **Double-click** the photo: from fit, zoom in on the clicked spot (to the remembered level, or
  2× fit the first time), centred on it; when zoomed, double-click returns to the whole photo.

### 3.6 Flipping while zoomed (no wrong-photo flash)
- On navigation while zoomed, show the new photo **immediately** using its already-cached
  fit-size decode, scaled to the current zoom/spot (soft for a moment), then swap in the
  full-resolution decode when it lands. The previous photo is never left on screen.
- While zoomed, **preload the full-resolution decode of the next shot** in the direction of travel
  (and keep the current one), so flipping forward through a burst is usually sharp straight away.
  Accepted cost: roughly one to two extra full frames in memory while zoomed (~180 MB each for a
  45 MP file). Nothing is preloaded at full size when not zoomed.

## 4. Calls I made (not explicitly confirmed — easy to change)

1. **Zoom range:** minimum = fit (can't zoom out smaller than the whole photo); maximum = **400%**.
   Zooming out with `−` down to fit **leaves zoom mode** (mini-map hides); the remembered level and
   spot stay as they were before that zoom-out, so `Z` still returns there.
2. **`+` from fit** zooms in one step (1.25× fit) around the centre; the wheel from fit zooms toward
   the pointer. Either way the result becomes the remembered level/spot.
3. **Zoom % meaning:** percent of the *displayed source's* actual pixels (100% = one screen pixel
   per image pixel, accounting for the display scale factor). The **level is carried across photos
   as this %**; on a burst from one camera that gives the identical scale and spot, which is what
   focus comparison needs. With the `r` RAW-preview toggle the % is relative to the embedded
   preview's pixels.
4. **Esc** while zoomed returns to the whole photo (Esc is unbound in the loupe today).
5. **Arrow at the edge does nothing**; it never falls through to prev/next.
6. **Focus mode** (`Enter`) hides the mini-map along with every other HUD panel.
7. **Window resize** while zoomed keeps the zoom % and the centre fraction, then re-clamps.
8. **Clamping vs memory:** navigating to a photo where the remembered spot must be clamped does
   *not* overwrite the remembered spot; only an actual user move (key, drag, wheel, mini-map,
   double-click) updates it. Flipping back and forth therefore keeps the intended spot.
9. **Scaling quality:** smooth interpolation at every level (no pixelated mode above 100%).
10. **"Zoomed" is a mode, not a scale.** Zoom mode stays on until `Z`, Esc, double-click, or `−`
    down to fit on the *current* photo turns it off. If the carried % would be **below this photo's
    fit** (a smaller file, a different orientation, a RAW preview, or a window resize that raises
    fit), the photo is shown **at fit while staying in zoom mode**: mini-map visible with a
    full-frame box and the real % shown, arrows still mean *pan* (and so do nothing here — they
    never navigate while zoom mode is on), and the remembered level/spot are untouched (call 8), so
    the next normal photo resumes exactly where you were. Full-res decode/preload still run.
11. **Exact 100% stop.** Stepping with `+`/`−`/wheel never skips over 100%: a step that would cross
    100% lands on exactly 100% first; the next step continues by 1.25×. (No dedicated 100% key —
    the user declined that extra.) The 400% cap is absolute (% of source pixels); if a tiny image's
    fit is already above 400%, the cap is fit (zooming does nothing).
12. **No "decoding…" indicator.** The soft interim image is accepted by the user (§3.6 choice); the
    sharp swap-in is the only signal.
13. **Bottom-right stacking.** Only the `?` button (`HudHelpHint`) lives bottom-right today; the
    mini-map sits above it with the standard gap and paints above the loupe's own TouchArea so its
    click/drag isn't swallowed. ⌘/Super on Linux as an edge modifier is harmless (WMs usually
    take Super+arrows before the app sees them).

## 5. Constraints (current code facts the builder must respect)

- **Keys reach Rust as `key-pressed(text, ctrl)`** from `culler/ui/app.slint`'s FocusScope; only
  Ctrl is forwarded and only ←/→ (not ↑/↓) are normalized to names. Shift (and ↑/↓) must be added
  end-to-end (`input::Modifiers.shift` already exists but is never filled).
- `input::key_to_action` is the pure, unit-tested keymap. It currently has no notion of "zoomed";
  arrows map to Prev/Next unconditionally. Zoom-aware mapping (arrows → pan only when zoomed) must
  stay pure and testable — e.g. pass zoom state in, or add a context — rather than special-casing
  in `main.rs`. Note its early `if mods.control { … }` branch returns `None` for every Ctrl chord
  except `S`: Ctrl+arrow (and Shift+arrow) must be routed before/inside it.
- **macOS Ctrl+arrows** are taken by the OS by default (Spaces / Mission Control). Verify how
  Slint's `modifiers.control` maps on macOS (the app's `Ctrl+S` uses the same flag); if it is the
  physical Ctrl key there, the "jump to edge" modifier must also work with ⌘ on macOS. The repo has
  **no `#[cfg(target_os)]` in Rust source** — keep platform differences out of Rust (e.g. accept
  `control || meta` on the Slint side).
- **Pan state lives in Slint today** (`pan-x`/`pan-y` on `AppWindow`, two-way bound into `Loupe`;
  `ui::ZoomState.pan_x/pan_y` are dead fields). The new model (level %, centre fraction,
  remembered-vs-active) should be owned by a pure Rust `ZoomState` with the math unit-tested; Slint
  receives derived geometry (image x/y/width/height, mini-map box) and reports drags/wheel/clicks
  back as callbacks.
- **Decode path:** `request_current` in `main.rs` requests `TargetSize::Full` when zoomed into a
  single `pipeline::FullSlot` keyed by **index only**, bypassing the fit LRU; fit decodes are
  `Fit(1600, 1000)`. Preloading needs more than one full slot (current + next), and full frames
  should be keyed so a RAW-toggle (`show_raw`) can't serve the wrong source. Must not evict the fit
  LRU (§12 of the main spec).
- **Freshness gate:** `pipeline::is_fresh_delivery` (index + generation) decides what may paint.
  The "show fit now, swap in full later" path must go through it so a stale full decode can't
  paint over a newer shot.
- **Original dimensions:** the zoom % and clamping must use the full-resolution dimensions even
  while the interim fit-size image is displayed. `DecodedImage` only carries its own `w/h`; the
  shot model records no dimensions. The aspect ratio is the same for fit and full, so geometry can
  be computed in photo-fraction space; the % label needs the real size (e.g. from the JPEG header
  read the decode already does).
- **HUD invariants:** keep the existing HUD overlays over the zoomed photo; no blur (DESIGN.md
  §5 deviation). Loupe must keep `width/height` bound to the stage (see comment in `app.slint`).
- **Non-destructive / disk:** zoom is pure view state; nothing is written to disk.

## 6. Left to the builder

- How `ZoomState` is shaped and how the keymap learns about zoom (as long as it stays pure + tested).
- Rendering approach for the scaled image (Slint `Image` with computed size/offset vs. other).
- Mini-map thumbnail source (the cached fit decode is the obvious cheap choice) and exact size
  (~160–180px on the long side).
- Whether held keys pan with an animation or plain key-repeat steps.
- Where original dimensions come from (small `culler-core` addition vs. glue).
- Exact preload policy details (direction of travel, eviction), within the memory note in §3.6.

## 7. Docs to update with the change

- Main spec `docs/specs/2026-07-08-fastcull-design.md` §9 key table (`Z`, `+`/`−`, arrows when
  zoomed, Shift/Ctrl, Esc) + a revision-log entry; the §12 note on the full-res slot (preload).
- `docs/design/DESIGN.md` §4 1b anatomy: the mini-map panel bottom-right while zoomed.
- `culler/ui/keysheet.slint` (`?` sheet) and the README key table / feature line.

## 8. Testing

- Unit tests (`cargo test -p culler <filter>`): zoom math (fit scale, 2×-fit first zoom, 1.25 steps,
  min/max clamp, zoom-around-point keeps the point fixed), pan steps (1/10, 1/2, edge), clamping
  incl. the "photo narrower than screen" axis, carry-over across photos of different size and
  orientation, remembered-vs-clamped spot, `−` to fit leaving zoom, keymap (arrows pan only when
  zoomed; Space/Backspace/Tab still navigate; edge does nothing), mini-map box geometry.
- Freshness: a stale full decode for a previous shot never paints after navigation.
- Manual smoke test (GUI isn't unit-testable): run on a folder with a burst of high-res shots,
  incl. a portrait among landscapes and a RAW+JPEG pair; drive every key/mouse path above.
- Gates: `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`.
