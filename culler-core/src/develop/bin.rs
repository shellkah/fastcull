//! CFA binning for fit-size develops: every 2x2 (Bayer) or 3x3 (X-Trans) block of
//! sensor samples becomes one RGB pixel, the mean of each colour's samples in the
//! block. A 26 MP sensor bins to ~3 MP, already larger than the fit box, with no
//! demosaic and no full-resolution float buffer (spec §5, §7): the samples are read in
//! place from rawler's buffer and black/white-level scaled on the fly.

use std::cmp::Ordering;

use rawler::CFA;
use rawler::RawImage;
use rawler::imgop::Rect;
use rayon::prelude::*;

use crate::decode::DecodeError;

/// Black and white levels of a CFA raw, as repeat patterns anchored at the sensor's
/// (0, 0) sample, the way rawler reports them.
pub struct Levels {
    /// Black level per position of a `black_w` x `black_h` repeat, row-major.
    pub black: Vec<f32>,
    pub black_w: usize,
    pub black_h: usize,
    /// White level per position of the 2x2 repeat (rawler's `WhiteLevel::as_bayer_array`).
    pub white: [f32; 4],
}

impl Levels {
    /// One black and one white level for every sample.
    pub fn uniform(black: f32, white: f32) -> Self {
        Levels {
            black: vec![black],
            black_w: 1,
            black_h: 1,
            white: [white; 4],
        }
    }

    /// The levels rawler decoded for `raw` (a one-sample-per-pixel CFA image).
    pub(crate) fn of(raw: &RawImage) -> Result<Self, DecodeError> {
        let b = &raw.blacklevel;
        if b.cpp != 1 || b.width == 0 || b.height == 0 || b.levels.len() != b.width * b.height {
            return Err(DecodeError::Decode(format!("unusable black level: {b:?}")));
        }
        if raw.whitelevel.0.is_empty() {
            return Err(DecodeError::Decode("missing white level".into()));
        }
        Ok(Levels {
            black: b.as_vec(),
            black_w: b.width,
            black_h: b.height,
            white: raw.whitelevel.as_bayer_array(),
        })
    }

    /// (black, 1 / (white - black)) for every position of the combined repeat of
    /// the black pattern and the 2x2 white pattern.
    fn table(&self) -> Result<LevelTable, DecodeError> {
        let pw = lcm(self.black_w, 2);
        let ph = lcm(self.black_h, 2);
        if self.black.len() != self.black_w * self.black_h || pw > 64 || ph > 64 {
            return Err(DecodeError::Decode("unusable black level pattern".into()));
        }
        let mut t = Vec::with_capacity(pw * ph);
        for r in 0..ph {
            for c in 0..pw {
                let black = self.black[(r % self.black_h) * self.black_w + c % self.black_w];
                let white = self.white[(r % 2) * 2 + c % 2];
                if white.partial_cmp(&black) != Some(Ordering::Greater) {
                    return Err(DecodeError::Decode(format!(
                        "white level {white} not above black level {black}"
                    )));
                }
                t.push((black, 1.0 / (white - black)));
            }
        }
        Ok(LevelTable {
            levels: t,
            w: pw,
            h: ph,
        })
    }
}

/// Per-sample (black, 1 / (white - black)) over a `w` x `h` repeat, row-major.
struct LevelTable {
    levels: Vec<(f32, f32)>,
    w: usize,
    h: usize,
}

fn gcd(a: usize, b: usize) -> usize {
    if b == 0 { a } else { gcd(b, a % b) }
}

fn lcm(a: usize, b: usize) -> usize {
    a / gcd(a, b) * b
}

/// Bin a Bayer CFA by 2x2 over `area` (sensor coordinates; the crop). `data` is
/// rawler's `width` x `height` sample buffer (`u16` or `f32`), `cfa` its pattern at
/// the sensor origin. Returns interleaved RGB, black/white-level scaled (0 = black,
/// 1.0 = sensor clip, per sample), and its size (`area` / 2, rounded down).
pub fn bin_bayer_2x2<T: Copy + Into<f32> + Sync>(
    data: &[T],
    width: usize,
    height: usize,
    area: Rect,
    levels: &Levels,
    cfa: &CFA,
) -> Result<(Vec<f32>, (usize, usize)), DecodeError> {
    bin_blocks(data, (width, height), area, levels, cfa, 2)
}

/// Bin an X-Trans CFA by 3x3 over `area`, like [`bin_bayer_2x2`]. The grid's phase
/// is chosen so every block holds the same mix of all three colours (the 6x6
/// pattern's quarters hold 2 R, 5 G, 2 B), dropping at most two samples at the
/// crop's top/left edge; size is about `area` / 3.
pub fn bin_xtrans_3x3<T: Copy + Into<f32> + Sync>(
    data: &[T],
    width: usize,
    height: usize,
    area: Rect,
    levels: &Levels,
    cfa: &CFA,
) -> Result<(Vec<f32>, (usize, usize)), DecodeError> {
    bin_blocks(data, (width, height), area, levels, cfa, 3)
}

/// `area` must lie inside the `width` x `height` image that `data` holds.
pub(crate) fn check_area(
    data_len: usize,
    (width, height): (usize, usize),
    area: Rect,
) -> Result<(), DecodeError> {
    let inside = width.checked_mul(height).is_some_and(|n| data_len >= n)
        && area.p.x.checked_add(area.d.w).is_some_and(|r| r <= width)
        && area.p.y.checked_add(area.d.h).is_some_and(|b| b <= height)
        && area.d.w > 0
        && area.d.h > 0;
    if inside {
        Ok(())
    } else {
        Err(DecodeError::Decode(format!(
            "crop {area:?} outside the {width}x{height} sensor data ({data_len} samples)"
        )))
    }
}

/// How many samples of each colour the `block` x `block` window at sensor (row, col) holds.
fn block_counts(cfa: &CFA, row: usize, col: usize, block: usize) -> [usize; 3] {
    let mut n = [0; 3];
    for j in 0..block {
        for i in 0..block {
            n[cfa.color_at(row + j, col + i).min(2)] += 1;
        }
    }
    n
}

/// Offset (dx, dy) < block from `area`'s corner where the block grid starts: the
/// first whose blocks all hold every colour in the same mix, else the first whose
/// blocks all hold every colour.
fn block_phase(cfa: &CFA, area: Rect, block: usize) -> Result<(usize, usize), DecodeError> {
    let mut complete = None;
    for dy in 0..block {
        for dx in 0..block {
            // Every block type of this phase: one per pattern period on each axis.
            let counts: Vec<[usize; 3]> = (0..cfa.height)
                .flat_map(|ky| (0..cfa.width).map(move |kx| (ky, kx)))
                .map(|(ky, kx)| {
                    let row = area.p.y + dy + ky * block;
                    let col = area.p.x + dx + kx * block;
                    block_counts(cfa, row, col, block)
                })
                .collect();
            if counts.iter().all(|n| n.iter().all(|&c| c > 0)) {
                if counts.iter().all(|n| *n == counts[0]) {
                    return Ok((dx, dy));
                }
                complete.get_or_insert((dx, dy));
            }
        }
    }
    complete.ok_or_else(|| {
        DecodeError::Decode(format!(
            "no {block}x{block} binning holds every colour of {cfa}"
        ))
    })
}

fn bin_blocks<T: Copy + Into<f32> + Sync>(
    data: &[T],
    (width, height): (usize, usize),
    area: Rect,
    levels: &Levels,
    cfa: &CFA,
    block: usize,
) -> Result<(Vec<f32>, (usize, usize)), DecodeError> {
    check_area(data.len(), (width, height), area)?;
    if !cfa.is_rgb() {
        return Err(DecodeError::Unsupported);
    }
    let (dx, dy) = block_phase(cfa, area, block)?;
    let (ow, oh) = ((area.d.w - dx) / block, (area.d.h - dy) / block);
    if ow == 0 || oh == 0 {
        return Err(DecodeError::Decode(format!(
            "crop {area:?} too small to bin"
        )));
    }
    let (x0, y0) = (area.p.x + dx, area.p.y + dy);

    // Per-position colour and levels over the combined repeat, extended by `block`
    // on each axis so a block's samples index it without wrapping.
    let LevelTable {
        levels: lt,
        w: lw,
        h: lh,
    } = levels.table()?;
    let (pw, ph) = (lcm(lw, cfa.width), lcm(lh, cfa.height));
    if pw > 64 || ph > 64 {
        return Err(DecodeError::Unsupported);
    }
    let (tw, th) = (pw + block, ph + block);
    let mut table = Vec::with_capacity(tw * th);
    for r in 0..th {
        for c in 0..tw {
            let (black, scale) = lt[(r % lh) * lw + c % lw];
            table.push((cfa.color_at(r, c).min(2), black, scale));
        }
    }

    let mut out = vec![0f32; ow * oh * 3];
    out.par_chunks_mut(ow * 3)
        .enumerate()
        .for_each(|(by, row_out)| {
            let r0 = y0 + by * block;
            let rm = r0 % ph;
            for (bx, px) in row_out.as_chunks_mut::<3>().0.iter_mut().enumerate() {
                let c0 = x0 + bx * block;
                let cm = c0 % pw;
                let mut sum = [0f32; 3];
                let mut n = [0u32; 3];
                for j in 0..block {
                    let src = &data[(r0 + j) * width + c0..][..block];
                    let tab = &table[(rm + j) * tw + cm..][..block];
                    for (&v, &(colour, black, scale)) in src.iter().zip(tab) {
                        sum[colour] += ((v.into() - black) * scale).clamp(0.0, 1.0);
                        n[colour] += 1;
                    }
                }
                for c in 0..3 {
                    px[c] = sum[c] / n[c] as f32;
                }
            }
        });
    Ok((out, (ow, oh)))
}

/// The `area` of a CFA as black/white-level scaled `f32` samples (0 = black,
/// 1.0 = clip): the full-size develop's demosaic input.
pub(crate) fn scaled_area<T: Copy + Into<f32> + Sync>(
    data: &[T],
    (width, height): (usize, usize),
    area: Rect,
    levels: &Levels,
) -> Result<Vec<f32>, DecodeError> {
    check_area(data.len(), (width, height), area)?;
    let LevelTable {
        levels: lt,
        w: lw,
        h: lh,
    } = levels.table()?;
    let mut out = vec![0f32; area.d.w * area.d.h];
    out.par_chunks_mut(area.d.w)
        .enumerate()
        .for_each(|(j, row_out)| {
            let r = area.p.y + j;
            let src = &data[r * width + area.p.x..][..area.d.w];
            // This row's levels, rotated so index 0 is the crop's first column.
            let row_levels: Vec<(f32, f32)> = (0..lw)
                .map(|i| lt[(r % lh) * lw + (area.p.x + i) % lw])
                .collect();
            for (o, s) in row_out.chunks_mut(lw).zip(src.chunks(lw)) {
                for ((o, &v), &(black, scale)) in o.iter_mut().zip(s).zip(&row_levels) {
                    *o = ((v.into() - black) * scale).clamp(0.0, 1.0);
                }
            }
        });
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rawler::imgop::{Dim2, Point};

    const XTRANS: &str = "GGRGGBGGBGGRBRGRBGGGBGGRGGRGGBRBGBRG";
    const PLANES: [u16; 3] = [200, 500, 800];

    /// A `w` x `h` CFA whose R, G and B samples are 200, 500 and 800, plus `black`.
    fn planes(cfa: &CFA, w: usize, h: usize, black: u16) -> Vec<u16> {
        (0..h)
            .flat_map(|y| (0..w).map(move |x| (y, x)))
            .map(|(y, x)| PLANES[cfa.color_at(y, x)] + black)
            .collect()
    }

    fn full(w: usize, h: usize) -> Rect {
        Rect::new(Point::zero(), Dim2::new(w, h))
    }

    fn assert_uniform(rgb: &[f32], want: [f32; 3]) {
        assert!(!rgb.is_empty());
        for px in rgb.as_chunks::<3>().0 {
            for c in 0..3 {
                assert!((px[c] - want[c]).abs() < 1e-6, "{px:?} != {want:?}");
            }
        }
    }

    #[test]
    fn bin_bayer_uniform_planes() {
        let cfa = CFA::new("RGGB");
        let (w, h) = (8, 6);
        let data = planes(&cfa, w, h, 0);
        let levels = Levels::uniform(0.0, 1000.0);
        let (rgb, dims) = bin_bayer_2x2(&data, w, h, full(w, h), &levels, &cfa).unwrap();
        assert_eq!(dims, (w / 2, h / 2));
        assert_eq!(rgb.len(), w / 2 * h / 2 * 3);
        assert_uniform(&rgb, [0.2, 0.5, 0.8]);
    }

    #[test]
    fn bin_xtrans_uniform_planes() {
        let cfa = CFA::new(XTRANS);
        let (w, h) = (12, 9);
        let data = planes(&cfa, w, h, 0);
        let levels = Levels::uniform(0.0, 1000.0);
        let (rgb, dims) = bin_xtrans_3x3(&data, w, h, full(w, h), &levels, &cfa).unwrap();
        assert_eq!(dims, (w / 3, h / 3));
        assert_eq!(rgb.len(), w / 3 * h / 3 * 3);
        assert_uniform(&rgb, [0.2, 0.5, 0.8]);
    }

    #[test]
    fn bin_follows_the_cfa_phase_of_an_odd_crop() {
        // A crop at an odd offset sees a shifted pattern; colours must not swap.
        let levels = Levels::uniform(100.0, 1100.0);
        let bayer = CFA::new("RGGB");
        let data = planes(&bayer, 20, 14, 100);
        let area = Rect::new(Point::new(3, 1), Dim2::new(13, 11));
        let (rgb, dims) = bin_bayer_2x2(&data, 20, 14, area, &levels, &bayer).unwrap();
        assert_eq!(dims, (6, 5));
        assert_uniform(&rgb, [0.2, 0.5, 0.8]);

        let xtrans = CFA::new(XTRANS);
        let data = planes(&xtrans, 30, 24, 100);
        let area = Rect::new(Point::new(7, 5), Dim2::new(20, 17));
        let (rgb, dims) = bin_xtrans_3x3(&data, 30, 24, area, &levels, &xtrans).unwrap();
        // At most two samples are dropped on each axis to phase the 3x3 grid.
        assert_eq!(dims, (6, 5));
        assert_uniform(&rgb, [0.2, 0.5, 0.8]);
    }

    #[test]
    fn bin_clamps_to_the_sensor_range() {
        // Samples below black or above white scale to exactly 0 and 1.
        let cfa = CFA::new("RGGB");
        let data: Vec<u16> = (0..16)
            .map(|i| match cfa.color_at(i / 4, i % 4) {
                0 => 50,   // under black
                1 => 2000, // over white
                _ => 600,
            })
            .collect();
        let levels = Levels::uniform(100.0, 1100.0);
        let (rgb, _) = bin_bayer_2x2(&data, 4, 4, full(4, 4), &levels, &cfa).unwrap();
        assert_uniform(&rgb, [0.0, 1.0, 0.5]);
    }

    #[test]
    fn bin_uses_per_position_black_levels() {
        // A 2x2 black pattern (one per Bayer site) must be subtracted per sample.
        let cfa = CFA::new("RGGB");
        let blacks = [100u16, 110, 120, 130];
        let data: Vec<u16> = (0..36)
            .map(|i| {
                let (y, x) = (i / 6, i % 6);
                PLANES[cfa.color_at(y, x)] + blacks[(y % 2) * 2 + x % 2]
            })
            .collect();
        let levels = Levels {
            black: blacks.iter().map(|&b| b as f32).collect(),
            black_w: 2,
            black_h: 2,
            white: blacks.map(|b| b as f32 + 1000.0),
        };
        let (rgb, _) = bin_bayer_2x2(&data, 6, 6, full(6, 6), &levels, &cfa).unwrap();
        assert_uniform(&rgb, [0.2, 0.5, 0.8]);
    }

    #[test]
    fn bin_rejects_an_area_outside_the_image() {
        let cfa = CFA::new("RGGB");
        let data = planes(&cfa, 8, 8, 0);
        let levels = Levels::uniform(0.0, 1000.0);
        let area = Rect::new(Point::new(4, 4), Dim2::new(8, 8));
        assert!(bin_bayer_2x2(&data, 8, 8, area, &levels, &cfa).is_err());
        assert!(bin_bayer_2x2(&data[..10], 8, 8, full(8, 8), &levels, &cfa).is_err());
    }
}
