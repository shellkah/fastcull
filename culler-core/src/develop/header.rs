//! Declared image sizes read from RAW headers alone, checked against the decode
//! bomb guard before rawler is asked for any image. rawler allocates `w * h`
//! from these fields before it decodes (even for a `dummy` decode), and a
//! failed allocation aborts the process: no panic boundary can catch it.
//!
//! The fields are exactly the ones rawler's decoders size their buffers from:
//! - TIFF-based (NEF, ARW, CR2, ORF, PEF, SRW, RW2, DNG, ...): every IFD rawler
//!   parses (chain, SubIFDs, EXIF), checking ImageWidth x ImageLength,
//!   TileWidth x TileLength, a tiled IFD's whole buffer (samples per pixel and
//!   tile padding in), Panasonic's sensor size, Kodak's KDC size, and the
//!   lossless-JPEG frame size of the strip CR2 decodes and of every strip and
//!   tile DNG decodes.
//! - RAF: the main IFD (the embedded JPEG's TIFF, searched first for the raw
//!   size) and the Fuji raw IFD (RawImageFullWidth x RawImageFullHeight), and
//!   the RAF directory's RawImageFullSize.
//! - CR3 (any BMFF, whatever its first box): every track's CMP1 frame size.
//! - DNG, once rawler has picked its raw IFD: the whole buffer it reserves for
//!   that IFD ([`check_plain_image`], samples per pixel and tile padding in).
//!
//! The root next-IFD chains of the TIFFs checked here (`get_decoder`'s TIFF
//! reader, RAF's main and Fuji IFDs) are walked first: rawler's TIFF reader
//! follows a chain that loops back on itself forever, its memory growing. The
//! TIFFs in a CR3's CMT1-4 boxes are not walked: rawler's BMFF parser, which
//! this check runs too, reads them eagerly, and a loop there still hangs.
//!
//! rawler's lossless-JPEG header parser reads until it finds its markers, up
//! to the end of what it is given. The check hands it one strip to the end of
//! the file (CR2's) and strips and tiles cut to their byte counts, at most twice
//! the file's length in all, each parse counted as 4 KB at least, so its work
//! stays linear in the file's size.
//!
//! Parsing goes through rawler's own public parsers (the same structures
//! `get_decoder` builds), reads only the file's bytes, and treats a header that
//! doesn't parse as declaring nothing: rawler then fails on it by itself.

use std::io::Cursor;

use rawler::bits::Endian;
use rawler::decoders::raf::{is_raf, parse_raf_format};
use rawler::decoders::{ari::is_ari, mrw::is_mrw, qtk::is_qtk, x3f::is_x3f};
use rawler::decompressors::ljpeg::LjpegDecompressor;
use rawler::formats::bmff::Bmff;
use rawler::formats::ciff::is_ciff;
use rawler::formats::tiff::reader::{GenericTiffReader, TiffReader};
use rawler::formats::tiff::{Entry, IFD};
use rawler::rawsource::RawSource;

use super::check_dims;
use crate::decode::{DecodeError, MAX_DECODE_PIXELS};

const IMAGE_WIDTH: u16 = 0x0100;
const IMAGE_LENGTH: u16 = 0x0101;
const BITS_PER_SAMPLE: u16 = 0x0102;
const COMPRESSION: u16 = 0x0103;
const PHOTOMETRIC: u16 = 0x0106;
const STRIP_OFFSETS: u16 = 0x0111;
const SAMPLES_PER_PIXEL: u16 = 0x0115;
const STRIP_BYTE_COUNTS: u16 = 0x0117;
const PANA_OFFSETS: u16 = 0x0118;
const TILE_WIDTH: u16 = 0x0142;
const TILE_LENGTH: u16 = 0x0143;
const TILE_OFFSETS: u16 = 0x0144;
const TILE_BYTE_COUNTS: u16 = 0x0145;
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
/// Fixed RAF header positions: the embedded JPEG (its TIFF starts 12 bytes
/// in), the RAF directory and the Fuji raw IFD.
const RAF_JPEG_PTR: usize = 84;
const RAF_DIRECTORY_PTR: usize = 92;
const RAF_FUJI_IFD_PTR: usize = 100;
/// TIFF magic numbers `get_decoder`'s TIFF reader accepts (TIFF, Panasonic,
/// Olympus x 2); RAF's TIFFs take only the first.
const TIFF_MAGICS: &[u16] = &[42, 85, 21330, 20306];
/// Deeper SubIFD nesting than any camera writes.
const MAX_DEPTH: usize = 8;
/// Longer next-IFD chains than any camera writes (2-4 in practice).
const MAX_CHAIN: usize = 16;
/// SOI, a one-component SOF3 and an SOS: the smallest lossless-JPEG strip.
const MIN_LJPEG_BYTES: usize = 25;
/// What each lossless-JPEG header parse costs against the scan budget, at
/// least: a parse has a fixed cost, so many tiny pieces (one header listed a
/// million times) would stall the check for tens of seconds within the byte
/// budget alone. Real lossless-JPEG tiles hold 8 KB and more.
const MIN_LJPEG_CHARGE: usize = 4096;

/// Reject a RAW whose header declares an image larger than
/// `MAX_DECODE_PIXELS`, or a TIFF chain rawler would follow forever. Formats
/// not listed in the module docs pass: rawler's `dummy` probe is their only
/// check.
pub(super) fn check_declared_sizes(src: &RawSource) -> Result<(), DecodeError> {
    Walk::new(src.buf()).check(src)
}

/// One header check over a file's bytes.
struct Walk<'a> {
    data: &'a [u8],
    /// Bytes handed to rawler's lossless-JPEG header parser so far.
    scanned: usize,
}

impl<'a> Walk<'a> {
    fn new(data: &'a [u8]) -> Self {
        Walk { data, scanned: 0 }
    }

    fn check(&mut self, src: &RawSource) -> Result<(), DecodeError> {
        // `get_decoder`'s order: MRW, RAF, ARI, QTK, CIFF and X3F claim a file
        // by its magic, and rawler tries its BMFF then its TIFF parser on the rest.
        if is_mrw(src) {
            return Ok(());
        }
        if is_raf(src) {
            return self.check_raf(src);
        }
        if is_ari(src) || is_qtk(src) || is_ciff(src) || is_x3f(src) {
            return Ok(());
        }
        check_bmff(self.data)?;
        self.check_tiff()
    }

    fn check_tiff(&mut self) -> Result<(), DecodeError> {
        let data = self.data;
        check_ifd_chain(data, 0, TIFF_MAGICS)?;
        let Ok(tiff) = GenericTiffReader::new(&mut Cursor::new(data), 0, 0, None, &[KODAK_IFD])
        else {
            return Ok(());
        };
        // CR2 sizes its raw buffer from the lossless-JPEG frame of one strip,
        // not from the IFD: strip 0 of the first IFD with Cr2Id, else of the
        // first with CFAPattern (whatever its Compression tag), read to the end
        // of the file. This reader is the one CR2's decoder builds.
        let raw = tiff
            .find_first_ifd(CR2_ID)
            .or_else(|| tiff.find_first_ifd(CFA_PATTERN));
        if let Some(strip) = raw
            .and_then(|ifd| first_value(ifd, STRIP_OFFSETS))
            .and_then(|off| data.get(off..))
            && let Some((w, h)) = self.ljpeg_frame(strip)
        {
            check_dims(w, h)?;
        }
        tiff.chains()
            .iter()
            .try_for_each(|ifd| self.check_ifd_tree(ifd, 0))
    }

    fn check_raf(&mut self, src: &RawSource) -> Result<(), DecodeError> {
        let data = self.data;
        // The main IFD: the TIFF in the embedded JPEG's EXIF. rawler's raw_image
        // takes the first IFD holding the Fuji StripOffsets and searches this one
        // before the Fuji IFD, so a raw size declared here is the one it uses.
        if let Some(jpeg) = be_u32(data, RAF_JPEG_PTR) {
            let base = jpeg.wrapping_add(12); // u32 arithmetic, as rawler's
            check_ifd_chain(data, base, &TIFF_MAGICS[..1])?;
            if let Ok(main) = IFD::new_root(&mut Cursor::new(data), base) {
                self.check_ifd_tree(&main, 0)?;
            }
        }
        // The Fuji raw IFD: a TIFF at the offset stored in the RAF header.
        if let Some(base) = be_u32(data, RAF_FUJI_IFD_PTR) {
            check_ifd_chain(data, base, &TIFF_MAGICS[..1])?;
            if let Ok(root) =
                IFD::new_root_with_correction(&mut Cursor::new(data), 0, base, 0, 10, &[FUJI_IFD])
            {
                self.check_ifd_tree(&root, 0)?;
            }
        }
        // The RAF directory, through rawler's own parser: a known tag's record
        // advances by what rawler reads of it, not by its stated length.
        if let Some(dir) = be_u32(data, RAF_DIRECTORY_PTR)
            && let Ok(raf) = parse_raf_format(src, dir)
            && let Some(size) = raf.get_entry(RAF_FULL_SIZE)
        {
            // [height, width]; rawler reads a missing value as 0.
            let at = |i| size.value.get_usize(i).ok().flatten().unwrap_or(0);
            check_dims(at(1), at(0))?;
        }
        Ok(())
    }

    /// Check one IFD and every IFD below it.
    fn check_ifd_tree(&mut self, ifd: &IFD, depth: usize) -> Result<(), DecodeError> {
        if depth > MAX_DEPTH {
            return Ok(());
        }
        self.check_ifd(ifd)?;
        for sub in ifd.sub_ifds().values().flatten().chain(&ifd.chain) {
            self.check_ifd_tree(sub, depth + 1)?;
        }
        Ok(())
    }

    fn check_ifd(&mut self, ifd: &IFD) -> Result<(), DecodeError> {
        let value = |tag: u16| first_value(ifd, tag);
        let pair = |w: u16, h: u16| match (value(w), value(h)) {
            (Some(w), Some(h)) => check_dims(w, h),
            _ => Ok(()),
        };
        pair(IMAGE_WIDTH, IMAGE_LENGTH)?;
        pair(TILE_WIDTH, TILE_LENGTH)?;
        // A tiled IFD rawler decodes (a DNG's raw or preview image, a NEF's
        // IFD0 thumbnail) takes a buffer padded to whole tiles.
        if tiled(ifd)
            && let Some((w, h)) = plain_image_size(ifd)
        {
            check_dims(w, h)?;
        }
        pair(FUJI_FULL_WIDTH, FUJI_FULL_HEIGHT)?;
        if let (Some(w), Some(h)) = (value(KDC_WIDTH), value(KDC_LENGTH)) {
            check_dims(w.saturating_add(80), h.saturating_add(70))?;
        }
        // Panasonic's tags 2/3 only mean a size in a raw IFD (one with strips).
        if ifd.get_entry(STRIP_OFFSETS).is_some() || ifd.get_entry(PANA_OFFSETS).is_some() {
            pair(PANA_WIDTH, PANA_LENGTH)?;
        }
        // DNG decodes each strip and tile into a buffer of its own frame's size.
        if lossless_jpeg(ifd) {
            self.check_ljpeg_pieces(ifd)?;
        }
        Ok(())
    }

    /// The lossless-JPEG frame (width x components x height) of every strip and
    /// tile, each against the decode limit and all together, as rawler decodes
    /// them side by side. Each piece is cut to its byte count, as rawler cuts
    /// it. Pieces laid out in a file can't hold more bytes than the file, nor
    /// outnumber what it has room for: past either, the IFD is refused.
    fn check_ljpeg_pieces(&mut self, ifd: &IFD) -> Result<(), DecodeError> {
        let pieces: Vec<(usize, usize)> = [
            (STRIP_OFFSETS, STRIP_BYTE_COUNTS),
            (TILE_OFFSETS, TILE_BYTE_COUNTS),
        ]
        .into_iter()
        .filter_map(|(offsets, counts)| Some((ifd.get_entry(offsets)?, ifd.get_entry(counts)?)))
        .flat_map(|(offsets, counts)| {
            (0..offsets.value.count().min(counts.value.count())).filter_map(|i| {
                let at = |e: &Entry| e.value.get_usize(i).ok().flatten();
                Some((at(offsets)?, at(counts)?))
            })
        })
        .collect();
        let data = self.data;
        if pieces.len() > data.len() / MIN_LJPEG_BYTES {
            return Err(DecodeError::Decode(format!(
                "RAW header: {} strips and tiles can't fit in a {}-byte file",
                pieces.len(),
                data.len()
            )));
        }
        let mut total = 0usize;
        for (off, len) in pieces {
            // rawler can't read a piece past the end of the file either.
            let Some(piece) = off.checked_add(len).and_then(|end| data.get(off..end)) else {
                continue;
            };
            if !piece.starts_with(&[0xFF, 0xD8]) {
                continue;
            }
            if self.scanned + piece.len().max(MIN_LJPEG_CHARGE) > 2 * data.len() {
                return Err(DecodeError::Decode(
                    "RAW header: lossless-JPEG strips and tiles overrun the file".into(),
                ));
            }
            let Some((w, h)) = self.ljpeg_frame(piece) else {
                continue;
            };
            check_dims(w, h)?;
            total += w * h;
            if total > MAX_DECODE_PIXELS {
                return Err(DecodeError::Decode(format!(
                    "RAW strips and tiles exceed the decode limit ({MAX_DECODE_PIXELS} pixels) together"
                )));
            }
        }
        Ok(())
    }

    /// The frame size rawler's lossless-JPEG decoder reads from `piece`, when it
    /// starts one. The parser may read all of `piece` looking for markers.
    fn ljpeg_frame(&mut self, piece: &[u8]) -> Option<(usize, usize)> {
        if !piece.starts_with(&[0xFF, 0xD8]) {
            return None;
        }
        self.scanned += piece.len().max(MIN_LJPEG_CHARGE);
        let ljpeg = LjpegDecompressor::new(piece).ok()?;
        Some((ljpeg.width(), ljpeg.height()))
    }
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

/// Walk the next-IFD chain of the TIFF at `base` as rawler's readers do, IFD
/// by IFD through rawler's own parser, and refuse a chain that loops or runs
/// past `MAX_CHAIN` IFDs. Anything rawler can't parse ends the walk: rawler
/// stops there too, with an error.
fn check_ifd_chain(data: &[u8], base: u32, magics: &[u16]) -> Result<(), DecodeError> {
    let at = base as usize;
    let (endian, big) = match data.get(at..at.saturating_add(2)) {
        Some(b"II") => (Endian::Little, false),
        Some(b"MM") => (Endian::Big, true),
        _ => return Ok(()),
    };
    if !read_u16(data, at + 2, big).is_some_and(|m| magics.contains(&m)) {
        return Ok(());
    }
    let Some(mut next) = read_u32(data, at + 4, big) else {
        return Ok(());
    };
    let mut seen = Vec::new();
    let mut reader = Cursor::new(data);
    while next != 0 {
        if seen.contains(&next) || seen.len() == MAX_CHAIN {
            return Err(DecodeError::Decode(format!(
                "RAW header: the IFD chain loops or runs past {MAX_CHAIN} IFDs"
            )));
        }
        seen.push(next);
        match IFD::new(&mut reader, next, base, 0, endian, &[]) {
            Ok(ifd) if !ifd.entries.is_empty() => next = ifd.next_ifd,
            _ => return Ok(()),
        }
    }
    Ok(())
}

/// rawler's `plain_image_from_ifd` (DNG) decodes Compression 7 with its
/// lossless-JPEG decoder unless the IFD is 8-bit YCbCr or BlackIsZero.
fn lossless_jpeg(ifd: &IFD) -> bool {
    let value = |tag: u16| first_value(ifd, tag);
    let photometric = value(PHOTOMETRIC).unwrap_or(1);
    value(COMPRESSION) == Some(7)
        && !(value(BITS_PER_SAMPLE) == Some(8) && matches!(photometric, 1 | 6))
}

/// The buffer rawler's DNG decoder (`plain_image_from_ifd`) reserves for its
/// raw IFD: width x samples per pixel by height, each rounded up to whole
/// tiles when the IFD is tiled.
pub(super) fn check_plain_image(ifd: &IFD) -> Result<(), DecodeError> {
    let Some((w, h)) = plain_image_size(ifd) else {
        return Err(DecodeError::Decode("raw IFD without image size".into()));
    };
    check_dims(w, h)
}

/// The buffer `plain_image_from_ifd` reserves for an IFD (see
/// [`check_plain_image`]): width x samples per pixel, height. `None` without
/// an image size.
fn plain_image_size(ifd: &IFD) -> Option<(usize, usize)> {
    let value = |tag: u16| first_value(ifd, tag);
    let (w, h) = (value(IMAGE_WIDTH)?, value(IMAGE_LENGTH)?);
    let cpp = value(SAMPLES_PER_PIXEL).unwrap_or(1);
    let round_up = |n: usize, tile: usize| n.div_ceil(tile).saturating_mul(tile);
    let (w, h) = match (value(TILE_WIDTH), value(TILE_LENGTH)) {
        (Some(tw), Some(th)) if tiled(ifd) && tw > 0 && th > 0 => {
            (round_up(w, tw), round_up(h, th))
        }
        _ => (w, h),
    };
    Some((w.saturating_mul(cpp), h))
}

/// Tiled, as `plain_image_from_ifd` decides: tile offsets and no strips.
fn tiled(ifd: &IFD) -> bool {
    ifd.get_entry(STRIP_OFFSETS).is_none() && ifd.get_entry(TILE_OFFSETS).is_some()
}

fn first_value(ifd: &IFD, tag: u16) -> Option<usize> {
    ifd.get_entry(tag)
        .and_then(|e| e.value.get_usize(0).ok().flatten())
}

fn be_u32(data: &[u8], at: usize) -> Option<u32> {
    read_u32(data, at, true)
}

fn read_u32(data: &[u8], at: usize, big: bool) -> Option<u32> {
    let b = data.get(at..at.checked_add(4)?)?.try_into().ok()?;
    Some(if big {
        u32::from_be_bytes(b)
    } else {
        u32::from_le_bytes(b)
    })
}

fn read_u16(data: &[u8], at: usize, big: bool) -> Option<u16> {
    let b = data.get(at..at.checked_add(2)?)?.try_into().ok()?;
    Some(if big {
        u16::from_be_bytes(b)
    } else {
        u16::from_le_bytes(b)
    })
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    fn check(data: &[u8]) -> Result<(), DecodeError> {
        check_declared_sizes(&RawSource::new_from_slice(data))
    }

    fn rejected(data: &[u8]) -> bool {
        match check(data) {
            Err(DecodeError::Decode(m)) => m.contains("decode limit"),
            _ => false,
        }
    }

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

    /// In `tiff_longs` values: `TAIL + k` is the offset of tail byte `k`.
    const TAIL: u32 = 0x8000_0000;

    /// A little-endian TIFF with one IFD of LONG entries of any number of
    /// values (arrays follow the IFD), then `tail` bytes.
    fn tiff_longs(entries: &[(u16, &[u32])], tail: &[u8]) -> Vec<u8> {
        let mut entries = entries.to_vec();
        entries.sort_by_key(|e| e.0);
        let arrays_at = 8 + 2 + entries.len() * 12 + 4;
        let arrays_len: usize = entries.iter().map(|e| e.1.len()).filter(|&n| n > 1).sum();
        let tail_at = (arrays_at + 4 * arrays_len) as u32;
        let fix = |v: u32| if v >= TAIL { tail_at + (v - TAIL) } else { v };
        let mut t = b"II*\0".to_vec();
        t.extend(8u32.to_le_bytes());
        t.extend((entries.len() as u16).to_le_bytes());
        let mut arrays = Vec::new();
        for (tag, values) in &entries {
            t.extend(tag.to_le_bytes());
            t.extend(4u16.to_le_bytes());
            t.extend((values.len() as u32).to_le_bytes());
            if let [v] = values {
                t.extend(fix(*v).to_le_bytes());
            } else {
                t.extend(((arrays_at + arrays.len()) as u32).to_le_bytes());
                arrays.extend(values.iter().flat_map(|&v| fix(v).to_le_bytes()));
            }
        }
        t.extend(0u32.to_le_bytes());
        t.extend(arrays);
        t.extend(tail);
        t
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
        assert!(check(&fine).is_ok());
        // Exactly at the limit passes; one row over doesn't.
        let at = tiff(
            &[(IMAGE_WIDTH, 4, 20000), (IMAGE_LENGTH, 4, 15000)],
            &[],
            &[],
        );
        assert!(check(&at).is_ok());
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
        assert!(check(&tiff(gps, &[], &[])).is_ok());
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
        // As long as the smallest piece the scan budget counts.
        j.resize(MIN_LJPEG_CHARGE, 0);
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
        assert!(check(&raw(6000, 4000)).is_ok());
    }

    /// A DNG-style lossless-JPEG raw IFD (Compression 7, 16 bit, CFA) whose
    /// image data is `pieces`, one frame each, as tiles or as strips.
    fn ljpeg_dng(tiled: bool, pieces: &[(u16, u16)]) -> Vec<u8> {
        let frames: Vec<Vec<u8>> = pieces.iter().map(|&(w, h)| ljpeg(w, h)).collect();
        let offsets: Vec<u32> = frames
            .iter()
            .scan(TAIL, |at, f| {
                Some(std::mem::replace(at, *at + f.len() as u32))
            })
            .collect();
        let counts: Vec<u32> = frames.iter().map(|f| f.len() as u32).collect();
        let (offsets_tag, counts_tag) = if tiled {
            (TILE_OFFSETS, 0x0145)
        } else {
            (STRIP_OFFSETS, 0x0117)
        };
        let n = pieces.len() as u32;
        tiff_longs(
            &[
                (0xC612, &[0x0104_0000]), // DNGVersion
                (IMAGE_WIDTH, &[16 * n]),
                (IMAGE_LENGTH, &[16]),
                (BITS_PER_SAMPLE, &[16]),
                (COMPRESSION, &[7]),
                (PHOTOMETRIC, &[32803]),
                (SAMPLES_PER_PIXEL, &[1]),
                (TILE_WIDTH, &[16]),
                (TILE_LENGTH, &[16]),
                (offsets_tag, &offsets),
                (counts_tag, &counts),
            ],
            &frames.concat(),
        )
    }

    #[test]
    fn dng_lossless_jpeg_every_strip_and_tile() {
        for tiled in [true, false] {
            // One absurd frame, after a sane one.
            assert!(rejected(&ljpeg_dng(tiled, &[(16, 16), (65535, 65535)])));
            // Each frame under the limit, together over it.
            let halves = [(16000, 10000), (16000, 10000)];
            assert!(rejected(&ljpeg_dng(tiled, &halves)));
            assert!(check(&ljpeg_dng(tiled, &[(16, 16), (16, 16)])).is_ok());
        }
        // An 8-bit YCbCr Compression 7 IFD is a lossy JPEG to rawler: not checked here.
        let mut lossy = ljpeg_dng(true, &[(65535, 65535)]);
        let ifd = IFD::new_root(&mut Cursor::new(&lossy), 0).unwrap();
        let bits_at = ifd.get_entry(BITS_PER_SAMPLE).unwrap().offset().unwrap();
        let photometric_at = ifd.get_entry(PHOTOMETRIC).unwrap().offset().unwrap();
        lossy[bits_at..bits_at + 4].copy_from_slice(&8u32.to_le_bytes());
        lossy[photometric_at..photometric_at + 4].copy_from_slice(&6u32.to_le_bytes());
        assert!(check(&lossy).is_ok());
        // More strips and tiles than the file has room for.
        let crowded = tiff_longs(
            &[
                (COMPRESSION, &[7]),
                (TILE_OFFSETS, &[8; 200]),
                (TILE_BYTE_COUNTS, &[0; 200]),
            ],
            &[],
        );
        assert!(matches!(check(&crowded), Err(DecodeError::Decode(m)) if m.contains("can't fit")));
    }

    /// The most strips (or tiles) a file of `len` bytes may list, each pointing
    /// at one SOI followed by zeros to the end of the file, so that rawler's
    /// lossless-JPEG parser reads from it to the end of the file looking for a
    /// marker. `ifd` adds the other entries; `counts` (StripByteCounts or
    /// TileByteCounts) gives each piece a byte count reaching the end of the file.
    fn many_pieces(len: usize, ifd: &[(u16, &[u32])], pieces: u16, counts: Option<u16>) -> Vec<u8> {
        let n = len / MIN_LJPEG_BYTES;
        let entries = ifd.len() + 1 + usize::from(counts.is_some());
        let tail = 8 + 2 + 12 * entries + 4 + 4 * n * (1 + usize::from(counts.is_some()));
        let offsets = vec![TAIL; n];
        let to_eof = vec![(len - tail) as u32; n];
        let mut all = ifd.to_vec();
        all.push((pieces, &offsets));
        if let Some(counts) = counts {
            all.push((counts, &to_eof));
        }
        let mut t = tiff_longs(&all, &[0xFF, 0xD8]);
        assert_eq!(t.len(), tail + 2);
        t.resize(len, 0);
        t
    }

    /// Run the check on `data`, returning its result and the bytes it handed
    /// rawler's lossless-JPEG parser.
    fn scan(data: &[u8]) -> (Result<(), DecodeError>, usize) {
        let mut walk = Walk::new(data);
        let result = walk.check(&RawSource::new_from_slice(data));
        (result, walk.scanned)
    }

    #[test]
    fn lossless_jpeg_scan_stays_linear() {
        let len = 128 * 1024;
        // A CFA IFD listing len / 25 strips: CR2 reads strip 0 only, to the end
        // of the file, and so does the check (once).
        let cfa = many_pieces(len, &[(CFA_PATTERN, &[0x0201_0100])], STRIP_OFFSETS, None);
        let (result, scanned) = scan(&cfa);
        assert!(result.is_ok());
        assert!(scanned <= len, "{scanned} bytes scanned");
        // A lossless-JPEG IFD whose len / 25 tiles each run to the end of the
        // file: refused once the tiles parsed overrun twice the file.
        let dng = &[(COMPRESSION, &[7][..]), (BITS_PER_SAMPLE, &[16][..])];
        for (pieces, counts) in [
            (STRIP_OFFSETS, STRIP_BYTE_COUNTS),
            (TILE_OFFSETS, TILE_BYTE_COUNTS),
        ] {
            let (result, scanned) = scan(&many_pieces(len, dng, pieces, Some(counts)));
            assert!(matches!(result, Err(DecodeError::Decode(m)) if m.contains("overrun")));
            assert!(scanned <= 2 * len, "{scanned} bytes scanned");
        }
    }

    #[test]
    fn tiled_ifd_buffer_in_any_ifd() {
        // A preview sub-IFD (NewSubFileType 1) whose 1 x 300M tiles pad its
        // 1000 x 1 image to 1000 x 300M: rawler's preview decode would reserve that.
        let preview = |tw: u32, th: u32| {
            let sub = &[
                (0x00FE, 4, 1), // NewSubFileType: reduced resolution
                (IMAGE_WIDTH, 4, 1000),
                (IMAGE_LENGTH, 4, 1),
                (TILE_WIDTH, 4, tw),
                (TILE_LENGTH, 4, th),
                (TILE_OFFSETS, 4, 8),
            ];
            tiff(MAKE_ONLY, sub, NIKON)
        };
        assert!(rejected(&preview(1, 300_000_000)));
        assert!(check(&preview(256, 256)).is_ok());
        // ...the same through the default view's camera-preview decode.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("preview.nef");
        std::fs::write(&path, preview(1, 300_000_000)).unwrap();
        match crate::decode::decode(&path, crate::decode::TargetSize::Fit(1600, 1000)) {
            Err(DecodeError::Decode(m)) => assert!(m.contains("decode limit"), "{m}"),
            other => panic!("expected a decode-limit error, got {:?}", other.map(|_| ())),
        }
        // Strips are not padded to tiles.
        let strips = &[
            (IMAGE_WIDTH, 4, 1000),
            (IMAGE_LENGTH, 4, 1),
            (TILE_WIDTH, 4, 1),
            (TILE_LENGTH, 4, 300_000_000),
            (STRIP_OFFSETS, 4, 8),
        ];
        assert!(check(&tiff(MAKE_ONLY, strips, NIKON)).is_ok());
    }

    #[test]
    fn tiny_lossless_jpeg_pieces_cost_a_minimum_each() {
        // One small lossless-JPEG header listed as every tile, as many times as
        // the file has room for, within twice its bytes: each parse counts as
        // MIN_LJPEG_CHARGE, so the check refuses after a bounded number of parses.
        let mut piece = ljpeg(16, 16);
        piece.truncate(40);
        let len = 64 * 1024;
        let n = len / MIN_LJPEG_BYTES;
        assert!(n * piece.len() <= 2 * len);
        let offsets = vec![TAIL; n];
        let counts = vec![piece.len() as u32; n];
        let ifd: [(u16, &[u32]); 4] = [
            (COMPRESSION, &[7]),
            (BITS_PER_SAMPLE, &[16]),
            (TILE_OFFSETS, &offsets),
            (TILE_BYTE_COUNTS, &counts),
        ];
        let mut dng = tiff_longs(&ifd, &piece);
        dng.resize(len.max(dng.len()), 0);
        let (result, scanned) = scan(&dng);
        assert!(
            matches!(&result, Err(DecodeError::Decode(m)) if m.contains("overrun")),
            "{result:?}"
        );
        let parses = scanned / MIN_LJPEG_CHARGE;
        assert!(
            parses <= 2 * dng.len() / MIN_LJPEG_CHARGE,
            "{parses} parses"
        );
    }

    #[test]
    fn dng_plain_image_buffer() {
        let ifd = |entries: &[(u16, &[u32])]| {
            IFD::new_root(&mut Cursor::new(tiff_longs(entries, &[])), 0).unwrap()
        };
        let size: [(u16, &[u32]); 2] = [(IMAGE_WIDTH, &[1000]), (IMAGE_LENGTH, &[1])];
        assert!(check_plain_image(&ifd(&size)).is_ok());
        // 1000 one-column tiles 300M rows long: 1000 x 300M samples.
        let tiles = [
            size[0],
            size[1],
            (TILE_WIDTH, &[1][..]),
            (TILE_LENGTH, &[300_000_000][..]),
            (TILE_OFFSETS, &[8][..]),
        ];
        assert!(matches!(check_plain_image(&ifd(&tiles)),
            Err(DecodeError::Decode(m)) if m.contains("decode limit")));
        // Strips are not rounded to tiles.
        let strips = [
            tiles[0],
            tiles[1],
            tiles[2],
            tiles[3],
            (STRIP_OFFSETS, &[8][..]),
        ];
        assert!(check_plain_image(&ifd(&strips)).is_ok());
        // Samples per pixel multiply the buffer.
        let at_limit: [(u16, &[u32]); 2] = [(IMAGE_WIDTH, &[20000]), (IMAGE_LENGTH, &[15000])];
        assert!(check_plain_image(&ifd(&at_limit)).is_ok());
        let rgb = [at_limit[0], at_limit[1], (SAMPLES_PER_PIXEL, &[3][..])];
        assert!(matches!(check_plain_image(&ifd(&rgb)),
            Err(DecodeError::Decode(m)) if m.contains("decode limit")));
        let no_size: [(u16, &[u32]); 1] = [(SAMPLES_PER_PIXEL, &[1])];
        assert!(check_plain_image(&ifd(&no_size)).is_err());
    }

    /// Append `bytes` to the RAF `r`, their offset stored at header position `ptr`.
    fn put(r: &mut Vec<u8>, ptr: usize, bytes: &[u8]) {
        let at = r.len() as u32;
        r[ptr..ptr + 4].copy_from_slice(&at.to_be_bytes());
        r.extend(bytes);
    }

    /// A RAF header, no pointers set.
    fn raf_header() -> Vec<u8> {
        let mut r = b"FUJIFILMCCD-RAW 0201FF383501".to_vec();
        r.resize(160, 0);
        r
    }

    /// A RAF directory: (tag, stated length, data) records.
    fn raf_directory(records: &[(u16, u16, &[u8])]) -> Vec<u8> {
        let mut d = (records.len() as u32).to_be_bytes().to_vec();
        for &(tag, len, data) in records {
            d.extend(tag.to_be_bytes());
            d.extend(len.to_be_bytes());
            d.extend(data);
        }
        d
    }

    fn hw(w: u16, h: u16) -> [u8; 4] {
        let [h0, h1] = h.to_be_bytes();
        let [w0, w1] = w.to_be_bytes();
        [h0, h1, w0, w1]
    }

    /// A big-endian TIFF: one IFD of LONG entries.
    fn mm_tiff(entries: &[(u16, u32)]) -> Vec<u8> {
        let mut t = b"MM\0*".to_vec();
        t.extend(8u32.to_be_bytes());
        t.extend((entries.len() as u16).to_be_bytes());
        for &(tag, v) in entries {
            t.extend([tag.to_be_bytes(), 4u16.to_be_bytes()].concat());
            t.extend(1u32.to_be_bytes());
            t.extend(v.to_be_bytes());
        }
        t.extend(0u32.to_be_bytes());
        t
    }

    /// A RAF: the directory's RawImageFullSize (pointer at 92) and the Fuji
    /// raw IFD's full size (pointer at 100), each when given.
    fn raf(full_size: Option<(u16, u16)>, fuji: Option<(u32, u32)>) -> Vec<u8> {
        let mut r = raf_header();
        if let Some((w, h)) = full_size {
            put(&mut r, 92, &raf_directory(&[(RAF_FULL_SIZE, 4, &hw(w, h))]));
        }
        if let Some((w, h)) = fuji {
            // Big-endian TIFF: root IFD with 0xF000 -> sub-IFD with 0xF001/0xF002.
            let mut t = mm_tiff(&[(FUJI_IFD, 26)]); // sub-IFD, relative to the TIFF
            t.extend(2u16.to_be_bytes());
            for (tag, v) in [(FUJI_FULL_WIDTH, w), (FUJI_FULL_HEIGHT, h)] {
                t.extend([tag.to_be_bytes(), 4u16.to_be_bytes()].concat());
                t.extend(1u32.to_be_bytes());
                t.extend(v.to_be_bytes());
            }
            t.extend(0u32.to_be_bytes());
            put(&mut r, 100, &t);
        }
        r
    }

    /// A RAF whose main IFD (the embedded JPEG's TIFF, pointer at 84 then 12
    /// bytes in) holds the Fuji raw size and strip offset, as rawler reads them.
    fn raf_main(w: u32, h: u32) -> Vec<u8> {
        let mut r = raf_header();
        let main = mm_tiff(&[(FUJI_FULL_WIDTH, w), (FUJI_FULL_HEIGHT, h), (0xF007, 0)]);
        put(&mut r, 84, &[vec![0; 12], main].concat());
        r
    }

    #[test]
    fn raf_directory_and_fuji_ifd_sizes() {
        assert!(rejected(&raf(Some((60000, 60000)), None)));
        assert!(rejected(&raf(None, Some((400_000, 400_000)))));
        assert!(check(&raf(Some((6384, 4182)), Some((6384, 4182)))).is_ok());
    }

    #[test]
    fn raf_main_ifd_sizes() {
        // rawler's raw_image finds 0xF007 in the main IFD first and sizes from it.
        assert!(rejected(&raf_main(400_000, 400_000)));
        assert!(check(&raf_main(6384, 4182)).is_ok());
    }

    #[test]
    fn raf_directory_records_advance_as_rawler_reads_them() {
        let full = hw(60000, 60000);
        // A known [u16] tag with an odd stated length: rawler reads (and moves
        // past) 2 values, 4 bytes, so the next record starts after those.
        let crop: &[u8] = &[0, 0, 0, 0];
        let known = raf_directory(&[(0x0110, 5, crop), (RAF_FULL_SIZE, 4, &full)]);
        // An unknown tag: rawler skips its stated length.
        let unknown = raf_directory(&[(0x9999, 3, &[0, 0, 0]), (RAF_FULL_SIZE, 4, &full)]);
        for dir in [known, unknown] {
            let mut r = raf_header();
            put(&mut r, 92, &dir);
            assert!(rejected(&r));
        }
    }

    fn bmff_box(typ: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut b = ((8 + body.len()) as u32).to_be_bytes().to_vec();
        b.extend(typ);
        b.extend(body);
        b
    }

    /// The smallest CR3 rawler's BMFF parser accepts: one track whose CMP1
    /// declares `w` x `h`, after a `free` box when `free_first`.
    fn cr3(free_first: bool, w: u32, h: u32) -> Vec<u8> {
        let cmp1 = [&[0u8; 8][..], &w.to_be_bytes(), &h.to_be_bytes(), &[0; 20]].concat();
        let craw = [vec![0u8; 82], bmff_box(b"CMP1", &cmp1)].concat();
        let stsd = [vec![0u8; 8], bmff_box(b"CRAW", &craw)].concat();
        let stbl = [
            bmff_box(b"stsd", &stsd),
            bmff_box(b"stts", &[0; 8]),
            bmff_box(b"stsc", &[0; 8]),
            bmff_box(b"stsz", &[0; 12]),
        ]
        .concat();
        let minf = [bmff_box(b"dinf", &[]), bmff_box(b"stbl", &stbl)].concat();
        let mdia = [
            bmff_box(b"mdhd", &[0; 22]),
            bmff_box(b"hdlr", &[0; 4]),
            bmff_box(b"minf", &minf),
        ]
        .concat();
        let trak = [bmff_box(b"tkhd", &[0; 4]), bmff_box(b"mdia", &mdia)].concat();
        let moov = [bmff_box(b"mvhd", &[0; 20]), bmff_box(b"trak", &trak)].concat();
        let mut f = if free_first {
            bmff_box(b"free", &[])
        } else {
            Vec::new()
        };
        f.extend(bmff_box(b"ftyp", b"crx \0\0\0\x01crx "));
        f.extend(bmff_box(b"moov", &moov));
        f.extend(bmff_box(b"mdat", &[]));
        f
    }

    #[test]
    fn cr3_frame_size_whatever_the_first_box() {
        for free_first in [false, true] {
            assert!(rejected(&cr3(free_first, 400_000, 400_000)));
            assert!(check(&cr3(free_first, 6000, 4000)).is_ok());
        }
    }

    /// The offset of IFD0's next-IFD pointer in a `tiff` with `n` IFD0 entries.
    fn next_ptr(n: usize) -> usize {
        8 + 2 + 12 * n
    }

    fn loops(data: &[u8]) -> bool {
        let start = Instant::now();
        let refused = matches!(check(data), Err(DecodeError::Decode(m)) if m.contains("IFD chain"));
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "took {:?}",
            start.elapsed()
        );
        refused
    }

    #[test]
    fn ifd_chains_that_loop_or_run_on() {
        // IFD0 -> IFD0.
        let mut one = tiff(MAKE_ONLY, &[], NIKON);
        one[next_ptr(1)..next_ptr(1) + 4].copy_from_slice(&8u32.to_le_bytes());
        assert!(loops(&one));
        // IFD0 -> its sub-IFD -> IFD0.
        let sub = &[(IMAGE_WIDTH, 4, 16), (IMAGE_LENGTH, 4, 16)];
        let mut two = tiff(MAKE_ONLY, sub, NIKON);
        let sub_at = next_ptr(2) + 4;
        two[next_ptr(2)..sub_at].copy_from_slice(&(sub_at as u32).to_le_bytes());
        let sub_next = sub_at + 2 + 12 * 2;
        two[sub_next..sub_next + 4].copy_from_slice(&8u32.to_le_bytes());
        assert!(loops(&two));
        // n chained one-entry IFDs: up to MAX_CHAIN pass.
        let chain = |n: usize| {
            let mut t = b"II*\0".to_vec();
            t.extend(8u32.to_le_bytes());
            for i in 0..n {
                let next = if i + 1 == n { 0 } else { 8 + 18 * (i + 1) };
                t.extend(1u16.to_le_bytes());
                t.extend([0xFE, 0, 4, 0, 1, 0, 0, 0, 0, 0, 0, 0]); // NewSubFileType
                t.extend((next as u32).to_le_bytes());
            }
            t
        };
        assert!(check(&chain(MAX_CHAIN)).is_ok());
        assert!(loops(&chain(MAX_CHAIN + 1)));
        // A RAF's main IFD looping on itself.
        let mut r = raf_main(6384, 4182);
        let base = be_u32(&r, RAF_JPEG_PTR).unwrap() as usize + 12;
        r[base + next_ptr(3)..base + next_ptr(3) + 4].copy_from_slice(&8u32.to_be_bytes());
        assert!(loops(&r));
    }

    /// `develop` on these bytes fails on the declared size, for Fit and Full.
    fn develop_rejects(name: &str, bytes: &[u8]) {
        develop_fails(name, bytes, "decode limit");
    }

    /// `develop` on these bytes fails with a message holding `why`.
    fn develop_fails(name: &str, bytes: &[u8], why: &str) {
        use crate::decode::TargetSize;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).unwrap();
        for target in [TargetSize::Fit(1600, 1000), TargetSize::Full] {
            match crate::develop::develop(&path, target).map(|_| ()) {
                Err(DecodeError::Decode(m)) => assert!(m.contains(why), "{name}: {m}"),
                other => panic!("{name}: expected a {why:?} error, got {other:?}"),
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
        develop_rejects("huge-main-ifd.raf", &raf_main(400_000, 400_000));
        develop_rejects("huge.cr3", &cr3(true, 400_000, 400_000));
        develop_rejects(
            "huge-tile.dng",
            &ljpeg_dng(true, &[(16, 16), (65535, 65535)]),
        );
        // A DNG whose tiles round its raw IFD's buffer up to 1000 x 300M.
        let tiles = tiff_longs(
            &[
                (0xC612, &[0x0104_0000]), // DNGVersion
                (IMAGE_WIDTH, &[1000]),
                (IMAGE_LENGTH, &[1]),
                (COMPRESSION, &[1]),
                (TILE_WIDTH, &[1]),
                (TILE_LENGTH, &[300_000_000]),
                (TILE_OFFSETS, &[8]),
            ],
            &[],
        );
        assert!(rejected(&tiles));
        develop_rejects("huge-tiles.dng", &tiles);
        // A DNG whose raw IFD passes the header check (strips, 20000 x 15000)
        // but whose three samples per pixel triple its buffer: caught on
        // rawler's own raw IFD.
        let rgb = tiff_longs(
            &[
                (0xC612, &[0x0104_0000]), // DNGVersion
                (IMAGE_WIDTH, &[20000]),
                (IMAGE_LENGTH, &[15000]),
                (COMPRESSION, &[1]),
                (SAMPLES_PER_PIXEL, &[3]),
                (STRIP_OFFSETS, &[8]),
            ],
            &[],
        );
        assert!(check(&rgb).is_ok());
        develop_rejects("huge-rgb.dng", &rgb);
        let mut looping = tiff(MAKE_ONLY, &[], NIKON);
        looping[next_ptr(1)..next_ptr(1) + 4].copy_from_slice(&8u32.to_le_bytes());
        develop_fails("loop.nef", &looping, "IFD chain");
    }

    #[test]
    fn garbage_declares_nothing() {
        for data in [
            &b""[..],
            b"II",
            b"MM\0*\0\0\0\x08",
            b"FUJIFILM",
            b"\0\0\0\x18ftypcrx ",
            b"\0\0\0\x08free",
        ] {
            assert!(check(data).is_ok());
        }
    }
}
