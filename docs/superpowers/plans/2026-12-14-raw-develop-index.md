# Developed RAW view Plan Index

**Goal:** make `r` show a RAW that FastCull develops itself (flat, neutral, brightness matched to the camera) for every format rawler reads, and make RAW-only shots of those formats cullable.
**Spec:** `docs/superpowers/specs/2026-12-14-raw-develop-design.md`
**Branch:** `feat/raw-develop` (every part works on this branch; cut from the branch that holds the zoom-navigation work)

## Global Constraints
- Dependencies: `rawler = "0.8"` (LGPL-2.1, MSRV 1.89), `rayon = "1"`. No system packages, no new bundled libraries, no `#[cfg(target_os)]` in Rust source.
- `culler-core` stays Slint-free and unit-testable.
- Nothing written to disk: no cache files, no sidecar fields (view state only).
- Every rawler call runs inside `std::panic::catch_unwind` and maps to `DecodeError::Decode(msg)`; a bad RAW never panics or hangs the app.
- `MAX_DECODE_PIXELS` (300_000_000) is checked against the RAW's dimensions before its pixel data is decoded.
- rawler runs only inside a dedicated rayon pool of `max(available_parallelism − 2, 1)` threads.
- RAW mode off ⇒ no develop runs; the JPEG path's code and timings are unchanged.
- The fit target stays `TargetSize::Fit(1600, 1000)`.
- Toast copy, exact: `"showing RAW"`, `"showing JPEG"`, `"showing camera preview"`, `"no RAW for this shot"`, `"can't develop this RAW (.<ext>)"`.
- Gates after every task: `cargo test --workspace`, `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`.
- Real-camera tests are `#[ignore]` and read `FASTCULL_RAW_SAMPLES=<dir>`; no camera file larger than 1 MB is committed.

## Parts

| Part | Name | Deliverable | Tasks (rough) | Depends on |
|------|------|-------------|---------------|------------|
| 1 | Develop engine | `culler-core::develop` (fit + full develop, look maths, panic boundary, pool), camera preview for every rawler RAW in `decode`, RAW-only promotion in `scan`. Usable and tested without the app. | 4 | — |
| 2 | App wiring | `culler`: caches/requests keyed by source, `r` routing incl. RAW-only flips, prefetch by mode (incl. zoom's full-res preload) with the current shot's develop ahead of neighbours, zoom geometry and % from the developed RAW's dims in RAW mode, truthful HUD with pending badge, fallback toast, docs, license notice, release packaging. | 5 | Part 1; the zoom-navigation work already on the base branch |

Part 1 file: `docs/superpowers/plans/2026-12-14-raw-develop-part-1-engine.md` (written and reviewed).
Part 2 file: `docs/superpowers/plans/2026-12-14-raw-develop-part-2-app-wiring.md` (written under autopilot against the post-zoom code, starting from the reviewed draft `docs/superpowers/plans/2026-12-14-raw-develop-part-2-draft.md`; cross-part checked).

## Cross-Part Interfaces

### Part 1 produces
- `culler_core::develop::develop(path: &std::path::Path, target: culler_core::decode::TargetSize) -> Result<culler_core::decode::DecodedImage, culler_core::decode::DecodeError>`: straight RGBA8, oriented, `Fit` ≤ the box, `Full` = sensor crop size. Part 2 doesn't call it: its develop lane makes every `Developed` request through `develop_with_source_dims_while` (below).
- `culler_core::develop::develop_with_source_dims(path: &std::path::Path, target: culler_core::decode::TargetSize) -> Result<(culler_core::decode::DecodedImage, (u32, u32)), culler_core::decode::DecodeError>`: the post-zoom twin of `decode_with_source_dims`, which `develop` wraps; the second value is the oriented size a `Full` develop returns, even for a `Fit` develop. Part 2's worker fills `DecodeResult::source_dims` from it for a `Developed` request, so zoom geometry and % follow the developed RAW's pixels in RAW mode and a developed full frame passes `FullCache`'s real-decode gate. A RAF's camera preview and its develop share one path, so Part 2 must key the path-keyed `DimsMap` (`main.rs`) by source too.
- `culler_core::develop::develop_with_source_dims_while(path: &std::path::Path, target: culler_core::decode::TargetSize, still_wanted: &(dyn Fn() -> bool + Sync)) -> Result<Option<culler_core::develop::Developed>, culler_core::decode::DecodeError>` (`Developed` = `(DecodedImage, (u32, u32))`): `develop_with_source_dims` that gives up once `still_wanted()` turns false; it is asked before the file is read, once the develop holds its turn and between decode and demosaic/resize, and `Ok(None)` means abandoned. Only one `Full` develop runs at a time (the call blocks its thread for the one running, then 1-2 s itself), so Part 2's worker must make every `Full` develop through this one, with a closure that says whether the request is still the wanted one (e.g. its generation is current), or a few quick arrow presses while zoomed leave every decode worker waiting on the lock. None of the three develop functions may be called from a develop-pool worker (`develop::pool()`).
- `culler_core::develop::pool() -> &'static rayon::ThreadPool`: `max(available_parallelism − 2, 1)` threads named `develop-{i}` (`develop/mod.rs`). Part 2's panic hook (`pipeline::quiet_develop_panics`) recognises the pool's workers by that name to silence caught rawler panics; Part 2 never runs a develop function on one.
- `culler_core::raw::preview_supported(ext_lower: &str) -> bool`: true for every `model::RAW_EXTS` entry rawler supports; Part 2 uses it to decide whether a shot's RAW can be shown/developed (`ui` routing, `on_raw_key`).
- `culler_core::decode::decode_with_source_dims(path, target)` (and `decode`, which wraps it) accepts every `preview_supported` RAW and returns its camera preview, with the oriented full preview size as source dims: Part 2's `Camera` source for RAW-only shots and the develop-failure fallback. The app's worker already calls `decode_with_source_dims`; a non-RAF RAW's camera preview may differ in size from its develop.
- `culler_core::scan::scan` / `scan_report` promote RAW-only stems of every `preview_supported` extension to `Shot { jpeg: None, raw: Some(..) }`: Part 2's routing treats them like today's RAF-only shots.
