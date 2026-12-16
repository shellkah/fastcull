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
/// Upper percentiles (of the unclipped pixels) matched between raw and preview.
/// The median alone under-exposed a low-key stage shot by ~1 stop (spec §6.5):
/// the preview crushes its toe and rolls off its highlights, so the lower
/// percentiles read a ratio well below the camera's real gain; only the upper
/// ones are trustworthy.
const MATCH_PERCENTILES: [f32; 3] = [0.90, 0.95, 0.98];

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

fn percentile(sorted: &[f32], p: f32) -> f32 {
    let i = ((sorted.len() - 1) as f32 * p).round() as usize;
    sorted[i]
}

/// Linear multiplier mapping the raw's tones onto the embedded preview's.
/// Both slices are pixel-aligned linear luma (raw: 1.0 = clip; preview: 0..1);
/// if lengths differ the common prefix is used. Pixels whose preview is
/// clipped are dropped, then the ratio of several upper percentiles of raw vs
/// preview is taken and the median ratio returned, clamped to
/// `GAIN_MIN..=GAIN_MAX`. No usable pixels → `FALLBACK_GAIN`.
pub fn exposure_gain(raw_luma: &[f32], preview_luma_lin: &[f32]) -> f32 {
    let (mut raw, mut prev): (Vec<f32>, Vec<f32>) = raw_luma
        .iter()
        .zip(preview_luma_lin)
        .filter(|&(_, &p)| p < PREVIEW_CLIP)
        .map(|(&r, &p)| (r, p))
        .unzip();
    if raw.is_empty() {
        return FALLBACK_GAIN;
    }
    raw.sort_by(f32::total_cmp);
    prev.sort_by(f32::total_cmp);
    let mut ratios: Vec<f32> = MATCH_PERCENTILES
        .iter()
        .filter_map(|&p| {
            let (r, v) = (percentile(&raw, p), percentile(&prev, p));
            (r > 0.0 && v > 0.0).then(|| v / r)
        })
        .collect();
    if ratios.is_empty() {
        // Raw all black (can't scale up meaningfully) or preview all black.
        return if raw.iter().all(|&r| r <= 0.0) {
            GAIN_MAX
        } else {
            GAIN_MIN
        };
    }
    ratios.sort_by(f32::total_cmp);
    ratios[ratios.len() / 2].clamp(GAIN_MIN, GAIN_MAX)
}

/// Soft gamut compression for linear sRGB that may be negative or > 1.
/// Out-of-gamut colours are pulled toward the grey of equal luma just far
/// enough to fit (hue order kept, greys untouched) instead of clipping each
/// channel independently, which would shift hue. Output is in 0..=1.
pub fn gamut_compress(rgb: [f32; 3]) -> [f32; 3] {
    let luma = 0.2126 * rgb[0] + 0.7152 * rgb[1] + 0.0722 * rgb[2];
    let l = luma.clamp(0.0, 1.0);
    // Largest k in 0..=1 such that l + k*(c - l) stays inside 0..=1 per channel.
    let mut k = 1.0f32;
    for c in rgb {
        let d = c - l;
        if d > 0.0 && l + d > 1.0 {
            k = k.min((1.0 - l) / d);
        } else if d < 0.0 && l + d < 0.0 {
            k = k.min(l / -d);
        }
    }
    if k >= 1.0 {
        return rgb.map(|c| c.clamp(0.0, 1.0)); // already in gamut: exact passthrough
    }
    rgb.map(|c| (l + k * (c - l)).clamp(0.0, 1.0))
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
        // In-gamut colours are untouched.
        assert_eq!(gamut_compress([0.2, 0.5, 0.8]), [0.2, 0.5, 0.8]);
    }
}
