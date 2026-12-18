//! Files of Deflate streams (zlib streams in documents, zip entries, gzip members,
//! PNG pictures): packed by their streams' data and written again on unpack, bit for
//! bit, in every mode; and blocks of them, damaged, refused without a panic.
//! Run in debug mode too (`cargo test --test deflate`), so that overflows panic.

use e8::codec::{Mode, Predictor};
use e8::deflate::zlib::{self, Settings};
use e8::format::Codec;
use e8::pack::{PackOptions, pack};
use e8::unpack::extract;
use std::fs;
use std::panic::catch_unwind;
use std::path::Path;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

/// Text that zlib packs about four to one, different for each `seed`.
fn text(n: usize, seed: u64) -> Vec<u8> {
    let words = ["stream", "object", "page", "font", "width", "height", "matrix", "fill", "stroke", "begin", "end", "glyph"];
    let mut r = Rng(seed | 1);
    let mut out = Vec::with_capacity(n + 16);
    while out.len() < n {
        out.extend_from_slice(words[r.below(words.len())].as_bytes());
        out.extend_from_slice(format!(" {} ", r.below(1000)).as_bytes());
        if r.below(9) == 0 {
            out.push(b'\n');
        }
    }
    out.truncate(n);
    out
}

fn random(n: usize, seed: u64) -> Vec<u8> {
    let mut r = Rng(seed | 1);
    (0..n).map(|_| r.next() as u8).collect()
}

fn s(level: u8) -> Settings {
    Settings { level, strategy: 0, mem: 8, wbits: 15 }
}

fn adler32(d: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for c in d.chunks(5552) {
        for &x in c {
            a += x as u32;
            b += a;
        }
        a %= 65521;
        b %= 65521;
    }
    b << 16 | a
}

fn crc32(d: &[u8]) -> u32 {
    let mut c = flate2::Crc::new();
    c.update(d);
    c.sum()
}

/// A zlib stream as zlib writes it with `s`: header, raw stream, checksum.
fn zlib_stream(data: &[u8], s: Settings) -> Vec<u8> {
    let level_flag = match s.level {
        0 | 1 => 0,
        2..=5 => 1,
        6 => 2,
        _ => 3,
    };
    let cmf = 0x08 | (s.wbits - 8) << 4;
    let mut flg = level_flag << 6;
    flg += 31 - ((cmf as u16 * 256 + flg as u16) % 31) as u8;
    let mut out = vec![cmf, flg];
    out.extend(zlib::deflate(data, s));
    out.extend(adler32(data).to_be_bytes());
    out
}

fn gzip(data: &[u8], s: Settings) -> Vec<u8> {
    let xfl = if s.level == 9 { 2 } else if s.level == 1 { 4 } else { 0 };
    let mut out = vec![0x1F, 0x8B, 8, 0, 0, 0, 0, 0, xfl, 3];
    out.extend(zlib::deflate(data, s));
    out.extend(crc32(data).to_le_bytes());
    out.extend((data.len() as u32).to_le_bytes());
    out
}

/// A zip archive of Deflate entries (local headers, data, central directory).
fn zip(entries: &[(&str, Vec<u8>, Settings)]) -> Vec<u8> {
    let (mut out, mut central) = (Vec::new(), Vec::new());
    for (name, data, s) in entries {
        let packed = zlib::deflate(data, *s);
        let at = out.len() as u32;
        let common = |v: &mut Vec<u8>| {
            v.extend([20, 0, 0, 0, 8, 0, 0, 0, 0x21, 0]);
            v.extend(crc32(data).to_le_bytes());
            v.extend((packed.len() as u32).to_le_bytes());
            v.extend((data.len() as u32).to_le_bytes());
            v.extend((name.len() as u16).to_le_bytes());
            v.extend([0, 0]);
        };
        out.extend(b"PK\x03\x04");
        common(&mut out);
        out.extend(name.as_bytes());
        out.extend(&packed);
        central.extend(b"PK\x01\x02\x14\x03");
        common(&mut central);
        central.extend([0; 8]);
        central.extend([0, 0, 0xA4, 0x81]);
        central.extend(at.to_le_bytes());
        central.extend(name.as_bytes());
    }
    let (cd_at, cd_len) = (out.len() as u32, central.len() as u32);
    out.extend(central);
    out.extend(b"PK\x05\x06\0\0\0\0");
    out.extend((entries.len() as u16).to_le_bytes());
    out.extend((entries.len() as u16).to_le_bytes());
    out.extend(cd_len.to_le_bytes());
    out.extend(cd_at.to_le_bytes());
    out.extend([0, 0]);
    out
}

fn png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], body: &[u8]) {
    out.extend((body.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend(kind);
    out.extend(body);
    let crc = crc32(&out[start..]);
    out.extend(crc.to_be_bytes());
}

/// A grey PNG picture, its zlib stream cut into IDAT chunks of `chunk` bytes.
fn png(w: u32, h: u32, chunk: usize, seed: u64) -> Vec<u8> {
    let mut r = Rng(seed | 1);
    let mut rows = Vec::new();
    for y in 0..h {
        rows.push(1); // filter: the pixel before
        rows.extend((0..w).map(|x| if (x + y) % 3 == 0 { r.next() as u8 & 15 } else { 1 }));
    }
    let z = zlib_stream(&rows, s(6));
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut ihdr = w.to_be_bytes().to_vec();
    ihdr.extend(h.to_be_bytes());
    ihdr.extend([8, 0, 0, 0, 0]);
    png_chunk(&mut out, b"IHDR", &ihdr);
    for c in z.chunks(chunk) {
        png_chunk(&mut out, b"IDAT", c);
    }
    png_chunk(&mut out, b"IEND", &[]);
    out
}

/// A document of zlib streams with bytes between them, as in PDF.
fn document(seed: u64, streams: &[(usize, Settings)]) -> Vec<u8> {
    let mut out = b"%PDF-1.4\n".to_vec();
    for (k, &(n, s)) in streams.iter().enumerate() {
        out.extend(format!("{k} 0 obj\n<< /Length {n} /Filter /FlateDecode >>\nstream\r\n").as_bytes());
        out.extend(zlib_stream(&text(n, seed * 31 + k as u64), s));
        out.extend(b"\r\nendstream\nendobj\n");
    }
    out.extend(b"trailer\n%%EOF\n");
    out
}

fn tree(root: &Path) {
    fs::create_dir_all(root.join("docs")).unwrap();
    for k in 0..6u64 {
        let levels = [s(6), s(9), s(1), Settings { level: 6, strategy: 1, mem: 9, wbits: 15 }, s(4), Settings { level: 9, strategy: 0, mem: 8, wbits: 13 }];
        fs::write(root.join(format!("docs/{k}.pdf")), document(k, &[(3000, levels[k as usize]), (40_000, s(6)), (900, levels[(k as usize + 1) % 6])])).unwrap();
    }
    // two versions of one document: what they share is found across files
    let mut v2 = document(1, &[(3000, s(9)), (40_000, s(6)), (900, s(1))]);
    v2.extend(b"% edited\n");
    fs::write(root.join("docs/1 copy edited.pdf"), v2).unwrap();
    fs::write(root.join("lib.jar"), zip(&[("a/A.class", text(20_000, 5), s(6)), ("a/B.class", text(7000, 6), s(6)), ("meta.txt", b"Manifest-Version: 1.0\n".to_vec(), s(6))])).unwrap();
    fs::write(root.join("log.gz"), gzip(&text(60_000, 8), s(6))).unwrap();
    fs::write(root.join("icon.png"), png(120, 90, 1000, 9)).unwrap();
    // zlib streams that zlib did not write: left as they are
    fs::write(root.join("other.gz"), [&[0x1F, 0x8B, 8, 0, 0, 0, 0, 0, 0, 3][..], &random(5000, 10)].concat()).unwrap();
}

fn same(a: &Path, b: &Path) {
    for e in fs::read_dir(a).unwrap() {
        let e = e.unwrap();
        let (x, y) = (e.path(), b.join(e.file_name()));
        if x.is_dir() {
            same(&x, &y);
        } else {
            assert!(fs::read(&x).unwrap() == fs::read(&y).unwrap(), "content {}", x.display());
        }
    }
}

#[test]
fn files_of_deflate_streams_come_back_bit_for_bit() {
    let t = tempfile::tempdir().unwrap();
    let src = t.path().join("src");
    tree(&src);
    for mode in [Mode::Fast, Mode::Default, Mode::Max, Mode::Ultra] {
        let arc = t.path().join(format!("{mode:?}.e8"));
        let opts = PackOptions { mode, jobs: 3, block_size: None, verbose: false, password: None };
        pack(&arc, std::slice::from_ref(&src), &opts).unwrap();
        let idx = e8::format::open_archive(fs::File::open(&arc).unwrap(), None).unwrap().index;
        let deflate = idx.blocks.iter().filter(|b| b.codec == Codec::Deflate).count();
        assert_eq!(deflate > 0, mode != Mode::Fast, "{mode:?}: {deflate} Deflate blocks");
        assert!(idx.blocks.iter().filter(|b| b.codec == Codec::Deflate).all(|b| b.expanded > b.raw_len), "{mode:?}");
        let dest = t.path().join(format!("out-{mode:?}"));
        extract(&arc, Some(&dest), 3, None).unwrap();
        same(&src, &dest.join("src"));
    }
}

/// A file longer than a block of Deflate streams is cut into such blocks, as unpacking
/// holds what a block expands to: not one block of the whole file.
#[test]
fn a_long_file_of_streams_is_cut_into_blocks() {
    let t = tempfile::tempdir().unwrap();
    let src = t.path().join("src");
    fs::create_dir_all(&src).unwrap();
    let streams: Vec<(usize, Settings)> = (0..300).map(|k| (60_000, s(if k % 2 == 0 { 6 } else { 1 }))).collect();
    let doc = document(7, &streams);
    assert!(doc.len() > e8::codec::DEFLATE_BLOCK[0], "{}", doc.len());
    fs::write(src.join("long.pdf"), &doc).unwrap();
    let arc = t.path().join("a.e8");
    let opts = PackOptions { mode: Mode::Default, jobs: 3, block_size: None, verbose: false, password: None };
    pack(&arc, std::slice::from_ref(&src), &opts).unwrap();
    let idx = e8::format::open_archive(fs::File::open(&arc).unwrap(), None).unwrap().index;
    let blocks: Vec<_> = idx.blocks.iter().filter(|b| b.codec == Codec::Deflate).collect();
    assert!(blocks.len() >= 2, "{} Deflate blocks", blocks.len());
    assert!(blocks.iter().all(|b| b.raw_len as usize <= e8::codec::DEFLATE_BLOCK[0]));
    let dest = t.path().join("out");
    extract(&arc, Some(&dest), 3, None).unwrap();
    same(&src, &dest.join("src"));
}

/// Blocks straight through the codec: every kind of stream, and the two ways of
/// writing them again (over the expanded block itself, or beside it when a stream
/// came out longer than its data: stored blocks of bytes that do not shrink).
#[test]
fn blocks_of_streams_come_back_bit_for_bit() {
    let long = text(3 << 20, 11); // written in parts on unpack
    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("document", document(3, &[(5000, s(6)), (70_000, s(9)), (100, s(2)), (20_000, Settings { level: 7, strategy: 1, mem: 7, wbits: 14 })])),
        ("stored first", [zlib_stream(&random(150_000, 12), s(6)), b"between".to_vec(), zlib_stream(&text(50_000, 13), s(6))].concat()),
        ("long stream", [b"%PDF-1.4\n".to_vec(), zlib_stream(&long, s(6)), b"\nendstream".to_vec()].concat()),
        ("picture", png(400, 300, 8192, 14)),
        ("zip", zip(&[("x", text(30_000, 15), s(6)), ("y", text(10, 16), s(6)), ("z", random(2000, 17), s(6))])),
        ("gzip", gzip(&text(100_000, 18), s(9))),
    ];
    for (name, data) in &cases {
        let exp = e8::deflate::expand(data, true).unwrap_or_else(|| panic!("{name}: nothing found"));
        assert!(exp.len() > data.len(), "{name}");
        let back = e8::deflate::contract(exp, data.len()).unwrap();
        assert!(&back == data, "{name}: written again differently");
        for mode in [Mode::Default, Mode::Ultra] {
            let Some((codec, packed)) = e8::codec::predict(data, Predictor::Deflate, 0, mode).unwrap() else {
                continue; // not worth it in this mode
            };
            assert_eq!(codec, Codec::Deflate);
            let back = e8::codec::decompress(codec, &packed, data.len()).unwrap();
            assert!(&back == data, "{name} {mode:?}");
        }
    }
}

/// Damaged blocks of Deflate streams, and damaged lists of what a block holds, go
/// straight into the decoder: refused (or wrong, which the archive's checksums catch),
/// never a panic, never more than they were asked for.
#[test]
fn damaged_blocks_of_streams_are_refused() {
    let data = [document(4, &[(4000, s(6)), (30_000, s(9)), (2000, s(1))]), zlib_stream(&random(70_000, 19), s(6)), gzip(&text(20_000, 20), s(6))].concat();
    let exp = e8::deflate::expand(&data, true).unwrap();
    let (_, packed) = e8::codec::predict(&data, Predictor::Deflate, 0, Mode::Ultra).unwrap().unwrap();
    let iters: usize = std::env::var("E8_FUZZ_ITERS").ok().and_then(|v| v.parse().ok()).unwrap_or(600);
    let mut r = Rng(21);
    let mut panics = Vec::new();
    for i in 0..iters {
        let whole = i % 2 == 0;
        let mut b = if whole { packed.clone() } else { exp.clone() };
        for _ in 0..1 + r.below(4) {
            // mostly where the lengths and settings are
            let p = if r.below(2) == 0 { r.below(b.len().min(if whole { 32 } else { 400 })) } else { r.below(b.len()) };
            b[p] = r.next() as u8;
        }
        if r.below(5) == 0 {
            b.truncate(r.below(b.len()));
        }
        let raw_len = if r.below(4) == 0 { r.below(2 * data.len()) } else { data.len() };
        let ok = catch_unwind(|| {
            let out = if whole { e8::codec::decompress(Codec::Deflate, &b, raw_len) } else { e8::deflate::contract(b, raw_len) };
            if let Ok(out) = out {
                assert_eq!(out.len(), raw_len);
            }
        });
        if ok.is_err() {
            panics.push(i);
        }
    }
    assert!(panics.is_empty(), "panicked on iterations {panics:?}");
}
