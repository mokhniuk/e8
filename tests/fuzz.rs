//! Robustness fuzzing on stable Rust: thousands of corrupted archives must never
//! panic, and extraction must never write outside the destination directory.
//! Run in debug mode (`cargo test --test fuzz`) so integer overflows panic too.
//! Iterations: E8_FUZZ_ITERS (default 600 per strategy).

use e8::codec::Mode;
use e8::format::{self, Index};
use e8::pack::{PackOptions, pack};
use e8::unpack::extract;
use std::fs;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};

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

fn iters() -> usize {
    std::env::var("E8_FUZZ_ITERS").ok().and_then(|v| v.parse().ok()).unwrap_or(600)
}

fn make_tree(root: &Path) {
    fs::create_dir_all(root.join("d/e")).unwrap();
    let text: String = (0..3000).map(|i| format!("line {i} {}\n", i % 17)).collect();
    fs::write(root.join("a.txt"), &text).unwrap();
    fs::write(root.join("d/copy.txt"), &text).unwrap(); // duplicate
    fs::write(root.join("d/e/empty"), b"").unwrap();
    let mut macho = vec![0xCF, 0xFA, 0xED, 0xFE, 0x0C, 0x00, 0x00, 0x01];
    macho.extend((0..20_000u32).flat_map(|i| (0x9400_0000 | (i % 5000)).to_le_bytes()));
    fs::write(root.join("d/prog"), &macho).unwrap();
    fs::write(root.join("pic.jpg"), [&b"\xFF\xD8\xFF"[..], &[7u8; 3000]].concat()).unwrap();
    std::os::unix::fs::symlink("a.txt", root.join("link")).unwrap();
}

/// Run one extraction attempt; returns whether it panicked.
fn attempt(arc: &Path, dest: &Path, pw: Option<&[u8]>) -> bool {
    catch_unwind(AssertUnwindSafe(|| {
        // With a password every call derives the key again (a third of a second), and
        // all three open the archive the same way: one of them is enough.
        if pw.is_none() {
            let _ = extract(arc, None, 2, pw);
            let _ = e8::unpack::list(arc, pw);
        }
        let _ = extract(arc, Some(dest), 2, pw);
    }))
    .is_err()
}

/// Everything under `root` except `allowed` top-level names.
fn strays(root: &Path, allowed: &[&str]) -> Vec<PathBuf> {
    fs::read_dir(root)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| !allowed.iter().any(|a| p.file_name().unwrap() == *a))
        .collect()
}

fn base_archives(t: &Path) -> Vec<(Vec<u8>, Option<&'static [u8]>)> {
    let src = t.join("src");
    make_tree(&src);
    let mut out = Vec::new();
    for (mode, pw) in [(Mode::Fast, None), (Mode::Max, None), (Mode::Ultra, None), (Mode::Max, Some(&b"pw"[..]))] {
        let arc = t.join("base.e8");
        let opts = PackOptions {
            mode,
            jobs: 2,
            block_size: Some(1 << 16), // several blocks
            verbose: false,
            password: pw.map(|p| zeroize::Zeroizing::new(p.to_vec())),
        };
        pack(&arc, &[src.clone()], &opts).unwrap();
        out.push((fs::read(&arc).unwrap(), pw));
        fs::remove_file(&arc).unwrap();
    }
    out
}

#[test]
fn fuzz_byte_mutations() {
    let t = tempfile::tempdir().unwrap();
    let bases = base_archives(t.path());
    fs::create_dir(t.path().join("outside")).unwrap();
    let mut rng = Rng(0x1234_5678_9abc_def1);
    let mut panics = Vec::new();
    for i in 0..iters() {
        // every 8th case uses the encrypted archive (each attempt pays the slow KDF)
        let (base, pw) = &bases[if i % 8 == 7 { 3 } else { i % 3 }];
        assert_eq!(pw.is_some(), i % 8 == 7);
        let mut b = base.clone();
        for _ in 0..1 + rng.below(3) {
            match rng.below(5) {
                0 => {
                    let p = rng.below(b.len());
                    b[p] ^= 1 << rng.below(8);
                }
                1 => {
                    let p = rng.below(b.len());
                    b[p] = rng.next() as u8;
                }
                2 => b.truncate(rng.below(b.len())),
                3 => {
                    let p = rng.below(b.len());
                    let n = rng.below(16);
                    b.splice(p..p, (0..n).map(|_| rng.next() as u8));
                }
                _ => {
                    let p = rng.below(b.len());
                    let n = rng.below(64).min(b.len() - p);
                    b[p..p + n].fill(0);
                }
            }
            if b.is_empty() {
                break;
            }
        }
        let arc = t.path().join("m.e8");
        fs::write(&arc, &b).unwrap();
        if attempt(&arc, &t.path().join("dest"), *pw) {
            panics.push(i);
        }
    }
    assert!(panics.is_empty(), "panicked on iterations {panics:?}");
    assert!(strays(t.path(), &["src", "outside", "dest", "m.e8"]).is_empty());
    assert_eq!(fs::read_dir(t.path().join("outside")).unwrap().count(), 0);
}

#[test]
fn fuzz_index_mutations() {
    // Mutate the *decoded* index bytes and re-pack them validly, so parsing and
    // validation logic is exercised instead of failing at decompression.
    let t = tempfile::tempdir().unwrap();
    let base = base_archives(t.path()).remove(1).0; // max mode, unencrypted
    let mut f = tempfile::NamedTempFile::new().unwrap();
    std::io::Write::write_all(&mut f, &base).unwrap();
    let ar = format::open_archive(fs::File::open(f.path()).unwrap(), None).unwrap();
    let raw = ar.index.encode();
    let idx_off = u64::from_le_bytes(base[base.len() - 24..base.len() - 16].try_into().unwrap()) as usize;
    let body = &base[..idx_off];

    let mut rng = Rng(0xfeed_beef_0bad_cafe);
    let mut panics = Vec::new();
    let mut decoded_ok = 0;
    for i in 0..iters() {
        let mut r = raw.clone();
        for _ in 0..1 + rng.below(4) {
            let p = rng.below(r.len());
            match rng.below(3) {
                0 => r[p] ^= 1 << rng.below(8),
                1 => r[p] = rng.next() as u8,
                _ => r[p] = [0, 1, 0x7f, 0x80, 0xff][rng.below(5)],
            }
        }
        // only well-formed-but-wrong indexes reach the deep code paths
        let Ok(idx) = Index::decode(&r) else { continue };
        decoded_ok += 1;
        let comp = format::seal_index(&idx, None, &format::header(None)).unwrap();
        let mut arc_bytes = body.to_vec();
        arc_bytes.extend_from_slice(&comp);
        arc_bytes.extend_from_slice(&format::footer(idx_off as u64, comp.len() as u64));
        let arc = t.path().join("m.e8");
        fs::write(&arc, &arc_bytes).unwrap();
        if attempt(&arc, &t.path().join("dest"), None) {
            panics.push(i);
        }
    }
    assert!(decoded_ok > iters() / 4, "too few decodable mutations ({decoded_ok})");
    assert!(panics.is_empty(), "panicked on iterations {panics:?}");
    assert!(strays(t.path(), &["src", "dest", "m.e8"]).is_empty());
}

#[test]
fn fuzz_decoders_with_garbage() {
    use e8::format::Codec;
    let mut rng = Rng(42);
    let mut panics = 0;
    for i in 0..iters() * 4 {
        let n = rng.below(300);
        let data: Vec<u8> = (0..n).map(|_| rng.next() as u8).collect();
        let raw_len = rng.below(5000);
        let codec = [Codec::Store, Codec::Zstd, Codec::Xz, Codec::Ppmd, Codec::LrPpmd, Codec::LzmaSdk, Codec::LrLzma, Codec::Pcm, Codec::Pix, Codec::Jpeg, Codec::Mp3][i % 11];
        let r = catch_unwind(|| {
            let _ = e8::codec::decompress(codec, &data, raw_len);
            let _ = Index::decode(&data);
            let _ = e8::lr::decode(rng_free(&data), &data, &data, raw_len);
        });
        if r.is_err() {
            panics += 1;
        }
    }
    assert_eq!(panics, 0);
}

/// Sound and a picture that are packed by prediction: damage anywhere in the archive
/// is an error or a failed checksum, never a panic, and a damaged block alone never
/// decodes to something the decoder then trips over.
#[test]
fn fuzz_predicted_blocks() {
    use e8::format::Codec;
    let t = tempfile::tempdir().unwrap();
    let src = t.path().join("src");
    fs::create_dir_all(&src).unwrap();
    let mut rng = Rng(77);
    let wave: Vec<u8> = (0..50_000)
        .flat_map(|i| [((i as f64 / 31.0).sin() * 8000.0) as i16 + (rng.next() & 7) as i16, ((i as f64 / 47.0).cos() * 6000.0) as i16])
        .flat_map(i16::to_le_bytes)
        .collect();
    let mut wav = b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x01\0\x02\0\x44\xAC\0\0\x10\xB1\x02\0\x04\0\x10\0data".to_vec();
    wav.extend_from_slice(&(wave.len() as u32).to_le_bytes());
    wav.extend_from_slice(&wave);
    fs::write(src.join("wave.wav"), &wav).unwrap();
    let (w, h) = (255u32, 220u32);
    let mut bmp = b"BM\0\0\0\0\0\0\0\0\x36\0\0\0\x28\0\0\0".to_vec();
    bmp.extend_from_slice(&w.to_le_bytes());
    bmp.extend_from_slice(&h.to_le_bytes());
    bmp.extend_from_slice(&[1, 0, 24, 0]);
    bmp.extend_from_slice(&[0; 24]);
    for y in 0..h {
        for x in 0..w {
            let g = (rng.next() & 3) as u32;
            bmp.extend_from_slice(&[(x / 2 + y / 3 + g) as u8, (x / 3 + g) as u8, (y / 2 + g) as u8]);
        }
        bmp.extend_from_slice(&[0; 3]); // rows end on a multiple of four bytes
    }
    fs::write(src.join("picture.bmp"), &bmp).unwrap();
    let photo = [
        e8::jpeg::sample::picture(300, 200, &[(2, 2), (1, 1), (1, 1)], 4, 3, 5),
        e8::jpeg::sample::picture(260, 180, &[(1, 1)], 0, 3, 6),
        e8::jpeg::sample::progressive(280, 190, &[(2, 1), (1, 1), (1, 1)], 3, 3, 7, false),
    ]
    .concat();
    fs::write(src.join("photo.jpg"), &photo).unwrap();
    let kind = e8::mp3::sample::Kind { version: 0, rate: 0, mono: false, crc: true, bitrate: None };
    let song = e8::mp3::sample::file(kind, 150, 8);
    fs::write(src.join("song.mp3"), &song).unwrap();

    let arc = t.path().join("base.e8");
    let opts = PackOptions { mode: Mode::Default, jobs: 2, block_size: Some(1 << 16), verbose: false, password: None };
    pack(&arc, &[src.clone()], &opts).unwrap();
    let base = fs::read(&arc).unwrap();
    let idx = e8::format::open_archive(fs::File::open(&arc).unwrap(), None).unwrap().index;
    for codec in [Codec::Pcm, Codec::Pix] {
        assert!(idx.blocks.iter().filter(|b| b.codec == codec).count() >= 2, "no blocks of {codec:?}");
    }
    assert!(idx.blocks.iter().any(|b| b.codec == Codec::Jpeg), "no block of JPEG pictures");
    assert!(idx.blocks.iter().any(|b| b.codec == Codec::Mp3), "no block of MP3 frames");
    fs::remove_file(&arc).unwrap();

    // the whole archive, damaged anywhere
    let mut panics = Vec::new();
    for i in 0..iters() / 2 {
        let mut b = base.clone();
        for _ in 0..1 + rng.below(3) {
            let p = rng.below(b.len());
            match rng.below(3) {
                0 => b[p] ^= 1 << rng.below(8),
                1 => b[p] = rng.next() as u8,
                _ => {
                    let n = rng.below(64).min(b.len() - p);
                    b[p..p + n].fill(0);
                }
            }
        }
        let arc = t.path().join("m.e8");
        fs::write(&arc, &b).unwrap();
        if attempt(&arc, &t.path().join("dest"), None) {
            panics.push(i);
        }
    }
    assert!(panics.is_empty(), "panicked on iterations {panics:?}");

    // one block of each kind, damaged, straight into its decoder (no checksum in
    // the way), also asked for more and for fewer bytes than it holds
    let packed = [
        (Codec::Pcm, e8::pcm::encode(&wave, e8::pcm::Layout { bytes: 2, channels: 2, big_endian: false, unsigned: false }, 0).unwrap(), wave.len()),
        (Codec::Pix, e8::pix::encode(&bmp[54..], e8::pix::Layout { channels: 3, width: w, stride: 768 }, 0).unwrap(), bmp.len() - 54),
        (Codec::Jpeg, e8::jpeg::encode(&photo).unwrap(), photo.len()),
        (Codec::Mp3, e8::mp3::encode(&song).unwrap(), song.len()),
    ];
    let mut panics = 0;
    for i in 0..iters() {
        let (codec, good, raw_len) = &packed[i % 4];
        let mut b = good.clone();
        for _ in 0..1 + rng.below(4) {
            let p = if rng.below(2) == 0 { rng.below(24) } else { rng.below(b.len()) };
            b[p] = rng.next() as u8;
        }
        if rng.below(4) == 0 {
            b.truncate(rng.below(b.len()));
        }
        let raw_len = match rng.below(4) {
            0 => rng.below(2 * raw_len),
            _ => *raw_len,
        };
        if catch_unwind(|| e8::codec::decompress(*codec, &b, raw_len).map(|out| assert_eq!(out.len(), raw_len))).is_err() {
            panics += 1;
        }
    }
    assert_eq!(panics, 0);
}

fn rng_free(d: &[u8]) -> u64 {
    d.first().copied().unwrap_or(0) as u64 % 8
}

#[test]
fn fuzz_repair_data() {
    // Damaged protected archives: reading, checking and repairing must never panic,
    // and a repair either restores the exact archive or fails leaving the file as is.
    let t = tempfile::tempdir().unwrap();
    let src = t.path().join("src");
    make_tree(&src);
    let arc = t.path().join("base.e8");
    let opts = PackOptions { mode: Mode::Fast, jobs: 2, block_size: Some(1 << 16), verbose: false, password: None };
    pack(&arc, &[src], &opts).unwrap();
    let plain = fs::read(&arc).unwrap();
    e8::repair::protect(&arc, 10).unwrap();
    let base = fs::read(&arc).unwrap();
    let mut rng = Rng(0x5eed_1234_abcd_0001);
    let mut panics = Vec::new();
    for i in 0..iters() / 3 {
        let mut b = base.clone();
        for _ in 0..1 + rng.below(4) {
            let p = rng.below(b.len());
            match rng.below(4) {
                0 => b[p] ^= 1 << rng.below(8),
                1 => {
                    let n = rng.below(5000).min(b.len() - p);
                    b[p..p + n].fill(rng.next() as u8);
                }
                2 => b.truncate(p.max(1)),
                _ => b[p] = rng.next() as u8,
            }
        }
        let m = t.path().join("m.e8");
        fs::write(&m, &b).unwrap();
        let r = catch_unwind(AssertUnwindSafe(|| {
            let _ = extract(&m, None, 2, None);
            let _ = e8::repair::check(&m);
            match e8::repair::repair(&m) {
                Ok(_) => assert_eq!(&fs::read(&m).unwrap()[..plain.len()], &plain[..], "repair produced wrong bytes"),
                Err(_) => assert_eq!(fs::read(&m).unwrap(), b, "failed repair modified the file"),
            }
        }));
        if r.is_err() {
            panics.push(i);
        }
    }
    assert!(panics.is_empty(), "panicked on iterations {panics:?}");
}

#[test]
fn fuzz_foreign_formats() {
    // Damaged zip / tar.* / 7z archives: never panic, never write outside the destination.
    use e8::foreign::{self, Action};
    let t = tempfile::tempdir().unwrap();
    let src = t.path().join("src");
    make_tree(&src);
    let mut bases = Vec::new();
    for name in ["b.zip", "b.tar", "b.tar.gz", "b.tar.xz", "b.tar.zst", "b.tar.bz2", "b.7z"] {
        let arc = t.path().join(name);
        foreign::create(&arc, &[src.clone()], foreign::output_format(&arc).unwrap(), Mode::Fast, 2, None).unwrap();
        bases.push(fs::read(&arc).unwrap());
        fs::remove_file(&arc).unwrap();
    }
    fs::create_dir(t.path().join("outside")).unwrap();
    let mut rng = Rng(0xf0f0_1234_5678_9abc);
    let mut panics = Vec::new();
    for i in 0..iters() / 2 {
        let mut b = bases[i % bases.len()].clone();
        for _ in 0..1 + rng.below(3) {
            let p = rng.below(b.len());
            match rng.below(3) {
                0 => b[p] ^= 1 << rng.below(8),
                1 => b.truncate(p.max(8)),
                _ => b[p] = rng.next() as u8,
            }
        }
        let arc = t.path().join("m.bin");
        fs::write(&arc, &b).unwrap();
        let dest = t.path().join("dest");
        let r = catch_unwind(AssertUnwindSafe(|| {
            if let Ok(fmt) = foreign::detect(&arc) {
                if fmt != foreign::Format::E8 {
                    let _ = foreign::read(&arc, fmt, Action::List, None, None, 2);
                    let _ = foreign::read(&arc, fmt, Action::Test, None, None, 2);
                    let _ = foreign::read(&arc, fmt, Action::Extract, Some(&dest), None, 2);
                }
            }
        }));
        if r.is_err() {
            panics.push(i);
        }
    }
    assert!(panics.is_empty(), "panicked on iterations {panics:?}");
    assert_eq!(fs::read_dir(t.path().join("outside")).unwrap().count(), 0);
    assert!(strays(t.path(), &["src", "outside", "dest", "m.bin"]).is_empty());
}

/// The archive of `make_blocks_tree`, with the blocks of two groups listed in turn
/// while a file of the first is still open across its blocks.
fn interleaved_archive(t: &Path) -> PathBuf {
    let src = t.join("src2");
    fs::create_dir_all(&src).unwrap();
    let mut rng = Rng(0x0dd_b10c);
    let mut noise = |n: usize| -> Vec<u8> { (0..n).map(|_| rng.next() as u8).collect() };
    // binary data, 120,000 bytes in two blocks of 60,000: the second file starts at
    // 50,000 and runs over the edge between them
    fs::write(src.join("one.bin"), noise(50_000)).unwrap();
    fs::write(src.join("two.bin"), noise(70_000)).unwrap();
    fs::write(src.join("note.txt"), "a short text file\n".repeat(300)).unwrap();
    let arc = t.join("base2.e8");
    let opts = PackOptions { mode: Mode::Fast, jobs: 2, block_size: Some(1 << 16), verbose: false, password: None };
    pack(&arc, &[src], &opts).unwrap();
    let base = fs::read(&arc).unwrap();
    let mut idx = format::open_archive(fs::File::open(&arc).unwrap(), None).unwrap().index;
    let idx_off = u64::from_le_bytes(base[base.len() - 24..base.len() - 16].try_into().unwrap()) as usize;

    // the group cut into several blocks, and a block of any other group
    let big = (0..idx.groups.len() as u32).find(|&g| idx.blocks.iter().filter(|b| b.group == g).count() >= 2).expect("a group of two blocks");
    let (mine, others): (Vec<_>, Vec<_>) = idx.blocks.iter().cloned().partition(|b| b.group == big);
    assert!(!others.is_empty(), "a second group");
    idx.blocks = vec![mine[0].clone(), others[0].clone()];
    idx.blocks.extend(mine[1..].iter().cloned());
    idx.blocks.extend(others[1..].iter().cloned());

    let comp = format::seal_index(&idx, None, &format::header(None)).unwrap();
    let mut bytes = base[..idx_off].to_vec();
    bytes.extend_from_slice(&comp);
    bytes.extend_from_slice(&format::footer(idx_off as u64, comp.len() as u64));
    let out = t.join("interleaved.e8");
    fs::write(&out, bytes).unwrap();
    out
}

#[test]
fn blocks_of_another_group_inside_an_open_file_are_refused() {
    // Every block is where the index says and each group's blocks are in order, so
    // the index passes validation; only the reader's own bookkeeping can notice.
    let t = tempfile::tempdir().unwrap();
    let arc = interleaved_archive(t.path());
    for dest in [None, Some(t.path().join("dest"))] {
        let r = catch_unwind(AssertUnwindSafe(|| extract(&arc, dest.as_deref(), 2, None)));
        let err = r.expect("no panic").expect_err("a file must not take bytes of another group");
        assert!(format!("{err:#}").contains("out of order"), "{err:#}");
    }
}

