//! Declared image sizes read from RAW headers alone, checked against the decode
//! bomb guard before rawler is asked for any image. rawler allocates `w * h`
//! from these fields before it decodes (even for a `dummy` decode), and a
//! failed allocation aborts the process: no panic boundary can catch it.
//!
//! The fields are exactly the ones rawler's decoders size their buffers from:
//! - TIFF-based (NEF, ARW, CR2, ORF, PEF, SRW, RW2, DNG, ...): every IFD rawler
//!   parses (chain, SubIFDs, EXIF), checking ImageWidth x ImageLength,
//!   TileWidth x TileLength, Panasonic's sensor size, Kodak's KDC size, and
//!   for CR2/DNG the lossless-JPEG frame size of the raw strip.
//! - RAF: the Fuji raw IFD (RawImageFullWidth x RawImageFullHeight) and the RAF
//!   directory's RawImageFullSize.
//! - CR3: every track's CMP1 frame size.
//!
//! Parsing goes through rawler's own public parsers (the same structures
//! `get_decoder` builds), reads only the file's bytes, and treats a header that
//! doesn't parse as declaring nothing: rawler then fails on it by itself.

use std::io::Cursor;

use rawler::decompressors::ljpeg::LjpegDecompressor;
use rawler::formats::bmff::Bmff;
use rawler::formats::tiff::IFD;
use rawler::formats::tiff::reader::{GenericTiffReader, TiffReader};

use super::check_dims;
use crate::decode::DecodeError;

const IMAGE_WIDTH: u16 = 0x0100;
const IMAGE_LENGTH: u16 = 0x0101;
const STRIP_OFFSETS: u16 = 0x0111;
const PANA_OFFSETS: u16 = 0x0118;
const TILE_WIDTH: u16 = 0x0142;
const TILE_LENGTH: u16 = 0x0143;
const CFA_PATTERN: u16 = 0x828E;
const CR2_ID: u16 = 0xC5D8;
/// Panasonic RW2: sensor width / height, in the raw IFD.
const PANA_WIDTH: u16 = 0x0002;
const PANA_LENGTH: u16 = 0x0003;
/// Kodak KDC: raw size minus a fixed border (rawler adds 80 x 70).
const KDC_WIDTH: u16 = 0xFD00;
const KDC_LENGTH: u16 = 0xFD01;
/// Fuji raw IFD (0xF000) and its full raw size.
const FUJI_IFD: u16 = 0xF000;
const FUJI_FULL_WIDTH: u16 = 0xF001;
const FUJI_FULL_HEIGHT: u16 = 0xF002;
/// CR2 parses this Kodak sub-IFD too.
const KODAK_IFD: u16 = 33424;
/// RAF directory tag holding [height, width].
const RAF_FULL_SIZE: u16 = 0x0100;
/// Fixed RAF header positions of the Fuji raw IFD and the RAF directory.
const RAF_FUJI_IFD_PTR: usize = 100;
const RAF_DIRECTORY_PTR: usize = 92;
/// rawler refuses RAF directories with more entries.
const RAF_MAX_ENTRIES: u32 = 4000;
/// Deeper SubIFD nesting than any camera writes.
const MAX_DEPTH: usize = 8;

/// Reject `data` when its header declares an image larger than
/// `MAX_DECODE_PIXELS`. Formats not listed in the module docs pass: rawler's
/// `dummy` probe is their only check.
pub(super) fn check_declared_sizes(data: &[u8]) -> Result<(), DecodeError> {
    if data.starts_with(b"FUJIFILM") {
        check_raf(data)
    } else if data.get(4..8) == Some(b"ftyp".as_slice()) {
        check_bmff(data)
    } else if data.starts_with(b"II") || data.starts_with(b"MM") {
        check_tiff(data)
    } else {
        Ok(())
    }
}

fn check_tiff(data: &[u8]) -> Result<(), DecodeError> {
    let Ok(tiff) = GenericTiffReader::new(&mut Cursor::new(data), 0, 0, None, &[KODAK_IFD]) else {
        return Ok(());
    };
    tiff.chains()
        .iter()
        .try_for_each(|ifd| check_ifd_tree(data, ifd, 0))
}

fn check_raf(data: &[u8]) -> Result<(), DecodeError> {
    // The Fuji raw IFD: a TIFF at the offset stored in the RAF header.
    if let Some(base) = be_u32(data, RAF_FUJI_IFD_PTR)
        && let Ok(root) =
            IFD::new_root_with_correction(&mut Cursor::new(data), 0, base, 0, 10, &[FUJI_IFD])
    {
        check_ifd_tree(data, &root, 0)?;
    }
    // The RAF directory: big-endian (tag u16, length u16, data) records.
    let Some(dir) = be_u32(data, RAF_DIRECTORY_PTR) else {
        return Ok(());
    };
    let mut at = dir as usize;
    let Some(count) = be_u32(data, at).filter(|&n| n <= RAF_MAX_ENTRIES) else {
        return Ok(());
    };
    at += 4;
    for _ in 0..count {
        let (Some(tag), Some(len)) = (be_u16(data, at), be_u16(data, at + 2)) else {
            break;
        };
        at += 4;
        if tag == RAF_FULL_SIZE
            && len >= 4
            && let (Some(h), Some(w)) = (be_u16(data, at), be_u16(data, at + 2))
        {
            check_dims(w as usize, h as usize)?;
        }
        at += len as usize;
    }
    Ok(())
}

fn check_bmff(data: &[u8]) -> Result<(), DecodeError> {
    let Ok(bmff) = Bmff::new(Cursor::new(data)) else {
        return Ok(());
    };
    for trak in &bmff.filebox.moov.traks {
        let craw = trak.mdia.minf.stbl.stsd.craw.as_ref();
        if let Some(cmp1) = craw.and_then(|craw| craw.cmp1.as_ref()) {
            check_dims(cmp1.f_width as usize, cmp1.f_height as usize)?;
        }
    }
    Ok(())
}

/// Check one IFD and every IFD below it.
fn check_ifd_tree(data: &[u8], ifd: &IFD, depth: usize) -> Result<(), DecodeError> {
    if depth > MAX_DEPTH {
        return Ok(());
    }
    check_ifd(data, ifd)?;
    for sub in ifd.sub_ifds().values().flatten().chain(&ifd.chain) {
        check_ifd_tree(data, sub, depth + 1)?;
    }
    Ok(())
}

fn check_ifd(data: &[u8], ifd: &IFD) -> Result<(), DecodeError> {
    let value = |tag: u16| {
        ifd.get_entry(tag)
            .and_then(|e| e.value.get_usize(0).ok().flatten())
    };
    let pair = |w: u16, h: u16| match (value(w), value(h)) {
        (Some(w), Some(h)) => check_dims(w, h),
        _ => Ok(()),
    };
    pair(IMAGE_WIDTH, IMAGE_LENGTH)?;
    pair(TILE_WIDTH, TILE_LENGTH)?;
    pair(FUJI_FULL_WIDTH, FUJI_FULL_HEIGHT)?;
    if let (Some(w), Some(h)) = (value(KDC_WIDTH), value(KDC_LENGTH)) {
        check_dims(w.saturating_add(80), h.saturating_add(70))?;
    }
    // Panasonic's tags 2/3 only mean a size in a raw IFD (one with strips).
    if ifd.get_entry(STRIP_OFFSETS).is_some() || ifd.get_entry(PANA_OFFSETS).is_some() {
        pair(PANA_WIDTH, PANA_LENGTH)?;
    }
    // CR2 sizes its raw buffer from the strip's lossless-JPEG frame header
    // (width x components x height), not from the IFD. It picks the raw IFD by
    // these tags alone (whatever the Compression tag says), so check the same.
    if ifd.get_entry(CR2_ID).is_some() || ifd.get_entry(CFA_PATTERN).is_some() {
        let strip = value(STRIP_OFFSETS).and_then(|off| data.get(off..));
        if let Some(strip) = strip.filter(|s| s.starts_with(&[0xFF, 0xD8]))
            && let Ok(ljpeg) = LjpegDecompressor::new(strip)
        {
            check_dims(ljpeg.width(), ljpeg.height())?;
        }
    }
    Ok(())
}

fn be_u32(data: &[u8], at: usize) -> Option<u32> {
    let b = data.get(at..at.checked_add(4)?)?;
    Some(u32::from_be_bytes(b.try_into().ok()?))
}

fn be_u16(data: &[u8], at: usize) -> Option<u16> {
    let b = data.get(at..at.checked_add(2)?)?;
    Some(u16::from_be_bytes(b.try_into().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A TIFF entry: tag, type (3 SHORT, 4 LONG), one value. `u32::MAX` stands
    /// for the offset of the tail bytes; a type 2 (ASCII) entry is the tail.
    type E = (u16, u16, u32);

    /// A little-endian TIFF whose IFD0 holds `ifd0` plus a SubIFDs pointer to
    /// one sub-IFD holding `sub` (when non-empty), then `tail` bytes.
    fn tiff(ifd0: &[E], sub: &[E], tail: &[u8]) -> Vec<u8> {
        let mut ifd0 = ifd0.to_vec();
        let ifd_len = |n: usize| 2 + n * 12 + 4;
        let n0 = ifd0.len() + usize::from(!sub.is_empty());
        let sub_at = 8 + ifd_len(n0);
        let tail_at = sub_at
            + if sub.is_empty() {
                0
            } else {
                ifd_len(sub.len())
            };
        if !sub.is_empty() {
            ifd0.push((0x014A, 4, sub_at as u32)); // SubIFDs
        }
        ifd0.sort_by_key(|e| e.0);
        let mut t = b"II*\0".to_vec();
        t.extend(8u32.to_le_bytes());
        for entries in [&ifd0[..], sub].into_iter().filter(|e| !e.is_empty()) {
            t.extend((entries.len() as u16).to_le_bytes());
            for &(tag, typ, v) in entries {
                let v = if v == u32::MAX || typ == 2 {
                    tail_at as u32
                } else {
                    v
                };
                let count = if typ == 2 { tail.len() as u32 } else { 1 };
                t.extend(tag.to_le_bytes());
                t.extend(typ.to_le_bytes());
                t.extend(count.to_le_bytes());
                match typ {
                    3 => t.extend([(v as u16).to_le_bytes(), [0, 0]].concat()),
                    _ => t.extend(v.to_le_bytes()),
                }
            }
            t.extend(0u32.to_le_bytes());
        }
        t.extend(tail);
        t
    }

    fn rejected(data: &[u8]) -> bool {
        match check_declared_sizes(data) {
            Err(DecodeError::Decode(m)) => m.contains("decode limit"),
            _ => false,
        }
    }

    const MAKE_ONLY: &[E] = &[(0x010F, 2, 0)];
    const NIKON: &[u8] = b"NIKON CORPORATION\0";

    #[test]
    fn tiff_image_size_in_a_sub_ifd() {
        // NEF/ARW keep the raw IFD under SubIFDs.
        let huge = tiff(
            MAKE_ONLY,
            &[(IMAGE_WIDTH, 4, 400_000), (IMAGE_LENGTH, 4, 400_000)],
            &[],
        );
        assert!(rejected(&huge));
        let fine = tiff(
            MAKE_ONLY,
            &[(IMAGE_WIDTH, 4, 6000), (IMAGE_LENGTH, 4, 4000)],
            &[],
        );
        assert!(check_declared_sizes(&fine).is_ok());
        // Exactly at the limit passes; one row over doesn't.
        let at = tiff(
            &[(IMAGE_WIDTH, 4, 20000), (IMAGE_LENGTH, 4, 15000)],
            &[],
            &[],
        );
        assert!(check_declared_sizes(&at).is_ok());
        let over = tiff(
            &[(IMAGE_WIDTH, 4, 20000), (IMAGE_LENGTH, 4, 15001)],
            &[],
            &[],
        );
        assert!(rejected(&over));
    }

    #[test]
    fn tiff_tile_and_vendor_sizes() {
        let tiles = tiff(
            &[(TILE_WIDTH, 4, 70_000), (TILE_LENGTH, 4, 70_000)],
            &[],
            &[],
        );
        assert!(rejected(&tiles));
        // RW2: tags 2/3 in a raw IFD.
        let rw2 = &[
            (STRIP_OFFSETS, 4, 8),
            (PANA_WIDTH, 3, 65535),
            (PANA_LENGTH, 3, 65535),
        ];
        assert!(rejected(&tiff(rw2, &[], &[])));
        // ...but not in an IFD without image data (GPS-style tags 2/3).
        let gps = &[(PANA_WIDTH, 3, 65535), (PANA_LENGTH, 3, 65535)];
        assert!(check_declared_sizes(&tiff(gps, &[], &[])).is_ok());
        let kdc = &[(KDC_WIDTH, 4, 60_000), (KDC_LENGTH, 4, 60_000)];
        assert!(rejected(&tiff(kdc, &[], &[])));
    }

    /// A lossless-JPEG header: SOI, SOF3 (14 bit, `h` x `w`, one component), SOS.
    fn ljpeg(w: u16, h: u16) -> Vec<u8> {
        let mut j = vec![0xFF, 0xD8, 0xFF, 0xC3, 0x00, 0x0B, 14];
        j.extend(h.to_be_bytes());
        j.extend(w.to_be_bytes());
        j.extend([1, 1, 0x11, 0]);
        j.extend([0xFF, 0xDA, 0x00, 0x08, 1, 1, 0x00, 1, 0, 0]);
        j.extend([0u8; 64]);
        j
    }

    #[test]
    fn cr2_lossless_jpeg_frame_size() {
        // The raw strip's SOF3 declares 65535 x 65535: rawler would allocate that.
        let raw = |w, h| {
            let ifd = &[
                (0x0103, 3, 6),               // Compression: old-style JPEG
                (STRIP_OFFSETS, 4, u32::MAX), // patched to the tail
                (CR2_ID, 3, 1),
            ];
            tiff(ifd, &[], &ljpeg(w, h))
        };
        assert!(rejected(&raw(65535, 65535)));
        assert!(check_declared_sizes(&raw(6000, 4000)).is_ok());
    }

    /// A RAF: header pointers at 92 (directory) and 100 (Fuji raw IFD).
    fn raf(full_size: Option<(u16, u16)>, fuji: Option<(u32, u32)>) -> Vec<u8> {
        let mut r = b"FUJIFILMCCD-RAW 0201FF383501".to_vec();
        r.resize(160, 0);
        if let Some((w, h)) = full_size {
            let dir = r.len() as u32;
            r[92..96].copy_from_slice(&dir.to_be_bytes());
            r.extend(1u32.to_be_bytes());
            r.extend(RAF_FULL_SIZE.to_be_bytes());
            r.extend(4u16.to_be_bytes());
            r.extend(h.to_be_bytes());
            r.extend(w.to_be_bytes());
        }
        if let Some((w, h)) = fuji {
            // Big-endian TIFF: root IFD with 0xF000 -> sub-IFD with 0xF001/0xF002.
            let base = r.len() as u32;
            r[100..104].copy_from_slice(&base.to_be_bytes());
            let mut t = b"MM\0*".to_vec();
            t.extend(8u32.to_be_bytes());
            t.extend(1u16.to_be_bytes());
            t.extend([FUJI_IFD.to_be_bytes(), 4u16.to_be_bytes()].concat());
            t.extend(1u32.to_be_bytes());
            t.extend(26u32.to_be_bytes()); // sub-IFD, relative to `base`
            t.extend(0u32.to_be_bytes());
            t.extend(2u16.to_be_bytes());
            for (tag, v) in [(FUJI_FULL_WIDTH, w), (FUJI_FULL_HEIGHT, h)] {
                t.extend([tag.to_be_bytes(), 4u16.to_be_bytes()].concat());
                t.extend(1u32.to_be_bytes());
                t.extend(v.to_be_bytes());
            }
            t.extend(0u32.to_be_bytes());
            r.extend(t);
        }
        r
    }

    #[test]
    fn raf_directory_and_fuji_ifd_sizes() {
        assert!(rejected(&raf(Some((60000, 60000)), None)));
        assert!(rejected(&raf(None, Some((400_000, 400_000)))));
        assert!(check_declared_sizes(&raf(Some((6384, 4182)), Some((6384, 4182)))).is_ok());
    }

    /// `develop` on these bytes fails on the declared size, for Fit and Full.
    fn develop_rejects(name: &str, bytes: &[u8]) {
        use crate::decode::TargetSize;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).unwrap();
        for target in [TargetSize::Fit(1600, 1000), TargetSize::Full] {
            match crate::develop::develop(&path, target).map(|_| ()) {
                Err(DecodeError::Decode(m)) => assert!(m.contains("decode limit"), "{name}: {m}"),
                other => panic!("{name}: expected a decode-limit error, got {other:?}"),
            }
        }
    }

    #[test]
    fn develop_checks_declared_sizes_before_rawler() {
        // A Nikon-made TIFF whose raw sub-IFD declares 400000 x 400000: rawler
        // routes it to its NEF decoder, whose `raw_image` (here failing on a
        // missing tag, before its allocation) is never reached.
        let raw = &[
            (IMAGE_WIDTH, 4, 400_000),
            (IMAGE_LENGTH, 4, 400_000),
            (CFA_PATTERN, 4, 0x0201_0100),
        ];
        develop_rejects("huge.nef", &tiff(MAKE_ONLY, raw, NIKON));
        develop_rejects("huge.raf", &raf(Some((60000, 60000)), None));
        develop_rejects("huge-fuji-ifd.raf", &raf(None, Some((400_000, 400_000))));
    }

    #[test]
    fn garbage_declares_nothing() {
        for data in [
            &b""[..],
            b"II",
            b"MM\0*\0\0\0\x08",
            b"FUJIFILM",
            b"\0\0\0\x18ftypcrx ",
        ] {
            assert!(check_declared_sizes(data).is_ok());
        }
    }
}
