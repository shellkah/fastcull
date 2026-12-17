//! Generator for the synthetic DNG fixtures `tests/fixtures/synthetic_{bayer,xtrans}.dng`
//! (see `tests/fixtures/README.md`). `#[ignore]`d: it rewrites committed files, so it only
//! runs on request:
//!
//! ```sh
//! cargo test -p culler-core --test make_synthetic_dng -- --ignored
//! ```
//!
//! Each file is a tiny uncompressed CFA DNG written with rawler's own DNG writer, so it goes
//! through the same rawler decoder as a camera file. The scene (in white-balanced linear
//! sRGB, 1.0 = sensor clip) has four quadrants of the default crop:
//!
//! | quadrant     | scene              | what it pins                                   |
//! |--------------|--------------------|------------------------------------------------|
//! | top-left     | grey 0.10          | neutral stays neutral; brightness matched      |
//! | top-right    | grey 4.0           | every channel clipped -> white                 |
//! | bottom-left  | grey 1.5           | green and blue clipped, red not -> still white |
//! | bottom-right | red (0.3,0.05,0.05)| red stays red (catches a CFA phase/R-B swap)   |
//!
//! The raw is that scene times the camera's neutral (AsShotNeutral 0.5, 1, 0.8), clipped to
//! the sensor range (black 512, white 16383). The colour matrix is XYZ -> sRGB (D65), so the
//! camera space is linear sRGB. The embedded preview is the camera's render of the crop:
//! the scene pushed one stop (x2), clipped, sRGB-encoded, at half size — so the develop's
//! brightness match must find a gain of 2. The default crop starts at an odd (7, 5) offset so
//! the CFA phase at the crop origin differs from the sensor's.

use std::io::Cursor;

use rawler::decoders::{Camera, Orientation, RawDecodeParams};
use rawler::dng::writer::DngWriter;
use rawler::dng::{CropMode, DNG_VERSION_V1_4, DngCompression, DngPhotometricConversion};
use rawler::imgop::xyz::{Illuminant, XYZ_TO_SRGB_D65};
use rawler::imgop::{Dim2, Point, Rect};
use rawler::pixarray::PixU16;
use rawler::rawimage::{BlackLevel, CFAConfig, RawPhotometricInterpretation, WhiteLevel};
use rawler::rawsource::RawSource;
use rawler::tags::TiffCommonTag;
use rawler::{CFA, RawImage};

const SENSOR_W: usize = 240;
const SENSOR_H: usize = 160;
const CROP: (usize, usize, usize, usize) = (7, 5, 224, 148); // x, y, w, h
const BLACK: u16 = 512;
const WHITE: u16 = 16383;
/// Camera response to a neutral (AsShotNeutral): R, G, B.
const NEUTRAL: [f32; 3] = [0.5, 1.0, 0.8];
/// The camera render pushes the raw by one stop.
const PREVIEW_PUSH: f32 = 2.0;
/// The X-M5's X-Trans layout as rawler reports it.
const XTRANS: &str = "GGRGGBGGBGGRBRGRBGGGBGGRGGRGGBRBGBRG";

/// Scene colour at crop-relative (x, y); outside the crop, a dull grey.
fn scene(x: isize, y: isize) -> [f32; 3] {
    let (_, _, cw, ch) = CROP;
    let (cw, ch) = (cw as isize, ch as isize);
    if x < 0 || y < 0 || x >= cw || y >= ch {
        return [0.05; 3];
    }
    match (x < cw / 2, y < ch / 2) {
        (true, true) => [0.1; 3],
        (false, true) => [4.0; 3],
        (true, false) => [1.5; 3],
        (false, false) => [0.3, 0.05, 0.05],
    }
}

fn srgb_oetf(l: f32) -> f32 {
    if l <= 0.003_130_8 {
        12.92 * l
    } else {
        1.055 * l.powf(1.0 / 2.4) - 0.055
    }
}

fn write_fixture(name: &str, cfa: &str, orientation: Orientation) {
    let mut cam = Camera::new();
    cam.make = "FastCull".into();
    cam.model = format!("Synthetic {name}");
    cam.clean_make = cam.make.clone();
    cam.clean_model = cam.model.clone();
    cam.cfa = CFA::new(cfa);
    cam.color_matrix
        .insert(Illuminant::D65, XYZ_TO_SRGB_D65.as_flattened().to_vec());

    let (cx, cy, cw, ch) = CROP;
    let mut pixels = vec![0u16; SENSOR_W * SENSOR_H];
    for y in 0..SENSOR_H {
        for x in 0..SENSOR_W {
            let c = cam.cfa.color_at(y, x);
            let s = scene(x as isize - cx as isize, y as isize - cy as isize);
            let v = (s[c] * NEUTRAL[c]).clamp(0.0, 1.0);
            pixels[y * SENSOR_W + x] = (BLACK as f32 + v * (WHITE - BLACK) as f32).round() as u16;
        }
    }
    let wb = [
        1.0 / NEUTRAL[0],
        1.0 / NEUTRAL[1],
        1.0 / NEUTRAL[2],
        f32::NAN,
    ];
    let photometric = RawPhotometricInterpretation::Cfa(CFAConfig::new_from_camera(&cam));
    let mut raw = RawImage::new(
        cam,
        PixU16::new_with(pixels, SENSOR_W, SENSOR_H),
        1,
        wb,
        photometric,
        Some(BlackLevel::new(&[BLACK; 4], 2, 2, 1)),
        Some(WhiteLevel::new(vec![WHITE as u32])),
        false,
    );
    raw.crop_area = Some(Rect::new(Point::new(cx, cy), Dim2::new(cw, ch)));

    // The camera's render of the crop, at half size, in sensor orientation.
    let (pw, ph) = (cw / 2, ch / 2);
    let mut preview = Vec::with_capacity(pw * ph * 3);
    for y in 0..ph {
        for x in 0..pw {
            let s = scene(2 * x as isize, 2 * y as isize);
            for v in s {
                let e = srgb_oetf((v * PREVIEW_PUSH).clamp(0.0, 1.0));
                preview.push((e * 255.0).round() as u8);
            }
        }
    }
    let preview = image::DynamicImage::ImageRgb8(
        image::RgbImage::from_raw(pw as u32, ph as u32, preview).expect("preview buffer"),
    );

    let mut buf = Cursor::new(Vec::new());
    let mut dng = DngWriter::new(&mut buf, DNG_VERSION_V1_4).expect("dng writer");
    let mut sub = dng.subframe_on_root(0);
    sub.raw_image(
        &raw,
        CropMode::Best,
        DngCompression::Uncompressed,
        DngPhotometricConversion::Original,
        0,
    )
    .expect("raw image");
    sub.finalize().expect("raw ifd");
    let mut sub = dng.subframe(1);
    sub.preview(&preview, 0.95).expect("preview");
    sub.finalize().expect("preview ifd");
    dng.load_base_tags(&raw).expect("base tags");
    dng.root_ifd_mut()
        .add_tag(TiffCommonTag::Orientation, orientation.to_u16());
    dng.close().expect("close");
    let bytes = buf.into_inner();

    // Read it back through rawler, exactly as `develop` will.
    let src = RawSource::new_from_slice(&bytes);
    let decoder = rawler::get_decoder(&src).expect("decoder");
    let params = RawDecodeParams::default();
    let back = decoder.raw_image(&src, &params, false).expect("raw back");
    assert_eq!((back.width, back.height), (SENSOR_W, SENSOR_H));
    assert_eq!(
        back.crop_area,
        Some(Rect::new(Point::new(cx, cy), Dim2::new(cw, ch)))
    );
    assert_eq!(back.orientation, orientation);
    for (c, n) in NEUTRAL.iter().enumerate() {
        assert!(
            (back.wb_coeffs[c] - 1.0 / n).abs() < 1e-3,
            "{:?}",
            back.wb_coeffs
        );
    }
    let p = decoder
        .preview_image(&src, &params)
        .expect("preview back")
        .expect("preview present");
    assert_eq!((p.width(), p.height()), (pw as u32, ph as u32));
    assert!(bytes.len() < 1024 * 1024, "fixture must stay under 1 MB");

    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(format!("synthetic_{name}.dng"));
    std::fs::write(&path, &bytes).expect("write fixture");
    println!("wrote {} ({} bytes)", path.display(), bytes.len());
}

#[test]
#[ignore = "rewrites the committed DNG fixtures"]
fn make_synthetic_dngs() {
    write_fixture("bayer", "RGGB", Orientation::Rotate90);
    write_fixture("xtrans", XTRANS, Orientation::Normal);
}
