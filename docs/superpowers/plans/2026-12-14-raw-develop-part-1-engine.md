# Developed RAW view — Part 1: Develop engine — Implementation Plan

**Part 1 of 2** · Index: `docs/superpowers/plans/2026-12-14-raw-develop-index.md`

> **For agentic workers:** REQUIRED SUB-SKILL: the handover prompt names which skill runs this plan, superpowers:subagent-driven-development or superpowers:executing-plans. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** a GUI-free `culler-core::develop` module that turns any rawler-readable RAW into the same `DecodedImage` the JPEG path returns (flat, neutral, brightness matched to the camera), plus camera previews and RAW-only culling for every rawler format.

**Architecture:** rawler decodes the sensor data inside a panic boundary and a dedicated rayon pool. Fit-size develops bin the CFA (no full-size float buffers); full-size develops demosaic. Both share one colour/tone path (WB with neutral clipping → cam→sRGB matrix → gamut compression → flat curve with a per-shot exposure gain matched to the embedded preview).

**Tech Stack:** Rust 2024, rawler 0.8, rayon 1, existing turbojpeg 0.5 + fast_image_resize 6.

**Spec:** `docs/superpowers/specs/2026-12-14-raw-develop-design.md`

## Global Constraints

See the index's Global Constraints; all apply. Part-relevant values: rawler `0.8`; `MAX_DECODE_PIXELS = 300_000_000`; pool `max(available_parallelism − 2, 1)`; `Fit(1600, 1000)`; real-camera tests `#[ignore]` + `FASTCULL_RAW_SAMPLES`; no committed camera file > 1 MB.

## Review Focus

1. A truncated RAF, a JPEG renamed `.NEF`, or a camera rawler doesn't know → `Err`, never a panic (Task 1 boundary, Task 3 tests).
2. A portrait RAW develops in the same orientation as its JPEG (Task 3, real-sample test).
3. A low-key stage shot lands within ⅓ stop of the camera's brightness, not a stop dark (Task 2 test).
4. A clipped highlight renders neutral white, not magenta/cyan (Task 3: equal clip level for all channels after WB; Task 2 gamut test).
5. A RAW whose header declares absurd dimensions is rejected before allocation (Task 3: bomb-guard test with a patched header or a stubbed dims check).

---

### Task 1: rawler dependency, panic boundary, extension gate, pool

**Files:**
- Modify: `culler-core/Cargo.toml`, `culler-core/src/lib.rs`, `culler-core/src/raw.rs`
- Create: `culler-core/src/develop/mod.rs`

**Interfaces:**
- Produces: `develop::guarded<T>(f: impl FnOnce() -> Result<T, DecodeError>) -> Result<T, DecodeError>`; `develop::pool() -> &'static rayon::ThreadPool` (`OnceLock`); `raw::preview_supported(ext_lower: &str) -> bool` = true for every `model::RAW_EXTS` entry present (case-insensitively) in `rawler::decoders::supported_extensions()`.

- [ ] **Step 1: Write the failing tests**
  - `guarded_turns_panic_into_decode_error`: `guarded(|| -> Result<(), DecodeError> { panic!("x") })` is `Err(DecodeError::Decode(_))`.
  - `preview_supported_covers_rawler_formats`: `raf cr3 nef arw dng rw2 orf pef srw cr2` → true; `jpg`, `""` → false.
  - `pool_is_bounded`: `pool().current_num_threads()` is `>= 1` and `<= available_parallelism`.
- [ ] **Step 2: Run** `cargo test -p culler-core develop raw::` → FAIL (missing items).
- [ ] **Step 3: Implement.** `guarded` = `catch_unwind(AssertUnwindSafe(f))`, panic payload message into `DecodeError::Decode`.
- [ ] **Step 4: Run** the same → PASS; then the gates.
- [ ] **Step 5: Commit** `feat(core): add rawler, develop panic boundary and RAW extension gate`

### Task 2: the look and brightness maths (pure)

**Files:**
- Create: `culler-core/src/develop/look.rs`

**Interfaces:**
- Produces: `look::flat_curve(x: f32, gain: f32) -> f32` (linear in, 1.0 = sensor clip; sRGB-encoded out, 0..=1); `look::exposure_gain(raw_luma: &[f32], preview_luma_lin: &[f32]) -> f32`; `look::gamut_compress(rgb: [f32; 3]) -> [f32; 3]`; consts `SHADOW_LIFT = 0.4`, `GAIN_MIN = 0.5`, `GAIN_MAX = 64.0`, `FALLBACK_GAIN = 1.44` (mid-grey 3 stops below clip).

- [ ] **Step 1: Write the failing tests**
  - `curve_is_monotone_and_hits_white_only_at_clip`: strictly increasing over 0..1 in 1/256 steps; for g in {1.44, 4, 16}: `flat_curve(1.0, g) == 1.0`, `flat_curve(0.999, g) < 1.0`, `flat_curve(0.0, g) == 0.0`.
  - `gain_is_one_for_identical_images`.
  - `gain_matches_low_key_scene`: raw luma log-uniform over [2^-10, 1] with 70% of samples below 2^-6; preview = sRGB-EOTF( clamp((srgb_oetf(min(raw·4, 1)) − 0.08) / 0.92) ) (a 2-stop push + crushed toe); assert `exposure_gain` ∈ [4·2^(−1/3), 4·2^(1/3)].
  - `gain_matches_normal_scene`: raw luma uniform over [0.02, 0.6]; preview = raw·2 (linear); gain ∈ [2·2^(−1/3), 2·2^(1/3)].
  - `gain_clamps`: all-black raw → `GAIN_MAX`; a preview darker than the raw everywhere → result `>= GAIN_MIN`.
  - `gamut_compress_keeps_neutral_and_hue`: grey stays grey; channel order of a saturated input is preserved; every output in [0, 1].
- [ ] **Step 2: Run** `cargo test -p culler-core look` → FAIL.
- [ ] **Step 3: Implement.** `flat_curve` = extended Reinhard with white `w = gain` on `s = x·gain`, then sRGB OETF, then `y + SHADOW_LIFT·y·(1−y)³` (the spike's curve). `exposure_gain`'s statistic is the implementer's choice but must pass both scene tests (ignore preview pixels ≥ 0.98; match several mid/upper percentiles, not the median alone).
- [ ] **Step 4: Run** → PASS; then the gates.
- [ ] **Step 5: Commit** `feat(core): flat RAW tone curve, exposure matching, gamut compression`

### Task 3: `develop()` at fit size and full size

**Files:**
- Modify: `culler-core/src/develop/mod.rs`, `culler-core/src/decode.rs` (make `resize_rgba` and the orientation helper `pub(crate)`)
- Create: `culler-core/src/develop/bin.rs`

**Interfaces:**
- Consumes: Task 1 `guarded`, `pool`; Task 2 `look::*`.
- Produces: `develop::develop(path: &Path, target: TargetSize) -> Result<DecodedImage, DecodeError>` (index Cross-Part Interface); `bin::bin_bayer_2x2` and `bin::bin_xtrans_3x3` (pure: CFA `&[f32]` + width/height + rawler `CFA` → interleaved RGB `Vec<f32>` + output dims).

- [ ] **Step 1: Measure first (spec §6.12).** Write `#[ignore] develop_timing_on_samples`: develops every file in `FASTCULL_RAW_SAMPLES` at `Fit(1600,1000)` and `Full`, prints per-file timings. Run it (after Step 4) on `~/Pictures/techito_dec_2026`. Targets: fit ≤ 0.5 s, full ≤ 2 s on a 26 MP X-M5. Fit up to ~1 s is accepted for v1 — record the measured numbers in the part record either way.
- [ ] **Step 2: Write the failing tests**
  - `bin_bayer_uniform_planes`, `bin_xtrans_uniform_planes`: a synthetic CFA with R = 0.2, G = 0.5, B = 0.8 gives every output pixel exactly (0.2, 0.5, 0.8); dims `(w/2, h/2)` and `(w/3, h/3)`.
  - `develop_rejects_non_raw`: a JPEG renamed `.NEF` → `Err`, no panic.
  - `develop_rejects_truncated_raw`: first 64 KB of a RAW (synthetic, or a real sample under `#[ignore]`) → `Err`.
  - `develop_rejects_oversized_dims`: the dims check (factor it as `fn check_dims(w: usize, h: usize) -> Result<(), DecodeError>`) rejects `20000 × 15001` and accepts `20000 × 15000` (mirrors `decode.rs`'s existing bomb-guard tests).
  - `#[ignore] develop_samples_orientation_and_size`: per sample, `Fit` dims ≤ 1600×1000 with aspect within 1% of the oriented preview's aspect; `Full` dims = rawler crop size after orientation.
- [ ] **Step 3: Run** `cargo test -p culler-core develop` → FAIL.
- [ ] **Step 4: Implement `develop`.** Inside `guarded` + `pool().install`: rawler `get_decoder` + `raw_image`, `check_dims` before pixel decode where rawler allows (else immediately after header/metadata parse). **Fit:** `bin_*` straight from rawler's integer CFA data, with the black/white-level scaling done inside the bin. Do not call `apply_scaling` on the full frame: the fit path must never hold a full-resolution float buffer (spec §5). Then WB with all channels clipped at the same level → rawler cam→sRGB matrix → `gamut_compress` → `flat_curve(·, gain)` → `resize_rgba` to fit → RGBA8. **Full:** rawler demosaic (X-Trans: `XTransMarkesteijnDemosaic::new_pass_1()` if it meets ≤ 2 s on the X-M5, else bilinear; Bayer: PPG) → same colour/tone path. Full develops are serialized by a `static FULL_DEVELOP: Mutex<()>`, so at most one runs at a time (spec §5, §6.13). **Gain:** from a small decode of the embedded preview (RAF: `raw::embedded_jpeg` + turbojpeg 1/8; others: rawler `preview_image`); no preview → `FALLBACK_GAIN`. Apply `RawImage::orientation`.
- [ ] **Step 5: Run** → PASS (plus the `#[ignore]` tests locally with `FASTCULL_RAW_SAMPLES` set); then the gates.
- [ ] **Step 6: Commit** `feat(core): develop RAWs at fit and full size`

### Task 4: camera preview for every RAW, RAW-only promotion

**Files:**
- Modify: `culler-core/src/decode.rs`, `culler-core/src/scan.rs`

**Interfaces:**
- Produces: `decode()` accepts every `preview_supported` RAW (RAF keeps the zero-copy `embedded_jpeg` path; others: `guarded` rawler `preview_image` → orientation → fit resize). `embedded_thumbnail()` returns `None` for non-RAF RAWs (the full decode fills the tile). `scan` promotes RAW-only stems of every `preview_supported` extension (index Cross-Part Interfaces).

- [ ] **Step 1: Write the failing tests**
  - Rename `cr3_only_stem_stays_raw_only_not_a_shot` → `cr3_only_stem_is_promoted`; add `nef_and_arw_only_stems_are_promoted` (synthetic files; extension gating only).
  - `raw_only_stem_is_reported_and_is_not_a_shot`: every `RAW_EXTS` entry is now promotable, so the `raw_only` report stays empty in practice. Rewrite it to assert that a stem whose RAW fails `preview_supported` is reported (drive it through a unit-level helper if no real extension qualifies), or delete it with a comment; keep `scan_report`'s signature.
  - `#[ignore] decode_preview_for_each_sample_format`: `decode(cr3|nef|arw, Fit(1600,1000))` → `Ok`, oriented aspect.
- [ ] **Step 2: Run** `cargo test -p culler-core scan decode` → FAIL.
- [ ] **Step 3: Implement.** Capture time + `ExifSummary` for non-RAF RAW-only stems come from rawler `raw_metadata().exif` (`date_time_original`, `sub_sec_time_original`, exposure fields), inside `guarded`; any failure → default `CaptureTime` + `None`, as today.
- [ ] **Step 4: Run** → PASS; then the gates.
- [ ] **Step 5: Commit** `feat(core): camera preview and RAW-only culling for every rawler format`
