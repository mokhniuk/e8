//! Content classification. Files of the same class are grouped and sorted together
//! so similar data sits close inside the compression window.

use crate::format::Filter;
use std::fs::File;
use std::io::Read;
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Class {
    Text,
    Binary,
    ExeX86,
    ExeArm64,
    /// Plain sound samples (wav, aiff, caf, au); delta distance = bytes per frame.
    Audio(u8),
    /// Sound as whole-number samples whose layout is known, and where in a frame the
    /// file's first byte falls (its header is rarely a whole number of frames long).
    /// Packed by prediction ([`crate::pcm`]); to formats that cannot hold that, as
    /// `Audio`.
    Pcm(crate::pcm::Layout, u8),
    /// Plain pixels (bmp, tiff, ppm); delta distance = bytes per pixel.
    Image(u8),
    /// Pixels of one byte a sample in rows of a known length, and where in a row the
    /// file's first byte falls. Packed by prediction ([`crate::pix`]); to formats that
    /// cannot hold that, as `Image`. Files start on multiples of a row in the group's
    /// stream, so rows line up from one file to the next.
    Pixels(crate::pix::Layout, u32),
    /// JPEG pictures of the kinds [`crate::jpeg`] can repack (sequential or
    /// progressive, Huffman coded). Stored in fast mode, like other compressed files.
    Jpeg,
    /// MP3 files ([`crate::mp3`] repacks their frames). Stored in fast mode.
    Mp3,
    /// Files whose Deflate streams [`crate::deflate`] can inflate and pack again (it
    /// tried their first ones). Kept as the class they would be otherwise in fast
    /// mode and in other archive formats; PNG pictures but in ultra mode too.
    Deflate(Holds),
    /// Files with a compressed format's name or mark that are worth a big dictionary
    /// after all (see [`worth_compressing`]): mostly dense bytes, among them padding,
    /// short matches, and content shared with other files.
    Dense,
    /// Already compressed (jpg, mp4, zip...): stored in fast mode, lightly compressed
    /// in the others.
    Compressed,
}

/// What kind of file of Deflate streams a [`Class::Deflate`] file is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Holds {
    /// PDF documents: their other bytes are not compressed
    Document,
    /// zip archives (and the documents and packages that are zip files), gzip
    /// files, WOFF fonts
    Archive,
    /// PNG pictures
    Picture,
}

impl Class {
    /// The class files of this one are where Deflate streams are not packed again
    /// (fast mode, other archive formats).
    pub fn plain(self) -> Class {
        match self {
            Class::Deflate(Holds::Document) => Class::Binary,
            Class::Deflate(_) => Class::Compressed,
            c => c,
        }
    }
    pub fn filter(self) -> Filter {
        match self {
            Class::ExeX86 => Filter::X86,
            Class::ExeArm64 => Filter::Arm64,
            Class::Audio(d) | Class::Image(d) => Filter::Delta(d),
            Class::Pcm(l, _) => Filter::Delta(l.frame() as u8),
            Class::Pixels(l, _) => Filter::Delta(l.channels),
            _ => Filter::None,
        }
    }
    pub fn hint(self) -> crate::codec::Hint {
        match self {
            Class::Text => crate::codec::Hint::Text,
            Class::ExeArm64 => crate::codec::Hint::Arm64,
            Class::Compressed | Class::Jpeg | Class::Mp3 | Class::Deflate(Holds::Archive | Holds::Picture) => crate::codec::Hint::Packed,
            Class::Dense => crate::codec::Hint::Dense,
            Class::Audio(d) => crate::codec::Hint::Sound(d),
            Class::Pcm(l, _) => crate::codec::Hint::Sound(l.frame() as u8),
            Class::Image(_) | Class::Pixels(..) => crate::codec::Hint::Pixels,
            _ => crate::codec::Hint::Other,
        }
    }
    /// Stream alignment for files of this class (filters need aligned positions).
    pub fn align(self) -> u64 {
        match self {
            // page-align ARM64 so ADRP page arithmetic matches real addresses
            Class::ExeArm64 => 4096,
            Class::ExeX86 => 16,
            Class::Audio(d) | Class::Image(d) => d as u64,
            Class::Pcm(l, _) => l.frame() as u64,
            Class::Pixels(l, _) => l.stride as u64,
            _ => 1,
        }
    }
    /// For sound and pictures that can be packed by prediction: their layout, and
    /// where frames or rows begin in the group's stream.
    pub fn predictor(self) -> Option<crate::codec::Predictor> {
        match self {
            Class::Pcm(l, phase) => Some(crate::codec::Predictor::Sound(l, phase as u64)),
            Class::Pixels(l, phase) => Some(crate::codec::Predictor::Picture(l, phase as u64)),
            Class::Jpeg => Some(crate::codec::Predictor::Jpeg),
            Class::Mp3 => Some(crate::codec::Predictor::Mp3),
            Class::Deflate(_) => Some(crate::codec::Predictor::Deflate),
            _ => None,
        }
    }
}

/// Extensions of files that are compressed already. (A file listed here that is not,
/// or that shares content with another, is found by [`worth_compressing`].)
const COMPRESSED_EXT: &[&str] = &[
    // pictures
    "jpg", "jpeg", "jpe", "jfif", "png", "apng", "gif", "webp", "heic", "heif", "hif", "avif", "jxl", "jp2", "j2k", "jpx",
    "jxr", "cr2", "cr3", "nef", "arw", "orf", "rw2", "raf", "pef", "srw",
    // sound
    "mp3", "mp2", "aac", "m4a", "m4b", "m4p", "ogg", "oga", "opus", "flac", "wma", "ac3", "eac3", "dts", "ape", "wv", "tta",
    "mpc", "amr", "spx", "mka",
    // video
    "mp4", "m4v", "mov", "mkv", "webm", "avi", "mpg", "mpeg", "mpe", "m2v", "vob", "ts", "m2ts", "mts", "wmv", "asf", "flv",
    "f4v", "3gp", "3g2", "rm", "rmvb", "ogv", "divx", "mxf",
    // archives and packages
    "zip", "gz", "tgz", "bz2", "tbz", "tbz2", "xz", "txz", "zst", "tzst", "lzma", "lz", "lzo", "z", "7z", "rar", "lz4", "br",
    "cab", "arj", "lzh", "lha", "jar", "war", "ear", "aar", "apk", "ipa", "xpi", "crx", "vsix", "nupkg", "whl", "appx", "msix",
    "deb", "rpm", "pkg", "xar", "dmg", "e8",
    // documents that are zip files
    "docx", "docm", "xlsx", "xlsm", "xlsb", "pptx", "pptm", "odt", "ods", "odp", "odg", "epub", "cbz", "cbr", "pages",
    "numbers", "key", "sketch",
    // fonts
    "woff", "woff2",
];

/// Delta filters reach this far back: a frame of 16 bytes is eight channels of 16 bits.
const MAX_FRAME: u32 = 16;

/// How much of a file of Deflate streams [`classify`] reads to try its first ones.
const PROBE_BYTES: u64 = 256 << 10;

/// The class of a file where Deflate streams are not packed again (fast mode, other
/// archive formats): never [`Class::Deflate`], and the file is not searched for them.
pub fn classify(path: &Path) -> std::io::Result<Class> {
    classify_for(path, None)
}

/// As [`classify`], but a file of Deflate streams is [`Class::Deflate`] if zlib wrote
/// the first ones, and in ultra mode (`Some(true)`) however long they take to write
/// again (see [`crate::deflate::expand`]); PNG pictures in ultra mode only.
pub fn classify_for(path: &Path, deflate: Option<bool>) -> std::io::Result<Class> {
    let mut head = [0u8; 8192];
    let mut f = File::open(path)?;
    let mut n = 0;
    while n < head.len() {
        let r = f.read(&mut head[n..])?;
        if r == 0 {
            break;
        }
        n += r;
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    let head = &head[..n];
    let len = f.metadata()?.len();
    let mut first = classify_bytes(head, &ext);
    // MP3 files only if runs of frames follow (after a tag, which may be longer than
    // the first bytes read); anything else that starts like one, by its other traits
    if first == Class::Mp3 && !mp3_frames(&f, head, len)? {
        first = classify_bytes_with(head, &ext, false);
    }
    let (class, rows) = match first {
        // a TIFF file says what it holds in a table that may be anywhere in it
        Class::Binary if head.starts_with(b"II*\0") || head.starts_with(b"MM\0*") => tiff(&f, head, len)?,
        c => (c, pix_layout(head)),
    };
    Ok(match class {
        // The header says samples or pixels; the content has the last word (silence,
        // a drawing in four colours, floating point: the filter would only hurt).
        Class::Audio(d) | Class::Image(d) if !delta_helps(&f, len, d)? => Class::Binary,
        Class::Audio(d) => match pcm_layout(head) {
            Some((layout, data)) if layout.frame() == d as usize && prediction_helps(&f, len, layout, data)? => {
                Class::Pcm(layout, (data % d as u64) as u8)
            }
            _ => Class::Audio(d),
        },
        // Arithmetic-coded and lossless JPEG pictures stay as they are. (Their header
        // may be longer than the first bytes read: then the file's start.)
        Class::Jpeg => match crate::jpeg::repackable(head) {
            Some(true) => Class::Jpeg,
            Some(false) => Class::Compressed,
            None => {
                use std::os::unix::fs::FileExt;
                let mut more = vec![0u8; len.min(1 << 20) as usize];
                let n = f.read_at(&mut more, 0)?;
                if crate::jpeg::repackable(&more[..n]) == Some(false) { Class::Compressed } else { Class::Jpeg }
            }
        },
        // files of Deflate streams only if zlib wrote the first ones; PDF documents
        // that are not, as what their bytes look like
        Class::Deflate(holds) => {
            use std::os::unix::fs::FileExt;
            let wrote = match deflate {
                // (PNG pictures are packed again in ultra mode only)
                Some(all) if all || holds != Holds::Picture => {
                    let mut more = vec![0u8; len.min(PROBE_BYTES) as usize];
                    let n = f.read_at(&mut more, 0)?;
                    crate::deflate::probe(&more[..n], n as u64 == len, all) != Some(false)
                }
                _ => false,
            };
            match holds {
                _ if wrote => class,
                Holds::Document if is_text(head) => Class::Text,
                _ => class.plain(),
            }
        }
        Class::Image(d) => match rows {
            Some((layout, data)) if layout.channels == d && rows_help(&f, len, layout, data)? => Class::Pixels(layout, (data % layout.stride as u64) as u32),
            _ => Class::Image(d),
        },
        c => c,
    })
}

/// Whether a file that starts like an MP3 (`head`, its first bytes) holds runs of
/// frames: past its tag, read from the file if the tag is longer than `head`.
fn mp3_frames(f: &File, head: &[u8], len: u64) -> std::io::Result<bool> {
    use std::os::unix::fs::FileExt;
    if let Some(found) = crate::mp3::repackable(head, head.len() as u64 == len) {
        return Ok(found);
    }
    let start = crate::mp3::tag_end(head) as u64;
    let mut more = vec![0u8; len.saturating_sub(start).min(8192) as usize];
    let n = f.read_at(&mut more, start)?;
    Ok(crate::mp3::repackable(&more[..n], start + n as u64 == len) == Some(true))
}

/// For BMP and PNM pictures of one byte a sample: how the pixels lie in rows, and
/// where they start. (TIFF: see [`tiff`].)
fn pix_layout(h: &[u8]) -> Option<(crate::pix::Layout, u64)> {
    use crate::pix::Layout;
    let u32le = |o: usize| h.get(o..o + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap()));
    let found = |channels: u32, width: u32, stride: u64, data: u64| {
        let l = Layout { channels: channels as u8, width, stride: u32::try_from(stride).ok()? };
        (channels <= 4 && l.valid()).then_some((l, data))
    };
    if h.starts_with(b"BM") {
        // the header's own size, width, height, planes, bits a pixel; rows are padded
        // to four bytes
        let (size, width, bits) = (u32le(14)?, u32le(18)?, u16::from_le_bytes([*h.get(28)?, *h.get(29)?]) as u32);
        if size < 40 || width > i32::MAX as u32 || !matches!(bits, 24 | 32) {
            return None;
        }
        return found(bits / 8, width, (width as u64 * bits as u64).div_ceil(32) * 4, u32le(10)? as u64);
    }
    let (channels, width, most, data) = pnm_header(h)?;
    (most <= 255).then(|| found(channels as u32, width, width as u64 * channels as u64, data as u64))?
}

/// True if prediction packs some rows from the middle of the picture better than a
/// quick compressor packs their differences.
fn rows_help(f: &File, len: u64, layout: crate::pix::Layout, data: u64) -> std::io::Result<bool> {
    use std::os::unix::fs::FileExt;
    const SAMPLE: u64 = 128 << 10;
    let stride = layout.stride as u64;
    // a picture of a few rows gains nothing from a coder that has to learn first
    if data >= len || (len - data) / stride < 16 || len < SAMPLE {
        return Ok(false);
    }
    let rows = (len - data) / stride;
    let take = SAMPLE.div_ceil(stride).clamp(4, rows);
    let mut buf = vec![0u8; (take * stride) as usize];
    f.read_exact_at(&mut buf, data + (rows - take) / 2 * stride)?;
    let Ok(predicted) = crate::pix::encode(&buf, layout, 0) else { return Ok(false) };
    crate::filters::encode(Filter::Delta(layout.channels), &mut buf);
    Ok(predicted.len() < zstd::bulk::compress(&buf, 1)?.len())
}

/// For sound files of whole-number samples: how the samples lie in the bytes, and
/// where they start. `None` if the header does not say (or says floating point, or a
/// logarithmic code): such sound keeps the plain delta filter.
fn pcm_layout(h: &[u8]) -> Option<(crate::pcm::Layout, u64)> {
    use crate::pcm::Layout;
    let at = |o: usize, m: &[u8]| h.get(o..o + m.len()) == Some(m);
    let u16le = |o: usize| h.get(o..o + 2).map(|b| u16::from_le_bytes([b[0], b[1]]));
    let u16be = |o: usize| h.get(o..o + 2).map(|b| u16::from_be_bytes([b[0], b[1]]));
    let u32le = |o: usize| h.get(o..o + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap()));
    let u32be = |o: usize| h.get(o..o + 4).map(|b| u32::from_be_bytes(b.try_into().unwrap()));
    let layout = |bytes: u32, channels: u32, big_endian: bool, unsigned: bool| {
        ((1..=4).contains(&bytes) && (1..=8).contains(&channels)).then_some(Layout { bytes: bytes as u8, channels: channels as u8, big_endian, unsigned })
    };
    if (at(0, b"RIFF") || at(0, b"RF64") || at(0, b"BW64")) && at(8, b"WAVE") {
        let (mut pos, mut found) = (12usize, None);
        while let Some(id) = h.get(pos..pos + 4) {
            let size = u32le(pos + 4)? as usize;
            if id == b"fmt " {
                let code = match u16le(pos + 8)? {
                    0xFFFE => u16le(pos + 32)?,
                    c => c,
                };
                let (channels, frame) = (u16le(pos + 10)? as u32, u16le(pos + 20)? as u32);
                if code != 1 || channels == 0 || frame % channels != 0 {
                    return None;
                }
                // samples of one byte count from 0, wider ones around it
                found = Some(layout(frame / channels, channels, false, frame == channels)?);
            } else if id == b"data" {
                return Some((found?, pos as u64 + 8));
            }
            pos = pos.checked_add(8 + size + (size & 1))?;
        }
        return None;
    }
    if at(0, b"FORM") && (at(8, b"AIFF") || at(8, b"AIFC")) {
        let (mut pos, mut found) = (12usize, None);
        while let Some(id) = h.get(pos..pos + 4) {
            let size = u32be(pos + 4)? as usize;
            if id == b"COMM" {
                let (channels, bits) = (u16be(pos + 8)? as u32, u16be(pos + 14)? as u32);
                let little = match if at(8, b"AIFC") { h.get(pos + 26..pos + 30)? } else { b"NONE" } {
                    b"NONE" | b"twos" | b"in24" | b"in32" => false,
                    b"sowt" => true,
                    _ => return None,
                };
                found = Some(layout(bits.div_ceil(8), channels, !little, false)?);
            } else if id == b"SSND" {
                // the samples follow two numbers, after as many bytes as the first says
                return Some((found?, pos as u64 + 16 + u32be(pos + 8)? as u64));
            }
            pos = pos.checked_add(8 + size + (size & 1))?;
        }
        return None;
    }
    if at(0, b"caff") && at(8, b"desc") && at(28, b"lpcm") {
        // flags: 1 floating point, 2 little-endian; then bytes a frame, frames a
        // packet, channels, bits
        let (flags, frame, channels) = (u32be(32)?, u32be(36)?, u32be(44)?);
        if flags & 1 != 0 || channels == 0 || frame % channels != 0 {
            return None;
        }
        let found = layout(frame / channels, channels, flags & 2 == 0, false)?;
        // chunks: four letters and a size of 8 bytes; the samples follow 4 more
        let mut pos = 8usize;
        while let Some(id) = h.get(pos..pos + 4) {
            if id == b"data" {
                return Some((found, pos as u64 + 16));
            }
            let size = u64::from_be_bytes(h.get(pos + 4..pos + 12)?.try_into().unwrap());
            pos = pos.checked_add(12)?.checked_add(usize::try_from(size).ok()?)?;
        }
        return None;
    }
    if at(0, b".snd") {
        // encodings 2 to 5: whole numbers of 1 to 4 bytes
        let bytes = u32be(12)?.checked_sub(1).filter(|b| (1..=4).contains(b))?;
        return Some((layout(bytes, u32be(20)?, true, false)?, u32be(4)? as u64));
    }
    None
}

/// True if prediction packs a piece from the middle of the file's samples better than
/// a quick compressor packs its differences: the layout read from the header is the
/// real one.
fn prediction_helps(f: &File, len: u64, layout: crate::pcm::Layout, data: u64) -> std::io::Result<bool> {
    use std::os::unix::fs::FileExt;
    const SAMPLE: u64 = 128 << 10;
    let frame = layout.frame() as u64;
    if data >= len {
        return Ok(false);
    }
    let n = (len - data).min(SAMPLE) / frame * frame;
    let start = data + (len - data - n) / 2 / frame * frame;
    let mut buf = vec![0u8; n as usize];
    f.read_exact_at(&mut buf, start)?;
    let Ok(predicted) = crate::pcm::encode(&buf, layout, 0) else { return Ok(false) };
    crate::filters::encode(Filter::Delta(frame as u8), &mut buf);
    Ok(predicted.len() < zstd::bulk::compress(&buf, 1)?.len())
}

/// True if a sample from the middle of the file shrinks more under a quick compressor
/// after the delta filter than before it.
fn delta_helps(f: &File, len: u64, d: u8) -> std::io::Result<bool> {
    use std::os::unix::fs::FileExt;
    const SAMPLE: u64 = 256 << 10;
    let n = len.min(SAMPLE);
    let mut buf = vec![0u8; n as usize];
    f.read_exact_at(&mut buf, (len - n) / 2)?;
    let plain = zstd::bulk::compress(&buf, 1)?.len();
    crate::filters::encode(Filter::Delta(d), &mut buf);
    Ok(zstd::bulk::compress(&buf, 1)?.len() < plain)
}

/// A TIFF file: `Image` if its first picture is plain pixels of 8 or 16 bits a sample
/// that make up most of the file (a camera's raw file starts with a small preview and
/// keeps the real data elsewhere), `Compressed` if the pixels are compressed.
fn tiff(f: &File, head: &[u8], len: u64) -> std::io::Result<(Class, Option<(crate::pix::Layout, u64)>)> {
    use std::os::unix::fs::FileExt;
    let be = head[0] == b'M';
    let u16at = |b: &[u8], o: usize| b.get(o..o + 2).map(|v| if be { u16::from_be_bytes([v[0], v[1]]) } else { u16::from_le_bytes([v[0], v[1]]) });
    let u32at = |b: &[u8], o: usize| {
        b.get(o..o + 4).map(|v| {
            let v: [u8; 4] = v.try_into().unwrap();
            if be { u32::from_be_bytes(v) } else { u32::from_le_bytes(v) }
        })
    };
    // read up to `n` bytes at `off`; short at the end of the file
    let read = |off: u64, n: usize| -> std::io::Result<Vec<u8>> {
        let mut buf = vec![0u8; n.min(len.saturating_sub(off) as usize)];
        f.read_exact_at(&mut buf, off)?;
        Ok(buf)
    };
    let Some(dir) = u32at(head, 4).map(u64::from).filter(|&o| o >= 8 && o < len) else { return Ok((Class::Binary, None)) };
    let count = u16at(&read(dir, 2)?, 0).unwrap_or(0) as usize;
    let table = read(dir + 2, count.min(512) * 12)?;
    let (mut width, mut height, mut bits, mut samples, mut compression, mut planar, mut palette) = (0u64, 0u64, 1u32, 1u32, 1u32, false, false);
    // where the first strip of pixels starts (the others follow it, as a rule); for a
    // picture cut into tiles, the first tile, and how wide tiles are: each is a
    // small picture of its own, rows and all
    let (mut strip, mut tile) = (None, None);
    for e in table.chunks_exact(12) {
        let (Some(tag), Some(kind), Some(n)) = (u16at(e, 0), u16at(e, 2), u32at(e, 4)) else { continue };
        // one value, held in the entry itself: a short (3) or a long (4)
        let value = match kind {
            3 => u16at(e, 8).map(u32::from),
            4 => u32at(e, 8),
            _ => None,
        };
        let Some(v) = value else { continue };
        match tag {
            256 => width = v as u64,
            257 => height = v as u64,
            // (one number per sample: with three or more they are elsewhere, at `v`)
            258 if n <= 2 => bits = v,
            258 => bits = u32at(e, 8).and_then(|at| read(at as u64, 2).ok()).and_then(|b| u16at(&b, 0)).map_or(0, u32::from),
            259 => compression = v,
            262 => palette = v == 3,
            322 => tile = Some(v as u64),
            273 | 324 if n == 1 => strip = Some(v as u64),
            // (several strips: their offsets are a list elsewhere, at `v`)
            273 | 324 => strip = read(v as u64, 4).ok().and_then(|b| if kind == 3 { u16at(&b, 0).map(u64::from) } else { u32at(&b, 0).map(u64::from) }),
            277 => samples = v,
            284 => planar = v == 2,
            _ => {}
        }
    }
    if matches!(compression, 5 | 6 | 7 | 8 | 32946 | 34712 | 34925 | 50000 | 50001) {
        return Ok((Class::Compressed, None));
    }
    // (tags are any 32-bit numbers)
    let frame = (bits / 8).saturating_mul(if planar { 1 } else { samples });
    let pixels = width.saturating_mul(height).saturating_mul((bits / 8) as u64 * samples as u64);
    let plain = compression == 1 && !palette && matches!(bits, 8 | 16) && (1..=MAX_FRAME).contains(&frame);
    if !(plain && pixels <= len && pixels >= len / 2) {
        return Ok((Class::Binary, None));
    }
    // rows of whole pixels, one byte a sample
    let across = tile.unwrap_or(width);
    let rows = match (strip, u32::try_from(across), u32::try_from(across.saturating_mul(samples as u64))) {
        (Some(data), Ok(width), Ok(stride)) if bits == 8 && !planar && samples <= 4 => {
            let l = crate::pix::Layout { channels: samples as u8, width, stride };
            l.valid().then_some((l, data))
        }
        _ => None,
    };
    Ok((Class::Image(frame as u8), rows))
}

/// Plain sound in a WAV file: bytes per frame, from the `fmt ` chunk.
fn wav_frame(h: &[u8]) -> Option<u8> {
    let u16le = |o: usize| h.get(o..o + 2).map(|b| u16::from_le_bytes([b[0], b[1]]));
    let mut pos = 12;
    while let Some(id) = h.get(pos..pos + 4) {
        let size = u32::from_le_bytes(h.get(pos + 4..pos + 8)?.try_into().unwrap()) as usize;
        if id == b"fmt " {
            // 1: whole numbers; 3: floating point; 6, 7: one byte a sample (A-law,
            // mu-law); 0xFFFE: the real code follows the plain fields
            let code = match u16le(pos + 8)? {
                0xFFFE => u16le(pos + 32)?,
                c => c,
            };
            let frame = u16le(pos + 20)? as u32;
            return (matches!(code, 1 | 3 | 6 | 7) && (1..=MAX_FRAME).contains(&frame)).then_some(frame as u8);
        }
        pos = pos.checked_add(8 + size + (size & 1))?;
    }
    None
}

/// Plain sound in an AIFF file: bytes per frame, from the `COMM` chunk.
fn aiff_frame(h: &[u8]) -> Option<u8> {
    let u16be = |o: usize| h.get(o..o + 2).map(|b| u16::from_be_bytes([b[0], b[1]]));
    let compressed = h.get(8..12)? == b"AIFC";
    let mut pos = 12;
    while let Some(id) = h.get(pos..pos + 4) {
        let size = u32::from_be_bytes(h.get(pos + 4..pos + 8)?.try_into().unwrap()) as usize;
        if id == b"COMM" {
            let (channels, bits) = (u16be(pos + 8)? as u32, u16be(pos + 14)? as u32);
            let bytes = match if compressed { h.get(pos + 26..pos + 30)? } else { b"NONE" } {
                b"NONE" | b"sowt" | b"twos" | b"raw " | b"in24" | b"in32" | b"fl32" | b"FL32" | b"fl64" | b"FL64" => bits.div_ceil(8),
                b"ulaw" | b"ULAW" | b"alaw" | b"ALAW" => 1,
                _ => return None,
            };
            let frame = channels * bytes;
            return (1..=MAX_FRAME).contains(&frame).then_some(frame as u8);
        }
        pos = pos.checked_add(8 + size + (size & 1))?;
    }
    None
}

/// A binary PPM or PGM picture (`P6`, `P5`): bytes per pixel, from its header of
/// numbers in text: width, height, the largest sample value.
fn pnm_frame(h: &[u8]) -> Option<u8> {
    let (channels, _, most, _) = pnm_header(h)?;
    match most {
        1..=255 => Some(channels),
        256..=65535 => Some(channels * 2),
        _ => None,
    }
}

/// The header of a binary PPM or PGM picture: channels, width, the largest sample
/// value, and where the pixels start (one byte after the last number).
fn pnm_header(h: &[u8]) -> Option<(u8, u32, u32, usize)> {
    let channels = match h.get(..2)? {
        b"P5" => 1,
        b"P6" => 3,
        _ => return None,
    };
    let mut numbers = Vec::new();
    let mut i = 2;
    while numbers.len() < 3 {
        match *h.get(i)? {
            b'#' => i += h[i..].iter().position(|&c| c == b'\n')?,
            c if c.is_ascii_whitespace() => i += 1,
            c if c.is_ascii_digit() => {
                let end = i + h[i..].iter().position(|c| !c.is_ascii_digit())?;
                numbers.push(std::str::from_utf8(&h[i..end]).ok()?.parse::<u32>().ok()?);
                i = end;
            }
            _ => return None,
        }
    }
    Some((channels, numbers[0], numbers[2], i + 1))
}

pub fn classify_bytes(h: &[u8], ext: &str) -> Class {
    classify_bytes_with(h, ext, true)
}

/// As [`classify_bytes`], with MP3 files told apart or not (`mp3`).
fn classify_bytes_with(h: &[u8], ext: &str, mp3: bool) -> Class {
    let at = |o: usize, m: &[u8]| h.len() >= o + m.len() && &h[o..o + m.len()] == m;
    let u16le = |o: usize| h.get(o..o + 2).map(|b| u16::from_le_bytes([b[0], b[1]]));
    let u32le = |o: usize| h.get(o..o + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap()));

    // JPEG pictures: repacked if they are of a kind that can be (see `classify`)
    if at(0, b"\xFF\xD8\xFF") {
        return Class::Jpeg;
    }
    // MP3 files: repacked if frames follow (see `classify`)
    if mp3 && crate::mp3::starts_like(h) {
        return Class::Mp3;
    }
    // files of Deflate streams: inflated and packed again
    if at(0, b"\x89PNG\r\n\x1a\n") {
        return Class::Deflate(Holds::Picture);
    }
    if at(0, b"PK\x03\x04") || at(0, b"\x1F\x8B\x08") || at(0, b"wOFF") {
        return Class::Deflate(Holds::Archive);
    }
    if at(0, b"%PDF-") {
        return Class::Deflate(Holds::Document);
    }
    // Compressed formats by magic.
    if at(0, b"\x89PNG")
        || at(0, b"PK\x03\x04")
        || at(0, b"\x1F\x8B")
        || at(0, b"\x28\xB5\x2F\xFD")
        || at(0, b"\xFD7zXZ\x00")
        || at(0, b"7z\xBC\xAF\x27\x1C")
        || at(0, b"BZh")
        || at(0, b"Rar!")
        || at(0, b"GIF8")
        // (tagged sound of other kinds; MP3 files are told apart above)
        || crate::mp3::id3_tag(h)
        || at(0, b"fLaC")
        || at(0, b"OggS")
        || at(4, b"ftyp")
        || (at(0, b"RIFF") && (at(8, b"WEBP") || at(8, b"AVI ")))
        || at(0, b"\x1A\x45\xDF\xA3")
        || at(0, b"wOFF")
        || at(0, b"wOF2")
        || at(0, crate::format::MAGIC)
        // MPEG program stream and video; a transport stream: a mark every 188 bytes
        || at(0, b"\x00\x00\x01\xBA")
        || at(0, b"\x00\x00\x01\xB3")
        || (at(0, b"G") && at(188, b"G") && at(376, b"G") && at(564, b"G"))
        // Windows Media (asf, wmv, wma), Flash video, RealMedia
        || at(0, b"\x30\x26\xB2\x75\x8E\x66\xCF\x11")
        || at(0, b"FLV\x01")
        || at(0, b".RMF")
        // JPEG 2000, JPEG XL
        || at(0, b"\x00\x00\x00\x0CjP  ")
        || at(0, b"\x00\x00\x00\x0CJXL ")
        || at(0, b"\xFF\x0A")
        // lz4, lzip, compress, cabinet, xar, rpm
        || at(0, b"\x04\x22\x4D\x18")
        || at(0, b"LZIP")
        || at(0, b"\x1F\x9D")
        || at(0, b"MSCF")
        || at(0, b"xar!")
        || at(0, b"\xED\xAB\xEE\xDB")
        // WavPack, Musepack, True Audio
        || at(0, b"wvpk")
        || at(0, b"MPCK")
        || at(0, b"TTA1")
    {
        return Class::Compressed;
    }
    // ELF
    if at(0, b"\x7FELF") {
        return match u16le(18) {
            Some(0xB7) => Class::ExeArm64,
            Some(0x3E) | Some(0x03) => Class::ExeX86,
            _ => Class::Binary,
        };
    }
    // Mach-O 64-bit little endian
    if at(0, b"\xCF\xFA\xED\xFE") {
        return match u32le(4) {
            Some(0x0100_000C) => Class::ExeArm64,
            Some(0x0100_0007) => Class::ExeX86,
            _ => Class::Binary,
        };
    }
    // Mach-O universal ("fat") binary; Java class files share the magic but have
    // a large version number where fat files have a small slice count.
    if at(0, b"\xCA\xFE\xBA\xBE") {
        let be = |o: usize| h.get(o..o + 4).map(|b| u32::from_be_bytes(b.try_into().unwrap()));
        if let Some(n @ 1..=8) = be(4) {
            let cpus: Vec<u32> = (0..n as usize).filter_map(|k| be(8 + 20 * k)).collect();
            if cpus.contains(&0x0100_000C) {
                return Class::ExeArm64;
            }
            if cpus.contains(&0x0100_0007) {
                return Class::ExeX86;
            }
        }
        return Class::Binary;
    }
    // Windows PE (and .NET assemblies, which use the format on every system): the
    // processor is named in the PE header, which the DOS header points to.
    if at(0, b"MZ") {
        let machine = u32le(0x3C).map(|o| o as usize).filter(|&o| at(o, b"PE\0\0")).and_then(|o| u16le(o + 4));
        return match machine {
            Some(0x014C | 0x8664) => Class::ExeX86,
            Some(0xAA64) => Class::ExeArm64,
            // Other processors, and .NET code compiled ahead of time for macOS or
            // Linux (processor XOR a mark of the system). Those come in pairs, one
            // per processor, that share most of their content: kept together they
            // pack smaller than each with its filter (measured 6% on one app).
            Some(_) => Class::Binary,
            // an old DOS program, or a header further in than we look
            None => Class::ExeX86,
        };
    }
    // Sound as plain samples: WAV (and its 64-bit forms), AIFF, Core Audio, Sun/NeXT.
    if (at(0, b"RIFF") || at(0, b"RF64") || at(0, b"BW64")) && at(8, b"WAVE") {
        return wav_frame(h).map_or(Class::Binary, Class::Audio);
    }
    if at(0, b"FORM") && (at(8, b"AIFF") || at(8, b"AIFC")) {
        return aiff_frame(h).map_or(Class::Binary, Class::Audio);
    }
    let u32be = |o: usize| h.get(o..o + 4).map(|b| u32::from_be_bytes(b.try_into().unwrap()));
    if at(0, b"caff") && at(8, b"desc") {
        // the format's four letters, then (two fields on) the bytes in a frame
        let frame = u32be(36).filter(|f| (1..=MAX_FRAME).contains(f));
        return match (&h.get(28..32), frame) {
            (Some(b"lpcm" | b"ulaw" | b"alaw"), Some(f)) => Class::Audio(f as u8),
            (Some(b"aac " | b"alac" | b".mp3" | b"opus" | b"flac"), _) => Class::Compressed,
            _ => Class::Binary,
        };
    }
    if at(0, b".snd") {
        // encoding: 1 mu-law, 2-5 whole numbers of 1-4 bytes, 6-7 floating point, 27 A-law
        let bytes = match u32be(12) {
            Some(1 | 2 | 27) => 1,
            Some(3) => 2,
            Some(4) => 3,
            Some(5 | 6) => 4,
            Some(7) => 8,
            _ => 0,
        };
        let frame = u32be(20).unwrap_or(0).saturating_mul(bytes);
        return if (1..=MAX_FRAME).contains(&frame) { Class::Audio(frame as u8) } else { Class::Binary };
    }
    // Pictures as plain pixels. BMP: 24 or 32 bits a pixel, not compressed (0), or
    // with the bits of each colour spelled out (3, 6). TIFF: see `classify`.
    if at(0, b"BM") && matches!(u32le(30), Some(0 | 3 | 6)) {
        match u16le(28) {
            Some(24) => return Class::Image(3),
            Some(32) => return Class::Image(4),
            _ => {}
        }
    }
    if let Some(frame) = pnm_frame(h) {
        return Class::Image(frame);
    }
    if COMPRESSED_EXT.contains(&ext) {
        return Class::Compressed;
    }
    if is_text(h) {
        Class::Text
    } else {
        Class::Binary
    }
}

// ---------------------------------------------------------------------------------------
// already-compressed files that are worth compressing after all
//
// Storing a jpg or a zip as it is costs nothing and loses almost nothing: its bytes
// look random. Two cases are different, and both are cheap to see:
// - files that share content (two zips holding the same compressed member, a file and
//   its edited copy): the bytes look random but occur twice, which an LZ coder with a
//   big dictionary turns into one copy;
// - files that are not really compressed (a zip of stored members, a tiny image that
//   is mostly metadata).

/// Files are read for the test in segments of this size, on all cores.
const SEGMENT: u64 = 8 << 20;
/// Content-defined chunks: a cut wherever a rolling hash of the last 64 bytes has its
/// top 13 bits clear, so on average every 8 KiB past the minimum. The same bytes give
/// the same cuts wherever they sit in a file.
const CHUNK_MIN: usize = 2 << 10;
const CHUNK_MAX: usize = 64 << 10;
const CUT_MASK: u64 = 0xFFF8 << 48;

/// One random number per byte value (splitmix64), for the rolling hash.
const GEAR: [u64; 256] = {
    let mut t = [0u64; 256];
    let mut x = 0u64;
    let mut i = 0;
    while i < 256 {
        x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = x;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        t[i] = z ^ (z >> 31);
        i += 1;
    }
    t
};

/// Cut `data` into content-defined chunks; one number per chunk: its CRC-32 in the high
/// half, its length in the low half.
fn chunk_marks(data: &[u8], out: &mut Vec<u64>) {
    let mut start = 0;
    while start < data.len() {
        let limit = (start + CHUNK_MAX).min(data.len());
        let first_cut = start + CHUNK_MIN;
        // the hash only depends on the last 64 bytes: start it that far before the
        // first place a cut may fall
        let mut i = (first_cut - 64).min(limit);
        let mut h = 0u64;
        let mut cut = limit;
        while i < limit {
            h = (h << 1).wrapping_add(GEAR[data[i] as usize]);
            i += 1;
            if i >= first_cut && h & CUT_MASK == 0 {
                cut = i;
                break;
            }
        }
        let chunk = &data[start..cut];
        out.push((crc32fast::hash(chunk) as u64) << 32 | chunk.len() as u64);
        start = cut;
    }
}

/// Short repeats, which the chunks above are too coarse for (a video stream repeats a
/// frame in pieces of a few hundred bytes, each under a header of its own): the hash of
/// a 64-byte window, taken where its top 12 bits are clear, so for one window in 4096.
/// The same 64 bytes are taken wherever they occur, so the share of windows seen twice
/// is the share of the data that repeats.
const WINDOW_MASK: u64 = 0xFFF << 52;
const MIN_WINDOWS: u64 = 8;

fn window_marks(data: &[u8], out: &mut Vec<u64>) {
    let mut h = 0u64;
    // (not before 64 bytes are in the hash; and after a mark not for another 64, or a
    // run of one byte would be all marks)
    let mut from = 63;
    for (i, &b) in data.iter().enumerate() {
        h = (h << 1).wrapping_add(GEAR[b as usize]);
        if h & WINDOW_MASK == 0 && i >= from {
            out.push(h);
            from = i + 64;
        }
    }
}

/// True if samples of the file shrink by 2% or more under a quick compressor (the
/// strong one then takes about twice that, and the light settings would leave a part
/// of it): the
/// whole file if it is small, else its start, middle and end, two of which must agree
/// (a video with an index at the front is not compressible).
fn samples_shrink(f: &File, len: u64) -> std::io::Result<bool> {
    use std::os::unix::fs::FileExt;
    const SAMPLE: u64 = 256 << 10;
    let shrinks = |off: u64, n: u64| -> std::io::Result<bool> {
        let mut buf = vec![0u8; n as usize];
        f.read_exact_at(&mut buf, off)?;
        Ok(zstd::bulk::compress(&buf, 1)?.len() as u64 * 100 <= n * 98)
    };
    if len <= 3 * SAMPLE {
        return shrinks(0, len);
    }
    let mut votes = 0;
    for off in [0, (len - SAMPLE) / 2, len - SAMPLE] {
        votes += shrinks(off, SAMPLE)? as u32;
    }
    Ok(votes >= 2)
}

/// The test reads what it looks at once more than packing does. Up to this much stored
/// data it looks at all of it; above, at a part spread evenly over the files, about
/// this much in total.
const TEST_BUDGET: u64 = 4 << 30;
/// Above the budget, files are taken in runs of this many (neighbours in a folder are
/// the likeliest to share content), every n-th run.
const TEST_RUN: usize = 64;

/// What the test of already-compressed files found in one of them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Worth {
    /// as dense as its name says, and nothing in it twice
    No,
    /// not as compressed as its name says: a quick compressor takes 2% or more off
    /// samples of it (padding in a video stream, an archive of stored members, text
    /// under a zip's name)
    Shrinks,
    /// 2% or more of it is content that occurs twice among these files: whole chunks,
    /// or enough of the 64-byte windows looked at
    Repeats,
}

/// For files classified as already compressed (path and length): which of them are
/// worth compressing after all, with the big dictionary, and why. (They get 7-Zip's
/// own settings, see [`crate::codec::dense`].)
pub fn worth_compressing(files: &[(&Path, u64)]) -> std::io::Result<Vec<Worth>> {
    worth_compressing_within(files, TEST_BUDGET)
}

fn worth_compressing_within(files: &[(&Path, u64)], budget: u64) -> std::io::Result<Vec<Worth>> {
    use rayon::prelude::*;
    use std::os::unix::fs::FileExt;
    let named = |i: usize, e: std::io::Error| std::io::Error::new(e.kind(), format!("reading {}: {e}", files[i].0.display()));
    // Over the budget by a factor n: every n-th run of files, and of each of those
    // every n-th segment (the same ones in every file: a copy of a big file is found
    // wherever the two were cut).
    let total: u64 = files.iter().map(|f| f.1).sum();
    let nth = total.div_ceil(budget.max(1)).max(1);
    let tested = |i: usize| (i / TEST_RUN) as u64 % nth == 0;
    let segments: Vec<(usize, u64, u64)> = files
        .iter()
        .enumerate()
        .filter(|(i, _)| tested(*i))
        .flat_map(|(i, &(_, len))| (0..len.div_ceil(SEGMENT)).step_by(nth as usize).map(move |k| (i, k * SEGMENT, SEGMENT.min(len - k * SEGMENT))))
        .collect();
    let marks: Vec<(usize, Vec<u64>, Vec<u64>)> = segments
        .par_iter()
        .map(|&(i, off, len)| {
            let mut buf = vec![0u8; len as usize];
            File::open(files[i].0).and_then(|f| f.read_exact_at(&mut buf, off)).map_err(|e| named(i, e))?;
            let (mut chunks, mut windows) = (Vec::with_capacity(buf.len() / 4096), Vec::with_capacity(buf.len() / 2048));
            chunk_marks(&buf, &mut chunks);
            window_marks(&buf, &mut windows);
            Ok((i, chunks, windows))
        })
        .collect::<std::io::Result<_>>()?;
    let count = |all: &mut dyn Iterator<Item = u64>| {
        let mut seen: std::collections::HashMap<u64, u32> = std::collections::HashMap::new();
        all.for_each(|m| *seen.entry(m).or_default() += 1);
        seen
    };
    let seen = count(&mut marks.iter().flat_map(|(_, m, _)| m.iter().copied()));
    let seen_windows = count(&mut marks.iter().flat_map(|(_, _, w)| w.iter().copied()));
    // per file: bytes looked at, and how many of them occur twice; the same in windows
    let (mut looked, mut twice) = (vec![0u64; files.len()], vec![0u64; files.len()]);
    let (mut windows, mut windows_twice) = (vec![0u64; files.len()], vec![0u64; files.len()]);
    for (i, m, w) in &marks {
        looked[*i] += m.iter().map(|m| m & 0xFFFF_FFFF).sum::<u64>();
        twice[*i] += m.iter().filter(|m| seen[m] > 1).map(|m| m & 0xFFFF_FFFF).sum::<u64>();
        windows[*i] += w.len() as u64;
        windows_twice[*i] += w.iter().filter(|w| seen_windows[w] > 1).count() as u64;
    }
    files
        .par_iter()
        .enumerate()
        .map(|(i, &(path, len))| {
            if len == 0 || !tested(i) {
                return Ok(Worth::No);
            }
            if File::open(path).and_then(|f| samples_shrink(&f, len)).map_err(|e| named(i, e))? {
                return Ok(Worth::Shrinks);
            }
            // (a handful of windows says little: one shared header would be 2% of them)
            let chunks = looked[i] > 0 && twice[i] * 50 >= looked[i];
            let short = windows_twice[i] >= MIN_WINDOWS && windows_twice[i] * 50 >= windows[i];
            Ok(if chunks || short { Worth::Repeats } else { Worth::No })
        })
        .collect()
}

fn is_text(h: &[u8]) -> bool {
    if h.contains(&0) {
        return false;
    }
    let ctrl = h
        .iter()
        .filter(|&&b| b < 0x20 && !matches!(b, b'\n' | b'\r' | b'\t' | 0x0C | 0x1B))
        .count();
    ctrl * 100 <= h.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn basics() {
        assert_eq!(classify_bytes(b"hello world\n", "txt"), Class::Text);
        assert_eq!(classify_bytes(b"\x89PNG\r\n", ""), Class::Compressed);
        let mut macho = vec![0xCF, 0xFA, 0xED, 0xFE];
        macho.extend_from_slice(&0x0100_000Cu32.to_le_bytes());
        assert_eq!(classify_bytes(&macho, ""), Class::ExeArm64);
        assert_eq!(classify_bytes(&[1, 0, 2, 0], "bin"), Class::Binary);
        // Windows programs: by the processor in the PE header
        let pe = |machine: u16| {
            let mut h = b"MZ".to_vec();
            h.resize(0x3C, 0);
            h.extend_from_slice(&0x80u32.to_le_bytes());
            h.resize(0x80, 0);
            h.extend_from_slice(b"PE\0\0");
            h.extend_from_slice(&machine.to_le_bytes());
            h
        };
        assert_eq!(classify_bytes(&pe(0x8664), "dll"), Class::ExeX86);
        assert_eq!(classify_bytes(&pe(0x014C), "exe"), Class::ExeX86);
        assert_eq!(classify_bytes(&pe(0xAA64), "dll"), Class::ExeArm64);
        assert_eq!(classify_bytes(&pe(0xEC20), "dll"), Class::Binary);
        assert_eq!(classify_bytes(&pe(0xC020), "dll"), Class::Binary);
        assert_eq!(classify_bytes(&pe(0x0200), "dll"), Class::Binary);
        assert_eq!(classify_bytes(b"MZ and nothing like a header after it", "exe"), Class::ExeX86);
    }

    fn noise(n: usize, mut x: u64) -> Vec<u8> {
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x >> 24) as u8
            })
            .collect()
    }

    /// The same bytes are cut the same way wherever they sit.
    #[test]
    fn chunks_follow_content() {
        let shared = noise(400_000, 1);
        let a = [noise(70_001, 2), shared.clone(), noise(30_000, 3)].concat();
        let b = [noise(5, 4), shared.clone(), noise(123_456, 5)].concat();
        let (mut ma, mut mb) = (Vec::new(), Vec::new());
        chunk_marks(&a, &mut ma);
        chunk_marks(&b, &mut mb);
        assert_eq!(ma.iter().map(|m| m & 0xFFFF_FFFF).sum::<u64>(), a.len() as u64);
        assert!(ma.iter().all(|m| (m & 0xFFFF_FFFF) as usize <= CHUNK_MAX));
        let set: std::collections::HashSet<u64> = ma.iter().copied().collect();
        let common: u64 = mb.iter().filter(|m| set.contains(m)).map(|m| m & 0xFFFF_FFFF).sum();
        assert!(common > 350_000, "only {common} of 400000 shared bytes line up");
        // average chunk size is in the expected range
        let avg = a.len() / ma.len();
        assert!((4_000..20_000).contains(&avg), "average chunk {avg}");
    }

    #[test]
    fn finds_files_worth_compressing() {
        let t = tempfile::tempdir().unwrap();
        let shared = noise(300_000, 7);
        let prose: Vec<u8> = (0..60_000).flat_map(|i| format!("entry {i} of the list\n").into_bytes()).collect();
        // one film in two containers: the same stream in packets of 184 and of 2000
        // bytes, every packet under a header of its own
        let film = noise(700_000, 20);
        let packets = |size: usize, header: usize| -> Vec<u8> {
            film.chunks(size).enumerate().flat_map(|(i, piece)| [&noise(header, 1000 + i as u64)[..], piece].concat()).collect()
        };
        let files: Vec<(&str, Vec<u8>, Worth)> = vec![
            // two "zips" holding the same compressed member at different places
            ("a.zip", [noise(1_000_000, 1), shared.clone(), noise(200_000, 2)].concat(), Worth::Repeats),
            ("b.zip", [noise(77, 3), shared.clone(), noise(500_000, 4)].concat(), Worth::Repeats),
            // really compressed, nothing in common
            ("c.jpg", noise(900_000, 5), Worth::No),
            ("d.mp4", noise(2_000_000, 6), Worth::No),
            // compressed only by name
            ("e.zip", prose.clone(), Worth::Shrinks),
            ("small.png", b"\x89PNG and then a lot of the same the same the same the same the same".repeat(20), Worth::Shrinks),
            // a compressible index at the front of a big incompressible file
            ("f.mov", [b"index entry, offset and size; ".repeat(7_000), noise(3_000_000, 8)].concat(), Worth::No),
            // a tiny shared part does not count
            ("g.jpg", [noise(2_000_000, 9), shared[..20_000].to_vec()].concat(), Worth::No),
            // repeats too short for the chunks
            ("h.ts", packets(184, 4), Worth::Repeats),
            ("i.mpg", packets(2000, 14), Worth::Repeats),
            // a stream with a fifth of padding
            ("j.wmv", noise(1_500_000, 30).chunks(8_000).flat_map(|c| [c, &[0u8; 2_000][..]].concat()).collect(), Worth::Shrinks),
        ];
        let paths: Vec<std::path::PathBuf> = files.iter().map(|(n, _, _)| t.path().join(n)).collect();
        for (p, (_, data, _)) in paths.iter().zip(&files) {
            std::fs::write(p, data).unwrap();
        }
        let input: Vec<(&Path, u64)> = paths.iter().zip(&files).map(|(p, (_, d, _))| (p.as_path(), d.len() as u64)).collect();
        let got = worth_compressing(&input).unwrap();
        for ((name, _, want), got) in files.iter().zip(&got) {
            assert_eq!(got, want, "{name}");
        }
        // a file that went missing is an error with its name
        std::fs::remove_file(&paths[2]).unwrap();
        let e = worth_compressing(&input).unwrap_err();
        assert!(e.to_string().contains("c.jpg"), "{e}");
    }

    /// Over the budget the test looks at a part of the files only: whole runs of
    /// neighbours, and of big files the same segments in each.
    #[test]
    fn test_of_stored_files_keeps_to_its_budget() {
        let t = tempfile::tempdir().unwrap();
        // 200 small files that would all be flagged (text behind a zip's name)
        let prose: Vec<u8> = (0..400).flat_map(|i| format!("entry {i} of the list\n").into_bytes()).collect();
        let paths: Vec<std::path::PathBuf> = (0..200).map(|i| t.path().join(format!("{i:03}.zip"))).collect();
        for p in &paths {
            std::fs::write(p, &prose).unwrap();
        }
        let input: Vec<(&Path, u64)> = paths.iter().map(|p| (p.as_path(), prose.len() as u64)).collect();
        let total = (prose.len() * paths.len()) as u64;
        assert!(worth_compressing_within(&input, total).unwrap().iter().all(|&w| w == Worth::Shrinks), "within the budget: all of them");
        // three times over: every third run of 64 (files 0-63 and 192-199)
        let got = worth_compressing_within(&input, total / 3 + 1).unwrap();
        for (i, &w) in got.iter().enumerate() {
            assert_eq!(w != Worth::No, (i / TEST_RUN) % 3 == 0, "file {i}");
        }
        assert_eq!(got.iter().filter(|&&w| w != Worth::No).count(), 72);
        // an unreadable file outside the part looked at does not matter to the test
        std::fs::remove_file(&paths[100]).unwrap();
        assert!(worth_compressing_within(&input, total / 3 + 1).is_ok());

        // two big files, the second a copy of the first with other bytes at its end:
        // found from their first segments alone
        let big = noise(2 * SEGMENT as usize + 5_000, 11);
        let copy = [&big[..2 * SEGMENT as usize], &noise(9_000, 12)].concat();
        let lone = noise(SEGMENT as usize + 1, 13);
        let files = [("x.mkv", &big, Worth::Repeats), ("y.mkv", &copy, Worth::Repeats), ("z.mkv", &lone, Worth::No)];
        let paths: Vec<std::path::PathBuf> = files.iter().map(|(n, _, _)| t.path().join(n)).collect();
        for (p, (_, data, _)) in paths.iter().zip(&files) {
            std::fs::write(p, data).unwrap();
        }
        let input: Vec<(&Path, u64)> = paths.iter().zip(&files).map(|(p, (_, d, _))| (p.as_path(), d.len() as u64)).collect();
        let got = worth_compressing_within(&input, 2 * SEGMENT).unwrap();
        for ((name, _, want), got) in files.iter().zip(&got) {
            assert_eq!(got, want, "{name}");
        }
    }

    /// A WAV header: format code, channels, bits a sample; `before` is a chunk some
    /// writers put ahead of the format.
    fn wav(code: u16, channels: u16, bits: u16, before: &[u8]) -> Vec<u8> {
        let frame = channels * bits.div_ceil(8);
        let mut h = b"RIFF\0\0\0\0WAVE".to_vec();
        h.extend_from_slice(before);
        h.extend_from_slice(b"fmt ");
        h.extend_from_slice(&if code == 0xFFFE { 40u32 } else { 16 }.to_le_bytes());
        for v in [code, channels] {
            h.extend_from_slice(&v.to_le_bytes());
        }
        h.extend_from_slice(&44100u32.to_le_bytes());
        h.extend_from_slice(&(44100 * frame as u32).to_le_bytes());
        for v in [frame, bits] {
            h.extend_from_slice(&v.to_le_bytes());
        }
        if code == 0xFFFE {
            // extension: its size, valid bits, speaker mask, then the real code
            h.extend_from_slice(&[22, 0, bits as u8, 0, 3, 0, 0, 0, 1, 0]);
            h.extend_from_slice(&[0; 14]);
        }
        h.extend_from_slice(b"data\0\0\0\0");
        h
    }

    fn aiff(kind: &[u8; 4], channels: u16, bits: u16, coding: &[u8]) -> Vec<u8> {
        let mut h = b"FORM\0\0\0\0".to_vec();
        h.extend_from_slice(kind);
        h.extend_from_slice(b"COMM");
        h.extend_from_slice(&(18 + coding.len() as u32).to_be_bytes());
        h.extend_from_slice(&channels.to_be_bytes());
        h.extend_from_slice(&[0, 0, 0, 100]); // frames
        h.extend_from_slice(&bits.to_be_bytes());
        h.extend_from_slice(&[0x40, 0x0E, 0xAC, 0x44, 0, 0, 0, 0, 0, 0]); // 44100 as an 80-bit float
        h.extend_from_slice(coding);
        // (the chunk's size, then where in it the samples start and their block size)
        h.extend_from_slice(b"SSND\0\0\0\0\0\0\0\0\0\0\0\0");
        h
    }

    #[test]
    fn sound_as_plain_samples() {
        assert_eq!(classify_bytes(&wav(1, 2, 16, b""), "wav"), Class::Audio(4));
        assert_eq!(classify_bytes(&wav(1, 1, 24, b""), "wav"), Class::Audio(3));
        assert_eq!(classify_bytes(&wav(0xFFFE, 6, 24, b""), "wav"), Class::Binary, "frames over 16 bytes are left alone");
        assert_eq!(classify_bytes(&wav(0xFFFE, 2, 24, b""), "wav"), Class::Audio(6));
        // the format after another chunk (of odd length, so padded)
        assert_eq!(classify_bytes(&wav(1, 2, 16, b"JUNK\x03\0\0\0abc\0"), "wav"), Class::Audio(4));
        // compressed inside the WAV container (ADPCM, MP3): not samples
        assert_eq!(classify_bytes(&wav(2, 2, 4, b""), "wav"), Class::Binary);
        assert_eq!(classify_bytes(&wav(0x55, 2, 0, b""), "wav"), Class::Binary);
        assert_eq!(classify_bytes(b"RIFF\0\0\0\0WAVEfmt ", "wav"), Class::Binary);

        assert_eq!(classify_bytes(&aiff(b"AIFF", 2, 16, b""), "aiff"), Class::Audio(4));
        assert_eq!(classify_bytes(&aiff(b"AIFF", 1, 24, b""), "aif"), Class::Audio(3));
        assert_eq!(classify_bytes(&aiff(b"AIFC", 2, 16, b"sowt\0\0"), "aifc"), Class::Audio(4));
        assert_eq!(classify_bytes(&aiff(b"AIFC", 2, 16, b"ulaw\0\0"), "aifc"), Class::Audio(2));
        assert_eq!(classify_bytes(&aiff(b"AIFC", 2, 16, b"ima4\0\0"), "aifc"), Class::Binary);
        assert_eq!(classify_bytes(b"FORM\0\0\0\0AIFFCOMM", "aiff"), Class::Binary);

        // Core Audio: "caff", version, flags; "desc", its size; rate, format, flags,
        // bytes in a frame
        let caf = |format: &[u8; 4], frame: u32| {
            let mut h = b"caff\0\x01\0\0desc\0\0\0\0\0\0\0\x20".to_vec();
            h.extend_from_slice(&44100f64.to_be_bytes());
            h.extend_from_slice(format);
            h.extend_from_slice(&[0; 4]);
            h.extend_from_slice(&frame.to_be_bytes());
            h.extend_from_slice(&[0; 12]);
            h
        };
        assert_eq!(classify_bytes(&caf(b"lpcm", 4), "caf"), Class::Audio(4));
        assert_eq!(classify_bytes(&caf(b"alac", 0), "caf"), Class::Compressed);
        assert_eq!(classify_bytes(&caf(b"ima4", 34), "caf"), Class::Binary);

        // Sun/NeXT: ".snd", data offset, data size, encoding, rate, channels
        let au = |encoding: u32, channels: u32| [&b".snd\0\0\0\x18\xFF\xFF\xFF\xFF"[..], &encoding.to_be_bytes(), &[0, 0, 0xAC, 0x44], &channels.to_be_bytes()].concat();
        assert_eq!(classify_bytes(&au(3, 2), "au"), Class::Audio(4));
        assert_eq!(classify_bytes(&au(1, 1), "au"), Class::Audio(1));
        assert_eq!(classify_bytes(&au(23, 1), "au"), Class::Binary); // ADPCM
    }

    #[test]
    fn pictures_as_plain_pixels() {
        // BMP: "BM", file size, reserved, data offset; header size, width, height,
        // planes, bits a pixel, compression
        let bmp = |bits: u16, compression: u32| {
            let mut h = b"BM\0\0\0\0\0\0\0\0\x36\0\0\0\x28\0\0\0".to_vec();
            h.extend_from_slice(&[64, 0, 0, 0, 64, 0, 0, 0, 1, 0]);
            h.extend_from_slice(&bits.to_le_bytes());
            h.extend_from_slice(&compression.to_le_bytes());
            h.extend_from_slice(&[0; 20]);
            h
        };
        assert_eq!(classify_bytes(&bmp(24, 0), "bmp"), Class::Image(3));
        assert_eq!(classify_bytes(&bmp(32, 3), "bmp"), Class::Image(4));
        assert_eq!(classify_bytes(&bmp(8, 0), "bmp"), Class::Binary); // numbers of colours in a palette
        assert_eq!(classify_bytes(&bmp(8, 1), "bmp"), Class::Binary); // run-length coded
        assert_eq!(classify_bytes(&bmp(24, 4), "bmp"), Class::Binary); // a JPEG inside

        assert_eq!(classify_bytes(b"P6\n# made by hand\n640 480\n255\n\x10\x20\x30", "ppm"), Class::Image(3));
        assert_eq!(classify_bytes(b"P6 640 480 65535\n\0\x10", "ppm"), Class::Image(6));
        assert_eq!(classify_bytes(b"P5\n640 480\n255\n\x10", "pgm"), Class::Image(1));
        assert_eq!(classify_bytes(b"P3\n2 2\n255\n1 2 3 4 5 6\n", "ppm"), Class::Text); // the text form
        assert_eq!(classify_bytes(b"P6 is a paper size nobody uses\n", "txt"), Class::Text);
    }

    #[test]
    fn more_compressed_formats() {
        for (magic, what) in [
            (&b"\x00\x00\x01\xBA\x44\x00"[..], "MPEG program stream"),
            (b"\x00\x00\x01\xB3\x16\x00", "MPEG video"),
            (b"\x30\x26\xB2\x75\x8E\x66\xCF\x11\xA6\xD9", "Windows Media"),
            (b"FLV\x01\x05\0\0\0\x09", "Flash video"),
            (b"\x04\x22\x4D\x18\x64\x40", "lz4"),
            (b"MSCF\0\0\0\0", "cabinet"),
        ] {
            assert_eq!(classify_bytes(magic, ""), Class::Compressed, "{what}");
        }
        let mut ts = vec![0x11u8; 4 * 188];
        (0..4).for_each(|k| ts[k * 188] = b'G');
        assert_eq!(classify_bytes(&ts, ""), Class::Compressed, "transport stream");
        for ext in ["mpg", "m2ts", "wmv", "ape", "cr2", "cab", "xlsm"] {
            assert_eq!(classify_bytes(&[7, 0, 9, 0, 200, 1], ext), Class::Compressed, "{ext}");
        }
    }

    /// A TIFF file of `w` x `h` pixels, three samples of `bits` each, written the way
    /// most programs do: pixels first, the table that describes them at the end.
    fn tiff_file(big_endian: bool, w: u32, h: u32, bits: u16, compression: u16, pixels: &[u8]) -> Vec<u8> {
        let n16 = |v: u16| if big_endian { v.to_be_bytes() } else { v.to_le_bytes() };
        let n32 = |v: u32| if big_endian { v.to_be_bytes() } else { v.to_le_bytes() };
        let mut f = if big_endian { b"MM\0*".to_vec() } else { b"II*\0".to_vec() };
        let bits_at = 8 + pixels.len() as u32;
        f.extend_from_slice(&n32(bits_at + 6));
        f.extend_from_slice(pixels);
        (0..3).for_each(|_| f.extend_from_slice(&n16(bits)));
        // tag, type (3 short, 4 long), count, value
        let entries: [(u16, u16, u32, u32); 8] =
            [(256, 4, 1, w), (257, 4, 1, h), (258, 3, 3, bits_at), (259, 3, 1, compression as u32), (262, 3, 1, 2), (273, 4, 1, 8), (277, 3, 1, 3), (279, 4, 1, pixels.len() as u32)];
        f.extend_from_slice(&n16(entries.len() as u16));
        for (tag, kind, count, value) in entries {
            f.extend_from_slice(&n16(tag));
            f.extend_from_slice(&n16(kind));
            f.extend_from_slice(&n32(count));
            if kind == 3 && count == 1 {
                f.extend_from_slice(&n16(value as u16));
                f.extend_from_slice(&[0, 0]);
            } else {
                f.extend_from_slice(&n32(value));
            }
        }
        f.extend_from_slice(&[0; 4]);
        f
    }

    /// A picture with soft gradients and a little noise: `bytes` a sample.
    fn gradient(w: u32, h: u32, bytes: usize) -> Vec<u8> {
        let mut x = 5u64;
        let mut out = Vec::new();
        for row in 0..h {
            for col in 0..w {
                for ch in 0..3u32 {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    let v = (row * 37 + col * (20 + ch * 9)) + (x % 5) as u32 * 40;
                    out.extend_from_slice(&(v as u16).to_be_bytes()[2 - bytes..]);
                }
            }
        }
        out
    }

    #[test]
    fn files_decide_by_their_content() {
        let t = tempfile::tempdir().unwrap();
        let put = |name: &str, data: &[u8]| {
            let p = t.path().join(name);
            std::fs::write(&p, data).unwrap();
            classify(&p).unwrap()
        };
        // TIFF, either byte order, 8 and 16 bits
        let (w, h) = (300, 200);
        assert_eq!(put("le.tiff", &tiff_file(false, w, h, 8, 1, &gradient(w, h, 1))), Class::Image(3));
        assert_eq!(put("be.tif", &tiff_file(true, w, h, 8, 1, &gradient(w, h, 1))), Class::Image(3));
        assert_eq!(put("deep.tif", &tiff_file(true, w, h, 16, 1, &gradient(w, h, 2))), Class::Image(6));
        // compressed pixels (LZW), whatever they look like
        assert_eq!(put("lzw.tif", &tiff_file(false, w, h, 8, 5, &noise(50_000, 3))), Class::Compressed);
        // a camera's raw file: the first picture is a small preview, the rest is not pixels
        let mut raw = tiff_file(false, 16, 16, 8, 1, &gradient(16, 16, 1));
        raw.extend_from_slice(&noise(200_000, 4));
        assert_eq!(put("camera.dng", &raw), Class::Binary);
        // a table that points outside the file, or at itself
        assert_eq!(put("bad.tif", b"II*\0\xFF\xFF\xFF\x7F"), Class::Binary);
        assert_eq!(put("short.tif", b"II*\0"), Class::Binary);

        // sound: a slow wave gains from the filter, noise and silence do not
        let wave: Vec<u8> = (0..60_000).flat_map(|i| [((i as f64 / 40.0).sin() * 9000.0) as i16, ((i as f64 / 55.0).cos() * 7000.0) as i16]).flat_map(i16::to_le_bytes).collect();
        // (its layout is known, so it is predicted: see `sound_whose_layout_is_known`)
        assert!(matches!(put("wave.wav", &[wav(1, 2, 16, b""), wave.clone()].concat()), Class::Pcm(l, 0) if l.frame() == 4));
        assert!(matches!(put("wave.aiff", &[aiff(b"AIFC", 2, 16, b"sowt\0\0"), wave.clone()].concat()), Class::Pcm(l, 0) if l.frame() == 4));
        // floating point is not predicted, but still gains from the filter
        let floats: Vec<u8> = (0..120_000).flat_map(|i| ((i as f32 / 40.0).sin() * 0.3).to_le_bytes()).collect();
        assert_eq!(put("float.wav", &[wav(3, 2, 32, b""), floats].concat()), Class::Audio(8));
        assert_eq!(put("noise.wav", &[wav(1, 2, 16, b""), noise(240_000, 9)].concat()), Class::Binary);
        assert_eq!(put("silence.wav", &[wav(1, 2, 16, b""), vec![0; 240_000]].concat()), Class::Binary);
        assert_eq!(put("empty.wav", &wav(1, 2, 16, b"")), Class::Binary);
    }

    /// Two channels of slow waves with a little hiss, as samples of `bytes` bytes.
    fn waves(bytes: usize, big_endian: bool, unsigned: bool, frames: usize) -> Vec<u8> {
        let mut x = 7u64;
        let mut out = Vec::new();
        for i in 0..frames {
            for ch in 0..2 {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                let v = ((i as f64 / (37.0 + 20.0 * ch as f64)).sin() * 0.3 * (1u64 << (8 * bytes - 1)) as f64) as i64 + (x >> 60) as i64;
                let v = if unsigned { v + (1 << (8 * bytes - 1)) } else { v };
                let le = &v.to_le_bytes()[..bytes];
                if big_endian { out.extend(le.iter().rev()) } else { out.extend_from_slice(le) }
            }
        }
        out
    }

    #[test]
    fn sound_whose_layout_is_known() {
        use crate::pcm::Layout;
        let t = tempfile::tempdir().unwrap();
        let put = |name: &str, head: &[u8], data: &[u8]| {
            let p = t.path().join(name);
            std::fs::write(&p, [head, data].concat()).unwrap();
            classify(&p).unwrap()
        };
        let known = |bytes: u8, big_endian: bool, unsigned: bool, head: &[u8]| Class::Pcm(Layout { bytes, channels: 2, big_endian, unsigned }, (head.len() % (2 * bytes as usize)) as u8);
        let frames = 60_000;

        // WAV: little-endian; one byte a sample counts from 0
        for (bits, code) in [(8u16, 1u16), (16, 1), (24, 1), (24, 0xFFFE), (32, 1)] {
            let bytes = (bits / 8) as u8;
            let head = wav(code, 2, bits, b"");
            assert_eq!(put("a.wav", &head, &waves(bytes as usize, false, bits == 8, frames)), known(bytes, false, bits == 8, &head), "{bits} bits, code {code:#x}");
        }
        // a chunk in front moves the samples off multiples of a frame
        let head = wav(1, 2, 16, b"LIST\x06\0\0\0abcdef");
        assert_eq!(head.len() % 4, 2);
        assert_eq!(put("moved.wav", &head, &waves(2, false, false, frames)), known(2, false, false, &head));

        // AIFF: big-endian, unless the newer kind says otherwise
        let head = aiff(b"AIFF", 2, 16, b"");
        assert_eq!(put("a.aiff", &head, &waves(2, true, false, frames)), known(2, true, false, &head));
        let head = aiff(b"AIFF", 2, 24, b"");
        assert_eq!(put("b.aiff", &head, &waves(3, true, false, frames)), known(3, true, false, &head));
        let head = aiff(b"AIFC", 2, 16, b"sowt\0\0");
        assert_eq!(put("a.aifc", &head, &waves(2, false, false, frames)), known(2, false, false, &head));
        let head = aiff(b"AIFC", 2, 16, b"NONE\0\0");
        assert_eq!(put("b.aifc", &head, &waves(2, true, false, frames)), known(2, true, false, &head));

        // Core Audio: flags say which end comes first; the samples follow 4 bytes
        // after the chunk's size
        let caf = |flags: u32, bytes: u32| {
            let mut h = b"caff\0\x01\0\0desc\0\0\0\0\0\0\0\x20".to_vec();
            h.extend_from_slice(&44100f64.to_be_bytes());
            h.extend_from_slice(b"lpcm");
            for v in [flags, 2 * bytes, 1, 2, 8 * bytes] {
                h.extend_from_slice(&v.to_be_bytes());
            }
            h.extend_from_slice(b"data\xFF\xFF\xFF\xFF\xFF\xFF\xFF\xFF\0\0\0\0");
            h
        };
        let head = caf(2, 2);
        assert_eq!(put("a.caf", &head, &waves(2, false, false, frames)), known(2, false, false, &head));
        let head = caf(0, 3);
        assert_eq!(put("b.caf", &head, &waves(3, true, false, frames)), known(3, true, false, &head));

        // Sun/NeXT: big-endian, the header says where the samples start
        let head = [&b".snd\0\0\0\x1A\xFF\xFF\xFF\xFF\0\0\0\x03\0\0\xAC\x44\0\0\0\x02"[..], b"hi"].concat();
        assert_eq!(head.len(), 0x1A);
        assert_eq!(put("a.au", &head, &waves(2, true, false, frames)), known(2, true, false, &head));

        // the wrong end first: prediction finds nothing, the plain way stays
        let head = wav(1, 2, 16, b"");
        assert!(!matches!(put("swapped.wav", &head, &waves(2, true, false, frames)), Class::Pcm(..)));
    }

    #[test]
    fn mp3_files_by_their_frames() {
        use crate::mp3::sample::{Kind, file, stream};
        let t = tempfile::tempdir().unwrap();
        let put = |name: &str, data: &[u8]| {
            let p = t.path().join(name);
            std::fs::write(&p, data).unwrap();
            classify(&p).unwrap()
        };
        let k = Kind { version: 0, rate: 0, mono: false, crc: false, bitrate: Some(9) };
        assert_eq!(put("a.mp3", &file(k, 30, 1)), Class::Mp3);
        assert_eq!(put("b.mp3", &stream(k, 30, 2)), Class::Mp3);
        // a tag longer than the bytes the classifier reads first
        let mut long = b"ID3\x03\0\0\0\x02\0\0".to_vec();
        long.extend(std::iter::repeat_n(7u8, 1 << 15));
        long.extend(stream(k, 30, 3));
        assert_eq!(put("c.mp3", &long), Class::Mp3);
        // a tag and no frames, frames too few to be a stream
        let mut none = b"ID3\x03\0\0\0\0\x10\0".to_vec();
        none.extend(std::iter::repeat_n(1u8, 20000));
        assert_eq!(put("d.mp3", &none), Class::Compressed);
        let few = stream(k, 3, 4);
        assert_eq!(put("e.mp3", &few), Class::Compressed);
        // what only starts like an MP3 is what its other bytes say
        assert_eq!(put("notes.txt", &b"ID3 tags, how they are read\n".repeat(100)), Class::Text);
        let mut data = stream(k, 2, 5);
        data.extend((0..20000u32).map(|i| (i * i % 251) as u8 & 0x0F));
        assert_ne!(put("data.bin", &data), Class::Compressed);
    }

    #[test]
    fn jpeg_pictures_by_their_kind() {
        let t = tempfile::tempdir().unwrap();
        let put = |name: &str, data: &[u8]| {
            let p = t.path().join(name);
            std::fs::write(&p, data).unwrap();
            classify(&p).unwrap()
        };
        let p = crate::jpeg::sample::picture(64, 48, &[(2, 2), (1, 1), (1, 1)], 0, 4, 1);
        assert_eq!(classify_bytes(&p, "jpg"), Class::Jpeg);
        assert_eq!(put("a.jpg", &p), Class::Jpeg);
        let sof = p.windows(2).position(|w| w == [0xFF, 0xC0]).unwrap();
        let mut prog = p.clone();
        prog[sof + 1] = 0xC2;
        assert_eq!(put("b.jpg", &prog), Class::Jpeg);
        let mut arith = p.clone();
        arith[sof + 1] = 0xC9;
        assert_eq!(put("b2.jpg", &arith), Class::Compressed);
        // metadata longer than the first bytes read (a thumbnail, say): read on
        let mut long = p[..2].to_vec();
        for _ in 0..3 {
            long.extend_from_slice(&[0xFF, 0xE1, 0xFF, 0xF0]);
            long.extend_from_slice(&[0x55; 0xFFEE]);
        }
        let mut long_arith = long.clone();
        long.extend_from_slice(&p[2..]);
        long_arith.extend_from_slice(&arith[2..]);
        assert_eq!(put("c.jpg", &long), Class::Jpeg);
        assert_eq!(put("d.jpg", &long_arith), Class::Compressed);
        // a JPEG mark and nothing like a picture after it
        assert_eq!(put("e.jpg", b"\xFF\xD8\xFF\xE0\x00\x10JFIF and then nothing"), Class::Compressed);
    }

    #[test]
    fn pictures_whose_rows_are_known() {
        use crate::pix::Layout;
        let t = tempfile::tempdir().unwrap();
        let put = |name: &str, data: &[u8]| {
            let p = t.path().join(name);
            std::fs::write(&p, data).unwrap();
            classify(&p).unwrap()
        };
        // soft slopes with a little grain, rows padded to `stride`
        let rows = |w: u32, h: u32, channels: u32, stride: u32| -> Vec<u8> {
            let mut x = 9u64;
            let mut out = vec![0u8; (h * stride) as usize];
            for (y, row) in out.chunks_exact_mut(stride as usize).enumerate() {
                for (i, v) in row[..(w * channels) as usize].iter_mut().enumerate() {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    let (col, ch) = (i / channels as usize, i % channels as usize);
                    *v = (col / 3 + y / 2 + ch * 20 + (x >> 62) as usize) as u8;
                }
            }
            out
        };
        let bmp = |w: u32, h: u32, bits: u16, pixels: &[u8]| {
            let mut f = b"BM\0\0\0\0\0\0\0\0\x36\0\0\0\x28\0\0\0".to_vec();
            f.extend_from_slice(&w.to_le_bytes());
            f.extend_from_slice(&h.to_le_bytes());
            f.extend_from_slice(&[1, 0]);
            f.extend_from_slice(&bits.to_le_bytes());
            f.extend_from_slice(&[0; 24]);
            f.extend_from_slice(pixels);
            f
        };
        // BMP: rows padded to four bytes; the pixels start at byte 54
        let (w, h) = (333u32, 300u32);
        let layout = Layout { channels: 3, width: w, stride: 1000 };
        assert_eq!(put("a.bmp", &bmp(w, h, 24, &rows(w, h, 3, 1000))), Class::Pixels(layout, 54));
        let layout = Layout { channels: 4, width: w, stride: 4 * w };
        assert_eq!(put("b.bmp", &bmp(w, h, 32, &rows(w, h, 4, 4 * w))), Class::Pixels(layout, 54));
        // PPM and PGM: no padding, the pixels follow the header's last number
        let head = format!("P6\n# a note\n{w} {h}\n255\n");
        let layout = Layout { channels: 3, width: w, stride: 3 * w };
        assert_eq!(put("a.ppm", &[head.as_bytes(), &rows(w, h, 3, 3 * w)].concat()), Class::Pixels(layout, head.len() as u32));
        let head = format!("P5 {w} 600 255\n");
        let layout = Layout { channels: 1, width: w, stride: w };
        assert_eq!(put("a.pgm", &[head.as_bytes(), &rows(w, 600, 1, w)].concat()), Class::Pixels(layout, head.len() as u32));
        // TIFF: one strip of whole rows, right after the header
        let layout = Layout { channels: 3, width: w, stride: 3 * w };
        assert_eq!(put("a.tiff", &tiff_file(false, w, h, 8, 1, &rows(w, h, 3, 3 * w))), Class::Pixels(layout, 8));
        assert_eq!(put("b.tiff", &tiff_file(true, w, h, 8, 1, &rows(w, h, 3, 3 * w))), Class::Pixels(layout, 8));

        // two bytes a sample, a few rows, noise: the plain way
        let deep: Vec<u8> = rows(w, h, 3, 3 * w).iter().flat_map(|&v| [v, 0]).collect();
        assert_eq!(put("deep.ppm", &[format!("P6 {w} {h} 65535\n").as_bytes(), &deep].concat()), Class::Image(6));
        assert_eq!(put("low.bmp", &bmp(2000, 8, 24, &rows(2000, 8, 3, 6000))), Class::Image(3));
        assert_eq!(put("noise.bmp", &bmp(w, h, 24, &noise(300_000, 5))), Class::Binary);
        // a header that lies about its width leaves the rows unknown, or useless
        assert_eq!(put("wide.bmp", &bmp(u32::MAX / 2, h, 24, &rows(w, h, 3, 1000))), Class::Image(3));
    }
}
