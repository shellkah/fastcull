//! The flat "developed RAW" look: tone curve, brightness matching against the
//! camera's embedded preview, and soft gamut compression. Pure maths — all the
//! tuning constants live here (spec §6.9).

/// Strength of the shadow lift added on top of the Reinhard + sRGB base.
pub const SHADOW_LIFT: f32 = 0.4;
/// Bounds for the preview-matching gain (-1 stop .. +6 stops).
pub const GAIN_MIN: f32 = 0.5;
pub const GAIN_MAX: f32 = 64.0;
/// Used when the preview gives no usable statistic: mid-grey three stops below clip.
pub const FALLBACK_GAIN: f32 = 1.44;

/// Preview pixels at or above this (linear) are treated as clipped and ignored.
const PREVIEW_CLIP: f32 = 0.98;
/// Midtone band of the *preview* (linear) the gain is read from. Selecting by
/// preview value, not by histogram rank, keeps the statistic on midtones for
/// any scene: camera renders roll the raw clip off to white, so rank-based
/// upper percentiles of a bright scene sit on that shoulder and under-read the
/// gain, while a low-key scene's lower ranks sit in the crushed toe and do the
/// same (spec §6.5, §9).
const BAND_LO: f32 = 0.05;
const BAND_HI: f32 = 0.5;

/// Gamut compression (ACES-RGC style, spec §6.6): distances from the
/// achromatic axis above `GAMUT_THRESHOLD` are soft-compressed so that a
/// distance of `GAMUT_LIMIT` lands exactly on the gamut edge.
pub const GAMUT_THRESHOLD: f32 = 0.8;
pub const GAMUT_LIMIT: f32 = 1.2;
const GAMUT_POWER: f32 = 1.2;

fn srgb_oetf(l: f32) -> f32 {
    if l <= 0.003_130_8 {
        12.92 * l
    } else {
        1.055 * l.powf(1.0 / 2.4) - 0.055
    }
}

/// Flat tone curve. `x` is linear with 1.0 = sensor clip (clamped to 0..=1);
/// `gain` is the exposure multiplier (also the Reinhard white point, so
/// `x = 1` maps exactly to white). Output is sRGB-encoded, 0..=1.
pub fn flat_curve(x: f32, gain: f32) -> f32 {
    let s = x.clamp(0.0, 1.0) * gain;
    let r = s * (1.0 + s / (gain * gain)) / (1.0 + s);
    let y = srgb_oetf(r.clamp(0.0, 1.0));
    if x >= 1.0 {
        return 1.0; // exact white at clip; float rounding must not leave 0.9999999
    }
    let lifted = y + SHADOW_LIFT * y * (1.0 - y).powi(3);
    lifted.clamp(0.0, 1.0)
}

/// Linear multiplier mapping the raw's tones onto the embedded preview's.
/// Both slices are linear luma (raw: 1.0 = clip; preview: 0..1) and must be on
/// the same grid (same crop, orientation and size): the ratio is per pixel, so
/// misaligned images give a wrong gain. Mismatched lengths are unusable and
/// return `FALLBACK_GAIN`. Takes the median of the
/// preview/raw ratio over pixels whose preview lies in the midtone band
/// (`BAND_LO..=BAND_HI`, below `PREVIEW_CLIP`), clamped to `GAIN_MIN..=GAIN_MAX`.
/// No pixels in the band -> `FALLBACK_GAIN`; band pixels but all-black raw ->
/// `GAIN_MAX`.
pub fn exposure_gain(raw_luma: &[f32], preview_luma_lin: &[f32]) -> f32 {
    if raw_luma.len() != preview_luma_lin.len() {
        return FALLBACK_GAIN;
    }
    let mut in_band = 0usize;
    let mut ratios: Vec<f32> = Vec::new();
    for (&r, &p) in raw_luma.iter().zip(preview_luma_lin) {
        if (BAND_LO..=BAND_HI).contains(&p) && p < PREVIEW_CLIP {
            in_band += 1;
            if r > 0.0 {
                ratios.push(p / r);
            }
        }
    }
    if in_band == 0 {
        return FALLBACK_GAIN;
    }
    if ratios.is_empty() {
        return GAIN_MAX;
    }
    ratios.sort_by(f32::total_cmp);
    ratios[ratios.len() / 2].clamp(GAIN_MIN, GAIN_MAX)
}

/// ACES-RGC compression of one distance `d` (0 = on the achromatic axis,
/// 1 = on the gamut edge): identity below the threshold, smooth above, with
/// `GAMUT_LIMIT` mapped to 1.
fn compress_distance(d: f32) -> f32 {
    let (t, l, p) = (GAMUT_THRESHOLD, GAMUT_LIMIT, GAMUT_POWER);
    if d <= t {
        return d;
    }
    let scale = (l - t) / (((1.0 - t) / (l - t)).powf(-p) - 1.0).powf(1.0 / p);
    let x = d - t;
    t + x / (1.0 + (x / scale).powf(p)).powf(1.0 / p)
}

/// Soft gamut compression for linear sRGB that may be negative or > 1.
/// The achromatic axis is the peak channel (so the light's peak is kept and
/// negatives do not collapse to luma); each channel's relative distance below
/// it is soft-compressed (no plateau at the edge, hue order kept, greys
/// untouched). A peak above 1 is then scaled to 1 and blended toward white by
/// (peak-1)/(peak-min), so a colour over clip on every channel is neutral
/// white and a near-clip colour desaturates rather than hue-shifting by
/// clipping. Output is in 0..=1.
pub fn gamut_compress(rgb: [f32; 3]) -> [f32; 3] {
    let ach = rgb[0].max(rgb[1]).max(rgb[2]);
    if ach <= 0.0 {
        return [0.0; 3];
    }
    let c = rgb.map(|v| {
        let d = (ach - v) / ach;
        if d <= GAMUT_THRESHOLD {
            v // untouched (exact, no round-trip drift)
        } else {
            ach - compress_distance(d) * ach
        }
    });
    let c = c.map(|v| v.max(0.0));
    if ach <= 1.0 {
        return c.map(|v| v.min(1.0));
    }
    let min = c[0].min(c[1]).min(c[2]);
    let t = if ach - min < 1e-6 {
        1.0
    } else {
        ((ach - 1.0) / (ach - min)).clamp(0.0, 1.0)
    };
    c.map(|v| (v / ach * (1.0 - t) + t).clamp(0.0, 1.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    const GAINS: [f32; 3] = [1.44, 4.0, 16.0];

    fn srgb_eotf(v: f32) -> f32 {
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    }

    #[test]
    fn curve_is_monotone_and_hits_white_only_at_clip() {
        for g in GAINS {
            let mut prev = flat_curve(0.0, g);
            for i in 1..=256 {
                let y = flat_curve(i as f32 / 256.0, g);
                assert!(y > prev, "g={g} i={i}: {y} <= {prev}");
                prev = y;
            }
            assert_eq!(flat_curve(1.0, g), 1.0);
            assert!(flat_curve(0.999, g) < 1.0, "g={g}");
            assert_eq!(flat_curve(0.0, g), 0.0);
        }
    }

    #[test]
    fn curve_lifts_shadows() {
        for g in GAINS {
            for i in 1..=64 {
                let x = i as f32 / 256.0;
                let s = x * g;
                let base = srgb_oetf(s * (1.0 + s / (g * g)) / (1.0 + s));
                assert!(flat_curve(x, g) > base, "g={g} x={x}");
            }
        }
    }

    #[test]
    fn gain_is_one_for_identical_images() {
        let img: Vec<f32> = (1..=200).map(|i| i as f32 / 400.0).collect();
        let g = exposure_gain(&img, &img);
        assert!((g - 1.0).abs() < 1e-4, "{g}");
    }

    #[test]
    fn gain_matches_low_key_scene() {
        // 70% of samples in [2^-10, 2^-6], 30% in [2^-6, 1], log-uniform.
        let n = 10_000;
        let raw: Vec<f32> = (0..n)
            .map(|i| {
                let u = (i as f32 + 0.5) / n as f32;
                let e = if u < 0.7 {
                    -10.0 + 4.0 * (u / 0.7)
                } else {
                    -6.0 + 6.0 * ((u - 0.7) / 0.3)
                };
                2f32.powf(e)
            })
            .collect();
        let preview: Vec<f32> = raw
            .iter()
            .map(|&r| {
                let v = srgb_oetf((r * 4.0).min(1.0));
                srgb_eotf(((v - 0.08) / 0.92).clamp(0.0, 1.0))
            })
            .collect();
        let g = exposure_gain(&raw, &preview);
        let third = 2f32.powf(1.0 / 3.0);
        eprintln!("low-key gain = {g}");
        assert!((4.0 / third..=4.0 * third).contains(&g), "{g}");
    }

    #[test]
    fn gain_matches_normal_scene() {
        let n = 5_000;
        let raw: Vec<f32> = (0..n)
            .map(|i| 0.02 + 0.58 * (i as f32 + 0.5) / n as f32)
            .collect();
        let preview: Vec<f32> = raw.iter().map(|&r| r * 2.0).collect();
        let g = exposure_gain(&raw, &preview);
        let third = 2f32.powf(1.0 / 3.0);
        eprintln!("normal gain = {g}");
        assert!((2.0 / third..=2.0 * third).contains(&g), "{g}");
    }

    #[test]
    fn gain_with_mismatched_lengths_is_the_fallback() {
        let raw = vec![0.1f32; 100];
        let preview = vec![0.2f32; 99];
        assert_eq!(exposure_gain(&raw, &preview), FALLBACK_GAIN);
        assert_eq!(exposure_gain(&preview, &raw), FALLBACK_GAIN);
    }

    #[test]
    fn gain_clamps() {
        let black = vec![0.0f32; 100];
        let mid = vec![0.5f32; 100];
        assert_eq!(exposure_gain(&black, &mid), GAIN_MAX);
        let raw: Vec<f32> = (1..=100).map(|i| i as f32 / 100.0).collect();
        let dark: Vec<f32> = raw.iter().map(|r| r * 0.01).collect();
        assert!(exposure_gain(&raw, &dark) >= GAIN_MIN);
    }

    #[test]
    fn gamut_compress_keeps_neutral_and_hue() {
        for v in [0.0, 0.3, 1.0] {
            assert_eq!(gamut_compress([v; 3]), [v; 3]);
        }
        for rgb in [[1.4, 0.2, -0.3], [-0.2, 0.9, 1.6], [1.4, 0.5, 0.1]] {
            let out = gamut_compress(rgb);
            assert!(out.iter().all(|c| (0.0..=1.0).contains(c)), "{out:?}");
            for (a, b) in [(0, 1), (1, 2), (0, 2)] {
                assert_eq!(rgb[a] > rgb[b], out[a] > out[b], "{rgb:?} -> {out:?}");
            }
        }
        // In-gamut, moderately saturated colours are untouched.
        assert_eq!(gamut_compress([0.2, 0.5, 0.8]), [0.2, 0.5, 0.8]);
    }

    #[test]
    fn gamut_compress_has_no_plateau_at_the_edge() {
        // Walk a blue channel from inside the gamut to past the edge: each
        // step must still change the output (no flat patch / slope break).
        let mut prev = f32::MAX;
        for i in 0..=11 {
            let blue = 0.5 - 0.05 * i as f32; // 0.5 .. -0.05, distance 0..1.1
            let out = gamut_compress([0.5, 0.5, blue]);
            assert!(out[2] < prev, "step {i}: {} !< {prev}", out[2]);
            prev = out[2];
        }
    }

    #[test]
    fn gamut_compress_keeps_a_saturated_blues_peak() {
        let out = gamut_compress([0.011, -0.057, 1.0]);
        assert_eq!(out[2], 1.0);
        assert!(out[0] > 0.0 && out[1] >= 0.0 && out[0] > out[1], "{out:?}");
        // Faint negatives in a lifted shadow must not collapse to black.
        let out = gamut_compress([0.002, -0.003, 0.002]);
        assert!(out[0] > 0.0 && out[2] > 0.0, "{out:?}");
    }

    #[test]
    fn gamut_compress_renders_over_clip_as_neutral_white() {
        assert_eq!(gamut_compress([1.8, 1.0, 1.4]), [1.0; 3]);
        assert_eq!(gamut_compress([1.5, 1.5, 1.5]), [1.0; 3]);
        // Near-clip magenta: desaturates toward white but keeps its hue order.
        let out = gamut_compress([1.1, 0.1, 1.05]);
        assert!(out[0] >= out[2] && out[2] > out[1], "{out:?}");
        assert!(out[1] > 0.1 && out[1] < 0.6, "{out:?}");
    }

    #[test]
    fn gain_follows_midtones_of_a_shouldered_preview() {
        // Preview = a camera-style rolled-off render of the raw at gain G.
        // Developing with the estimated gain must land within 1/3 stop of the
        // preview over the preview's midtone pixels.
        let raw: Vec<f32> = (0..4000)
            .map(|i| 2f32.powf(-10.0 + 10.0 * (i as f32 + 0.5) / 4000.0))
            .collect();
        for g in [1.44f32, 4.0, 16.0] {
            let preview: Vec<f32> = raw.iter().map(|&r| srgb_eotf(flat_curve(r, g))).collect();
            let est = exposure_gain(&raw, &preview);
            let mut errs: Vec<f32> = raw
                .iter()
                .zip(&preview)
                .filter(|&(_, &p)| (0.05..0.5).contains(&p))
                .map(|(&r, &p)| (srgb_eotf(flat_curve(r, est)) / p).log2())
                .collect();
            errs.sort_by(f32::total_cmp);
            let med = errs[errs.len() / 2];
            eprintln!("shouldered G={g}: est={est} midtone err={med:+.3} stops");
            assert!(med.abs() <= 1.0 / 3.0, "G={g} est={est} err={med}");
        }
    }
}
