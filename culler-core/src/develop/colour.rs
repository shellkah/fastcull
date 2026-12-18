//! The colour half of a develop, shared by the fit and full paths: white balance
//! with one clip level, camera -> sRGB matrix, gamut compression, the flat tone
//! curve as a lookup table, and the coarse luma grids the exposure gain is read from.

use rawler::RawImage;
use rawler::imgop::chromatic_adaption::adapt_bradford;
use rawler::imgop::matrix::{multiply, normalize, pseudo_inverse};
use rawler::imgop::xyz::{Illuminant, SRGB_TO_XYZ_D65};

use super::look::{flat_curve, gamut_compress};
use crate::decode::DecodeError;

/// Rec. 709 / sRGB luma weights (linear light).
const LUMA: [f32; 3] = [0.2126, 0.7152, 0.0722];

/// Tone LUT resolution: one step is ~1/4 of a 14-bit sensor's DN.
const LUT_STEPS: usize = 1 << 16;

/// Per-shot colour transform: camera RGB (black/white-level scaled, 1.0 = clip)
/// to linear sRGB in 0..=1.
pub(super) struct Colour {
    /// White balance, normalised so the smallest multiplier is 1.
    wb: [f32; 3],
    cam2rgb: [[f32; 3]; 3],
}

impl Colour {
    /// rawler's as-shot white balance and its colour matrix, picked the way rawler's
    /// own develop (`Calibrate` step) does: D65 if present, else the first of the
    /// others Bradford-adapted to D65, else identity.
    pub(super) fn of(raw: &RawImage) -> Result<Self, DecodeError> {
        let found = raw.color_matrix_find_first([
            Illuminant::D65,
            Illuminant::A,
            Illuminant::B,
            Illuminant::C,
            Illuminant::D50,
            Illuminant::D55,
            Illuminant::D75,
            Illuminant::Daylight,
            Illuminant::Flash,
        ]);
        let xyz2cam = match found {
            None => [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
            Some((illuminant, m)) => {
                // Three rows (camera R, G, B), as rawler's 3-colour path reads them;
                // a fourth row, when present, is unused.
                let Some(m) = m.get(..9) else {
                    return Err(DecodeError::Unsupported);
                };
                let m = [[m[0], m[1], m[2]], [m[3], m[4], m[5]], [m[6], m[7], m[8]]];
                if illuminant == Illuminant::D65 {
                    m
                } else {
                    adapt_bradford(&illuminant, &Illuminant::D65, &m)
                }
            }
        };
        let colour = Colour::new(raw.wb_coeffs, xyz2cam);
        if colour.cam2rgb.iter().flatten().all(|v| v.is_finite()) {
            Ok(colour)
        } else {
            Err(DecodeError::Decode("singular colour matrix".into()))
        }
    }

    pub(super) fn new(wb: [f32; 4], xyz2cam: [[f32; 3]; 3]) -> Self {
        let wb = [wb[0], wb[1], wb[2]];
        let wb = if wb.iter().all(|v| v.is_finite() && *v > 0.0) {
            let min = wb[0].min(wb[1]).min(wb[2]);
            wb.map(|v| v / min)
        } else {
            [1.0; 3]
        };
        // As rawler's map_3ch_to_rgb: rows of sRGB -> camera sum to 1, so camera
        // white (after WB) maps to sRGB white.
        let rgb2cam = normalize(multiply(&xyz2cam, &SRGB_TO_XYZ_D65));
        Colour {
            wb,
            cam2rgb: pseudo_inverse(rgb2cam),
        }
    }

    /// One pixel to linear sRGB: white balance, every channel clipped at the same
    /// level (so a clipped highlight is neutral), matrix, soft gamut compression.
    #[inline]
    pub(super) fn linear(&self, cam: [f32; 3]) -> [f32; 3] {
        let b = [0, 1, 2].map(|c| (cam[c] * self.wb[c]).clamp(0.0, 1.0));
        let m = &self.cam2rgb;
        gamut_compress([0, 1, 2].map(|r| m[r][0] * b[0] + m[r][1] * b[1] + m[r][2] * b[2]))
    }
}

/// The flat tone curve at one gain, as an 8-bit lookup over linear 0..=1.
pub(super) struct ToneLut(Vec<u8>);

impl ToneLut {
    pub(super) fn new(gain: f32) -> Self {
        let last = (LUT_STEPS - 1) as f32;
        ToneLut(
            (0..LUT_STEPS)
                .map(|i| (flat_curve(i as f32 / last, gain) * 255.0).round() as u8)
                .collect(),
        )
    }

    #[inline]
    pub(super) fn encode(&self, linear: f32) -> u8 {
        // NaN casts to index 0.
        let i = (linear.clamp(0.0, 1.0) * (LUT_STEPS - 1) as f32 + 0.5) as usize;
        self.0[i.min(LUT_STEPS - 1)]
    }
}

/// The sRGB transfer function's inverse: encoded 0..=1 to linear light.
pub(super) fn srgb_eotf(v: f32) -> f32 {
    if v <= 0.04045 {
        v / 12.92
    } else {
        ((v + 0.055) / 1.055).powf(2.4)
    }
}

/// Rec. 709 luma of linear RGB.
#[inline]
pub(super) fn luma(rgb: [f32; 3]) -> f32 {
    LUMA[0] * rgb[0] + LUMA[1] * rgb[1] + LUMA[2] * rgb[2]
}

/// Sum `value(x, y)` into the `grid` cell each pixel falls in, sampling every
/// `step`th pixel on both axes; returns the per-cell means (NaN for a cell no
/// sample fell in).
fn grid_means(
    w: usize,
    h: usize,
    (gw, gh): (usize, usize),
    value: impl Fn(usize, usize) -> [f32; 3],
) -> Vec<[f32; 3]> {
    // ~8 samples per cell and axis are plenty for a mean; big previews are sampled.
    let step = (w / (gw * 8)).min(h / (gh * 8)).max(1);
    let mut sum = vec![[0f64; 3]; gw * gh];
    let mut n = vec![0u32; gw * gh];
    for y in (0..h).step_by(step) {
        let row = y * gh / h * gw;
        for x in (0..w).step_by(step) {
            let cell = row + x * gw / w;
            let v = value(x, y);
            for c in 0..3 {
                sum[cell][c] += v[c] as f64;
            }
            n[cell] += 1;
        }
    }
    sum.iter()
        .zip(&n)
        .map(|(s, &k)| {
            if k == 0 {
                [f32::NAN; 3]
            } else {
                s.map(|s| (s / k as f64) as f32)
            }
        })
        .collect()
}

/// Mean linear RGB of an 8-bit sRGB image with `channels` = 3 or 4, over a
/// `grid` of cells spanning the whole image. Cells must not outnumber pixels on
/// either axis; large images are sampled, not read in full.
pub(super) fn srgb8_rgb_grid(
    px: &[u8],
    channels: usize,
    w: usize,
    h: usize,
    grid: (usize, usize),
) -> Vec<[f32; 3]> {
    let lut: Vec<f32> = (0..=255).map(|v| srgb_eotf(v as f32 / 255.0)).collect();
    grid_means(w, h, grid, |x, y| {
        let p = &px[(y * w + x) * channels..][..3];
        [0, 1, 2].map(|c| lut[p[c] as usize])
    })
}

/// Mean linear luma (Rec. 709 weights) of an 8-bit sRGB image, like
/// [`srgb8_rgb_grid`].
pub(super) fn srgb8_luma_grid(
    px: &[u8],
    channels: usize,
    w: usize,
    h: usize,
    grid: (usize, usize),
) -> Vec<f32> {
    let cells = srgb8_rgb_grid(px, channels, w, h, grid);
    cells.into_iter().map(luma).collect()
}

/// Mean of interleaved linear RGB over a `grid` spanning the image, like
/// [`srgb8_rgb_grid`].
pub(super) fn linear_rgb_grid(
    rgb: &[f32],
    w: usize,
    h: usize,
    grid: (usize, usize),
) -> Vec<[f32; 3]> {
    grid_means(w, h, grid, |x, y| {
        let p = &rgb[(y * w + x) * 3..][..3];
        [p[0], p[1], p[2]]
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::develop::look::flat_curve;

    /// Sony a6400 D65 XYZ -> camera matrix (Adobe DNG), a realistic non-identity case.
    const A6400: [[f32; 3]; 3] = [
        [0.5973, -0.1695, -0.0419],
        [-0.3826, 1.1797, 0.2293],
        [-0.0639, 0.1398, 0.5789],
    ];
    const WB: [f32; 4] = [2.0, 1.0, 1.5, f32::NAN];

    #[test]
    fn clipped_raw_renders_neutral_white() {
        let c = Colour::new(WB, A6400);
        // Every channel at sensor clip.
        for v in c.linear([1.0, 1.0, 1.0]) {
            assert!(v >= 0.999, "{v}");
        }
        // Green clipped; red and blue past clip once white-balanced: still white,
        // not magenta.
        for v in c.linear([0.6, 1.0, 0.8]) {
            assert!(v >= 0.999, "{v}");
        }
    }

    #[test]
    fn neutral_stays_neutral() {
        let c = Colour::new(WB, A6400);
        let out = c.linear([0.05, 0.1, 0.1 / 1.5]);
        assert!(
            (out[0] - out[1]).abs() < 1e-4 && (out[2] - out[1]).abs() < 1e-4,
            "{out:?}"
        );
        assert!((out[1] - 0.1).abs() < 1e-4, "{out:?}");
    }

    #[test]
    fn white_balance_is_normalised_to_its_smallest_multiplier() {
        // A green multiplier above red/blue (unusual, e.g. a DNG AsShotNeutral) must
        // still put the clip of every channel at 1.0.
        let c = Colour::new([0.8, 1.6, 1.2, f32::NAN], A6400);
        for v in c.linear([1.0, 1.0, 1.0]) {
            assert!(v >= 0.999, "{v}");
        }
        // NaN or non-positive white balance falls back to unity.
        let c = Colour::new([f32::NAN; 4], A6400);
        let out = c.linear([0.2, 0.2, 0.2]);
        assert!((out[0] - 0.2).abs() < 1e-4, "{out:?}");
    }

    #[test]
    fn tone_lut_matches_the_flat_curve() {
        for gain in [0.5, 1.44, 4.0, 64.0] {
            let lut = ToneLut::new(gain);
            for i in 0..=1000 {
                let x = i as f32 / 1000.0;
                let want = (flat_curve(x, gain) * 255.0).round() as i32;
                let got = lut.encode(x) as i32;
                assert!(
                    (got - want).abs() <= 1,
                    "gain {gain} x {x}: {got} vs {want}"
                );
            }
            assert_eq!(lut.encode(1.0), 255);
            assert_eq!(lut.encode(2.0), 255);
            assert_eq!(lut.encode(-1.0), 0);
            assert_eq!(lut.encode(f32::NAN), 0);
        }
    }
}
