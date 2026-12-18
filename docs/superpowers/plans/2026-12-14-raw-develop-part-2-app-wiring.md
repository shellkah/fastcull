# Developed RAW view — Part 2: App wiring Implementation Plan

**Part 2 of 2** · Index: `/home/fxxx/projects/fastcull/.worktrees/feat-raw-develop/docs/superpowers/plans/2026-12-14-raw-develop-index.md`

> **For agentic workers:** REQUIRED SUB-SKILL: the handover prompt names which skill runs this plan, superpowers:subagent-driven-development or superpowers:executing-plans. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** wire Part 1's develop engine into the `culler` app: caches and requests keyed by source, `r` developing the RAW (RAW-only shots included), develops on their own prioritised lane, a HUD that names the image actually on screen, the camera-image fallback, and the docs, licence notice and release packaging.

**Architecture:** every decode the app asks for is a `Want` keyed by `CacheKey { index, source }`, where `Source` is `Camera` (the JPEG, or a RAW-only shot's embedded preview) or `Developed`. One pure routing function (`ui::request_for`) picks the source per shot, and one pure builder (`ui::wants`) turns the current shot, zoom's preload and the prefetch window into an ordered request list. `Camera` wants go to the unchanged 3-worker JPEG queue. `Developed` wants go to a new single-thread develop lane, whose latest batch replaces the previous one: the current shot runs first, and a develop no batch wants any more gives up at its next checkpoint. The loupe state records which source is painted, so the HUD, the zoom geometry and the paint rules follow the image on screen, not the mode.

**Tech Stack:** Rust 2024, Slint 1.17, `culler_core::develop` (rawler 0.8 behind Part 1's panic boundary and pool), std threads + `Mutex`/`Condvar`.

**Spec:** `/home/fxxx/projects/fastcull/.worktrees/feat-raw-develop/docs/superpowers/specs/2026-12-14-raw-develop-design.md` (Part 2 covers §3.2, §3.4, §4 licence obligations, §5 cache keys / freshness / zoom / threads / memory, §6.1–6.3, §6.10, §6.13–6.14, §9 app-level, §10 `culler` pure tests, §11).

## Global Constraints

- Dependencies: `rawler = "0.8"` (LGPL-2.1, MSRV 1.89), `rayon = "1"`. No system packages, no new bundled libraries, no `#[cfg(target_os)]` in Rust source.
- `culler-core` stays Slint-free and unit-testable. Part 2 changes no `culler-core` code except the stale comments in Task 5.
- Nothing written to disk: no cache files, no sidecar fields (view state only).
- Every rawler call runs inside `std::panic::catch_unwind` and maps to `DecodeError::Decode(msg)`; a bad RAW never panics or hangs the app.
- rawler runs only inside the dedicated rayon pool of `max(available_parallelism − 2, 1)` threads. Never call `develop`, `develop_with_source_dims` or `develop_with_source_dims_while` from a `develop::pool()` worker.
- RAW mode off ⇒ no develop runs; the JPEG path's code and timings are unchanged.
- The fit target stays `TargetSize::Fit(1600, 1000)`.
- Toast copy, exact: `"showing RAW"`, `"showing JPEG"`, `"showing camera preview"`, `"no RAW for this shot"`, `"can't develop this RAW (.<ext>)"` (`<ext>` lower-case). The existing `"RAW preview unsupported (.<ext>)"` stays for a pair whose RAW rawler doesn't read.
- Gates after every task: `cargo test --workspace`, `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`.
- `culler` is a binary crate: run its tests as `cargo test -p culler <filter>`, never with `--lib`.
- **Never run a blanket `cargo test -- --ignored`**: the ignored `make_synthetic_dng` test rewrites the committed DNG fixtures. Name ignored tests explicitly if a step runs one.
- Real-camera tests are `#[ignore]` and read `FASTCULL_RAW_SAMPLES=<dir>`; no camera file larger than 1 MB is committed.
- Not allowed unattended: `cargo install`, `apt`, triggering `workflow_dispatch`, the interactive GUI smoke test. A GUI launch on a **scratch copy** of sample files plus a `spectacle` screenshot is allowed. Never launch the GUI on `~/Pictures/techito_dec_2026` or `~/Pictures/danse` (opening a folder writes its session file there); those folders are read-only.
- Licence check: `cargo metadata --format-version 1` only (no cargo-deny/cargo-about).

## Review Focus

1. `r` while zoomed (typically at 100%, comparing JPEG and RAW): the other source stays up at the same % and spot with a dim `RAW…` badge, never a blank loupe or a whole-photo flash, then the developed frame lands in place. Task 3: `zoomed_r_keeps_the_other_source_up`, `layout_follows_the_painted_source`, `should_paint_matrix`.
2. Holding an arrow key or jumping through the filmstrip in RAW mode: the lane never runs a develop nobody wants, never runs one twice, and a wanted develop that gave up mid-way is not lost. Task 2: the `DevelopQueue` tests.
3. A RAW that won't develop (corrupt, a renamed JPEG, an unsupported layout such as a LinearRaw DNG, an ORF/SRW without a camera preview): it shows the camera image or the placeholder, toasts once, keeps a dim badge, and is never retried in a loop. Task 4: `develop_error_returns_camera_image_flagged_fallback`, `fallback_toast_once_per_shot`. Task 2: `a_failed_develop_is_not_requeued`.
4. RAW mode off: no develop is requested, and a develop already running gives up. Task 1: `raw_mode_off_never_requests_developed`, `jpeg_mode_requests_are_unchanged`. Task 2: `raw_mode_off_abandons_the_running_develop`.
5. Opening another folder from the landing screen while a 1–2 s full develop runs: the old folder's lane stops, and nothing of it paints or keeps the CPU busy. Task 2: `closing_stops_the_lane`, plus `Drop for Pipeline`.

## Decisions (calls made in this plan, with the reason)

- **One develop lane, one thread.** Develops leave the 3-worker JPEG queue. A single lane runs one develop at a time with the whole develop pool, in the batch's order, so the current shot's develop goes ahead of neighbour prefetches (spec §6.14). The app never contends for Part 1's `FULL_DEVELOP` lock, so no decode worker sits blocked on it (index note on `develop_with_source_dims_while`), and the JPEG queue is untouched (spec §5 Threads). Cost: a wanted neighbour develop already running finishes first, adding at most one Fit develop (≈0.25 s on the X-M5) to landing on an unprefetched shot. That stays within spec §9's 0.5 s target or its ~1 s fallback. Not preempting it keeps the queue simple.
- **Latest batch wins, by key, not by generation.** Each `request_current` replaces the lane's pending batch. A running develop gives up only when the new batch no longer lists it, so a navigation by one shot doesn't throw away the develop of what just became the `+1` neighbour. Every lane develop, Fit included, goes through `develop_with_source_dims_while`.
- **No camera interim on landing in RAW mode.** Spec §6.2: the previous image stays until the develop arrives, and spec §5 names "flash the JPEG before the RAW" as the bug to avoid. A `Camera` delivery therefore never paints while `Developed` is wanted. The draft's "first paint of either source" rule existed to get the fallback image up; Task 4 does that by recording the failure and re-routing the shot to `Camera`, so a wrong-source image never paints under a pending badge.
- **Zoom geometry follows the painted image, not a dims probe.** The zoom work's rough edge (`r` while zoomed shows the whole photo, because the RAW's size is unknown until its decode lands) is real: `relayout` looks up dims by the wanted file and finds none. Laying out with the *painted* source's dims (Task 3, `layout_source`) keeps the other source zoomed in place until the developed image paints, and that image always arrives with its dims. A header-only probe would add `culler-core` API for no remaining case. The second rough edge (the index-keyed fit LRU serving the JPEG's fit under `r`) is fixed by `CacheKey` in Task 1.
- **RAW-only badge:** the amber `RAW ONLY` badge stays as it is. In RAW mode a second badge sits beside it: accent `RAW` once developed, dim `RAW…` while pending (spec §6.1: "the amber RAW ONLY badge stays. The badge also shows the accent RAW state when developed"). A pair keeps its single badge: dim `RAW`, accent `RAW` or dim `RAW…`.
- **`r` on a shot whose develop already failed** still flips the sticky mode, which is global. Its toast says `can't develop this RAW (.<ext>)` instead of `showing RAW`, because "showing RAW" would be false.
- **ORF/SRW (no rawler camera preview, Part 1 M-c):** a RAW-only ORF/SRW shows the placeholder while RAW mode is off (no develop may run then), and `r` develops it. Pinned in `request_for_matrix`.
- **A develop failure is remembered for the session, by shot index.** The shot routes to `Camera` from then on, so a broken file is never developed again on every navigation.
- **Licence notice scope:** `THIRD_PARTY_LICENSES.md` covers rawler (its full LGPL-2.1 text and source pointer) and every crate rawler and rayon bring in, with their licence texts, generated by a committed script from `cargo metadata`. Notices for the rest of the dependency graph (Slint and others, shipped before this feature) are a PR open item: doing them properly needs cargo-about, which can't be installed unattended.
- **Toggling `r` at full resolution re-develops the full frame (≈1.5 s on X-Trans) each time.** The two full-res slots hold the current and preloaded shots, and spec §6.13 adds no slot. The other source's fit stays in the LRU, so the toggle shows it immediately, soft until the full frame lands. Listed as a PR open item.

## File Structure

- `culler/src/pipeline.rs`: `Source`, `CacheKey`, `Want`, `DimsMap`, the source-keyed `LruCache` and `FullCache`, the paint rules (`should_paint`, `Up`, `zoomed_paint`, `minimap_paint`, `layout_source`), the JPEG worker queue, and the new develop lane (`DevelopQueue`, lane thread, `run_develop`, the panic hook).
- `culler/src/ui.rs`: routing (`request_for`, `wants`, `on_raw_key`), the HUD (`hud_text`), and `DevelopFailures` (failure memory and its toast copy).
- `culler/src/main.rs`: `LoupeShown`, the delivery hop, `request_current`, `relayout`/`zoom_frame`, `refresh_view`, the `r` handler, and the callback wiring.
- `culler/ui/app.slint`, `culler/ui/hud.slint`: the `hud-raw-pending` property, the badges, and the `develop-failed` callback.
- `culler/ui/keysheet.slint`, `README.md`, `CLAUDE.md`, `docs/…`: docs (Task 5).
- `scripts/third-party-licenses.py` (new), `THIRD_PARTY_LICENSES.md` (new, generated), `.github/workflows/release.yml`, `culler/macos/bundle-app.sh`, `culler/macos/make-dmg.sh`: licence notice and packaging (Task 5).

Test fixtures used from `culler` tests: `culler-core/tests/fixtures/synthetic_bayer.dng` (camera preview: oriented 74×112; develop: oriented 148×224) and `culler-core/tests/fixtures/orientation_6.jpg` (oriented 80×120). Reach them with `Path::new(env!("CARGO_MANIFEST_DIR")).join("../culler-core/tests/fixtures/<name>")`.

---

### Task 1: Key caches and requests by source; route `r` by mode

**Files:**
- Modify: `culler/src/pipeline.rs` (types; `LruCache` (`:142-220`); `FullCache` (`:426-467`); `Delivery`, `Shown`, `should_paint`, `full_keep`, `cache_full` (`:519-573`); `DecodeRequest`, `DecodeResult`, `Pipeline` (`:302-424`); tests)
- Modify: `culler/src/ui.rs` (replace `Showing`/`showing`/`decode_path`/`current_dims` (`:13-48`, `:195-205`); `on_raw_key` (`:50-95`); `hud_text` internals (`:357-423`); tests)
- Modify: `culler/src/main.rs` (`DimsMap`/`PREFETCH_N` (`:40-46`); `LoupeShown` (`:58-76`); `zoom_frame` (`:93-105`); the hop (`:385-486`); `relayout` (`:492-503`); `request_current` (`:507-675`); `refresh_view` (`:678-715`); `zoom_apply` (`:772-794`); the `r` arm (`:951-966`))

**Interfaces:**
- Consumes: `culler_core::develop::{develop_with_source_dims, develop_with_source_dims_while}`, `culler_core::decode::decode_with_source_dims`, `culler_core::raw::preview_supported` (index Cross-Part Interfaces).
- Produces (pipeline.rs):
  - `#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)] pub enum Source { Camera, Developed }` with `pub fn other(self) -> Source`.
  - `#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)] pub struct CacheKey { pub index: usize, pub source: Source }`.
  - `#[derive(Clone, Debug, PartialEq)] pub struct Want { pub key: CacheKey, pub path: PathBuf, pub target: TargetSize, pub thumb_first: bool }`: one decode, in priority order. `path` is the file to decode (`Developed`: the RAW).
  - `pub type DimsMap = HashMap<CacheKey, (u32, u32)>` (moved from main.rs); `pub const PREFETCH_N: usize = 4` (moved); `pub const FIT_BOX: (u32, u32) = (1600, 1000)`.
  - `LruCache`: `get(&mut self, CacheKey)`, `put(&mut self, CacheKey, Arc<DecodedImage>)`, `contains(&self, CacheKey)`, and new `peek(&self, CacheKey) -> Option<Arc<DecodedImage>>`, which does not refresh recency.
  - `FullCache`: `get(&self, CacheKey)`, `put(&mut self, CacheKey, Arc<DecodedImage>)`, `retain_only(&mut self, keep: &[CacheKey])`.
  - `pub struct Delivery { pub index: usize, pub source: Source, pub full: bool, pub fresh: bool, pub real: bool }` and `pub struct Shown { pub index: usize, pub source: Source, pub zoomed: bool, pub showing_full: bool }`, no lifetimes (`path` replaced by `source`).
  - `full_keep(cur: CacheKey, preload: Option<CacheKey>, zoomed: bool) -> Vec<CacheKey>`; `cache_full(d: &Delivery, keep: &[CacheKey]) -> bool`.
  - `pub struct DecodeRequest { pub req: Request, pub want: Want }`; `pub struct DecodeResult { pub req: Request, pub source: Source, pub target: TargetSize, pub image: Arc<DecodedImage>, pub source_dims: Option<(u32, u32)> }` (`path` removed: nothing reads it once dims and paint rules use the key).
  - `Pipeline::enqueue(&self, want: Want)`.
  - private `fn takes_exif_thumbnail(w: &Want) -> bool` = `w.thumb_first && w.key.source == Source::Camera`.
- Produces (ui.rs):
  - `pub fn request_for(shot: &Shot, show_raw: bool, develop_failed: bool) -> (&Path, Source)`.
  - `pub struct WantCtx<'a> { pub show_raw: bool, pub zoomed: bool, pub preload: Option<usize>, pub failed: &'a dyn Fn(usize) -> bool, pub fit_cached: &'a dyn Fn(CacheKey) -> bool, pub full_cached: &'a dyn Fn(CacheKey) -> bool }`.
  - `pub fn wants(session: &Session, ctx: &WantCtx) -> Vec<Want>`.
  - `pub fn on_raw_key(shot: &Shot, show_raw_before: bool, develop_failed: bool) -> RawKeyOutcome`.
  - `pub fn raw_ext(shot: &Shot) -> String`: the RAW's extension, lower-case, `"raw"` when there is none.
- Produces (main.rs): `LoupeShown { index, source: Source, zoomed, painted: bool, showing_full, full_keep: Vec<CacheKey> }` (`path` → `source`).

- [ ] **Step 1: Write the failing tests**

In `pipeline.rs` `cache_tests`, translate the three existing LRU tests to keys (`k(i, C)`), then add:

```rust
// Shared by every test module in pipeline.rs and ui.rs: a `#[cfg(test)] pub(crate) mod test_keys` in pipeline.rs.
pub(crate) const C: Source = Source::Camera;
pub(crate) const D: Source = Source::Developed;
pub(crate) fn k(index: usize, source: Source) -> CacheKey { CacheKey { index, source } }

#[test]
fn camera_entry_never_serves_developed() {
    let mut c = LruCache::new(1000);
    c.put(k(3, C), img(100));
    assert!(c.get(k(3, D)).is_none() && !c.contains(k(3, D)) && c.peek(k(3, D)).is_none());
    assert!(c.get(k(3, C)).is_some());
}

#[test]
fn developed_entry_never_serves_camera() { /* the mirror of the test above */ }

#[test]
fn byte_accounting_unchanged_with_keys() {
    let mut c = LruCache::new(300);
    c.put(k(1, C), img(100));
    c.put(k(1, D), img(100));
    assert_eq!((c.len(), c.used_bytes()), (2, 200)); // two sources, two entries
    c.put(k(1, C), img(50)); // same key: replaced, not duplicated
    assert_eq!(c.used_bytes(), 150);
    c.put(k(2, D), img(100));
    c.put(k(3, D), img(100)); // 350 > 300: the LRU entry, (1, D), goes
    assert!(!c.contains(k(1, D)) && c.contains(k(1, C)));
    assert_eq!(c.used_bytes(), 250);
}

#[test]
fn peek_does_not_refresh_recency() {
    let mut c = LruCache::new(200);
    c.put(k(1, C), img(100));
    c.put(k(2, C), img(100));
    assert!(c.peek(k(1, C)).is_some());
    c.put(k(3, C), img(100)); // (1, C) is still the LRU entry
    assert!(!c.contains(k(1, C)) && c.contains(k(2, C)));
}
```

In `full_cache_tests`, change the `d`/`not_real`/`now` helpers to take a `Source` where they took a path (`"5.jpg"` → `C`, `"5.raf"` → `D`), and translate every existing test the same way. `full_cache_misses_on_other_path` becomes `full_cache_misses_on_other_source`: put `k(3, C)`; then `get(k(3, C))` is `Some`, while `get(k(3, D))` and `get(k(4, C))` are `None`. `retain_only_drops_others` also asserts that `retain_only(&[k(2, D)])` drops `(2, C)`. `full_keep_is_current_plus_preload_only_while_zoomed` uses keys (`full_keep(k(5, D), Some(k(6, D)), true) == vec![k(5, D), k(6, D)]` …).

New `worker_tests` module in `pipeline.rs`:

```rust
fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../culler-core/tests/fixtures").join(name)
}

#[test]
fn one_path_two_sources_two_dims() {
    // A RAW-only DNG: its camera preview and its develop share one path, not one size.
    let (tx, rx) = std::sync::mpsc::channel();
    let p = Pipeline::spawn(2, move |r: DecodeResult| { let _ = tx.send(r); });
    let dng = fixture("synthetic_bayer.dng");
    for source in [C, D] {
        p.enqueue(Want { key: k(0, source), path: dng.clone(), target: TargetSize::Fit(1600, 1000), thumb_first: false });
    }
    let mut dims = HashMap::new();
    for _ in 0..2 {
        let r = rx.recv_timeout(Duration::from_secs(60)).expect("a result");
        dims.insert(r.source, r.source_dims);
    }
    assert_eq!(dims[&C], Some((74, 112)));  // oriented camera preview
    assert_eq!(dims[&D], Some((148, 224))); // oriented develop crop
}

#[test]
fn exif_thumbnail_fast_path_is_camera_only() {
    let w = |source, thumb_first| Want { key: k(1, source), path: "/s/1.RAF".into(), target: TargetSize::Fit(1600, 1000), thumb_first };
    assert!(takes_exif_thumbnail(&w(C, true)));
    assert!(!takes_exif_thumbnail(&w(C, false)));
    // A RAF's EXIF thumbnail is a camera render: cached under the Developed key it
    // would paint as "developed" under an accent badge.
    assert!(!takes_exif_thumbnail(&w(D, true)));
}
```

In `ui.rs`, delete `showing_resolves_every_case`, `decode_path_matches_showing` and `current_dims_follow_the_displayed_path`. `on_raw_key_covers_four_cases` becomes `on_raw_key_matrix`. Add the routing tests:

```rust
// pair / raf / orf / jpg / odd are shared by both matrices: build them in one helper.
#[test]
fn request_for_matrix() {
    let pair = shot(Some("/s/S.JPG"), Some("/s/S.RAF"));
    let raf = shot(None, Some("/s/S.RAF"));
    let orf = shot(None, Some("/s/S.ORF")); // no rawler camera preview: placeholder until r
    let jpg = shot(Some("/s/S.JPG"), None);
    let odd = shot(Some("/s/S.JPG"), Some("/s/S.XYZ")); // a RAW rawler doesn't read
    let cases = [
        // (shot, show_raw, develop_failed) -> (path, source)
        (&pair, false, false, "/s/S.JPG", C), (&pair, true, false, "/s/S.RAF", D), (&pair, true, true, "/s/S.JPG", C),
        (&raf, false, false, "/s/S.RAF", C), (&raf, true, false, "/s/S.RAF", D), (&raf, true, true, "/s/S.RAF", C),
        (&orf, false, false, "/s/S.ORF", C), (&orf, true, false, "/s/S.ORF", D),
        (&jpg, false, false, "/s/S.JPG", C), (&jpg, true, false, "/s/S.JPG", C),
        (&odd, true, false, "/s/S.JPG", C),
    ];
    for (s, raw, failed, path, source) in cases {
        assert_eq!(request_for(s, raw, failed), (Path::new(path), source), "{s:?} raw={raw} failed={failed}");
    }
}

#[test]
fn on_raw_key_matrix() {
    let nef = shot(Some("/s/S.JPG"), Some("/s/S.NEF"));
    // (shot, show_raw_before, develop_failed) -> (flip, toast)
    let cases = [
        (&pair, false, false, true, "showing RAW"), (&pair, true, false, true, "showing JPEG"),
        (&raf, false, false, true, "showing RAW"), (&raf, true, false, true, "showing camera preview"),
        (&jpg, false, false, false, "no RAW for this shot"), (&jpg, true, false, false, "no RAW for this shot"),
        (&odd, false, false, false, "RAW preview unsupported (.xyz)"),
        (&nef, false, true, true, "can't develop this RAW (.nef)"), (&raf, false, true, true, "can't develop this RAW (.raf)"),
        (&nef, true, true, true, "showing JPEG"), (&raf, true, true, true, "showing camera preview"),
    ];
    // assert flip and toast for each row
}
```

`wants` tests (a `want(index, source, path, target, thumb_first)` helper builds the expected `Want`s; `F` = `TargetSize::Fit(1600, 1000)`):

- `jpeg_mode_requests_are_unchanged`: 4 JPG+RAF pairs (so RAWs exist but must not matter), `current = 1`, `show_raw = false`.
  - Unzoomed, nothing cached → `[(1,C) JPG1 F false, (2,C) JPG2 F true, (0,C) JPG0 F true, (3,C) JPG3 F true]`.
  - Unzoomed with `(1,C)` and `(2,C)` cached → `[(1,C) JPG1 F false, (0,C) F true, (3,C) F true]`. The current shot is re-requested even when cached, as today: its LRU entry may be a 160 px EXIF thumbnail.
  - Zoomed, `preload = Some(2)`, nothing cached → `[(1,C) F false, (1,C) Full false, (2,C) Full false, (2,C) F true, (0,C) F true, (3,C) F true]`.
- `prefetch_uses_request_for`: session `[pair0, jpg1, raf2, pair3, pair4]`, `current = 0`, `show_raw = true`, unzoomed.
  - Nothing cached → `[(0,D) RAF0 F false, (1,C) JPG1 F true, (2,D) RAF2 F true, (3,D) RAF3 F true, (4,D) RAF4 F true]`.
  - With only `(3,C)` cached, `(3,D)` is still wanted: a camera fit never satisfies a develop.
  - With `(3,D)` cached, index 3 is absent.
- `developed_current_is_requested_only_when_missing`: `show_raw = true` and `(0,D)` cached → no `Want` for index 0. There is no thumbnail interim for a develop, and re-developing costs ≈0.25 s of lane time.
- `zoomed_raw_mode_develops_current_and_preload_at_full`: session `[pair0, pair1, jpg2]`, `current = 0`, zoomed, `preload = Some(1)`, nothing cached → `[(0,D) F false, (0,D) Full false, (1,D) Full false, (1,D) F true, (2,C) F true]`. This is zoom's preload developing the RAW (spec §5).
- `raw_mode_off_never_requests_developed`: session `[pair, raf-only, jpg, orf-only, nef pair]`. For every `current` in 0..5, `zoomed` in {false, true} and `preload` in {None, Some((current+1) % 5)}, nothing cached, `show_raw = false` → no `Want` has `Source::Developed`.

Update `hud_text_reports_raw_state_and_shown_filename`: a RAF-only shot with `show_raw = false` now reports `showing_raw == false` (camera preview), filename `DSCF1.RAF`. Add the RAF-only `show_raw = true` row: `showing_raw == true`.

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test -p culler` (cargo takes a single test-name filter, so run the whole crate).
Expected: compile errors (`Source`, `CacheKey`, `Want`, `peek`, `request_for`, `wants` undefined).

- [ ] **Step 3: Implement the keyed types and caches in `pipeline.rs`**

`LruCache` and `FullCache` swap `usize` / `(usize, PathBuf)` for `CacheKey`, with the same eviction and byte accounting. Rewrite their doc comments (`FullCache` is "keyed by (index, source)": a RAF's camera preview and its develop share one path). `Delivery`/`Shown`/`should_paint` swap `path` for `source` with the same rules (`shown` = index and source match). `full_keep` and `cache_full` take keys.

- [ ] **Step 4: Implement routing in `ui.rs`**

- `request_for`: `Developed` (the RAW path) when `show_raw && !develop_failed` and the shot's RAW extension passes `preview_supported`. Otherwise `Camera` with `shot.display_path()` (the JPEG, else the RAW's preview).
- `wants`: emits, in this order:
  1. Unzoomed: the current shot at `Fit(FIT_BOX)`, `thumb_first: false`. `Camera` is always emitted; `Developed` only when `!fit_cached`.
  2. Zoomed: current `Fit` if `!fit_cached`, then current `Full` if `!full_cached`, then the preload's `Full` if `!full_cached` (the preload key from `request_for`).
  3. For each `idx` of `prefetch_set(current, PREFETCH_N, len)` other than `current`, whose key isn't `fit_cached`: `Fit(FIT_BOX)`, `thumb_first: true`.

  `failed(idx)` feeds `request_for` for every shot.
- `on_raw_key` follows the matrix. `raw_ext` replaces the inline extension code, and `on_raw_key`'s unsupported toast uses it.
- `hud_text` keeps its signature for now and reads its source from `request_for(shot, show_raw, false)`: `filename` is that path's file name, `showing_raw` is `source == Developed`.
- Delete `Showing`, `showing`, `decode_path`, `current_dims` and `raw_previewable`'s RAF-only doc; keep a private supported-RAW helper if it reads better.

- [ ] **Step 5: Wire `main.rs`**

- `LoupeShown.path` → `source`, initial value `Source::Camera`, with `index: usize::MAX` as today.
- `DimsMap` and `PREFETCH_N` come from `pipeline`.
- The hop builds `key = CacheKey { index: res.req.index, source: res.source }`. It inserts dims, `FullCache` and LRU entries by key; `for_shown` is `key == (sh.index, sh.source)`.
- `zoom_frame(app, shown: &Mutex<LoupeShown>, dims: &Mutex<DimsMap>)` and `relayout` look dims up by `CacheKey { index: sh.index, source: sh.source }`. Copy the key out of the `shown` guard before locking `dims`. `zoom_apply` and `relayout` capture `shown` instead of `session`/`show_raw`.
- `request_current`:
  - Gets `(path, source)` from `request_for(&s.shots[cur], show_raw.get(), failed(cur))` and sets `cur_key`.
  - `same` = same index and same source.
  - The preload key comes from `request_for` on the preload shot.
  - `full_keep` and the `FullCache`/LRU lookups use keys.
  - All three enqueue blocks become `for w in ui::wants(&s, &ctx) { pipeline.enqueue(w) }`.
  - `let failed = |_: usize| false;` is a placeholder; Task 4 reads the real failures there.
  - The zoomed target comes from `z.target(FIT_BOX.0, FIT_BOX.1)` as before.
- `refresh_view`'s `thumb_for(i)` takes `get` of the shot's wanted key, else `peek` of the other source, else grey. This keeps a tile from going grey while its develop is pending.
- The `r` arm passes `false` as `develop_failed` (Task 4 wires it).

- [ ] **Step 6: Dispatch by source in the worker**

The EXIF-thumbnail fast path runs only when `takes_exif_thumbnail(&job.want)`. Then:
- `Camera`: `decode_with_source_dims` as today.
- `Developed` + `Full`: `develop_with_source_dims_while(path, Full, &|| !Scheduler::is_stale(&job.req, generation.load(SeqCst)))`. Every Full develop must go through `_while`.
- `Developed` + `Fit`: `develop_with_source_dims(path, target)`.

`Ok(None)` (abandoned) delivers nothing. Errors keep today's handling: a placeholder only when `!thumb_first`, plus `eprintln!`. Developed jobs move to their own lane in Task 2; this arm is interim.

- [ ] **Step 7: Run the tests and the gates**

Run: `cargo test -p culler`, then `cargo test --workspace`, `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`.
Expected: all pass, no warnings.

- [ ] **Step 8: Commit**

```bash
git add culler/src/pipeline.rs culler/src/ui.rs culler/src/main.rs
git commit -m "feat(ui): key decode caches by source; r develops the RAW, RAW-only shots included"
```

---

### Task 2: The develop lane

**Files:**
- Modify: `culler/src/pipeline.rs` (new `DevelopQueue`, lane thread, `Pipeline::submit_develops`, `impl Drop for Pipeline`, `run_develop`, `DevelopOutcome`, panic hook; remove the worker's `Developed` arm; tests)
- Modify: `culler/src/main.rs` (`request_current` splits wants by source; `main()` installs the panic hook)

**Interfaces:**
- Consumes: Task 1 `Want`, `CacheKey`, `Source`, `DecodeResult`, `Request`; `culler_core::develop::develop_with_source_dims_while`; the `develop-{i}` thread names of `culler_core::develop::pool()` (index Cross-Part Interfaces), which the panic hook matches.
- Produces (pipeline.rs):
  - `pub type JobId = (CacheKey, bool)` (the bool is "target is Full"); `pub fn job_id(w: &Want) -> JobId`.
  - `#[derive(Default)] pub struct DevelopQueue` (pure) with:
    - `replace(&mut self, batch: Vec<Want>, generation: u64)`;
    - `next(&mut self) -> Option<(Request, Want)>`;
    - `still_wanted(&self, id: JobId) -> bool`;
    - `finish(&mut self, abandoned: bool)`;
    - `close(&mut self)` and `is_closed(&self) -> bool`.
  - `pub enum DevelopOutcome { Done(Option<DecodeResult>), Abandoned }`.
  - `pub fn run_develop(req: Request, w: &Want, still_wanted: &(dyn Fn() -> bool + Sync)) -> DevelopOutcome`.
  - `Pipeline::submit_develops(&self, batch: Vec<Want>)`: `Developed` wants in priority order. It replaces the lane's pending batch, stamped with the current generation.
  - `pub fn quiet_develop_panics()`; `fn is_develop_pool_thread(name: Option<&str>) -> bool`.
  - `Pipeline::enqueue` takes `Camera` wants only (`debug_assert_eq!(want.key.source, Source::Camera)`).

`DevelopQueue` rules. The tests pin them:
- `replace`:
  - stores the batch's ids, in order, as `wanted`;
  - stores `generation`;
  - sets `pending` to the batch minus the job equal to the running one, each stamped `Request { index, generation }`.
- `next`: returns `None` when closed, else pops the front, remembers it as running, and returns it.
- `still_wanted(id)`: `!closed && wanted.contains(&id)`.
- `finish(abandoned)`: clears running. When `abandoned`, not closed, the job is still in `wanted` and not already pending, it re-inserts the job at its batch place: before the first pending job that comes later in `wanted`, else at the back, stamped with the stored generation. A finished develop (delivered or failed) is never requeued.
- `close`: closed for good; clears `pending` and `wanted`.

The lane thread is the hard part to get right: no lock may be held while a develop runs or while `on_ready` runs.

```rust
// One thread, named "develop-lane", spawned by `Pipeline::spawn` next to the JPEG workers.
loop {
    let (req, want) = {
        let mut q = lane.queue.lock().unwrap();
        loop {
            if q.is_closed() { return; }
            if let Some(job) = q.next() { break job; }
            q = lane.ready.wait(q).unwrap();
        }
    };
    let id = job_id(&want);
    let outcome = run_develop(req, &want, &|| lane.queue.lock().unwrap().still_wanted(id));
    lane.queue.lock().unwrap().finish(matches!(outcome, DevelopOutcome::Abandoned));
    if let DevelopOutcome::Done(Some(result)) = outcome { on_ready(result); }
}
```

`submit_develops`: lock, `replace` with `self.generation.load(SeqCst)`, `notify_one`. `Drop for Pipeline`: lock, `close`, `notify_all`. The in-flight develop then sees `still_wanted == false` and gives up at its next checkpoint. The FIFO workers already exit when the channel closes. `CullingUi` owns `_pipeline` and every app closure holds only weak `AppWindow` handles, so opening another folder drops the old `Pipeline`. Keep it that way: never capture a strong `AppWindow` or an `Arc<Pipeline>` in the `on_ready` hop.

`run_develop`: calls `develop_with_source_dims_while(&w.path, w.target, still_wanted)`.
- `Ok(Some((img, dims)))` → `Done(Some(DecodeResult { source: Developed, source_dims: Some(dims), .. }))`.
- `Ok(None)` → `Abandoned`.
- `Err(e)` → `eprintln!`, then `Done(Some(placeholder result, source_dims: None))` when `!w.thumb_first`, else `Done(None)`. Task 4 replaces this arm with the camera fallback.

`quiet_develop_panics`: installs a panic hook that stays silent on threads named `develop-<digits>` (the pool's workers) and calls the previous hook everywhere else. Caught rawler panics already reach the user as `DecodeError::Decode("RAW decode panicked: …")`. A half-length ARW otherwise prints thousands of `panicked at` lines (Part 1 deferred minor T3 M6). `is_develop_pool_thread` is true only for `develop-` followed by one or more ASCII digits, so it is false for `develop-lane`: a real bug there must still print.

- [ ] **Step 1: Write the failing tests**

`w(index, full, thumb_first)` builds a `Developed` `Want` for `/s/<index>.RAF`, `Fit(1600, 1000)` or `Full`.

```rust
#[test]
fn develop_queue_runs_the_batch_in_priority_order() {
    let mut q = DevelopQueue::default();
    q.replace(vec![w(5, false, false), w(5, true, false), w(6, true, false), w(6, false, true), w(4, false, true)], 7);
    for (index, full) in [(5, false), (5, true), (6, true), (6, false), (4, false)] {
        let (r, j) = q.next().unwrap();
        assert_eq!((r.index, r.generation, job_id(&j)), (index, 7, (k(index, D), full)));
        q.finish(false);
    }
    assert!(q.next().is_none());
}

#[test]
fn replace_drops_what_the_new_batch_no_longer_wants() {
    let mut q = DevelopQueue::default();
    q.replace(vec![w(1, false, true), w(2, false, true)], 1);
    let (_, a) = q.next().unwrap();
    q.replace(vec![w(3, false, true)], 2); // a jump: 1 and 2 left the window
    assert!(!q.still_wanted(job_id(&a))); // the running develop gives up at its next checkpoint
    q.finish(true);                       // abandoned and unwanted: not requeued
    let (r, j) = q.next().unwrap();
    assert_eq!((r.generation, j.key.index), (2, 3));
    assert!(q.next().is_none());          // 2 was dropped
}
```

- `the_running_job_is_not_queued_twice`: `replace([w1, w2], 1)`; `next` gives w1; `replace([w1, w3], 2)` → `still_wanted(w1)` is true. `finish(false)`; `next` gives w3; then `next` is `None`.
- `an_abandoned_job_wanted_again_keeps_its_batch_place`: `replace([a], 1)`; `next` gives a; `replace([], 2)`; `replace([c, a, d], 3)`; `finish(true)` → `next` order is c, a, d, all stamped generation 3. This is `r` off and on, or a jump away and back, while a gave up.
- `a_failed_develop_is_not_requeued`: `replace([a], 1)`; `next`; `finish(false)` while a is still wanted → `next` is `None`.
- `fit_and_full_of_one_shot_are_separate_jobs`: `replace([w(5,false,false), w(5,true,false)], 1)`; `next` gives Fit; `replace([w(5,true,false)], 2)` → Fit is no longer wanted, Full is; `finish(true)`; `next` gives Full.
- `raw_mode_off_abandons_the_running_develop`: `replace([a], 1)`; `next`; `replace(vec![], 2)` (JPEG mode's batch is always empty) → `!still_wanted(a)`; `finish(true)`; `next` is `None`.
- `closing_stops_the_lane`: `replace([a, b], 1)`; `next`; `close()` → `!still_wanted(a)`, `next` is `None`; a later `replace([c], 2)` still gives `next` `None`; `finish(true)` requeues nothing.
- `develop_pool_threads_are_recognised`: true for `Some("develop-0")` and `Some("develop-13")`; false for `Some("develop-lane")`, `Some("develop-")`, `Some("develop-1a")`, `Some("main")` and `None`.
- `run_develop_gives_up_when_unwanted`: on the DNG fixture's `Fit` want, `run_develop(req, &want, &|| false)` is `DevelopOutcome::Abandoned`.
- `lane_develops_fit_then_full_in_order`: `Pipeline::spawn(1, …)` with a channel; `submit_develops(vec![dng Fit (0,D), dng Full (0,D)])`. Two results arrive, Fit then Full, both `source == Developed`, `source_dims == Some((148, 224))`, and the Full image is 148×224.
- Update Task 1's `one_path_two_sources_two_dims` to send the `Developed` want through `submit_develops`.

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test -p culler`
Expected: compile errors (`DevelopQueue`, `job_id`, `run_develop`, `submit_develops`, `is_develop_pool_thread` undefined).

- [ ] **Step 3: Implement `DevelopQueue`, `run_develop`, the lane thread, `submit_develops`, `Drop`, the panic hook; remove the worker's `Developed` arm**

- [ ] **Step 4: Route by source in `request_current`; install the hook**

`let (develops, camera): (Vec<_>, Vec<_>) = ui::wants(&s, &ctx).into_iter().partition(|w| w.key.source == Source::Developed);` Enqueue each `camera` want in order, then `pipeline.submit_develops(develops)` on every call: JPEG mode sends an empty batch, which is what abandons a running develop. `main()` calls `pipeline::quiet_develop_panics()` first.

- [ ] **Step 5: Run the tests and the gates**

Run: `cargo test -p culler`, then the three gates.
Expected: all pass.

- [ ] **Step 6: Commit**

```bash
git add culler/src/pipeline.rs culler/src/main.rs
git commit -m "feat(ui): develop RAWs on their own lane, current shot first"
```

---

### Task 3: A truthful HUD and paint rules across a source switch

**Files:**
- Modify: `culler/src/pipeline.rs` (`Shown`, `should_paint`, `zoomed_paint`, `minimap_paint`; new `Up`, `up`, `layout_source`; tests)
- Modify: `culler/src/ui.rs` (`hud_text`, `HudText`; tests)
- Modify: `culler/src/main.rs` (`LoupeShown.painted`, `request_current`, the hop, `relayout`/`zoom_frame`, `refresh_view`)
- Modify: `culler/ui/app.slint` (`hud-raw-pending`), `culler/ui/hud.slint` (`HudTopLeft` badges)

**Interfaces:**
- Consumes: Task 1 `Source`, `CacheKey`, `Delivery`, `request_for`.
- Produces:
  - `Shown { index, source, zoomed, painted: Option<Source>, showing_full }`; `LoupeShown.painted: Option<Source>`. Both mean the source of the image on screen when it is this shot's, and `None` when the screen shows another shot or nothing.
  - `should_paint(d: &Delivery, now: &Shown) -> bool`:
    - `wanted` = `d.index == now.index && d.source == now.source`;
    - `full_up` = `now.painted == Some(now.source) && now.showing_full`;
    - Full delivery: `d.real && now.zoomed && wanted && !full_up`;
    - fresh Fit: `wanted && !(now.zoomed && full_up)`;
    - stale Fit: `d.real && wanted && !full_up`.
  - `#[derive(Clone, Copy, PartialEq, Eq, Debug)] pub enum Up { Nothing, OtherSource, Fit, Full }` and `pub fn up(same_shot: bool, painted: Option<Source>, showing_full: bool, wanted: Source) -> Up`. Not the same shot, or nothing painted → `Nothing`. Painted ≠ wanted → `OtherSource`. Otherwise `Full` if `showing_full`, else `Fit`.
  - `zoomed_paint(i: Interim, up: Up) -> ZoomedPaint`, rules in order:
    - `Up::Full` → `Keep`;
    - `Interim::Full` → `Full`;
    - `Interim::Fit` → `Fit`;
    - `Interim::Clear` → `Clear` for `Up::Nothing`, else `Keep`.
  - `minimap_paint(fit_cached: bool, up: Up) -> MiniMapPaint`: `Fit` if cached; else `Clear` for `Up::Nothing`, else `Keep`.
  - `pub fn layout_source(wanted: Source, painted: Option<Source>) -> Source` = `painted.unwrap_or(wanted)`: which source's dims lay out the zoom.
  - `ui::hud_text(session: &Session, filter: Filter, wanted: Source, painted: Option<Source>) -> HudText`, with new field `HudText.raw_pending: bool`. The HUD's source is `layout_source(wanted, painted)`:
    - `filename` is its file;
    - `showing_raw` = `painted == Some(Developed)`;
    - `raw_pending` = `wanted == Developed && painted != Some(Developed)`;
    - `has_raw` and `raw_only` are unchanged.
  - Slint: `AppWindow`'s `in property <bool> hud-raw-pending`, `HudTopLeft`'s `in property <bool> raw-pending`.

- [ ] **Step 1: Write the failing tests**

```rust
// pipeline.rs full_cache_tests. New helpers, index 5 throughout: at5(source, painted, zoomed, showing_full) -> Shown;
// del5(source, full, fresh) -> Delivery with real: true. The translated `d`/`now` helpers keep their shape,
// and `now` sets painted: Some(source).
#[test]
fn should_paint_matrix() {
    // Developed over the camera image after r: unzoomed; zoomed, its fit over the camera's full
    // frame (a soft true image beats a sharp one under a pending badge); zoomed, its full frame.
    assert!(should_paint(&del5(D, false, true), &at5(D, Some(C), false, false)));
    assert!(should_paint(&del5(D, false, true), &at5(D, Some(C), true, true)));
    assert!(should_paint(&del5(D, true, false), &at5(D, Some(C), true, true)));
    // A camera image never paints while the developed RAW is wanted: over a develop,
    // over the previous shot (no JPEG flash when landing in RAW mode), fresh or not.
    for fresh in [false, true] {
        for full in [false, true] {
            assert!(!should_paint(&del5(C, full, fresh), &at5(D, Some(D), true, false)));
            assert!(!should_paint(&del5(C, full, fresh), &at5(D, None, false, false)));
        }
    }
    // r back to the JPEG: the camera image paints over the develop.
    assert!(should_paint(&del5(C, false, true), &at5(C, Some(D), false, false)));
    // A developed fit never covers the developed full frame.
    assert!(!should_paint(&del5(D, false, true), &at5(D, Some(D), true, true)));
}

#[test]
fn stale_develop_never_paints_after_navigation() {
    let req = Request { index: 5, generation: 1 };
    let fresh = is_fresh_delivery(&req, 6, 2); // the user moved to 6 meanwhile
    assert!(!fresh);
    let late = Delivery { index: 5, source: D, full: false, fresh, real: true };
    assert!(!should_paint(&late, &Shown { index: 6, source: D, zoomed: false, painted: None, showing_full: false }));
}

#[test]
fn up_reads_what_is_on_screen_for_this_request() {
    assert_eq!(up(false, Some(D), true, D), Up::Nothing); // another shot
    assert_eq!(up(true, None, false, D), Up::Nothing);
    assert_eq!(up(true, Some(C), true, D), Up::OtherSource); // r: the JPEG's frame is up
    assert_eq!(up(true, Some(D), false, D), Up::Fit);
    assert_eq!(up(true, Some(D), true, D), Up::Full);
}

#[test]
fn zoomed_r_keeps_the_other_source_up() {
    assert_eq!(zoomed_paint(Interim::Clear, Up::OtherSource), ZoomedPaint::Keep); // never blank
    assert_eq!(zoomed_paint(Interim::Fit, Up::OtherSource), ZoomedPaint::Fit);    // a cached develop paints at once
    assert_eq!(zoomed_paint(Interim::Full, Up::OtherSource), ZoomedPaint::Full);
    assert_eq!(minimap_paint(false, Up::OtherSource), MiniMapPaint::Keep);
}

#[test]
fn layout_follows_the_painted_source() {
    assert_eq!(layout_source(D, Some(C)), C); // r while zoomed: lay out the JPEG still up
    assert_eq!(layout_source(D, None), D);
    assert_eq!(layout_source(D, Some(D)), D);
}
```

Translate the existing `zoomed_paint_*` and `minimap_only_ever_shows_a_fit_of_this_shot` tests to `Up`, with the same expectations:
- `same == false` → `Up::Nothing`;
- `same && !painted` → `Up::Nothing` (the stale-screen repro);
- `same && painted && !full` → `Up::Fit`;
- `same && painted && full` → `Up::Full`.

The existing `should_paint` tests keep their expectations, with `now(…)` setting `painted: Some(source)` wherever the old test meant "this file is up".

```rust
// ui.rs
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
```

Update the other `hud_text` callers in tests to `(…, Source::Camera, None)` (or the matching sources for the RAW rows).

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test -p culler`
Expected: compile errors (`Up`, `up`, `layout_source`, `Shown.painted`, the new `hud_text` arity).

- [ ] **Step 3: Implement the paint rules and `hud_text` (pipeline.rs, ui.rs)**

- [ ] **Step 4: Wire `main.rs`**

- `request_current` reads `same_shot` (index), `same` (index and source) and the previous `painted`/`showing_full`, then computes `up(…)`.
  - Not the same shot: `painted = None`, `showing_full = false`.
  - Same shot, other source: both stay. That image is still this shot's and still on screen.
  - The zoomed branch passes `up` to `zoomed_paint` and `minimap_paint`.
  - Every `mark` records `Some(source)` or `None`, so `ZoomedPaint::Clear` → `None`.
  - The unzoomed cache paint sets `Some(source)`. With no cached fit it leaves the screen and `painted` alone: the previous image stays (spec §6.2).
  - `wheel_acc` still resets on `!same || !z.active`.
- The hop: a painting delivery sets `painted = Some(res.source)` and `showing_full = is_full`. After a painting Full delivery, call `app.invoke_thumbs_updated()` (it runs `refresh_view`, which refreshes the HUD), as Fit deliveries already do. Invoke Slint callbacks from the hop only after every lock guard is dropped: the callbacks lock the same `std::sync::Mutex`es, which are not re-entrant.
- `relayout`/`zoom_frame`: `CacheKey { index: sh.index, source: layout_source(sh.source, sh.painted) }`.
- `refresh_view`: `wanted` = `request_for(&s.shots[s.current], show_raw, false).1` (Task 4 passes the real failure flag); `painted` = `shown.painted` when `shown.index == s.current`, else `None`. Push `h.raw_pending` with `app.set_hud_raw_pending`.

- [ ] **Step 5: The badges (`hud.slint`, `app.slint`)**

Add `hud-raw-pending` to `AppWindow` and pass it to `HudTopLeft`'s `raw-pending`. In `HudTopLeft`, replace the single badge with two:
- The amber `RAW ONLY` badge, `if root.raw-only`, styled as today.
- The RAW-state badge, `if (root.has-raw && !root.raw-only) || (root.raw-only && (root.showing-raw || root.raw-pending))`:
  - border `Theme.accent-primary` when `showing-raw`, else `#45484e`;
  - background `Theme.accent-primary.with-alpha(0.22)` when `showing-raw`, else transparent;
  - text `"RAW…"` with colour `Theme.text-dim` when `raw-pending`, else `"RAW"` with `Theme.text`.

Update the badge comment to the four states. `cargo build -p culler` compiles the `.slint` files. The new badge states can't be seen without key injection: their visual check is a PR open item (Task 5 lists it).

- [ ] **Step 6: Run the tests and the gates**

Run: `cargo test -p culler`, then the three gates.
Expected: all pass.

- [ ] **Step 7: Commit**

```bash
git add culler/src/pipeline.rs culler/src/ui.rs culler/src/main.rs culler/ui/app.slint culler/ui/hud.slint
git commit -m "feat(ui): HUD reflects the painted source while a RAW develops"
```

---

### Task 4: A RAW that won't develop falls back to the camera image

**Files:**
- Modify: `culler/src/pipeline.rs` (`Want.fallback`, `DecodeResult.develop_failed`, `run_develop`'s error arm; tests)
- Modify: `culler/src/ui.rs` (`DevelopFailures`; `wants` fills `fallback`; tests)
- Modify: `culler/src/main.rs` (failure state, the hop, the `develop-failed` callback, `request_current`'s toast, the `r` arm, `refresh_view`)
- Modify: `culler/ui/app.slint` (`callback develop-failed();` next to `thumbs-updated`, with a comment)

**Interfaces:**
- Consumes: Task 2 `run_develop`, `DevelopOutcome`; Task 1 `request_for`, `on_raw_key`, `raw_ext`, `WantCtx.failed`; `culler_core::decode::decode_with_source_dims` (index Cross-Part Interfaces) for the camera fallback.
- Produces:
  - `Want.fallback: Option<PathBuf>`: for a `Developed` want, the shot's camera source path (`request_for(shot, false, false).0`: the JPEG, or the RAW itself for its preview). `None` for `Camera` wants. Update every `Want { .. }` literal.
  - `DecodeResult.develop_failed: bool`: true only on a fallback result; `false` everywhere else.
  - `#[derive(Default)] pub struct DevelopFailures` (ui.rs, `Send`) with:
    - `record(&mut self, index: usize)`: idempotent; keeps the told flag;
    - `failed(&self, index: usize) -> bool`;
    - `take_toast(&mut self, index: usize, shot: &Shot, show_raw: bool) -> Option<String>`: `Some(format!("can't develop this RAW (.{})", raw_ext(shot)))` the first time it is asked for a failed shot while `show_raw`, then `None`. An ask with `show_raw == false` doesn't use it up.
  - Slint `callback develop-failed();`.

`run_develop`'s `Err(e)` arm becomes: `eprintln!`, then:
- `decode_with_source_dims(fallback, w.target)` → `Done(Some(DecodeResult { source: Camera, source_dims: Some(dims), develop_failed: true, .. }))`;
- that also fails, or there is no fallback → `Done(Some(placeholder, source: Camera, source_dims: None, develop_failed: true))`, whatever `w.thumb_first` says. The failure must always reach the hop: a neighbour's develop that is still running when the user lands on that shot keeps its `thumb_first: true` (the new batch doesn't queue it twice), and dropping its result would leave the current shot under `RAW…` with nothing recorded.

An abandoned develop is never a failure. The fallback doesn't re-check `still_wanted`: it is cheap and it is what records the failure.

The hop, for a `develop_failed` result:
1. `failures.record(index)`;
2. cache and paint-check it as the `Camera` delivery it is (it won't paint: `Developed` is still wanted). Skip this step for a placeholder (`source_dims` None) of a shot other than the current one: that tile keeps its thumbnail or grey, as the JPEG path does for a neighbour's failed decode, and landing on the shot later requests its camera image;
3. last, with every guard dropped, if `index` is the current shot, `app.invoke_develop_failed()`.

The `develop-failed` handler runs `request_current(); refresh_view();`. The shot now routes to `Camera`, whose image is in the cache, so it paints at once, and the HUD shows a dim badge.

- [ ] **Step 1: Write the failing tests**

```rust
// pipeline.rs worker_tests
#[test]
fn develop_error_returns_camera_image_flagged_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let bad = dir.path().join("S.NEF");
    std::fs::write(&bad, b"not a raw at all").unwrap();
    let want = Want { key: k(4, D), path: bad, target: TargetSize::Fit(1600, 1000), thumb_first: false,
                      fallback: Some(fixture("orientation_6.jpg")) };
    let DevelopOutcome::Done(Some(r)) = run_develop(Request { index: 4, generation: 1 }, &want, &|| true) else { panic!("expected a fallback image") };
    assert_eq!((r.req.index, r.source, r.develop_failed), (4, C, true));
    assert_eq!(r.source_dims, Some((80, 120))); // the JPEG's oriented size: a real image, not a placeholder
}

#[test]
fn develop_and_camera_failing_still_reports_the_failure() {
    // bad .NEF + a fallback that doesn't exist, for thumb_first false AND true
    // (a neighbour develop still running when the user lands on it):
    // Done(Some(r)) with r.source_dims None, r.develop_failed, r.source == C.
}
```

```rust
// ui.rs
#[test]
fn fallback_toast_once_per_shot() {
    let nef = shot(Some("/s/S.JPG"), Some("/s/S.NEF"));
    let mut f = DevelopFailures::default();
    assert_eq!(f.take_toast(2, &nef, true), None); // not failed
    f.record(2);
    assert!(f.failed(2) && !f.failed(3));
    assert_eq!(f.take_toast(2, &nef, true).as_deref(), Some("can't develop this RAW (.nef)"));
    assert_eq!(f.take_toast(2, &nef, true), None);  // once per shot
    f.record(2);
    assert_eq!(f.take_toast(2, &nef, true), None);  // re-recording doesn't re-arm it
    f.record(4);
    assert_eq!(f.take_toast(4, &nef, false), None); // RAW mode off: nothing to say, not used up
    assert!(f.take_toast(4, &nef, true).is_some());
}

#[test]
fn failed_shot_routes_to_camera_and_develops_carry_a_fallback() {
    // session [pair0 (JPG0/RAF0), raf1-only, pair2], current 0, show_raw, unzoomed, nothing cached,
    // failed = |i| i == 2:
    // (0,D) fallback Some("/s/JPG0"); (1,D) fallback Some(RAF1 itself); (2,C) JPG2 with fallback None.
}
```

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test -p culler`
Expected: compile errors (`fallback`, `develop_failed`, `DevelopFailures` undefined).

- [ ] **Step 3: Implement the fallback, `DevelopFailures`, and `wants`' `fallback` (pipeline.rs, ui.rs)**

- [ ] **Step 4: Wire `main.rs` and `app.slint`**

- `let failures = Arc::new(Mutex::new(ui::DevelopFailures::default()));` is created in `build_culling_ui` next to `dims`, before the `Pipeline::spawn` hop, so it lasts one folder (indices are only stable within one). It is shared by the hop (record), `request_current`, `refresh_view` and the `r` arm.
- `request_current`'s `failed` closure, `refresh_view`'s `request_for` calls (the HUD's wanted source and each filmstrip tile's key) and the `r` arm read it, replacing the `false` placeholders of Tasks 1 and 3.
- Right after `cur` is known, `request_current` runs `if let Some(t) = failures.lock().unwrap().take_toast(cur, &s.shots[cur], show_raw.get()) { app.invoke_show_toast(t.into(), -1) }`. This toasts a failure found while the shot was a neighbour, the first time the user lands on it.
- The `r` arm passes `failures.lock().unwrap().failed(cur)` to `on_raw_key`. It keeps calling `show_toast(o.toast)` after `request_current`/`refresh_view`, so the `r` toast is the one that shows.
- Register `app.on_develop_failed(…)` after `refresh_view` exists.

- [ ] **Step 5: Run the tests and the gates**

Run: `cargo test -p culler`, then the three gates.
Expected: all pass.

- [ ] **Step 6: Commit**

```bash
git add culler/src/pipeline.rs culler/src/ui.rs culler/src/main.rs culler/ui/app.slint
git commit -m "feat(ui): fall back to the camera image when a RAW won't develop"
```

---

### Task 5: Docs, licence notice, release packaging, launch check

**Files:**
- Create: `scripts/third-party-licenses.py`, `THIRD_PARTY_LICENSES.md` (generated)
- Modify: `.github/workflows/release.yml` (Linux `Package` step; release body), `culler/macos/bundle-app.sh`, `culler/macos/make-dmg.sh`
- Modify: `CLAUDE.md`, `README.md`, `docs/specs/2026-07-08-fastcull-design.md`, `docs/superpowers/specs/2026-07-13-raw-embedded-preview-design.md`, `docs/design/DESIGN.md` (`:199`), `culler/ui/keysheet.slint` (`:177`)
- Modify (comments only): `culler-core/src/decode.rs` (`:256`, `:276`, `:283`), `culler-core/src/scan.rs` (`:4-6`)

**Interfaces:**
- Consumes: Tasks 1–4 behaviour (for the docs).
- Produces: `THIRD_PARTY_LICENSES.md` at the repo root, shipped in the Linux tarball, in `FastCull.app/Contents/Resources/` and at the root of the `.dmg`.

- [ ] **Step 1: Write and run the notice generator**

`scripts/third-party-licenses.py` uses the Python standard library only, so it runs as `python3 -I`. It writes Markdown to stdout and warnings to stderr:
1. For each of `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu` and `aarch64-apple-darwin`, it runs `cargo metadata --format-version 1 --filter-platform <triple>` (not `--offline`: the macOS graph may need a crates.io fetch, which the run notes allow).
2. From the `rawler` and `rayon` packages, it walks `resolve.nodes[].deps[]` edges whose `dep_kinds` include a normal dependency (`kind` null), and unions the packages over the three triples.
3. It writes the header: what the file is; that FastCull itself is MIT; that the file is generated by this script; and the command to regenerate it when dependencies change.
4. It writes a `rawler` section:
   - the version;
   - `https://crates.io/crates/rawler/<version>` and the repository `https://github.com/dnglab/dnglab`;
   - one paragraph on relinking: FastCull's complete source is public at `https://github.com/shellkah/fastcull`, so anyone can rebuild it against a modified rawler, e.g. with a `[patch.crates-io]` entry;
   - the crate's own `LICENSE` file verbatim (from the directory of its `manifest_path`), which is the LGPL-2.1 text.
5. It writes a table of every other package: name | version | licence expression | repository, sorted by name.
6. It writes the licence texts: every file in each package's directory whose name starts with `LICENSE`, `LICENCE`, `COPYING` or `NOTICE`, deduplicated by exact content. Each distinct text goes in a fenced block under a heading listing the packages that carry it.
7. On stderr it warns about any package with no licence file, and any package other than rawler whose expression uses an identifier outside `MIT, Apache-2.0, BSD-2-Clause, BSD-3-Clause, Zlib, ISC, Unlicense, 0BSD, CC0-1.0, Unicode-3.0, Unicode-DFS-2016, BSL-1.0`. Treat `/` as `OR`.

Run: `python3 -I scripts/third-party-licenses.py > THIRD_PARTY_LICENSES.md`
Expected:
- exit 0;
- `grep -c "GNU LESSER GENERAL PUBLIC LICENSE" THIRD_PARTY_LICENSES.md` ≥ 1;
- the table has about 170 rows (169 packages reachable from rawler and rayon on Linux at 241ec2c);
- no licence warning on stderr; if one appears, report the crate and its licence rather than editing it away;
- a missing-file warning gets a manual look at the crate's source dir, recorded in the report.

- [ ] **Step 2: Ship the notice in the release artifacts**

- `release.yml` Linux `Package` step: `cp README.md LICENSE THIRD_PARTY_LICENSES.md "$STAGE/"`.
- `bundle-app.sh`: `install -m 0644 "$HERE/../../LICENSE" "$HERE/../../THIRD_PARTY_LICENSES.md" "$APP/Contents/Resources/"`, placed before the `codesign` lines (files in `Resources` are sealed by the signature).
- `make-dmg.sh`: copy `"$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/../../THIRD_PARTY_LICENSES.md"` into `$staging/` beside the app.
- Release body: one line under the platform sections. FastCull is MIT; it includes rawler (LGPL-2.1) and other open-source crates; their licences and rawler's source pointer are in `THIRD_PARTY_LICENSES.md`, in the archive and in the `.dmg`.

- [ ] **Step 3: Verify the packaging as far as Linux allows**

Run, from the worktree root:

```bash
bash -n culler/macos/bundle-app.sh && bash -n culler/macos/make-dmg.sh
grep -n 'THIRD_PARTY_LICENSES\|^codesign' culler/macos/bundle-app.sh   # the THIRD_PARTY_LICENSES line must come before the first codesign line
cargo build --release --locked -p culler
python3 -I - <<'EOF'
import os, subprocess, tempfile, yaml
wf = yaml.safe_load(open(".github/workflows/release.yml"))
step = next(s for s in wf["jobs"]["build"]["steps"] if s.get("name") == "Package")
script = step["run"].replace("${{ matrix.arch }}", "x86_64")
env = dict(os.environ, GITHUB_REF_NAME="v0.0.0-localcheck")
subprocess.run(["bash", "-euo", "pipefail", "-c", script], check=True, env=env)
EOF
tar tzf fastcull-v0.0.0-localcheck-x86_64-linux.tar.gz | grep -E 'THIRD_PARTY_LICENSES.md|LICENSE|fastcull$'
rm -rf fastcull-v0.0.0-localcheck-x86_64-linux fastcull-v0.0.0-localcheck-x86_64-linux.tar.gz*
```

Expected: both `bash -n` checks are silent; the YAML parses; the tarball lists `THIRD_PARTY_LICENSES.md`, `LICENSE` and `fastcull`; the cleanup leaves `git status` showing no stray files. The macOS `.app`/`.dmg` and the release dry-run (`workflow_dispatch`) are PR open items.

- [ ] **Step 4: Update the docs**

- `CLAUDE.md`:
  - Replace the invariant `Display source is always a JPEG (RAW shows its embedded preview; no demosaic)` with: the default view is the JPEG, or a RAW-only shot's embedded camera preview; `r` shows the RAW developed in-app by rawler (`culler-core::develop`, a fixed flat neutral look); a RAW that won't develop falls back to the camera image; no develop runs while RAW mode is off.
  - Under Build environment, add:
    - `culler-core` uses **rawler 0.8**, pure Rust and LGPL-2.1, with no system package;
    - every rawler call runs in `develop::pool()` behind `develop::guarded`;
    - releases ship `THIRD_PARTY_LICENSES.md` (regenerate with `python3 -I scripts/third-party-licenses.py > THIRD_PARTY_LICENSES.md` when dependencies change);
    - the root `Cargo.toml` turns off rawler's overflow checks in dev builds.
  - Under the loop, add: never run a blanket `cargo test -- --ignored` (it rewrites the committed DNG fixtures); real-camera tests read `FASTCULL_RAW_SAMPLES=<dir>`.
- Main spec `docs/specs/2026-07-08-fastcull-design.md`:
  - Prepend `rev 7 (2026-12-18: developed RAW view — r shows a RAW demosaiced in-app by rawler with a flat, neutral look; RAW-only stems of every rawler format are cullable; see docs/superpowers/specs/2026-12-14-raw-develop-design.md)` to the Status line.
  - Replace the non-goal at `:35` with "RAW editing (exposure/WB sliders, curves, presets); the developed RAW view has one fixed flat look *(rev 7: RAW demosaicing is in)*".
  - Rewrite the Formats premise at `:47-48`: pairs, JPEG-only, or RAW-only of any rawler format; the default view is the JPEG or the RAW-only preview; `r` shows the developed RAW.
  - Update the decisions-log Formats row at `:421` to match, marked *(rev 7)*.
- `docs/superpowers/specs/2026-07-13-raw-embedded-preview-design.md`: a blockquote under the title, "Superseded in part (2026-12-14) by [`2026-12-14-raw-develop-design.md`](2026-12-14-raw-develop-design.md): `r` now shows a RAW developed in-app, and RAW-only stems of every rawler format are cullable. The RAF preview extractor still drives the default view."
- `docs/design/DESIGN.md:199`: the badge states. Dim `RAW`: a RAW exists, camera image up. Accent `RAW`: the developed RAW is up. Dim `RAW…`: the develop is pending. Amber `RAW ONLY`: no JPEG; in RAW mode the accent or pending `RAW` badge sits beside it.
- `culler/ui/keysheet.slint:177`: `desc: "developed RAW / JPEG toggle"`.
- `README.md`:
  - Features: RAW + JPEG bullet. A RAW with no JPEG, in any format rawler reads (RAF, CR3, NEF, ARW, DNG, …), is cullable via its embedded preview, and `r` shows the RAW developed in-app with a flat, neutral look.
  - Keys table `R` row: "Toggle developed RAW / JPEG (camera preview for RAW-only)".
  - License section: FastCull is MIT; it links [rawler](https://github.com/dnglab/dnglab) (LGPL-2.1) for RAW decoding; its licence, source pointer and the other bundled crates' notices are in [`THIRD_PARTY_LICENSES.md`](THIRD_PARTY_LICENSES.md), shipped with every release.
  - Development: the test count, set from the final `cargo test --workspace` run.
- Stale comments, the Part 1 deferred minor M-d (`grep -n "RAF today\|Read from the JPEG header only\|Neither branch copies" culler-core/src/decode.rs culler-core/src/scan.rs` must come back empty afterwards):
  - `decode.rs:256`: `decode` accepts a JPEG, a Fuji RAF (its embedded JPEG, zero-copy) or any other rawler RAW (its camera preview, via rawler).
  - `decode.rs:276`: for a JPEG or RAF the size comes from the JPEG header; other RAWs report the oriented preview size.
  - `decode.rs:283`: the RAF branch slices its embedded JPEG; other rawler RAWs take the branch below; the JPEG and RAF branches don't copy.
  - `scan.rs:4-6`: a shot needs a JPEG or a RAW whose extension rawler reads (`raw::preview_supported`), and a RAW-only stem of any such format is cullable; `scan_report`'s `raw_only` keeps stems whose RAW rawler can't read.

- [ ] **Step 5: Launch check on a scratch copy (no key injection)**

```bash
S=$(mktemp -d)
cp ~/Pictures/techito_dec_2026/DSCF6324.{JPG,RAF} ~/Pictures/techito_dec_2026/DSCF6327.{JPG,RAF} "$S"/   # read-only source; copies only
cp /home/fxxx/projects/fastcull/.superpowers/autopilot/raw-develop/samples/cc0/{IMG_6310.CR3,Nikon_Z_fc_14bit.NEF,DSC04880.ARW} "$S"/
cargo build --release -p culler
target/release/fastcull "$S" & APP=$!
sleep 6
spectacle --background --nonotify --fullscreen --output "$S/launch.png"
kill $APP; wait $APP 2>/dev/null
```

Expected:
- the app starts and the culling window shows 5 shots in the filmstrip, so the CR3, NEF and ARW are cullable;
- the current shot's HUD shows its filename and the right badge (amber `RAW ONLY` for a RAW-only shot, dim `RAW` for a pair);
- no panic text on stderr.

Look at `$S/launch.png` with the image viewer tool and describe it in the report. Never point the app at the `~/Pictures` folders themselves.

- [ ] **Step 6: Gates and commits**

Run the three gates; set the README test count from `cargo test --workspace`.

```bash
git add scripts/third-party-licenses.py THIRD_PARTY_LICENSES.md .github/workflows/release.yml culler/macos/bundle-app.sh culler/macos/make-dmg.sh
git commit -m "build: ship the rawler LGPL notice and third-party licences in release artifacts"
git add CLAUDE.md README.md docs/specs/2026-07-08-fastcull-design.md docs/superpowers/specs/2026-07-13-raw-embedded-preview-design.md docs/design/DESIGN.md culler/ui/keysheet.slint culler-core/src/decode.rs culler-core/src/scan.rs
git commit -m "docs: developed RAW view, rawler license notice"
```

- [ ] **Step 7: Report the PR open items**

List these in the final report, for autopilot's PR:
- the interactive GUI smoke checklist from spec §10, done by the user on a scratch copy of `~/Pictures/techito_dec_2026` / `~/Pictures/danse` plus CR3/NEF/ARW samples:
  - toggle `r` on a pair and on a RAW-only shot;
  - browse fast in RAW mode;
  - `Z` in RAW mode and `r` while zoomed;
  - confirm the badge, filename and histogram always tell the truth, including the new `RAW…` and RAW-only accent states;
  - Part 1's look check (`rendered_gain`), done in the same session;
  - spec §9's app-level timings on the X-M5 files, release build: landing on an unprefetched shot in RAW mode ≤ 0.5 s (≤ ~1 s fallback), stepping through prefetched shots as immediate as JPEG mode, `Z` in RAW mode ≤ 2 s, and no change in JPEG-mode latency or memory;
- the release dry-run (`workflow_dispatch` on `release.yml`): the tarball and the `.dmg` carry `THIRD_PARTY_LICENSES.md`, and the `.app` still verifies after signing;
- macOS CI for rawler/rayon (it runs on the PR);
- licence notices for the rest of the dependency graph (needs cargo-about);
- landing on an unprefetched shot in RAW mode may wait for one wanted neighbour develop already running (≈0.25 s);
- toggling `r` at full resolution re-develops the full frame each time (≈1.5 s on X-Trans).
