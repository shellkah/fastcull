# Developed RAW view — Part 2 DRAFT (app wiring)

> **Not an executable plan.** Reviewed draft, written 2026-12-14 against the **pre-zoom** code. Part 2's writer re-plans it against the post-zoom code into `docs/superpowers/plans/2026-12-14-raw-develop-part-2-app-wiring.md`, keeping its intent, tests and copy. Where zoom renamed or reshaped `request_current`, the full-res slots or `is_fresh_delivery`, the code wins.

**Spec:** `docs/superpowers/specs/2026-12-14-raw-develop-design.md` · **Index:** `docs/superpowers/plans/2026-12-14-raw-develop-index.md`

## Review Focus (part 2)
1. Flipping fast through a burst in RAW mode: no stale develop paints, and a camera image never paints over a developed one (Task 7).
2. `r` on a RAW-only shot really switches preview ⇄ developed, and the badge tells the truth throughout (Tasks 6–7).
3. Zoomed in RAW mode, navigating: zoom's full-res preload develops the next RAW instead of decoding its JPEG (Task 6).
4. A pair whose RAW fails to develop shows the JPEG, toasts once, badge stays dim (Tasks 5, 7).
5. RAW mode off: no develop request is ever enqueued (Task 6 test on the request builder).

### Task 5: source-keyed caches and requests
**Files:** `culler/src/pipeline.rs`, `culler/src/main.rs`
**Produces:** `pipeline::Source { Camera, Developed }`; `pipeline::CacheKey { index: usize, source: Source }`; `LruCache` and the full-res slot(s) keyed by `CacheKey`; `DecodeRequest`/`DecodeResult` carry `source` and `fallback: bool`; the worker calls `decode` for `Camera`, `culler_core::develop::develop` for `Developed`; a develop error falls back to `decode(camera_path)` with `fallback = true` (the request carries `camera_path: PathBuf`).
- Tests: `camera_entry_never_serves_developed` (and the reverse); `byte_accounting_unchanged_with_keys`; `develop_error_returns_camera_image_flagged_fallback` (worker on a garbage `.NEF` + a real JPEG `camera_path`).
- Commit `refactor(ui): key decode caches by source`.

### Task 6: `r` routing, RAW-only flips, prefetch by mode
**Files:** `culler/src/ui.rs`, `culler/src/main.rs`
**Produces:** `ui::request_for(shot, show_raw) -> (PathBuf, Source)`, used by the current-shot request, the prefetch loop and zoom's full-res preload. `ui::on_raw_key` keeps its signature; matrix: pair → flip, `"showing RAW"`/`"showing JPEG"`; RAW-only → **flip**, `"showing RAW"`/`"showing camera preview"`; JPEG-only → no flip, `"no RAW for this shot"`; pair whose RAW isn't `preview_supported` → no flip, the existing unsupported toast.
- Tests: update `on_raw_key_covers_four_cases` to the matrix; `request_for_matrix` (pair / RAW-only / JPEG-only × `show_raw` on/off → path + `Source`); `prefetch_uses_request_for` (extract the prefetch list builder as a pure fn); `raw_mode_off_never_requests_developed`.
- Commit `feat(ui): r develops the RAW, including RAW-only shots`.

### Task 7: truthful HUD, pending badge, paint rules
**Files:** `culler/src/ui.rs`, `culler/src/pipeline.rs`, `culler/src/main.rs`, `culler/ui/hud.slint`
**Produces:** `pipeline::should_paint(result: Source, painted: Option<Source>, wanted: Source) -> bool` (paint when `result == wanted`, or when nothing of this shot is painted yet), applied after the freshness gate; `hud_text(…, painted: Option<Source>)` adds `raw_pending: bool` (wanted `Developed`, painted ≠ `Developed`), and `filename`/`showing_raw` follow `painted`, not `show_raw`; new `hud-raw-pending` prop renders a dim `"RAW…"` badge; on a fallback result: toast `"can't develop this RAW (.<ext>)"` once per shot, badge stays dim.
- Tests: `should_paint_matrix` (developed over camera = yes; camera over developed = no; first paint of either = yes); `hud_pending_then_accent`; `filename_follows_painted_source`; `stale_develop_never_paints_after_navigation` (generation bump between enqueue and delivery); `fallback_toast_once_per_shot`.
- Commit `feat(ui): HUD reflects the painted source while a RAW develops`.

### Task 8: docs, license notice, release packaging, acceptance numbers
**Files:** `CLAUDE.md` (display invariant + rawler note); `docs/specs/2026-07-08-fastcull-design.md` (non-goal, formats row, revision log); `docs/superpowers/specs/2026-07-13-raw-embedded-preview-design.md` ("superseded in part" note); `culler/ui/keysheet.slint` (`r` = developed RAW); `README.md` (formats + license); new `THIRD_PARTY_LICENSES.md` (rawler LGPL-2.1 text + source URL, plus transitive notices); `.github/workflows/release.yml` and `culler/macos/` (ship the notice in the tarball and the `.dmg`).
- Transitive licenses: use `cargo metadata --format-version 1` license fields (do **not** install cargo-deny/cargo-about).
- Do **not** trigger `workflow_dispatch` (outside side effect): leave the release dry-run as a PR open item.
- Record the spec §9 timings measurable without the GUI (fit develop, full develop) in the part record; the interactive GUI smoke checklist (spec §10) becomes a PR open item for the user — keys can't be injected on this machine.
- Commit `docs: developed RAW view, rawler license notice`.
