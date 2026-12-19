//! RAW develop engine (GUI-free). This module owns the two safety rails every
//! rawler call goes through: `guarded` (panic boundary) and `pool` (dedicated,
//! bounded rayon pool).

use std::any::Any;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use rawler::decoders::{Decoder, RawDecodeParams, WellKnownIFD};
use rawler::imgop::sensor::Demosaic;
use rawler::imgop::sensor::bayer::ppg::PPGDemosaic;
use rawler::imgop::sensor::xtrans::bilinear::XTransBilinearDemosaic;
use rawler::imgop::sensor::xtrans::markesteijn::XTransMarkesteijnDemosaic;
use rawler::imgop::{Dim2, Point, Rect};
use rawler::pixarray::PixF32;
use rawler::rawimage::{RawImage, RawImageData, RawPhotometricInterpretation};
use rawler::rawsource::RawSource;
use rawler::{CFA, RawlerError};
use rayon::prelude::*;

use crate::decode::{
    DecodeError, DecodedImage, MAX_DECODE_PIXELS, TargetSize, apply_orientation, decompress_scaled,
    fit_dims, resize_rgba,
};
use bin::Levels;
use colour::{Colour, ToneLut};

pub mod bin;
mod colour;
mod header;
pub mod look;

/// Run `f`, turning a panic (rawler can panic on malformed files) into
/// `DecodeError::Decode` carrying the panic message.
pub fn guarded<T>(f: impl FnOnce() -> Result<T, DecodeError>) -> Result<T, DecodeError> {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(r) => r,
        Err(payload) => Err(DecodeError::Decode(panic_message(payload.as_ref()))),
    }
}

fn panic_message(payload: &(dyn Any + Send)) -> String {
    let msg = payload
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic".to_string());
    format!("RAW decode panicked: {msg}")
}

/// The dedicated pool rawler runs in: `max(available_parallelism - 2, 1)` threads,
/// leaving cores for the UI and the JPEG pipeline.
pub fn pool() -> &'static rayon::ThreadPool {
    static POOL: OnceLock<rayon::ThreadPool> = OnceLock::new();
    POOL.get_or_init(|| {
        let n = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);
        rayon::ThreadPoolBuilder::new()
            .num_threads(n.saturating_sub(2).max(1))
            .thread_name(|i| format!("develop-{i}"))
            .build()
            .expect("develop thread pool")
    })
}

/// Full-resolution develops run one at a time (spec §5, §6.13): each holds a few
/// hundred MB of float buffers.
static FULL_DEVELOP: Mutex<()> = Mutex::new(());

/// Reject a RAW whose declared size exceeds the decode bomb guard
/// (`decode::MAX_DECODE_PIXELS`), before its pixel data is decoded.
pub fn check_dims(w: usize, h: usize) -> Result<(), DecodeError> {
    match w.checked_mul(h) {
        Some(pixels) if pixels <= MAX_DECODE_PIXELS => Ok(()),
        _ => Err(DecodeError::Decode(format!(
            "RAW dimensions {w}x{h} exceed the decode limit ({MAX_DECODE_PIXELS} pixels)"
        ))),
    }
}

/// A developed image and the size a `Full` develop of its RAW returns.
pub type Developed = (DecodedImage, (u32, u32));

/// Develop the RAW at `path` (see [`develop_with_source_dims`]), dropping the
/// full-size dims. At most one `Full` develop runs at a time: the call blocks
/// its thread until the one running finishes. Never call it from a
/// develop-pool worker.
pub fn develop(path: &Path, target: TargetSize) -> Result<DecodedImage, DecodeError> {
    develop_with_source_dims(path, target).map(|(image, _)| image)
}

/// Develop the RAW at `path` into straight RGBA8, oriented like the camera's JPEG,
/// with the flat neutral look. `Fit(w, h)` bins the sensor data (no demosaic) and
/// fits the result in the box; `Full` demosaics at the crop's full size, one at a
/// time. The second value is the size a `Full` develop returns (rawler's crop after
/// orientation), even for `Fit`: zoom geometry needs it. `Scaled(_)` is
/// `Unsupported`. A file rawler can't read, a truncated file or an unknown camera is
/// an `Err`, never a panic.
///
/// At most one `Full` develop runs at a time: the call blocks its thread until
/// the one running finishes, then takes 1-2 s itself (see
/// [`develop_with_source_dims_while`] to give up on a stale one). Never call it
/// from a develop-pool worker ([`pool`]): it runs its work in that pool.
pub fn develop_with_source_dims(
    path: &Path,
    target: TargetSize,
) -> Result<(DecodedImage, (u32, u32)), DecodeError> {
    develop_path_with(path, target, XTRANS_FULL, &|| true)
        .map(|r| r.expect("a develop that is always wanted is never abandoned"))
}

/// [`develop_with_source_dims`] that gives up once the result is no longer
/// wanted: `still_wanted` is asked before the file is read, again once the
/// develop holds its turn (a `Full` develop waits for the one running), and
/// between its decode and its demosaic or resize. `Ok(None)` means abandoned.
/// Same rules: at most one `Full` at a time, the call blocks its thread, and
/// never call it from a develop-pool worker. A `Full` develop for the app
/// should come through here, so that a stale one waiting its turn doesn't
/// hold a decode worker for seconds.
pub fn develop_with_source_dims_while(
    path: &Path,
    target: TargetSize,
    still_wanted: &(dyn Fn() -> bool + Sync),
) -> Result<Option<Developed>, DecodeError> {
    develop_path_with(path, target, XTRANS_FULL, still_wanted)
}

/// Demosaic used for X-Trans `Full` develops.
#[derive(Clone, Copy, Debug)]
enum XTransFull {
    Markesteijn,
    #[allow(dead_code)] // measured against Markesteijn by the timing test
    Bilinear,
}

const XTRANS_FULL: XTransFull = XTransFull::Markesteijn;

fn develop_path_with(
    path: &Path,
    target: TargetSize,
    xtrans: XTransFull,
    still_wanted: &(dyn Fn() -> bool + Sync),
) -> Result<Option<Developed>, DecodeError> {
    debug_assert!(
        pool().current_thread_index().is_none(),
        "develop called from a develop-pool worker"
    );
    let fit = match target {
        TargetSize::Fit(w, h) => Some((w, h)),
        TargetSize::Full => None,
        TargetSize::Scaled(_) => return Err(DecodeError::Unsupported),
    };
    if !still_wanted() {
        return Ok(None);
    }
    // Read, never mmap: a file shrinking under a mapping is a SIGBUS no panic
    // boundary catches.
    let data = Arc::new(std::fs::read(path).map_err(DecodeError::Io)?);
    // Taken on the calling thread, never inside the pool: a pool worker blocked
    // on it could be the one the holder's own parallel work is waiting for. A
    // panic in a previous holder doesn't disable full develops.
    let _one_at_a_time = fit
        .is_none()
        .then(|| FULL_DEVELOP.lock().unwrap_or_else(PoisonError::into_inner));
    if !still_wanted() {
        return Ok(None);
    }
    guarded(|| pool().install(|| develop_bytes(data, fit, xtrans, still_wanted)))
}

fn rawler_error(e: RawlerError) -> DecodeError {
    match e {
        RawlerError::Unsupported { .. } => DecodeError::Unsupported,
        RawlerError::DecoderFailed(m) => DecodeError::Decode(m),
    }
}

/// The CFA layouts this engine develops: one sample per pixel, R/G/B only, as a
/// 2x2 Bayer or 6x6 X-Trans repeat. Anything else (LinearRaw DNGs, four-colour
/// CFAs, Fuji's rotated SuperCCD) is `Unsupported`: the caller keeps the preview.
fn supported_cfa(raw: &RawImage) -> Result<CFA, DecodeError> {
    let RawPhotometricInterpretation::Cfa(config) = &raw.photometric else {
        return Err(DecodeError::Unsupported);
    };
    let cfa = &config.cfa;
    let shape = (cfa.width, cfa.height);
    if raw.cpp != 1
        || raw.fuji_rotation_width.is_some()
        || !cfa.is_rgb()
        || !(shape == (2, 2) || shape == (6, 6))
    {
        return Err(DecodeError::Unsupported);
    }
    Ok(cfa.clone())
}

/// The final crop rawler reports (crop, else active area, else the whole
/// sensor), checked to lie inside the sample buffer.
fn crop_area(raw: &RawImage) -> Result<Rect, DecodeError> {
    let area = raw
        .crop_area
        .or(raw.active_area)
        .unwrap_or_else(|| Rect::new(Point::zero(), Dim2::new(raw.width, raw.height)));
    let len = match &raw.data {
        RawImageData::Integer(v) => v.len(),
        RawImageData::Float(v) => v.len(),
    };
    bin::check_area(len, (raw.width, raw.height), area)?;
    Ok(area)
}

/// EXIF orientation (1..=8) of the shot; rawler only sets `RawImage::orientation`
/// for DNG, so the EXIF value comes first.
fn orientation_of(decoder: &dyn Decoder, src: &RawSource, raw: &RawImage) -> u16 {
    let exif = decoder
        .raw_metadata(src, &RawDecodeParams::default())
        .ok()
        .and_then(|md| md.exif.orientation)
        .filter(|o| (1..=8).contains(o));
    exif.unwrap_or_else(|| match raw.orientation.to_u16() {
        o @ 1..=8 => o,
        _ => 1,
    })
}

/// Second line of the decode bomb guard, after `header::check_declared_sizes`:
/// the size rawler's decoder itself will use. DNG: the whole buffer for its raw
/// IFD (rawler's DNG decoder ignores `dummy` and would decode). Others: a
/// `dummy` decode, which parses headers but already reserves the declared
/// buffer, so it is only safe for sizes the header pre-check has seen.
fn check_declared_dims(decoder: &dyn Decoder, src: &RawSource) -> Result<(), DecodeError> {
    if let Some(ifd) = decoder.ifd(WellKnownIFD::Raw).map_err(rawler_error)? {
        return header::check_plain_image(&ifd);
    }
    let probe = decoder
        .raw_image(src, &RawDecodeParams::default(), true)
        .map_err(rawler_error)?;
    check_dims(probe.width, probe.height)
}

/// The first half of every develop: the RAW decoded and checked, its crop
/// binned to linear sRGB, and the shot's exposure gain.
struct Binned {
    raw: RawImage,
    cfa: CFA,
    area: Rect,
    levels: Levels,
    colour: Colour,
    orientation: u16,
    /// The binned crop, interleaved linear sRGB, `dims` in sensor orientation.
    lin: Vec<f32>,
    dims: (usize, usize),
    gain: f32,
}

fn bin_and_match(data: Arc<Vec<u8>>) -> Result<Binned, DecodeError> {
    let src = RawSource::new_from_shared_vec(data.clone());
    // Declared sizes, from the header bytes alone, before rawler allocates for any.
    header::check_declared_sizes(&src)?;
    let decoder = rawler::get_decoder(&src).map_err(rawler_error)?;
    check_declared_dims(decoder.as_ref(), &src)?;

    // The camera preview (for the exposure match) decodes beside the RAW. The
    // decoder moves into its closure (it is `Send`, not `Sync`) and drops there.
    let (raw, preview) = rayon::join(
        move || -> Result<(RawImage, u16), DecodeError> {
            let raw = decoder
                .raw_image(&src, &RawDecodeParams::default(), false)
                .map_err(rawler_error)?;
            check_dims(raw.width, raw.height)?;
            let orientation = orientation_of(decoder.as_ref(), &src, &raw);
            Ok((raw, orientation))
        },
        || guarded(|| Ok(camera_preview(&data))).ok().flatten(),
    );
    let (raw, orientation) = raw?;
    drop(data);

    let cfa = supported_cfa(&raw)?;
    let area = crop_area(&raw)?;
    let levels = Levels::of(&raw)?;
    let colour = Colour::of(&raw)?;

    // Binned, linear sRGB: the whole fit develop, and the raw side of the gain.
    let (mut lin, dims) = match &raw.data {
        RawImageData::Integer(v) => bin_cfa(v, &raw, area, &levels, &cfa)?,
        RawImageData::Float(v) => bin_cfa(v, &raw, area, &levels, &cfa)?,
    };
    lin.par_chunks_mut(3).for_each(|px| {
        let out = colour.linear([px[0], px[1], px[2]]);
        px.copy_from_slice(&out);
    });
    // The preview (a full-size RGB image for most non-RAF formats) is done with
    // here: it must not live on through a full-size demosaic.
    let gain = exposure_gain(&lin, dims, preview.as_ref());
    drop(preview);
    Ok(Binned {
        raw,
        cfa,
        area,
        levels,
        colour,
        orientation,
        lin,
        dims,
        gain,
    })
}

fn develop_bytes(
    data: Arc<Vec<u8>>,
    fit: Option<(u32, u32)>,
    xtrans: XTransFull,
    still_wanted: &(dyn Fn() -> bool + Sync),
) -> Result<Option<Developed>, DecodeError> {
    let binned = bin_and_match(data)?;
    // The decode is done; the demosaic (Full) or the resize (Fit) is next.
    if !still_wanted() {
        return Ok(None);
    }
    let Binned {
        raw,
        cfa,
        area,
        levels,
        colour,
        orientation,
        lin,
        dims: (bw, bh),
        gain,
    } = binned;
    let rotates = matches!(orientation, 5..=8);
    let (cw, ch) = (area.d.w as u32, area.d.h as u32);
    let source_dims = if rotates { (ch, cw) } else { (cw, ch) };
    let lut = ToneLut::new(gain);

    let image = match fit {
        Some((fw, fh)) => {
            drop(raw);
            let rgba = encode_rgba(lin.par_chunks(3).map(|px| [px[0], px[1], px[2]]), &lut);
            let binned = DecodedImage {
                w: bw as u32,
                h: bh as u32,
                rgba,
            };
            // Box in sensor orientation, as decode.rs's fit: never upscale.
            let (bx, by) = if rotates { (fh, fw) } else { (fw, fh) };
            let (tw, th) = fit_dims((bw as u32, bh as u32), (bx, by));
            resize_rgba(binned, tw, th)?
        }
        None => {
            drop(lin);
            let rgb = demosaic_full(raw, area, &levels, &cfa, xtrans)?;
            let rgba = encode_rgba(rgb.data.par_iter().map(|&px| colour.linear(px)), &lut);
            DecodedImage { w: cw, h: ch, rgba }
        }
    };
    let (rgba, w, h) = apply_orientation(image.rgba, image.w, image.h, orientation);
    Ok(Some((DecodedImage { w, h, rgba }, source_dims)))
}

/// Bin the crop by the CFA's block: 2x2 for Bayer, 3x3 for X-Trans.
fn bin_cfa<T: Copy + Into<f32> + Sync>(
    data: &[T],
    raw: &RawImage,
    area: Rect,
    levels: &Levels,
    cfa: &CFA,
) -> Result<(Vec<f32>, (usize, usize)), DecodeError> {
    if cfa.width == 6 {
        bin::bin_xtrans_3x3(data, raw.width, raw.height, area, levels, cfa)
    } else {
        bin::bin_bayer_2x2(data, raw.width, raw.height, area, levels, cfa)
    }
}

/// Demosaic the crop at full size into camera RGB (level-scaled, 1.0 = clip). The
/// RAW's sample buffer is dropped as soon as it is scaled.
fn demosaic_full(
    raw: RawImage,
    area: Rect,
    levels: &Levels,
    cfa: &CFA,
    xtrans: XTransFull,
) -> Result<rawler::pixarray::Color2D<f32, 3>, DecodeError> {
    let dims = (raw.width, raw.height);
    let scaled = match &raw.data {
        RawImageData::Integer(v) => bin::scaled_area(v, dims, area, levels)?,
        RawImageData::Float(v) => bin::scaled_area(v, dims, area, levels)?,
    };
    let colors = match &raw.photometric {
        RawPhotometricInterpretation::Cfa(config) => config.colors.clone(),
        _ => return Err(DecodeError::Unsupported),
    };
    drop(raw);
    let pixels = PixF32::new_with(scaled, area.d.w, area.d.h);
    let cfa = cfa.shift(area.p.x, area.p.y);
    let roi = Rect::new(Point::zero(), Dim2::new(area.d.w, area.d.h));
    Ok(if cfa.width == 6 {
        match xtrans {
            XTransFull::Markesteijn => {
                XTransMarkesteijnDemosaic::new_pass_1().demosaic(&pixels, &cfa, &colors, roi)
            }
            XTransFull::Bilinear => {
                XTransBilinearDemosaic::new().demosaic(&pixels, &cfa, &colors, roi)
            }
        }
    } else {
        PPGDemosaic::new().demosaic(&pixels, &cfa, &colors, roi)
    })
}

/// Linear sRGB pixels (in order) through the tone LUT into opaque RGBA8.
fn encode_rgba(pixels: impl IndexedParallelIterator<Item = [f32; 3]>, lut: &ToneLut) -> Vec<u8> {
    let mut rgba = vec![0u8; pixels.len() * 4];
    rgba.par_chunks_mut(4).zip(pixels).for_each(|(out, px)| {
        out[0] = lut.encode(px[0]);
        out[1] = lut.encode(px[1]);
        out[2] = lut.encode(px[2]);
        out[3] = 255;
    });
    rgba
}

/// Long side of the grid the binned develop and the camera preview are compared on.
const GAIN_GRID: usize = 96;

/// The gain that brings the develop's midtones to the camera preview's: matched
/// in linear light (`look::exposure_gain`), then as rendered through the tone
/// curve (`look::rendered_gain`). Both images are resampled onto one coarse
/// grid over their whole frame, in sensor orientation (cameras store the
/// preview unrotated, like the sensor data). Without a preview:
/// `look::FALLBACK_GAIN`.
fn exposure_gain(lin: &[f32], (bw, bh): (usize, usize), preview: Option<&Preview>) -> f32 {
    let Some(p) = preview else {
        return look::FALLBACK_GAIN;
    };
    let grid = gain_grid((bw, bh), (p.w, p.h));
    let raw = colour::linear_rgb_grid(lin, bw, bh, grid);
    let raw_luma: Vec<f32> = raw.iter().map(|&c| colour::luma(c)).collect();
    let preview_luma = colour::srgb8_luma_grid(&p.px, p.channels, p.w, p.h, grid);
    let gain = look::exposure_gain(&raw_luma, &preview_luma);
    look::rendered_gain(&raw, &preview_luma, gain)
}

/// Grid of at most `GAIN_GRID` cells on the long side, keeping the binned image's
/// aspect, with no more cells than either image has pixels.
fn gain_grid((bw, bh): (usize, usize), (pw, ph): (usize, usize)) -> (usize, usize) {
    let cap_w = bw.min(pw).max(1);
    let cap_h = bh.min(ph).max(1);
    if bw >= bh {
        let gw = GAIN_GRID.min(cap_w);
        let gh = (gw * bh).div_ceil(bw).clamp(1, cap_h);
        (gw, gh)
    } else {
        let gh = GAIN_GRID.min(cap_h);
        let gw = (gh * bw).div_ceil(bh).clamp(1, cap_w);
        (gw, gh)
    }
}

/// A camera preview's pixels as decoded (8-bit sRGB, 3 or 4 channels), in sensor
/// orientation.
struct Preview {
    w: usize,
    h: usize,
    channels: usize,
    px: Vec<u8>,
}

/// The camera's embedded preview: RAF through its zero-copy JPEG at 1/8, other
/// formats through rawler. `None` when there is none or it doesn't decode.
fn camera_preview(data: &Arc<Vec<u8>>) -> Option<Preview> {
    if let Some(jpeg) = crate::raw::embedded_jpeg(data) {
        let img = decompress_scaled(jpeg, 8).ok()?;
        return Some(Preview {
            w: img.w as usize,
            h: img.h as usize,
            channels: 4,
            px: img.rgba,
        });
    }
    let src = RawSource::new_from_shared_vec(data.clone());
    let decoder = rawler::get_decoder(&src).ok()?;
    let img = decoder
        .preview_image(&src, &RawDecodeParams::default())
        .ok()??;
    let (w, h) = (img.width() as usize, img.height() as usize);
    check_dims(w, h).ok()?;
    // No copy when the preview already is 8-bit RGB (rawler's JPEG previews are).
    let px = img.into_rgb8().into_raw();
    (w > 0 && h > 0).then_some(Preview {
        w,
        h,
        channels: 3,
        px,
    })
}

/// A non-RAF RAW's embedded camera preview as straight RGBA8 (stored
/// orientation) with the shot's EXIF orientation (1..=8, else 1). `Unsupported`
/// for a file rawler doesn't recognise or one with no preview. Runs the header
/// pre-check, then rawler, inside the panic boundary and the develop pool; the
/// bytes (the whole file, read) are never mapped, and rawler takes them
/// without a copy.
pub(crate) fn camera_preview_rgba(data: Vec<u8>) -> Result<(DecodedImage, u16), DecodeError> {
    let data = Arc::new(data);
    guarded(|| {
        pool().install(|| {
            let src = RawSource::new_from_shared_vec(data);
            header::check_declared_sizes(&src)?;
            let decoder = rawler::get_decoder(&src).map_err(rawler_error)?;
            let img = decoder
                .preview_image(&src, &RawDecodeParams::default())
                .map_err(rawler_error)?
                .ok_or(DecodeError::Unsupported)?;
            let (w, h) = (img.width() as usize, img.height() as usize);
            check_dims(w, h)?;
            if w == 0 || h == 0 {
                return Err(DecodeError::Decode("empty camera preview".into()));
            }
            let orientation = decoder
                .raw_metadata(&src, &RawDecodeParams::default())
                .ok()
                .and_then(|md| md.exif.orientation)
                .filter(|o| (1..=8).contains(o))
                .unwrap_or(1);
            let rgba = img.into_rgba8().into_raw();
            Ok((
                DecodedImage {
                    w: w as u32,
                    h: h as u32,
                    rgba,
                },
                orientation,
            ))
        })
    })
}

/// rawler's EXIF block for a RAW's bytes (the whole file, read, taken without
/// a copy; header pre-check first), inside the panic boundary and the develop
/// pool. Any failure is an `Err`.
pub(crate) fn raw_exif(data: Vec<u8>) -> Result<rawler::exif::Exif, DecodeError> {
    let data = Arc::new(data);
    guarded(|| {
        pool().install(|| {
            let src = RawSource::new_from_shared_vec(data);
            header::check_declared_sizes(&src)?;
            let decoder = rawler::get_decoder(&src).map_err(rawler_error)?;
            let md = decoder
                .raw_metadata(&src, &RawDecodeParams::default())
                .map_err(rawler_error)?;
            Ok(md.exif)
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guarded_turns_panic_into_decode_error() {
        let r = guarded(|| -> Result<(), DecodeError> { panic!("x") });
        match r {
            Err(DecodeError::Decode(m)) => assert!(m.contains('x'), "{m}"),
            other => panic!("expected Decode error, got {other:?}"),
        }
    }

    #[test]
    fn guarded_passes_results_through() {
        assert_eq!(guarded(|| Ok(3)).unwrap(), 3);
    }

    #[test]
    fn pool_is_bounded() {
        let n = std::thread::available_parallelism().unwrap().get();
        let t = pool().current_num_threads();
        assert!((1..=n).contains(&t));
    }

    // ---- develop(): synthetic fixtures (CI) ----

    use crate::decode::apply_orientation;
    use crate::develop::look::flat_curve;
    use std::path::PathBuf;

    const FIT: TargetSize = TargetSize::Fit(1600, 1000);

    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name)
    }

    fn write_temp(name: &str, bytes: &[u8]) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).unwrap();
        (dir, path)
    }

    fn rgb_at(img: &DecodedImage, x: usize, y: usize) -> [u8; 3] {
        let i = (y * img.w as usize + x) * 4;
        [img.rgba[i], img.rgba[i + 1], img.rgba[i + 2]]
    }

    /// The pixel at (u, v) of the unoriented crop (0..1 each), found in an image
    /// developed with EXIF `orientation` 1 or 6.
    fn sample(img: &DecodedImage, orientation: u16, u: f32, v: f32) -> [u8; 3] {
        let (u, v) = match orientation {
            6 => (1.0 - v, u),
            _ => (u, v),
        };
        rgb_at(
            img,
            (u * img.w as f32) as usize,
            (v * img.h as f32) as usize,
        )
    }

    /// The synthetic DNG's quadrants (see tests/fixtures/README.md) come out as
    /// designed; returns the developed grey.
    fn check_quadrants(img: &DecodedImage, orientation: u16) -> u8 {
        let grey = sample(img, orientation, 0.25, 0.25);
        assert!(
            grey[0].abs_diff(grey[1]) <= 2 && grey[2].abs_diff(grey[1]) <= 2,
            "grey patch not neutral: {grey:?}"
        );
        // The preview is the raw pushed one stop: the brightness match must find gain 2.
        let want = (flat_curve(0.1, 2.0) * 255.0).round() as u8;
        assert!(grey[1].abs_diff(want) <= 3, "grey {grey:?}, want ~{want}");
        for (u, v) in [(0.75, 0.25), (0.25, 0.75)] {
            let px = sample(img, orientation, u, v);
            assert!(
                px.iter().all(|&c| c >= 254),
                "clipped patch at ({u},{v}) not white: {px:?}"
            );
        }
        let red = sample(img, orientation, 0.75, 0.75);
        assert!(
            red[0] > red[1].saturating_add(60) && red[1].abs_diff(red[2]) <= 6,
            "red patch: {red:?}"
        );
        grey[1]
    }

    fn check_synthetic(name: &str, orientation: u16, full_dims: (u32, u32)) {
        let path = fixture(name);
        let (fit, source_dims) = develop_with_source_dims(&path, FIT).unwrap();
        assert_eq!(source_dims, full_dims);
        let full = develop(&path, TargetSize::Full).unwrap();
        assert_eq!((full.w, full.h), full_dims);
        assert_eq!(full.rgba.len(), (full.w * full.h * 4) as usize);
        assert_eq!(fit.rgba.len(), (fit.w * fit.h * 4) as usize);
        // Fit bins the crop (no upscale): a half (Bayer) or a third (X-Trans) of Full.
        let div = if name.contains("xtrans") { 3 } else { 2 };
        assert!(
            fit.w.abs_diff(full.w / div) <= 1 && fit.h.abs_diff(full.h / div) <= 1,
            "fit {}x{} vs full {}x{}",
            fit.w,
            fit.h,
            full.w,
            full.h
        );
        let g_fit = check_quadrants(&fit, orientation);
        let g_full = check_quadrants(&full, orientation);
        // One exposure gain per shot: Fit and Full agree.
        assert!(
            g_fit.abs_diff(g_full) <= 2,
            "fit grey {g_fit} vs full {g_full}"
        );
    }

    #[test]
    fn develop_synthetic_dng_bayer_portrait() {
        // 224x148 crop, EXIF orientation 6: develops portrait.
        check_synthetic("synthetic_bayer.dng", 6, (148, 224));
    }

    #[test]
    fn develop_synthetic_dng_xtrans() {
        check_synthetic("synthetic_xtrans.dng", 1, (224, 148));
    }

    #[test]
    fn develop_rejects_non_raw() {
        // A JPEG renamed .NEF: Err, never a panic.
        let jpeg = std::fs::read(fixture("orientation_6.jpg")).unwrap();
        let (_dir, path) = write_temp("photo.NEF", &jpeg);
        assert!(develop(&path, FIT).is_err());
        assert!(develop(&path, TargetSize::Full).is_err());
    }

    #[test]
    fn develop_rejects_truncated_raw() {
        let dng = std::fs::read(fixture("synthetic_bayer.dng")).unwrap();
        let cut = 64 * 1024;
        assert!(dng.len() > cut, "fixture must be larger than the cut");
        let (_dir, path) = write_temp("cut.dng", &dng[..cut]);
        assert!(develop(&path, FIT).is_err());
        assert!(develop(&path, TargetSize::Full).is_err());
    }

    /// A minimal little-endian TIFF whose IFD0 holds only `Make`.
    fn tiff_with_make(make: &str) -> Vec<u8> {
        let value = format!("{make}\0");
        let mut t = b"II*\0".to_vec();
        t.extend(8u32.to_le_bytes()); // IFD0 offset
        t.extend(1u16.to_le_bytes()); // one entry
        t.extend(0x010Fu16.to_le_bytes()); // Make
        t.extend(2u16.to_le_bytes()); // ASCII
        t.extend((value.len() as u32).to_le_bytes());
        t.extend(26u32.to_le_bytes()); // value offset: 8 + 2 + 12 + 4
        t.extend(0u32.to_le_bytes()); // no next IFD
        t.extend(value.as_bytes());
        t
    }

    #[test]
    fn develop_rejects_unknown_camera() {
        let (_dir, path) = write_temp("x.nef", &tiff_with_make("NoSuchCameraMaker"));
        assert!(matches!(develop(&path, FIT), Err(DecodeError::Unsupported)));
    }

    #[test]
    fn develop_rejects_oversized_dims() {
        // Mirrors decode.rs's bomb-guard boundary: 300_020_000 px rejected,
        // exactly 300_000_000 accepted.
        match check_dims(20000, 15001) {
            Err(DecodeError::Decode(m)) => assert!(m.contains("decode limit"), "{m}"),
            other => panic!("expected a decode-limit error, got {other:?}"),
        }
        assert!(check_dims(20000, 15000).is_ok());
        assert!(check_dims(usize::MAX, 2).is_err(), "overflow must not wrap");
    }

    /// Patch the synthetic DNG's raw IFD (IFD0) ImageWidth/ImageLength.
    fn patch_dng_dims(mut dng: Vec<u8>, w: u32, h: u32) -> Vec<u8> {
        assert_eq!(&dng[..2], b"II");
        let ifd = u32::from_le_bytes(dng[4..8].try_into().unwrap()) as usize;
        let n = u16::from_le_bytes(dng[ifd..ifd + 2].try_into().unwrap()) as usize;
        let mut patched = 0;
        for e in 0..n {
            let at = ifd + 2 + e * 12;
            let tag = u16::from_le_bytes(dng[at..at + 2].try_into().unwrap());
            let typ = u16::from_le_bytes(dng[at + 2..at + 4].try_into().unwrap());
            let v = match tag {
                256 => w,
                257 => h,
                _ => continue,
            };
            assert_eq!(typ, 4, "ImageWidth/ImageLength written as LONG");
            dng[at + 8..at + 12].copy_from_slice(&v.to_le_bytes());
            patched += 1;
        }
        assert_eq!(patched, 2);
        dng
    }

    #[test]
    fn develop_rejects_oversized_dims_before_decoding() {
        // A raw IFD declaring 20000 x 15001 is refused from its header alone; rawler
        // would otherwise allocate the declared 600 MB before finding the data short.
        let dng = std::fs::read(fixture("synthetic_bayer.dng")).unwrap();
        let (_dir, path) = write_temp("huge.dng", &patch_dng_dims(dng, 20000, 15001));
        for target in [FIT, TargetSize::Full] {
            match develop(&path, target).map(|_| ()) {
                Err(DecodeError::Decode(m)) => assert!(m.contains("decode limit"), "{m}"),
                other => panic!("expected a decode-limit error, got {other:?}"),
            }
        }
    }

    #[test]
    fn develop_rejects_scaled_target() {
        let path = fixture("synthetic_bayer.dng");
        assert!(matches!(
            develop(&path, TargetSize::Scaled(2)),
            Err(DecodeError::Unsupported)
        ));
    }

    #[test]
    fn develop_missing_file_is_io() {
        let path = Path::new("/nonexistent/does/not/exist.raf");
        assert!(matches!(develop(path, FIT), Err(DecodeError::Io(_))));
    }

    #[test]
    fn full_develop_survives_a_poisoned_lock() {
        // A panic while holding the full-develop lock must not make every later
        // Full develop fail. `resume_unwind` poisons without printing a panic.
        let _ = std::thread::spawn(|| {
            let _one = FULL_DEVELOP.lock().unwrap_or_else(PoisonError::into_inner);
            std::panic::resume_unwind(Box::new("poison"));
        })
        .join();
        assert!(FULL_DEVELOP.is_poisoned());
        assert!(develop(&fixture("synthetic_bayer.dng"), TargetSize::Full).is_ok());
    }

    #[test]
    fn unwanted_develop_does_no_work() {
        // Abandoned before the file is read: no Io error for a missing file.
        let missing = Path::new("/nonexistent/does/not/exist.raf");
        for target in [FIT, TargetSize::Full] {
            assert!(matches!(
                develop_with_source_dims_while(missing, target, &|| false),
                Ok(None)
            ));
            let fixture = fixture("synthetic_bayer.dng");
            assert!(matches!(
                develop_with_source_dims_while(&fixture, target, &|| false),
                Ok(None)
            ));
        }
        // Wanted throughout: the same develop as `develop_with_source_dims`.
        let path = fixture("synthetic_bayer.dng");
        let (img, dims) = develop_with_source_dims_while(&path, FIT, &|| true)
            .unwrap()
            .expect("wanted develop");
        assert_eq!(dims, (148, 224));
        assert_eq!(img.rgba.len(), (img.w * img.h * 4) as usize);
    }

    #[test]
    fn stale_full_develop_waiting_its_turn_is_abandoned() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let wanted = AtomicBool::new(true);
        let asked = AtomicUsize::new(0);
        let still_wanted = || {
            asked.fetch_add(1, Ordering::SeqCst);
            wanted.load(Ordering::SeqCst)
        };
        let path = fixture("synthetic_bayer.dng");
        // Another Full develop holds the turn while this one is asked for.
        let turn = FULL_DEVELOP.lock().unwrap_or_else(PoisonError::into_inner);
        let result = std::thread::scope(|s| {
            let waiting = s.spawn(|| {
                develop_with_source_dims_while(&path, TargetSize::Full, &still_wanted)
                    .map(|r| r.is_some())
            });
            // Wanted when it started; the user moves on while it waits.
            while asked.load(Ordering::SeqCst) == 0 {
                std::thread::yield_now();
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
            wanted.store(false, Ordering::SeqCst);
            drop(turn);
            waiting.join().unwrap()
        });
        assert!(matches!(result, Ok(false)), "{result:?}");
        // Asked before reading the file and once it held the turn, never after.
        assert_eq!(asked.load(Ordering::SeqCst), 2);
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "develop-pool worker")]
    fn develop_from_a_pool_worker_is_a_bug() {
        let _ = pool().install(|| develop(&fixture("synthetic_bayer.dng"), FIT));
    }

    #[test]
    fn develop_unwanted_after_its_decode_is_abandoned() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let path = fixture("synthetic_bayer.dng");
        for target in [FIT, TargetSize::Full] {
            // Wanted at the start and at its turn; not once the decode is done.
            let asked = AtomicUsize::new(0);
            let still_wanted = || asked.fetch_add(1, Ordering::SeqCst) < 2;
            let r = develop_with_source_dims_while(&path, target, &still_wanted);
            assert!(matches!(r, Ok(None)), "{target:?}");
            assert_eq!(asked.load(Ordering::SeqCst), 3);
        }
    }

    // ---- real cameras: #[ignore], FASTCULL_RAW_SAMPLES=<dir> ----

    /// The RAWs in `FASTCULL_RAW_SAMPLES` (symlinks followed, non-RAW files
    /// skipped), or none with a note when it is unset.
    fn samples() -> Vec<PathBuf> {
        let Some(dir) = std::env::var_os("FASTCULL_RAW_SAMPLES") else {
            eprintln!("FASTCULL_RAW_SAMPLES is unset: no samples to develop");
            return Vec::new();
        };
        let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
            .expect("FASTCULL_RAW_SAMPLES must be a readable directory")
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| std::fs::metadata(p).is_ok_and(|m| m.is_file()))
            .filter(|p| {
                p.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| crate::raw::preview_supported(&e.to_ascii_lowercase()))
            })
            .collect();
        files.sort();
        assert!(!files.is_empty(), "no RAW files in {dir:?}");
        files
    }

    fn name(p: &Path) -> String {
        p.file_name().unwrap().to_string_lossy().into_owned()
    }

    /// What rawler itself says about a sample: crop size and EXIF orientation.
    fn rawler_facts(data: &[u8]) -> ((u32, u32), u16) {
        let src = rawler::rawsource::RawSource::new_from_slice(data);
        let dec = rawler::get_decoder(&src).unwrap();
        let params = rawler::decoders::RawDecodeParams::default();
        let raw = dec.raw_image(&src, &params, true).unwrap();
        let crop = raw
            .crop_area
            .or(raw.active_area)
            .map(|r| (r.d.w as u32, r.d.h as u32))
            .unwrap_or((raw.width as u32, raw.height as u32));
        let md = dec.raw_metadata(&src, &params).unwrap();
        let orientation = md.exif.orientation.unwrap_or(1);
        (crop, orientation)
    }

    /// The camera preview as oriented RGBA8.
    fn oriented_preview(data: &[u8], orientation: u16) -> DecodedImage {
        let p = camera_preview(&Arc::new(data.to_vec())).expect("sample has a camera preview");
        let rgba: Vec<u8> = if p.channels == 4 {
            p.px
        } else {
            p.px.as_chunks::<3>()
                .0
                .iter()
                .flat_map(|&[r, g, b]| [r, g, b, 255])
                .collect()
        };
        let (rgba, w, h) = apply_orientation(rgba, p.w as u32, p.h as u32, orientation);
        DecodedImage { w, h, rgba }
    }

    /// Median, 25th and 75th percentile of the developed/preview luma ratio in
    /// stops, over cells whose preview is a midtone (spec §9: within ~1/3 stop).
    fn midtone_error(dev: &DecodedImage, preview: &DecodedImage) -> (f32, f32, f32) {
        let gw = 96usize.min(dev.w as usize).min(preview.w as usize);
        let gh = ((gw as f32 * dev.h as f32 / dev.w as f32).round() as usize)
            .clamp(1, (dev.h as usize).min(preview.h as usize));
        let d = colour::srgb8_luma_grid(&dev.rgba, 4, dev.w as usize, dev.h as usize, (gw, gh));
        let p = colour::srgb8_luma_grid(
            &preview.rgba,
            4,
            preview.w as usize,
            preview.h as usize,
            (gw, gh),
        );
        band_error(&d, &p)
    }

    /// Median, 25th and 75th percentile, in stops, of `dev / preview` (linear
    /// luma, one grid) over the cells whose preview is a midtone.
    fn band_error(dev: &[f32], preview: &[f32]) -> (f32, f32, f32) {
        let mut errs: Vec<f32> = dev
            .iter()
            .zip(preview)
            .filter(|&(&dv, &pv)| (0.05..=0.5).contains(&pv) && dv > 0.0)
            .map(|(&dv, &pv)| (dv / pv).log2())
            .collect();
        if errs.is_empty() {
            return (f32::NAN, f32::NAN, f32::NAN);
        }
        errs.sort_by(f32::total_cmp);
        let q = |f: f32| errs[((errs.len() - 1) as f32 * f) as usize];
        (q(0.5), q(0.25), q(0.75))
    }

    /// The shot's exposure gain, and the midtone error before the tone curve:
    /// the binned linear develop times the gain against the preview's linear
    /// luma, on the gain's own grid (sensor orientation).
    fn gain_and_pre_curve_error(data: &[u8]) -> (f32, (f32, f32, f32)) {
        let b = guarded(|| pool().install(|| bin_and_match(Arc::new(data.to_vec())))).unwrap();
        let p = camera_preview(&Arc::new(data.to_vec())).expect("sample has a camera preview");
        let (bw, bh) = b.dims;
        let grid = gain_grid(b.dims, (p.w, p.h));
        let dev: Vec<f32> = colour::linear_rgb_grid(&b.lin, bw, bh, grid)
            .into_iter()
            .map(|c| colour::luma(c) * b.gain)
            .collect();
        let preview = colour::srgb8_luma_grid(&p.px, p.channels, p.w, p.h, grid);
        (b.gain, band_error(&dev, &preview))
    }

    fn write_jpeg(dir: &Path, file: String, img: &DecodedImage) {
        let image = turbojpeg::Image {
            pixels: img.rgba.as_slice(),
            width: img.w as usize,
            pitch: img.w as usize * 4,
            height: img.h as usize,
            format: turbojpeg::PixelFormat::RGBA,
        };
        let jpeg = turbojpeg::compress(image, 92, turbojpeg::Subsamp::Sub2x2).unwrap();
        std::fs::write(dir.join(file), &*jpeg).unwrap();
    }

    #[test]
    #[ignore = "needs FASTCULL_RAW_SAMPLES=<dir of camera RAWs>"]
    fn develop_samples_orientation_and_size() {
        let dump = std::env::var_os("FASTCULL_DEVELOP_DUMP").map(PathBuf::from);
        if let Some(d) = &dump {
            std::fs::create_dir_all(d).unwrap();
        }
        for p in samples() {
            let data = std::fs::read(&p).unwrap();
            let (crop, orientation) = rawler_facts(&data);
            let full_dims = if (5..=8).contains(&orientation) {
                (crop.1, crop.0)
            } else {
                crop
            };
            let preview = oriented_preview(&data, orientation);

            let (fit, source_dims) = develop_with_source_dims(&p, FIT).unwrap();
            assert!(
                fit.w <= 1600 && fit.h <= 1000,
                "{}: fit {}x{}",
                name(&p),
                fit.w,
                fit.h
            );
            let aspect = |w: u32, h: u32| w as f32 / h as f32;
            let (fa, pa) = (aspect(fit.w, fit.h), aspect(preview.w, preview.h));
            assert!(
                (fa / pa - 1.0).abs() < 0.01,
                "{}: fit aspect {fa} vs preview {pa}",
                name(&p)
            );
            if let Ok(jpeg_view) = crate::decode::decode(&p, FIT) {
                // RAF today: the camera-preview view, oriented by decode.rs itself.
                let ja = aspect(jpeg_view.w, jpeg_view.h);
                assert!(
                    (fa / ja - 1.0).abs() < 0.01,
                    "{}: fit {fa} vs JPEG view {ja}",
                    name(&p)
                );
            }

            let full = develop(&p, TargetSize::Full).unwrap();
            assert_eq!(
                (full.w, full.h),
                full_dims,
                "{}: full vs rawler crop",
                name(&p)
            );
            assert_eq!(source_dims, (full.w, full.h), "{}: source dims", name(&p));

            let (med, p25, p75) = midtone_error(&fit, &preview);
            let (gain, (pre, pre25, pre75)) = gain_and_pre_curve_error(&data);
            println!(
                "{}: orientation {orientation}, fit {}x{}, full {}x{}, preview {}x{}, \
                 gain {gain:.3}, midtone error pre-curve {pre:+.2} stops (p25 {pre25:+.2}, \
                 p75 {pre75:+.2}), developed {med:+.2} stops (p25 {p25:+.2}, p75 {p75:+.2})",
                name(&p),
                fit.w,
                fit.h,
                full.w,
                full.h,
                preview.w,
                preview.h
            );
            if let Some(d) = &dump {
                let stem = p.file_stem().unwrap().to_string_lossy().into_owned();
                write_jpeg(d, format!("{stem}.develop.jpg"), &fit);
                write_jpeg(d, format!("{stem}.preview.jpg"), &preview);
            }
        }
    }

    #[test]
    #[ignore = "needs FASTCULL_RAW_SAMPLES=<dir of camera RAWs>"]
    fn develop_rejects_damaged_samples() {
        for p in samples() {
            let data = std::fs::read(&p).unwrap();
            let ext = p.extension().unwrap().to_string_lossy().into_owned();
            // Truncated: the header survives, the pixel data doesn't.
            for cut in [64 * 1024, data.len() / 2] {
                let (_dir, path) = write_temp(&format!("cut.{ext}"), &data[..cut]);
                for target in [FIT, TargetSize::Full] {
                    assert!(develop(&path, target).is_err(), "{} cut at {cut}", name(&p));
                }
            }
            // A camera rawler doesn't know: rename the model everywhere in the header.
            let src = rawler::rawsource::RawSource::new_from_slice(&data);
            let model = rawler::get_decoder(&src)
                .unwrap()
                .raw_metadata(&src, &rawler::decoders::RawDecodeParams::default())
                .unwrap()
                .model;
            let mut unknown = data.clone();
            let head = unknown.len().min(1 << 20);
            let needle = model.as_bytes();
            let mut hits = 0;
            for i in 0..head.saturating_sub(needle.len()) {
                if &unknown[i..i + needle.len()] == needle {
                    unknown[i..i + needle.len()].fill(b'Q');
                    hits += 1;
                }
            }
            if hits > 0 {
                let (_dir, path) = write_temp(&format!("unknown.{ext}"), &unknown);
                let r = develop(&path, FIT);
                println!(
                    "{}: model {model:?} renamed ({hits}x) -> {:?}",
                    name(&p),
                    r.as_ref().err()
                );
                assert!(r.is_err(), "{}: unknown camera developed", name(&p));
            }
            // Absurd declared size in the field rawler sizes its raw buffer from:
            // refused from the header. Were the pre-check missing, rawler's own
            // allocation of 400000 x 400000 samples would abort this process.
            let mut huge = data.clone();
            let field = patch_raw_size(&mut huge);
            let (_dir, path) = write_temp(&format!("huge.{ext}"), &huge);
            for target in [FIT, TargetSize::Full] {
                let r = develop(&path, target).map(|_| ());
                println!("{}: {field} -> {r:?}", name(&p));
                assert!(
                    matches!(&r, Err(DecodeError::Decode(m)) if m.contains("decode limit")),
                    "{}: absurd {field} not refused: {r:?}",
                    name(&p)
                );
            }
        }
    }

    /// Patch the raw image size a sample declares to 400000 x 400000 (65535 x
    /// 65535 where the field is 16-bit) in the header field rawler's decoder
    /// sizes its buffer from; returns which field.
    fn patch_raw_size(data: &mut [u8]) -> &'static str {
        use rawler::formats::tiff::IFD;
        use rawler::formats::tiff::reader::{GenericTiffReader, TiffReader};
        use std::io::Cursor;

        // Rewrite `tags` in the IFD at absolute `at` (big- or little-endian).
        fn patch_ifd(data: &mut [u8], at: usize, big: bool, tags: [u16; 2]) -> usize {
            let u16_at = |d: &[u8], i: usize| {
                let b = [d[i], d[i + 1]];
                if big {
                    u16::from_be_bytes(b)
                } else {
                    u16::from_le_bytes(b)
                }
            };
            let mut patched = 0;
            for e in 0..u16_at(data, at) as usize {
                let rec = at + 2 + e * 12;
                if !tags.contains(&u16_at(data, rec)) {
                    continue;
                }
                let typ = u16_at(data, rec + 2);
                let v = &mut data[rec + 8..rec + 12];
                match typ {
                    3 if big => v[..2].copy_from_slice(&u16::MAX.to_be_bytes()),
                    3 => v[..2].copy_from_slice(&u16::MAX.to_le_bytes()),
                    4 if big => v.copy_from_slice(&400_000u32.to_be_bytes()),
                    4 => v.copy_from_slice(&400_000u32.to_le_bytes()),
                    t => panic!("size tag of type {t}"),
                }
                patched += 1;
            }
            patched
        }

        if data.starts_with(b"FUJIFILM") {
            // The Fuji raw IFD's RawImageFullWidth/Height.
            let base = u32::from_be_bytes(data[100..104].try_into().unwrap());
            let root =
                IFD::new_root_with_correction(&mut Cursor::new(&*data), 0, base, 0, 10, &[0xF000])
                    .unwrap();
            // rawler files the sub-IFD under its entry's type (13), not its tag.
            let fuji = root
                .sub_ifds()
                .values()
                .flatten()
                .find(|ifd| ifd.get_entry(0xF001u16).is_some())
                .unwrap();
            let at = (fuji.base + fuji.offset) as usize;
            let big = data[base as usize..].starts_with(b"MM");
            assert_eq!(patch_ifd(data, at, big, [0xF001, 0xF002]), 2);
            "RAF RawImageFullWidth/Height"
        } else if data.get(4..8) == Some(b"ftyp".as_slice()) {
            // CR3: the CMP1 box's frame width/height (u32 BE after 8 header bytes).
            let at = data.windows(4).position(|w| w == b"CMP1").unwrap() + 4 + 8;
            data[at..at + 4].copy_from_slice(&400_000u32.to_be_bytes());
            data[at + 4..at + 8].copy_from_slice(&400_000u32.to_be_bytes());
            "CR3 CMP1 f_width/f_height"
        } else {
            // NEF/ARW: the raw IFD (the one with a CFA pattern), ImageWidth/Length.
            let big = data.starts_with(b"MM");
            let tiff = GenericTiffReader::new(&mut Cursor::new(&*data), 0, 0, None, &[]).unwrap();
            let raw = tiff.find_first_ifd_with_tag(0x828Eu16).unwrap();
            let at = (raw.base + raw.offset) as usize;
            assert_eq!(patch_ifd(data, at, big, [0x0100, 0x0101]), 2);
            "raw IFD ImageWidth/ImageLength"
        }
    }

    #[test]
    #[ignore = "timing: run in release with FASTCULL_RAW_SAMPLES=<dir>"]
    fn develop_timing_on_samples() {
        use std::time::Instant;
        let ms = |t: Instant| t.elapsed().as_secs_f64() * 1000.0;
        println!("file\tfit cold\tfit in-pool\tfull cold\tfull in-pool\t(ms)");
        for p in samples() {
            let t = Instant::now();
            develop(&p, FIT).unwrap();
            let fit_cold = ms(t);
            let t = Instant::now();
            develop(&p, FIT).unwrap();
            let fit_warm = ms(t);
            let t = Instant::now();
            develop(&p, TargetSize::Full).unwrap();
            let full_cold = ms(t);
            let t = Instant::now();
            develop(&p, TargetSize::Full).unwrap();
            let full_warm = ms(t);
            println!(
                "{}\t{fit_cold:.0}\t{fit_warm:.0}\t{full_cold:.0}\t{full_warm:.0}",
                name(&p)
            );
            if p.extension().is_some_and(|e| e.eq_ignore_ascii_case("raf")) {
                for xtrans in [XTransFull::Markesteijn, XTransFull::Bilinear] {
                    let t = Instant::now();
                    develop_path_with(&p, TargetSize::Full, xtrans, &|| true)
                        .unwrap()
                        .unwrap();
                    println!(
                        "{}\tfull in-pool, X-Trans {xtrans:?}: {:.0}",
                        name(&p),
                        ms(t)
                    );
                }
            }
        }
    }
}
