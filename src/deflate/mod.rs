//! Deflate streams in files (PNG pictures, PDF documents, zip archives and the files
//! made of them, gzip files), packed again by a stronger coder. A block of such files
//! is searched for streams; each is inflated and kept so only if [`zlib`] writes it
//! again exactly, with settings found by trying. In the block's place goes what it
//! expands to: the bytes around the streams as they are, each stream's data in its
//! place, and before them a list of where the streams were and how to write them;
//! all of that is packed by the usual coders.

pub mod tokens;
pub mod zlib;

use anyhow::{Result, bail, ensure};
use zlib::{Mark, Settings};

/// Streams of this much data or more are written again in parts side by side (see
/// [`zlib::marked`]), about [`PART`] bytes of it each: one long stream would
/// otherwise keep a single core busy while the others wait.
const PARTED: usize = 2 << 20;
const PART: usize = 1 << 20;

/// Most places to start again a stream has (one every [`PART`] bytes of data, or every
/// 64th of it): more in a list means it is damaged.
const MAX_MARKS: usize = 64;

/// Most a block expands to (its streams' data and the rest), for the memory of
/// packing and unpacking it: streams past that stay as they are.
pub fn most_expanded(raw_len: usize) -> usize {
    raw_len.saturating_mul(8).min(256 << 20).max(raw_len + 64)
}

/// Streams shorter than this (packed) are left as they are: too little to gain.
const MIN_STREAM: usize = 32;

/// How fast 7-Zip unpacks files of Deflate streams as they are, in bytes a second (PDF
/// documents, Java archives, gzip files and PNG pictures, files written: 140-190 MB/s),
/// and on how many cores unpacking should be no slower than that.
const RIVAL: f64 = 160e6;
const CORES: f64 = 8.0;

/// What writing a stream of `data` bytes inflated again costs, in seconds of one core:
/// zlib's time for its level and LZMA's to unpack the data, a core (measured on 10
/// cores, the slower ones among them, on text, programs and PDF documents).
fn cost(s: Settings, data: usize) -> f64 {
    let zlib = match (s.strategy, s.level) {
        (2 | 3, _) => 150.0,
        (_, 1..=3) => 120.0,
        (_, 4) => 100.0,
        (_, 5) => 80.0,
        (_, 6) => 60.0,
        (_, 7) => 50.0,
        (_, 8) => 38.0,
        _ => 28.0,
    };
    data as f64 * (1.0 / zlib + 1.0 / 150.0) / 1e6
}

/// Whether a stream written with `s` takes one core: a long one that cannot be
/// written in parts.
fn alone(s: Settings, data: usize) -> bool {
    !zlib::restartable(s) && data >= PARTED
}

/// Whether a stream, `packed` bytes as it is, of `data` inflated, which zlib writes
/// with `s`, is quick enough to write again by itself: on [`CORES`] (or the one it
/// takes), no slower than 7-Zip unpacks it as it is.
fn quick(s: Settings, data: usize, packed: usize) -> bool {
    cost(s, data) <= if alone(s, data) { 1.0 } else { CORES } * packed as f64 / RIVAL
}

/// Of the streams found in a block of `len` bytes, those that writing again leaves
/// the block quick enough to unpack: on [`CORES`], no slower than 7-Zip unpacks the
/// block as it is. The cheapest for what they take in the block go first.
fn within(taken: Vec<(Found, Settings, Vec<Mark>)>, len: usize) -> Vec<(Found, Settings, Vec<Mark>)> {
    let wall = len as f64 / RIVAL;
    let mut order: Vec<usize> = (0..taken.len()).collect();
    let per = |k: usize| cost(taken[k].1, taken[k].0.data.len()) / taken[k].0.len as f64;
    order.sort_by(|&a, &b| per(a).total_cmp(&per(b)));
    let (mut used, mut keep) = (0.0, vec![false; taken.len()]);
    for k in order {
        let (f, s, _) = &taken[k];
        let c = cost(*s, f.data.len());
        if used + c <= CORES * wall && (!alone(*s, f.data.len()) || c <= wall) {
            used += c;
            keep[k] = true;
        }
    }
    taken.into_iter().zip(keep).filter_map(|(t, k)| k.then_some(t)).collect()
}

/// How a stream sits in the block.
#[derive(Clone, Debug, PartialEq)]
enum Kind {
    /// a Deflate stream, its bytes one after the other (in zlib's or gzip's wrapping,
    /// or a zip entry's, which stay among the bytes around it)
    Plain,
    /// a PNG picture's IDAT chunks: a zlib stream (`prefix` its header, `suffix` what
    /// follows the Deflate data, the checksum) cut into chunks of `chunks` bytes, each
    /// with its length, type and CRC
    Png { prefix: Vec<u8>, suffix: Vec<u8>, chunks: Vec<u32> },
}

/// A stream found in the block: where it is (`at`, `len`: the bytes it takes, the
/// chunks' framing included), its data, and the Deflate bytes themselves.
struct Found {
    at: usize,
    len: usize,
    kind: Kind,
    data: Vec<u8>,
    /// the Deflate bytes: of a PNG picture, its chunks' data put together; of the
    /// others, in the block from `at` on, `len` bytes
    deflated: Option<Vec<u8>>,
    /// zlib's window and level class, from its header (None: a raw stream)
    wbits: u8,
    flevel: Option<u8>,
}

/// Inflate a raw Deflate stream at the start of `d`, at most `most` bytes of data: the
/// data and the bytes the stream takes.
fn inflate(z: &mut flate2::Decompress, d: &[u8], most: usize) -> Option<(Vec<u8>, usize)> {
    match inflate_some(z, d, most)? {
        (out, used, true) => Some((out, used)),
        _ => None,
    }
}

/// As [`inflate`], of a stream that may be cut short: the data so far, the bytes it
/// took, and whether the stream ended. (Never more than `most` bytes of data: the
/// room reserved may be more than asked for.)
fn inflate_some(z: &mut flate2::Decompress, d: &[u8], most: usize) -> Option<(Vec<u8>, usize, bool)> {
    z.reset(false);
    let mut out: Vec<u8> = Vec::with_capacity((d.len().min(1 << 16) * 4).min(most));
    loop {
        if out.len() == out.capacity() {
            if out.len() >= most {
                return None;
            }
            out.reserve((out.len().max(1 << 16)).min(most - out.len()));
        }
        let (before_in, before_out) = (z.total_in(), z.total_out());
        let r = z.decompress_vec(&d[z.total_in() as usize..], &mut out, flate2::FlushDecompress::None).ok()?;
        if out.len() > most {
            return None;
        }
        if r == flate2::Status::StreamEnd {
            // (no more held than the data: the room grew by doubling)
            if out.capacity() - out.len() > out.len() / 8 {
                out.shrink_to_fit();
            }
            return Some((out, z.total_in() as usize, true));
        }
        if z.total_in() == before_in && z.total_out() == before_out && out.len() < out.capacity() {
            // (the stream is cut short)
            return Some((out, z.total_in() as usize, false));
        }
    }
}

/// A zlib header at the start of `d`: its window bits and level class.
fn zlib_header(d: &[u8]) -> Option<(u8, u8)> {
    let (cmf, flg) = (*d.first()?, *d.get(1)?);
    (cmf & 15 == 8 && cmf >> 4 <= 7 && (cmf as u16 * 256 + flg as u16).is_multiple_of(31) && flg & 0x20 == 0).then_some(((cmf >> 4) + 8, flg >> 6))
}

/// The IDAT chunks of the PNG picture at the start of `d`: where they start and end,
/// their data, how long each is, and where the picture ends; `None` if they are not
/// one run of chunks, or the picture cannot be read.
fn png_idat(d: &[u8]) -> Option<(usize, usize, Vec<u8>, Vec<u32>, bool, usize)> {
    let mut i = 8;
    let (mut start, mut end, mut z, mut sizes, mut cgbi) = (0, 0, Vec::new(), Vec::new(), false);
    loop {
        let n = u32::from_be_bytes(d.get(i..i + 4)?.try_into().ok()?) as usize;
        let ty = d.get(i + 4..i + 8)?;
        let next = i.checked_add(12 + n).filter(|&e| e <= d.len())?;
        match ty {
            b"CgBI" => cgbi = true,
            b"IDAT" => {
                if sizes.is_empty() {
                    start = i;
                } else if end != i {
                    // (IDAT chunks with others between them)
                    return None;
                }
                let crc = u32::from_be_bytes(d[next - 4..next].try_into().unwrap());
                if crc != crc32fast::hash(&d[i + 4..i + 8 + n]) {
                    return None;
                }
                z.extend_from_slice(&d[i + 8..i + 8 + n]);
                sizes.push(n as u32);
                end = next;
            }
            b"IEND" => return (!sizes.is_empty()).then_some((start, end, z, sizes, cgbi, next)),
            _ => {}
        }
        i = next;
    }
}

/// The memory level a stream's first block says (see `expand`): `Err` if zlib did not
/// write it, `Ok(None)` if the block does not tell.
fn mem_level(start: &tokens::Start) -> std::result::Result<Option<u8>, ()> {
    match start.first_block {
        Some((n, false)) => (1..=9u8).find(|m| n + 1 == 1 << (m + 6)).map(Some).ok_or(()),
        _ => Ok(None),
    }
}

/// Whether a file of Deflate streams that starts with `head` (all of it if
/// `whole`) is worth trying: the first few streams in it, or as much of them as is
/// there, are checked as [`expand`] would (but for [`quick`] if `all`). `None` if
/// none is found.
pub fn probe(head: &[u8], whole: bool, all: bool) -> Option<bool> {
    if whole {
        let found = find(head, most_expanded(head.len()), true);
        return (!found.is_empty()).then(|| expand(head, all).is_some());
    }
    let mut z = flate2::Decompress::new(false);
    // streams to check: (where the Deflate bytes start, zlib's header, a picture's)
    let mut streams: Vec<(Vec<u8>, Option<(u8, u8)>, bool)> = Vec::new();
    if head.starts_with(b"\x89PNG\r\n\x1a\n") {
        // the IDAT chunks there are, whole
        let (mut i, mut idat, mut cgbi) = (8, Vec::new(), false);
        while let Some(n) = head.get(i..i + 4).map(|b| u32::from_be_bytes(b.try_into().unwrap()) as usize) {
            let Some(chunk) = head.get(i + 8..).and_then(|r| r.get(..n)) else { break };
            match &head[i + 4..i + 8] {
                b"CgBI" => cgbi = true,
                b"IDAT" => idat.extend_from_slice(chunk),
                _ if !idat.is_empty() => break,
                _ => {}
            }
            i += 12 + n;
        }
        if cgbi {
            streams.push((idat, None, true));
        } else if let Some(h) = zlib_header(&idat) {
            streams.push((idat[2..].to_vec(), Some(h), true));
        }
    } else if head.starts_with(b"PK\x03\x04") || head.starts_with(b"\x1F\x8B\x08") {
        // the first entry or member: where `find` would look
        let at = if head[0] == b'P' {
            (head.len() >= 30 && u16::from_le_bytes([head[8], head[9]]) == 8).then(|| 30 + u16::from_le_bytes([head[26], head[27]]) as usize + u16::from_le_bytes([head[28], head[29]]) as usize)
        } else {
            gzip_body(head)
        };
        if let Some(at) = at.filter(|&a| a < head.len()) {
            streams.push((head[at..].to_vec(), None, false));
        }
    } else {
        // zlib streams anywhere (PDF documents, fonts): the first few that hold
        // something
        let mut i = 0;
        while i + 2 < head.len() && streams.len() < 4 {
            if let Some(h) = zlib_header(&head[i..])
                && let Some((out, used, ended)) = inflate_some(&mut z, &head[i + 2..], 1 << 24)
                && (if ended { used >= MIN_STREAM } else { out.len() >= 4096 })
            {
                streams.push((head[i + 2..i + 2 + used].to_vec(), Some(h), false));
                i += 2 + used;
                continue;
            }
            i += 1;
        }
    }
    let mut checked = false;
    for (deflated, header, png) in streams {
        let Some((data, used, ended)) = inflate_some(&mut z, &deflated, 1 << 24) else { continue };
        let deflated = &deflated[..used];
        let start = tokens::first(deflated, 1 << 14);
        checked = true;
        let Ok(mem) = mem_level(&start) else { continue };
        let (wbits, flevel) = header.map_or((15, None), |(w, f)| (w, Some(f)));
        let mut settings = tries_for(flevel, wbits, png);
        settings.retain(|s| mem.is_none_or(|m| s.mem == m));
        // A gzip file is its one stream: worth it only if that is quick to write again
        // (cut short, it expands as much as what is there). Other files have more,
        // and what is worth it is seen once they are all found.
        settings.retain(|&s| all || !head.starts_with(b"\x1F\x8B") || quick(s, data.len(), deflated.len()));
        let ok = if ended {
            settings.into_iter().any(|s| zlib::writes(&data, s, deflated, &start.symbols))
        } else {
            // the symbols well before the end of what is there: the same as with all of it
            let mut pos = 0;
            let n = start.symbols.iter().take_while(|&&(d, l)| {
                pos += if d == 0 { 1 } else { l as usize + 3 };
                pos + 1024 <= data.len()
            });
            let symbols: Vec<(u16, u8)> = n.copied().collect();
            symbols.len() >= 64 && settings.into_iter().any(|s| zlib::starts(&data, s, &symbols))
        };
        if ok {
            return Some(true);
        }
    }
    checked.then_some(false)
}

/// Where the Deflate data of the gzip member at the start of `d` begins.
fn gzip_body(d: &[u8]) -> Option<usize> {
    let flg = *d.get(3)?;
    let mut at = 10;
    if flg & 4 != 0 {
        at += 2 + u16::from_le_bytes(d.get(10..12)?.try_into().ok()?) as usize;
    }
    for bit in [8, 16] {
        if flg & bit != 0 {
            at += d.get(at..)?.iter().position(|&c| c == 0)? + 1;
        }
    }
    if flg & 2 != 0 {
        at += 2;
    }
    Some(at)
}

/// Find the streams in a block, inflated, at most `most` bytes of data in all; PNG
/// pictures only if `pictures`.
fn find(data: &[u8], most: usize, pictures: bool) -> Vec<Found> {
    let mut z = flate2::Decompress::new(false);
    let mut found = Vec::new();
    let mut left = most.saturating_sub(data.len());
    let mut i = 0;
    while i + 2 < data.len() {
        let d = &data[i..];
        let b = d[0];
        // PNG picture
        if pictures && b == 0x89 && d.starts_with(b"\x89PNG\r\n\x1a\n") {
            if let Some((start, end, idat, sizes, cgbi, after)) = png_idat(d) {
                let (wbits, flevel, skip) = if cgbi {
                    (15, None, 0)
                } else {
                    match zlib_header(&idat) {
                        Some((w, f)) => (w, Some(f), 2),
                        None => (0, None, usize::MAX),
                    }
                };
                if skip != usize::MAX
                    && let Some((out, used)) = inflate(&mut z, &idat[skip..], left)
                    && used >= MIN_STREAM
                    && idat.len() - skip - used <= 64
                {
                    left -= out.len();
                    let kind = Kind::Png { prefix: idat[..skip].to_vec(), suffix: idat[skip + used..].to_vec(), chunks: sizes };
                    found.push(Found { at: i + start, len: end - start, kind, data: out, deflated: Some(idat[skip..skip + used].to_vec()), wbits, flevel });
                }
                i += after;
                continue;
            }
        }
        // zip entry, Deflate after the local header
        if b == b'P' && d.starts_with(b"PK\x03\x04") && d.len() >= 30 && u16::from_le_bytes([d[8], d[9]]) == 8 {
            let at = 30 + u16::from_le_bytes([d[26], d[27]]) as usize + u16::from_le_bytes([d[28], d[29]]) as usize;
            if at < d.len()
                && let Some((out, used)) = inflate(&mut z, &d[at..], left)
            {
                if used >= MIN_STREAM {
                    left -= out.len();
                    found.push(Found { at: i + at, len: used, kind: Kind::Plain, data: out, deflated: None, wbits: 15, flevel: None });
                }
                i += at + used;
                continue;
            }
        }
        // gzip member
        if b == 0x1F && d[1] == 0x8B && d[2] == 8 && d.len() > 10 {
            let at = gzip_body(d).unwrap_or(d.len());
            if at < d.len()
                && let Some((out, used)) = inflate(&mut z, &d[at..], left)
            {
                if used >= MIN_STREAM {
                    left -= out.len();
                    found.push(Found { at: i + at, len: used, kind: Kind::Plain, data: out, deflated: None, wbits: 15, flevel: None });
                }
                i += at + used;
                continue;
            }
        }
        // zlib stream anywhere (PDF documents, fonts, ...)
        if let Some((wbits, flevel)) = zlib_header(d)
            && let Some((out, used)) = inflate(&mut z, &d[2..], left)
            && used >= MIN_STREAM
        {
            left -= out.len();
            found.push(Found { at: i + 2, len: used, kind: Kind::Plain, data: out, deflated: None, wbits, flevel: Some(flevel) });
            i += 2 + used;
            continue;
        }
        i += 1;
    }
    found
}

/// The settings to try for a stream, likeliest first: the levels its zlib header
/// says, the defaults of PNG and zip writers, then the rest.
fn tries(f: &Found) -> Vec<Settings> {
    tries_for(f.flevel, f.wbits, matches!(f.kind, Kind::Png { .. }))
}

fn tries_for(flevel: Option<u8>, wbits: u8, png: bool) -> Vec<Settings> {
    let w = wbits.max(9);
    let by_class: &[u8] = match flevel {
        Some(0) => &[1],
        Some(1) => &[2, 3, 4, 5],
        Some(2) => &[6],
        Some(3) => &[9, 7, 8],
        _ => &[6, 9, 1],
    };
    let mut levels: Vec<u8> = by_class.to_vec();
    levels.extend((1..=9).filter(|l| !by_class.contains(l)));
    let mut out = Vec::new();
    for &mem in &[8u8, 9] {
        for (k, &level) in levels.iter().enumerate() {
            // (PNG writers mostly filter: zlib's strategy for that first)
            let strategies: &[u8] = if level < 4 { &[0] } else if png { &[1, 0] } else { &[0, 1] };
            for &strategy in strategies {
                out.push(Settings { level, mem, wbits: w, strategy });
            }
            if k == 0 {
                out.push(Settings { level, mem, wbits: w, strategy: 3 });
                out.push(Settings { level, mem, wbits: w, strategy: 2 });
            }
        }
    }
    // other memory levels, at the header's levels only
    for mem in (1..=7).rev() {
        for &level in by_class {
            out.push(Settings { level, mem, wbits: w, strategy: if png && level >= 4 { 1 } else { 0 } });
        }
    }
    out
}

/// A stream's Deflate bytes as they sit in the block.
fn frame(kind: &Kind, body: &[u8], out: &mut Vec<u8>) -> Result<()> {
    match kind {
        Kind::Plain => out.extend_from_slice(body),
        Kind::Png { prefix, suffix, chunks } => {
            let z = [&prefix[..], body, &suffix[..]].concat();
            ensure!(chunks.iter().map(|&c| c as usize).sum::<usize>() == z.len(), "Deflate block corrupt");
            let mut at = 0;
            for &c in chunks {
                let piece = &z[at..at + c as usize];
                at += c as usize;
                out.extend_from_slice(&c.to_be_bytes());
                let start = out.len();
                out.extend_from_slice(b"IDAT");
                out.extend_from_slice(piece);
                let crc = crc32fast::hash(&out[start..]);
                out.extend_from_slice(&crc.to_be_bytes());
            }
        }
    }
    Ok(())
}

fn put_uv(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push(v as u8 | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn get_uv(d: &[u8], pos: &mut usize) -> Result<u64> {
    let mut v = 0u64;
    for shift in (0..64).step_by(7) {
        let Some(&b) = d.get(*pos) else { bail!("Deflate block corrupt") };
        *pos += 1;
        v |= ((b & 0x7F) as u64) << shift;
        if b < 0x80 {
            return Ok(v);
        }
    }
    bail!("Deflate block corrupt")
}

fn get_bytes<'a>(d: &'a [u8], pos: &mut usize, most: usize) -> Result<&'a [u8]> {
    let n = get_uv(d, pos)? as usize;
    ensure!(n <= most && d.len() - *pos >= n, "Deflate block corrupt");
    *pos += n;
    Ok(&d[*pos - n..*pos])
}

/// Expand a block: the list of its streams, then its bytes with each stream's data in
/// its place. `None` if it holds no stream that zlib writes again. Only the streams
/// [`quick`] to write again, and no PNG pictures (theirs take long), unless `all`.
pub fn expand(data: &[u8], all: bool) -> Option<Vec<u8>> {
    use rayon::prelude::*;
    let found = find(data, most_expanded(data.len()), all);
    if found.is_empty() {
        return None;
    }
    // the settings zlib wrote each with, side by side (the first that do, in one
    // order: the same archive every time); and the bytes it then gives
    let taken: Vec<(Found, Settings, Vec<Mark>)> = found
        .into_par_iter()
        .filter_map(|f| {
            let deflated = f.deflated.as_deref().unwrap_or(&data[f.at..f.at + f.len]);
            let start = tokens::first(deflated, 1 << 14);
            // zlib ends a block that is not the last when it holds 2^(mem + 6) - 1
            // symbols: what that block holds says the memory level, or that zlib
            // did not write the stream
            let mem = mem_level(&start).ok()?;
            let every = if f.data.len() >= PARTED { PART.max(f.data.len() / MAX_MARKS) } else { 0 };
            let (s, mut marks) = tries(&f)
                .into_iter()
                .filter(|s| mem.is_none_or(|m| s.mem == m))
                .find_map(|s| zlib::marked(&f.data, s, deflated, &start.symbols, every).map(|m| (s, m)))?;
            // (the parts are checked: written side by side, they must make the stream)
            if !marks.is_empty() && zlib::deflate_parts(&f.data, s, &marks) != deflated {
                marks.clear();
            }
            // (a picture's chunks must come out as they were: their lengths, their
            // checksums)
            if f.deflated.is_some() {
                let mut again = Vec::with_capacity(f.len);
                frame(&f.kind, deflated, &mut again).ok()?;
                if again[..] != data[f.at..f.at + f.len] {
                    return None;
                }
            }
            Some((f, s, marks))
        })
        .collect();
    let taken = if all { taken } else { within(taken, data.len()) };
    if taken.is_empty() {
        return None;
    }
    let mut side = Vec::new();
    put_uv(&mut side, taken.len() as u64);
    let mut from = 0;
    for (f, s, marks) in &taken {
        put_uv(&mut side, (f.at - from) as u64);
        put_uv(&mut side, f.data.len() as u64);
        put_uv(&mut side, f.len as u64);
        side.push(s.level << 4 | s.strategy);
        side.push(s.mem << 4 | s.wbits);
        match &f.kind {
            Kind::Plain => side.push(0),
            Kind::Png { prefix, suffix, chunks } => {
                side.push(1);
                for b in [prefix, suffix] {
                    put_uv(&mut side, b.len() as u64);
                    side.extend_from_slice(b);
                }
                put_uv(&mut side, chunks.len() as u64);
                for &c in chunks {
                    put_uv(&mut side, c as u64);
                }
            }
        }
        put_uv(&mut side, marks.len() as u64);
        let mut last = Mark { at: 0, bit: 0 };
        for m in marks {
            put_uv(&mut side, m.at - last.at);
            put_uv(&mut side, m.bit - last.bit);
            last = *m;
        }
        from = f.at + f.len;
    }
    let mut out = Vec::with_capacity(side.len() + 10 + data.len() + taken.iter().map(|t| t.0.data.len()).sum::<usize>());
    put_uv(&mut out, side.len() as u64);
    out.extend_from_slice(&side);
    // (each stream's data let go of as soon as it is in place)
    let mut from = 0;
    for (f, _, _) in taken {
        out.extend_from_slice(&data[from..f.at]);
        out.extend_from_slice(&f.data);
        from = f.at + f.len;
    }
    out.extend_from_slice(&data[from..]);
    (out.len() <= expanded_limit(data.len())).then_some(out)
}

/// Most bytes [`expand`] may give for a block of `raw_len` bytes (the list of streams
/// included).
pub fn expanded_limit(raw_len: usize) -> usize {
    most_expanded(raw_len) + raw_len + 64
}

/// A stream as the list gives it.
struct Stream {
    gap: usize,
    len: usize,
    /// the bytes it takes in the block
    packed: usize,
    s: Settings,
    kind: Kind,
    marks: Vec<Mark>,
}

/// The block again from what [`expand`] made of it, `raw_len` bytes.
pub fn contract(exp: Vec<u8>, raw_len: usize) -> Result<Vec<u8>> {
    use rayon::prelude::*;
    let mut pos = 0;
    let side = get_bytes(&exp, &mut pos, exp.len())?;
    let body_len = exp.len() - pos;
    let mut sp = 0;
    let n = get_uv(side, &mut sp)? as usize;
    // (each takes at least four bytes of the list)
    ensure!(n <= side.len() / 4, "Deflate block corrupt");
    let mut streams = Vec::with_capacity(n);
    let mut used = 0usize;
    for _ in 0..n {
        let gap = get_uv(side, &mut sp)? as usize;
        let len = get_uv(side, &mut sp)? as usize;
        let packed = get_uv(side, &mut sp)? as usize;
        ensure!(packed <= raw_len, "Deflate block corrupt");
        used = used.checked_add(gap).and_then(|u| u.checked_add(len)).filter(|&u| u <= body_len).ok_or_else(|| anyhow::anyhow!("Deflate block corrupt"))?;
        let (a, b) = (*side.get(sp).unwrap_or(&0), *side.get(sp + 1).unwrap_or(&0));
        let k = *side.get(sp + 2).ok_or_else(|| anyhow::anyhow!("Deflate block corrupt"))?;
        sp += 3;
        let s = Settings { level: a >> 4, strategy: a & 15, mem: b >> 4, wbits: b & 15 };
        ensure!(s.valid(), "Deflate block corrupt");
        let kind = match k {
            0 => Kind::Plain,
            1 => {
                let prefix = get_bytes(side, &mut sp, 64)?.to_vec();
                let suffix = get_bytes(side, &mut sp, 64)?.to_vec();
                let count = get_uv(side, &mut sp)? as usize;
                ensure!(count >= 1 && count <= side.len() - sp, "Deflate block corrupt");
                let chunks = (0..count).map(|_| get_uv(side, &mut sp).and_then(|c| u32::try_from(c).map_err(|_| anyhow::anyhow!("Deflate block corrupt")))).collect::<Result<Vec<u32>>>()?;
                Kind::Png { prefix, suffix, chunks }
            }
            _ => bail!("Deflate block corrupt"),
        };
        // places to start again, in order, inside the stream
        let count = get_uv(side, &mut sp)? as usize;
        ensure!(count <= MAX_MARKS && count <= side.len() - sp, "Deflate block corrupt");
        let mut marks = Vec::with_capacity(count);
        let mut last = Mark { at: 0, bit: 0 };
        for _ in 0..count {
            let (da, db) = (get_uv(side, &mut sp)?, get_uv(side, &mut sp)?);
            let m = Mark { at: last.at.saturating_add(da), bit: last.bit.saturating_add(db) };
            ensure!(da > 0 && db > 0 && m.at < len as u64 && m.bit < 8 * packed as u64, "Deflate block corrupt");
            marks.push(m);
            last = m;
        }
        streams.push(Stream { gap, len, packed, s, kind, marks });
    }
    ensure!(sp == side.len(), "Deflate block corrupt");
    let base = pos;
    if fits_in_place(&streams, base, exp.len(), raw_len) {
        return contract_in_place(exp, base, streams, raw_len);
    }
    let body = &exp[base..];
    // the bytes between the streams in their places; then each stream written again
    // straight into its own, side by side
    let mut out = vec![0u8; raw_len];
    let (mut from, mut to) = (0, 0);
    let mut places = Vec::with_capacity(streams.len());
    for st in &streams {
        ensure!(to + st.gap + st.packed <= raw_len, "Deflate block corrupt");
        out[to..to + st.gap].copy_from_slice(&body[from..from + st.gap]);
        places.push((from + st.gap, to + st.gap));
        from += st.gap + st.len;
        to += st.gap + st.packed;
    }
    ensure!(body.len() - from == raw_len - to, "Deflate block corrupt");
    out[to..].copy_from_slice(&body[from..]);
    let mut rest = &mut out[..];
    let mut taken = 0;
    let mut slots = Vec::with_capacity(streams.len());
    for (st, &(_, to)) in streams.iter().zip(&places) {
        let (_, r) = std::mem::take(&mut rest).split_at_mut(to - taken);
        let (slot, r) = r.split_at_mut(st.packed);
        slots.push(slot);
        rest = r;
        taken = to + st.packed;
    }
    streams.par_iter().zip(places.par_iter()).zip(slots.into_par_iter()).try_for_each(|((st, &(at, _)), slot)| {
        let mut o = Vec::with_capacity(st.packed);
        frame(&st.kind, &zlib::deflate_parts(&body[at..at + st.len], st.s, &st.marks), &mut o)?;
        ensure!(o.len() == slot.len(), "Deflate block corrupt");
        slot.copy_from_slice(&o);
        Ok(())
    })?;
    Ok(out)
}

/// Whether the block can be written over what it expanded to, `exp_len` bytes with
/// the streams' data from `base` on: each stream, written again, ends before what is
/// still to be read (the next stream's data, the bytes after it) starts. So it does
/// when no stream got longer, as Deflate's do but for stored ones.
fn fits_in_place(streams: &[Stream], base: usize, exp_len: usize, raw_len: usize) -> bool {
    let (mut from, mut to) = (base, 0usize);
    for st in streams {
        from += st.gap + st.len;
        to += st.gap + st.packed;
        if to > from {
            return false;
        }
    }
    raw_len <= exp_len && to + (exp_len - from) == raw_len
}

/// What one wave of streams to write again side by side holds at most: the streams'
/// data, about three times what they are written in, which is kept until the wave is
/// done.
const WAVE: usize = 4 << 20;

/// [`contract`] over the expanded block itself (see [`fits_in_place`]): streams written
/// again in waves side by side, then each, in order, moved down to its place with the
/// bytes before it, and the block cut to its length.
fn contract_in_place(mut exp: Vec<u8>, base: usize, streams: Vec<Stream>, raw_len: usize) -> Result<Vec<u8>> {
    use rayon::prelude::*;
    let (mut from, mut to) = (base, 0usize);
    let mut k = 0;
    while k < streams.len() {
        let mut end = k + 1;
        let mut held = streams[k].len;
        while end < streams.len() && held + streams[end].len <= WAVE {
            held += streams[end].len;
            end += 1;
        }
        // where each stream's data is, from the wave's start
        let mut at = Vec::with_capacity(end - k);
        let mut f = from;
        for st in &streams[k..end] {
            at.push(f + st.gap);
            f += st.gap + st.len;
        }
        let view = &exp;
        let written: Vec<Vec<u8>> = streams[k..end]
            .par_iter()
            .zip(at.par_iter())
            .map(|(st, &a)| {
                let body = zlib::deflate_parts(&view[a..a + st.len], st.s, &st.marks);
                let o = if let Kind::Plain = st.kind {
                    body
                } else {
                    let mut o = Vec::with_capacity(st.packed);
                    frame(&st.kind, &body, &mut o)?;
                    o
                };
                ensure!(o.len() == st.packed, "Deflate block corrupt");
                Ok(o)
            })
            .collect::<Result<_>>()?;
        for (st, o) in streams[k..end].iter().zip(written) {
            exp.copy_within(from..from + st.gap, to);
            to += st.gap;
            from += st.gap + st.len;
            exp[to..to + st.packed].copy_from_slice(&o);
            to += st.packed;
        }
        k = end;
    }
    let n = exp.len();
    exp.copy_within(from..n, to);
    exp.truncate(raw_len);
    Ok(exp)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn raw_deflate(data: &[u8], level: u32) -> Vec<u8> {
        let mut e = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::new(level));
        e.write_all(data).unwrap();
        e.finish().unwrap()
    }

    #[test]
    fn inflating_never_gives_more_than_asked_for() {
        // the room grows 600, 66,136, 132,272 bytes: past the 100,000 asked for
        let d = raw_deflate(&vec![0u8; 120_000], 6);
        let mut z = flate2::Decompress::new(false);
        assert!(inflate_some(&mut z, &d, 100_000).is_none());
        assert_eq!(inflate(&mut z, &d, 120_000).unwrap().0.len(), 120_000);
    }

    /// An expanded block of one stream, `data` written as `deflated` with zlib's
    /// level 6, with the places to start again `marks` (where, which bit).
    fn one_stream(data: &[u8], deflated: &[u8], marks: &[(u64, u64)]) -> Vec<u8> {
        let mut side = Vec::new();
        put_uv(&mut side, 1);
        put_uv(&mut side, 0);
        put_uv(&mut side, data.len() as u64);
        put_uv(&mut side, deflated.len() as u64);
        side.push(6 << 4);
        side.push(8 << 4 | 15);
        side.push(0);
        put_uv(&mut side, marks.len() as u64);
        let mut last = (0, 0);
        for &m in marks {
            put_uv(&mut side, m.0 - last.0);
            put_uv(&mut side, m.1 - last.1);
            last = m;
        }
        let mut exp = Vec::new();
        put_uv(&mut exp, side.len() as u64);
        exp.extend_from_slice(&side);
        exp.extend_from_slice(data);
        exp
    }

    #[test]
    fn damaged_places_to_start_again_are_refused_quickly() {
        // (letters at random: short blocks, so a part that started wrong stops soon)
        let mut x = 1u64;
        let data: Vec<u8> = (0..3_000_000)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                b'a' + (x % 20) as u8
            })
            .collect();
        // (zlib's own stream, which flate2's coder does not write)
        let deflated = zlib::deflate(&data, Settings { level: 6, mem: 8, wbits: 15, strategy: 0 });
        assert_eq!(contract(one_stream(&data, &deflated, &[]), deflated.len()).unwrap(), deflated);
        // more than a stream ever has
        let many: Vec<(u64, u64)> = (1..=MAX_MARKS as u64 + 1).map(|k| (k * 40_000, k * 9_000)).collect();
        assert!(contract(one_stream(&data, &deflated, &many), deflated.len()).is_err());
        // as many as it may have, in the wrong places: each part stops at the first
        // block that ends with a match past the next place: they come to a few times
        // the stream at most (they used to write on to its end, 37 streams' worth)
        let wrong: Vec<(u64, u64)> = (1..=MAX_MARKS as u64).map(|k| (k * 40_000 + 17, k * 9_000 + 3)).collect();
        let back = contract(one_stream(&data, &deflated, &wrong), deflated.len());
        assert!(back.is_err() || back.unwrap() != deflated);
        let marks: Vec<Mark> = wrong.iter().map(|&(at, bit)| Mark { at, bit }).collect();
        let s = Settings { level: 6, mem: 8, wbits: 15, strategy: 0 };
        let parts = zlib::deflate_parts(&data, s, &marks).len();
        assert!(parts < deflated.len() * 3, "{parts} for a stream of {}", deflated.len());
    }
}
