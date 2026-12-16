# Developed RAW view — design

**Date:** 2026-12-14 · **Status:** draft for review · **Touches:** `culler-core` (new develop
module, decode dispatch, scan promotion), `culler` (pipeline cache keys, `r` routing, HUD), docs,
release packaging (license notice).
**Supersedes:** the "no demosaic" decision of
[`2026-07-13-raw-embedded-preview-design.md`](2026-07-13-raw-embedded-preview-design.md) and the
matching non-goal / invariant in the main spec and `CLAUDE.md`.

## 1. Why

`r` is meant to show the RAW, but today it shows the JPEG the camera embedded in the RAF. On Fuji
files that embedded JPEG is the same render as the out-of-camera JPEG (same film simulation, same
tone curve, same clipped highlights), so the toggle changes the badge and filename and nothing
else. The user called it "useless" after comparing with another app (they edit in darktable: there
is a `darktable_exported/` folder beside their shots), where the RAW looks clearly different:
**neutral colours, and visibly more detail in highlights and shadows.**

The job of the RAW view in a culler: **judge what an edit could recover** — is that sky really
blown, is there anything in the shadows, what do the colours look like without the film
simulation — while deciding tiers. A shot rejected from its JPEG may be a keeper from its RAW.

## 2. Goals · non-goals · anti-goals

**Goals**
- `r` shows a **developed RAW**: FastCull demosaics the sensor data itself and renders it with a
  fixed **flat, neutral** look that shows the full captured range.
- **Any RAW format the decoder reads** (Fuji, Canon, Nikon, Sony, …), not only RAF.
- **RAW-only shots from any supported camera become cullable** (today only RAF-only stems are;
  CR3/NEF/ARW-only stems are dropped into the scan's `raw_only` report).
- Browsing in RAW mode stays quick: screen-sized develops, neighbours developed in the background.

**Non-goals**
- Any editing control: exposure/WB sliders, curves, presets, film simulations, camera profiles
  (DCP), lens corrections, noise reduction.
- **Clipping-warning overlay** and an **on-disk cache of developed RAWs** — both offered, both
  declined for this round.
- Exporting or writing developed images anywhere.
- Changing what the default (JPEG / camera-preview) view looks like or how fast it is.

**Anti-goals (a failure even if it "works")**
- The JPEG view (RAW mode off) getting slower in any way: navigation, prefetch, memory.
- The HUD saying RAW while the camera JPEG is on screen, or the reverse.
- A RAW file the decoder can't handle **crashing or hanging the app**. Bad files degrade to the
  camera preview or the placeholder tile, never a panic.
- New system packages to install, or new libraries to bundle in the macOS app.
- Anything written to disk before Apply (the core invariant).

## 3. Behaviour — decided with the user

### 3.1 The look
- **Flat and neutral:** camera "as shot" white balance, the decoder's colour matrix to sRGB, no
  film simulation, no saturation or contrast boost. A soft highlight shoulder that reaches white
  only at the sensor's clipping point, plus a gentle shadow lift. It looks flatter than a finished
  photo **on purpose**.
- **Brightness matched to the camera:** midtones are as bright as the camera's own JPEG/preview,
  and the extra range the RAW holds is squeezed in above them. This matters most on Fuji
  **DR200/DR400** shots, where the camera deliberately underexposes the RAW by 1–2 stops and
  brightens the JPEG. Matched against the camera's embedded preview, so it works for every brand.
- Reference: the spike renders (§8) were judged "about right" by the user. They sit close to the
  user's own darktable exports.

### 3.2 Speed
- In RAW mode the loupe shows a **screen-sized** develop (the same `Fit(1600, 1000)` target the JPEG
  path uses), and the neighbours in the prefetch window are **developed in the background** with
  the same priority rules the JPEG prefetch uses today.
- **Zoom (`Z`) in RAW mode develops at full resolution on demand**, with a short wait.

### 3.3 Formats
- Every RAW format **rawler** decodes gets the developed view (§4 for the library).
- RAW-only stems of those formats are promoted to cullable shots, shown by their embedded preview
  (RAW mode off) or developed (RAW mode on).

### 3.4 Unchanged from today
- `r` / `R` stays a **sticky global** switch that persists across navigation, like `Z`.
- The badge states (dim "RAW", accent "RAW", amber "RAW ONLY") and the rule that the filename
  shows the file actually displayed.

## 4. Library: rawler (my call, from the spike)

**rawler 0.8** (the pure-Rust decoder behind dnglab).
- It decoded every file in the spike: the user's **Fujifilm X-M5** RAFs (uncompressed X-Trans; the
  X-M5 is in rawler's camera database, including compressed modes) and public samples of a **Canon
  EOS R10 CR3**, a **Nikon Z fc NEF** and a **Sony a6400 ARW**. Crops and colours were correct.
- It is pure Rust: no system package, nothing new to bundle in `FastCull.app`, same build on Linux
  and macOS. Its MSRV is 1.89, below the toolchain the project already uses.
- It also extracts embedded previews (`Decoder::preview_image`) for ARW, CR2, CR3, DNG, NEF, PEF,
  RAF, RW2 and TFR, which is what makes RAW-only culling work beyond RAF.

**Rejected: LibRaw.** At full quality it took **~19 s per 26 MP X-Trans shot**. Half-size was fast
(~0.4 s) but came out with a pink cast and uncropped black margins. The vendored LibRaw in the Rust
crate (`rsraw-sys`, 0.21.3) predates the X-M5, so the project would have to maintain its own binding
to LibRaw 0.22. It is also C++ to build and ship on two platforms.

**License (my call):** rawler is **LGPL-2.1**. FastCull stays MIT. Linking rawler statically into a
binary is fine under the LGPL because FastCull's complete source is public, so anyone can rebuild
it against a modified rawler. Obligations: ship rawler's LGPL text and a pointer to its source with
every release artifact (Linux tarballs and the macOS `.dmg`), and mention it in the README. The
builder should also check rawler's transitive dependencies' licenses (e.g. `cargo deny` or
`cargo about`) and fold any further notices into the same file.

## 5. Constraints (current code facts the builder must respect)

- **Cache keys:** `pipeline::LruCache` (fit decodes) and `pipeline::FullSlot` are keyed by **shot
  index only**. The prefetch in `request_current` (`main.rs`) always decodes
  `shot.display_path()`, so neighbours are prefetched as JPEGs even in RAW mode. With identical
  embedded previews this never showed. With a real develop it would flash the JPEG before the RAW,
  and could serve one source in place of the other. **Keys must include the source** (JPEG/preview
  vs developed RAW), and prefetch must request the source the current mode will display.
- **Freshness gate:** `pipeline::is_fresh_delivery` (index + generation) decides what may paint.
  A RAW develop is slower than a JPEG decode, so the stale-delivery window is wider. Every develop
  result must go through the same gate.
- **The zoom work in flight:** `2026-12-14-zoom-navigation-design.md` (same day, another session)
  rewrites the zoom state, adds a full-res **preload** of the next shot, and already asks for full
  frames "keyed so a RAW-toggle (`show_raw`) can't serve the wrong source". Both designs change
  `request_current` and the full-res slot. **Decided with the user: zoom is built first, then this
  design on top of it.** Zoom is not in the code yet (only its design doc). Plan this work against
  the post-zoom `request_current` and full-res slots. This work owns adding the source to the cache
  keys (fit LRU and full-res slots) if zoom hasn't already done it. When RAW mode is on, zoom's
  full-res preload of the next shot must develop the RAW rather than decode the JPEG. Its "% relative to the embedded preview's pixels" note becomes "% of
  the developed RAW's pixels" in RAW mode.
- **`culler-core` stays GUI-free and testable** — the develop code lives there; no Slint.
- **Panics:** rawler has `todo!()` / `panic!` paths, e.g. `develop_intermediate` on an unexpected
  channel count, or "ActiveArea is not possible when rotation is not normalized". Every rawler call
  must run behind `std::panic::catch_unwind` (or an equivalent isolation) and map to a
  `DecodeError`. The decompression-bomb guard (`MAX_DECODE_PIXELS`) must also apply to the RAW's
  dimensions **before** the pixel data is decoded.
- **Memory:** a naive full-resolution develop holds float RGB buffers. A 26 MP frame is ~310 MB in
  `f32`×3, plus the raw data, and a 61 MP file would be more than double that. The screen-sized
  path must not allocate full-resolution float buffers. Run at most **one full-resolution develop
  at a time**.
- **Threads:** rawler parallelises internally with rayon. The decode pipeline's own worker threads
  must not oversubscribe the CPU into making the JPEG path slower.
- **Disk:** read-only. No cache files, no sidecar fields. View state only.
- **No `#[cfg(target_os)]`** in Rust source (CLAUDE.md). rawler needs none.

## 6. Calls I made (not explicitly confirmed — easy to change)

1. **RAW-only shots and `r`:** today `r` on a RAW-only shot is a no-op ("RAW only — no JPEG to
   switch to"). Now it flips between the **camera preview** (RAW mode off) and the **developed
   RAW** (on), mirroring JPEG ⇄ RAW on a pair. The amber "RAW ONLY" badge stays. The badge also
   shows the accent "RAW" state when developed. Toasts: pair `"showing RAW"` / `"showing JPEG"`,
   RAW-only `"showing RAW"` / `"showing camera preview"`.
2. **Truthful HUD while developing:** after `r` (or landing on a shot in RAW mode whose develop
   isn't cached), the previous image stays on screen until the develop arrives. The badge shows a
   **pending** state (e.g. a dim "RAW…") until then, and the filename and histogram switch when
   the developed image paints. Never a JPEG under an accent RAW badge. If a usable cached image of
   the target source exists, it paints immediately as today.
3. **Fallbacks:**
   - Pair whose RAW won't develop (unknown camera, corrupt file, panic caught): show the JPEG, a
     toast `"can't develop this RAW (.ext)"` once per shot, and the badge stays dim.
   - RAW-only shot that won't develop: show its embedded preview the same way.
   - No preview either: the existing placeholder tile. The shot stays cullable and movable.
4. **Which RAW extensions count:** the extension gate (`raw::preview_supported` today, used by
   `scan` to decide cullability without opening files) becomes the set of extensions rawler
   supports. A mislabeled file still fails closed at decode time. Keep the existing zero-copy RAF
   preview extractor for RAF's default view (fast, tested). Other formats get their default view
   from rawler's `preview_image`.
5. **Brightness matching method:** compare the developed RAW with a **downscaled** decode of the
   camera's embedded preview (cheap; e.g. turbojpeg at 1/8) and derive one exposure gain per
   shot. The spike's median-luma match worked on normal scenes but left a **low-key stage shot ~1
   stop too dark**, because the camera's S-curve crushes the blacks that dominate the median. The
   builder picks a sturdier statistic, for example matching several mid/upper percentiles while
   ignoring pixels clipped in the preview, or reading Fuji's DR setting from the maker notes. The
   acceptance criteria are in §9. If no preview exists, fall back to a fixed anchor: mid-grey 3
   stops below sensor clip.
6. **Highlight handling:** clipped channels must render as **neutral** white, not magenta or
   cyan. The spike's stage shot showed hue shifts and banding in saturated blue stage light,
   where colours fall outside sRGB. Clip consistently after white balance and compress
   out-of-gamut colours softly (e.g. desaturate toward the gamut edge) rather than hard-clamping
   each channel.
7. **Full-res quality (zoom):** for X-Trans, rawler's default pipeline uses a **bilinear**
   demosaic, which is visibly soft at 100%. rawler also ships a public
   `XTransMarkesteijnDemosaic` (1- or 3-pass). The builder measures 1-pass Markesteijn on the
   X-M5 files and uses it if it stays within the zoom target (§9), else bilinear. Either is
   acceptable for v1, since critical focus checks can still use the JPEG. For Bayer sensors,
   rawler's PPG is fine.
8. **Orientation:** apply the RAW's orientation so the developed image matches the JPEG's
   framing. The spike did this from `RawImage::orientation`.
9. **No user-facing settings** for the look. The constants (curve shape, lift, gamut softness)
   live in one place in `culler-core` so they can be tuned later.
10. **`r` on a JPEG-only shot:** unchanged. No flip, the toast `"no RAW for this shot"`, no badge.
    The sticky RAW mode may stay on while such a shot is current. That shot simply shows its JPEG,
    and the next shot with a RAW shows developed.
11. **Brightness reference = the embedded preview, for pairs too.** One code path for every shot.
    On Fuji the preview is the same render as the JPEG. On other brands the preview is the camera's
    own render even if smaller, e.g. the Sony sample's preview is 1616×1080, which is plenty for a
    brightness statistic. §9's "within ⅓ stop of the camera JPEG" is measured against that
    preview.
12. **Speed fallback:** the **first plan step measures** the screen-sized develop on the X-M5
    files. If no route reaches §9's 0.5 s, up to ~1 s is acceptable for v1. Report the measured
    number to the user rather than block on it. Prefetch keeps neighbours instant either way.
13. **Memory:** one full-res develop at a time with transient float buffers is accepted: ~310 MB
    peak for 26 MP, under ~1 GB for 61 MP. No tiled or `u16` pipeline is required. The developed
    full-res **result** (RGBA8) lives in the same full-res slots zoom budgets for. Screen-sized
    develops count against the existing fit LRU budget like any fit decode (~6 MB each at
    1600×1000).
14. **Threads:** rawler runs on a **dedicated, bounded rayon pool** (≈ cores − 2, minimum 1), never
    the global one. The current shot's develop goes ahead of neighbour prefetches. In JPEG mode no
    develop runs at all, so the JPEG path is untouched.
15. **RAW-only scan promotion:** the scan tests that assert CR3/NEF/ARW-only stems stay in the
    `raw_only` report (e.g. `cr3_only_stem_stays_raw_only_not_a_shot`) flip to "promoted",
    mirroring the RAF tests. `scan_report`'s `raw_only` list is not shown anywhere in the `culler`
    UI. It keeps holding stems whose extension rawler doesn't support. Apply already moves
    RAW-only shots generically through `Shot::files()` (shipped with RAF-only), so no apply
    change is needed.

## 7. Left to the builder

- Module shape in `culler-core` (e.g. a `develop` module beside `raw`/`decode`) and how
  `decode()`'s dispatch learns about "developed" vs "camera preview" requests (a new
  `TargetSize`-like source parameter, a separate entry point, …).
- How the screen-sized develop reaches its speed target. One route: bin the CFA (2×2 superpixel
  for Bayer, which rawler provides; 3×3 blocks for X-Trans, each of which holds 2R/5G/2B) before
  colour processing, which gives ~2–3 MP output with no demosaic artifacts. The other: demosaic
  at full size and downscale, if fast enough.
- Exact tone-curve maths, within §3.1 and §6.6.
- Cache budget split between fit JPEGs and fit RAW develops, within today's LRU budget.
- Test fixtures (§10).

## 8. Spike record (throwaway, 2026-12-14)

The spike lives outside the repo. It used rawler 0.8 with the steps
`[Rescale, Demosaic, FujiRotate, CropActiveArea, WhiteBalance, Calibrate, CropDefault]`
(i.e. rawler's default develop **minus** its sRGB gamma), then the flat curve: extended Reinhard
with the white point at sensor clip, sRGB encoding, and a shadow lift of `y + 0.4·y·(1−y)³`.
Timings on the dev machine (16 cores), 26 MP X-M5:

| step | time |
|---|---|
| rawler decode (uncompressed RAF) | 45–170 ms |
| rawler develop, full res (bilinear X-Trans) | ~0.87 s |
| rawler preview extraction + decode (full size) | ~0.2 s |
| CR3 / NEF / ARW (24 MP Bayer): decode + develop | ~0.6–0.9 s |
| LibRaw 0.22.3 full quality (`-q 3`) | ~19 s |
| LibRaw half-size (`-h`) | ~0.4 s |

These are full-size numbers. The screen-sized path in §7 should be several times faster.

## 9. Acceptance

- **Look:** on the user's X-M5 shots, including a DR-mode one, the developed RAW is visibly
  flatter and neutral, keeps texture where the JPEG clips (bright walls, projected screens,
  skies), and its midtones are within **~⅓ stop** of the camera's render (its embedded preview,
  §6.11), low-key stage shots included. Clipped areas are neutral, and saturated stage light shows no banding.
- **Speed** (dev machine, 26 MP X-M5, release build):
  - landing on a shot in RAW mode whose develop wasn't prefetched → developed image on screen in
    **≤ 0.5 s** (fallback ≤ ~1 s, reported, per §6.12);
  - stepping forward through prefetched shots in RAW mode → **as immediate as the JPEG path**;
  - `Z` in RAW mode → full-res developed image in **≤ 2 s**.
- **JPEG mode:** no measurable change in navigation latency or memory with RAW mode off.
- **Formats:** RAF, CR3, NEF and ARW each develop correctly (orientation, crop, colours). A
  CR3-only, NEF-only or ARW-only stem is now a cullable shot.
- **Robustness:** a truncated RAW, a non-RAW file with a RAW extension, and a RAW from a camera
  rawler doesn't know each fall back per §6.3 without a panic or hang.

## 10. Testing

- **Unit (`culler-core`):** tone curve (monotone, white only at clip, lift), brightness-gain
  maths, gamut compression keeps hue, the `catch_unwind` boundary turns a panic into an error, the
  extension gate, and the scan promotion of CR3/NEF/ARW-only stems (from synthetic files where
  extension gating is all that's tested).
- **Fixtures:** no multi-MB camera files committed. Prefer a tiny synthetic DNG (rawler can write
  DNG) or a few-hundred-KB CC0 sample if one exists. Run real-camera checks against files outside
  the repo, gated by an env var (e.g. `FASTCULL_RAW_SAMPLES=dir`) as `#[ignore]` tests the builder
  runs locally. raw.pixls.us samples are a good source.
- **`culler` pure:** cache keys by source (a JPEG entry never satisfies a RAW request and vice
  versa), prefetch source follows the mode, the `r` outcome matrix incl. RAW-only flips, the HUD
  pending/landed states, and freshness for slow develops (a stale develop never paints).
- **Manual smoke** (GUI isn't unit-testable): the user's `~/Pictures/techito_dec_2026` and
  `~/Pictures/danse` folders (X-M5 RAF+JPG pairs) plus a folder of RAW-only CR3/NEF/ARW samples:
  toggle `r`, browse fast in RAW mode, zoom in RAW mode, and confirm the badge/filename/histogram
  always tell the truth.
- **Gates:** `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`,
  CI green on Linux + macOS (rawler is new to the macOS build).

## 11. Docs to update with the change

- `CLAUDE.md` design invariant "Display source is always a JPEG (RAW shows its embedded preview;
  no demosaic)". It becomes: the **default** view is the JPEG or the camera's embedded preview, and
  `r` shows a RAW developed in-app by rawler. Add rawler to the dependency notes, including the
  LGPL note.
- Main spec `docs/specs/2026-07-08-fastcull-design.md`: the non-goal "RAW demosaicing / true RAW
  rendering", the "RAW is never the display source" premise, the formats row, and a revision-log
  entry.
- `2026-07-13-raw-embedded-preview-design.md`: a "superseded in part by" note at the top.
- `culler/ui/keysheet.slint` (`?` sheet) and README: `r` = "developed RAW", the supported-formats
  line, and the license notice.
- Release workflow (`release.yml`, `culler/macos/` packaging): ship the third-party license file.

## Run notes

Settled 2026-12-14 for an autopilot run the user triggers after the zoom-navigation work is pushed.

- **Approval:** the user approved this spec ("good") and reviewed the plan ("write it"). The plan is
  `docs/superpowers/plans/2026-12-14-raw-develop-index.md` (2 parts). Part 1 is written and
  reviewed; Part 2 is a reviewed **draft** (`…-part-2-draft.md`) to be re-planned against the
  post-zoom code.
- **Base branch:** the branch the autopilot session starts on, which must already contain the
  **implemented** zoom-navigation work (`2026-12-14-zoom-navigation-design.md`), not only its design
  doc. If zoom's code is missing, that is a blocker: stop and ask. One PR, targeting that branch,
  from `feat/raw-develop`.
- **Checkpoints:** none. Run both parts without stopping (default; the user wants it finished
  hands-off).
- **Services:** none. No databases, containers or servers are involved.
- **Network:** fetching crates (`rawler`, `rayon`) from crates.io is fine. Non-Fuji test samples may
  be re-downloaded (CC0, source approved by the user on 2026-12-14) into a scratch folder
  **outside the repo** with `curl -L`:
  - `https://raw.pixls.us/data/Canon/Canon%20EOS%20R10/IMG_6310.CR3`
  - `https://raw.pixls.us/data/NIKON%20CORPORATION/NIKON%20Z%20fc/Nikon_Z_fc_14bit.NEF`
  - `https://raw.pixls.us/data/SONY/ILCE-6400A/DSC04880.ARW`
- **User photo folders are read-only:** `~/Pictures/techito_dec_2026` and `~/Pictures/danse` (Fuji
  X-M5 RAF+JPG pairs) may be **read** as `FASTCULL_RAW_SAMPLES`. Never write into them and never
  launch the FastCull GUI on them, because opening a folder writes its session file there. To
  launch the GUI, copy a few pairs into a scratch folder first.
- **Not allowed unattended** (leave each as a PR open item): installing tools (`cargo install`,
  `apt`), triggering GitHub workflows (`workflow_dispatch`), and the interactive GUI smoke test.
  Keys can't be injected on this machine; a launch plus screenshot is fine.
- **Pre-flight (2026-12-16, on `master` @ ceee323):** all passed — `cargo test --workspace`,
  `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`,
  `cargo metadata`, crates.io reachable (`cargo search`), CC0 sample URL reachable (`curl -I`),
  both user photo folders readable, `gh auth status`, `git worktree list`. Screenshots: X11
  session on `:0`, `spectacle` available (no `grim`/`scrot`). Nothing refused; no unprobed
  command needs asking: sample downloads, crate fetches and a GUI launch on a scratch copy are
  already allowed above.
