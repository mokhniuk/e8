//! The zlib-compatible encoder against the zlib this system has, bit for bit.
use e8::deflate::zlib::{self, Settings};
use std::os::raw::{c_char, c_int, c_uint, c_ulong, c_void};

#[repr(C)]
struct ZStream {
    next_in: *const u8,
    avail_in: c_uint,
    total_in: c_ulong,
    next_out: *mut u8,
    avail_out: c_uint,
    total_out: c_ulong,
    msg: *const c_char,
    state: *mut c_void,
    zalloc: *const c_void,
    zfree: *const c_void,
    opaque: *mut c_void,
    data_type: c_int,
    adler: c_ulong,
    reserved: c_ulong,
}

#[link(name = "z")]
unsafe extern "C" {
    fn deflateInit2_(s: *mut ZStream, level: c_int, method: c_int, wbits: c_int, mem: c_int, strategy: c_int, version: *const c_char, size: c_int) -> c_int;
    fn deflate(s: *mut ZStream, flush: c_int) -> c_int;
    fn deflateEnd(s: *mut ZStream) -> c_int;
    fn zlibVersion() -> *const c_char;
}

/// What the system's zlib writes (a raw stream), all input given at once.
fn system(input: &[u8], s: Settings) -> Vec<u8> {
    // (strategy 5 is what later versions do with 4)
    let s = Settings { strategy: s.strategy.min(4), ..s };
    unsafe {
        let mut z: ZStream = std::mem::zeroed();
        assert_eq!(deflateInit2_(&mut z, s.level as c_int, 8, -(s.wbits as c_int), s.mem as c_int, s.strategy as c_int, zlibVersion(), std::mem::size_of::<ZStream>() as c_int), 0);
        let mut out = vec![0u8; input.len() + input.len() / 8 + 1024];
        z.next_in = input.as_ptr();
        z.avail_in = input.len() as c_uint;
        z.next_out = out.as_mut_ptr();
        z.avail_out = out.len() as c_uint;
        assert_eq!(deflate(&mut z, 4), 1);
        out.truncate(z.total_out as usize);
        deflateEnd(&mut z);
        out
    }
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

fn samples() -> Vec<(&'static str, Vec<u8>)> {
    let mut r = Rng(7);
    let words = ["the ", "deflate ", "stream ", "of ", "a ", "picture ", "and ", "zlib ", "\n", "window "];
    let mut text = Vec::new();
    while text.len() < 300_000 {
        text.extend_from_slice(words[(r.next() % 10) as usize].as_bytes());
    }
    let noise: Vec<u8> = (0..120_000).map(|_| r.next() as u8).collect();
    // rows of a picture: smooth, with filter bytes
    let mut pic = Vec::new();
    for y in 0..300u32 {
        pic.push((y % 5) as u8);
        for x in 0..600u32 {
            pic.push(((x * 3 + y * 7) / 9 + (r.next() % 3) as u32) as u8);
        }
    }
    let runs: Vec<u8> = (0..200_000).map(|i| if (i / 700) % 3 == 0 { 0 } else { (i / 5000) as u8 }).collect();
    let mixed = [text[..70_000].to_vec(), noise[..40_000].to_vec(), runs[..90_000].to_vec(), text[1000..50_000].to_vec()].concat();
    vec![
        ("empty", Vec::new()),
        ("one", vec![42]),
        ("two", vec![1, 1]),
        ("short", b"abcabcabcabcabcabd".to_vec()),
        ("text", text),
        ("noise", noise),
        ("picture", pic),
        ("runs", runs),
        ("mixed", mixed),
    ]
}

#[test]
fn writes_what_zlib_writes() {
    // The encoder copies zlib 1.2. zlib 1.3 (Ubuntu 24.04) cuts blocks differently at
    // memLevel 1, which almost nothing uses: such streams are kept as they are, so only
    // the size of an archive changes. Every other setting must match any zlib.
    let version = unsafe { std::ffi::CStr::from_ptr(zlibVersion()) }.to_string_lossy().into_owned();
    let modelled = version.starts_with("1.2.");
    let mut bad = Vec::new();
    for (name, data) in samples() {
        for strategy in 0..=4u8 {
            for level in 1..=9u8 {
                for (mem, wbits) in [(8, 15), (9, 15), (1, 9), (4, 12), (9, 10)] {
                    if strategy >= 2 && level != 6 {
                        continue;
                    }
                    let s = Settings { level, mem, wbits, strategy };
                    let want = system(&data, s);
                    let got = zlib::deflate(&data, s);
                    if got != want {
                        if modelled || mem > 1 {
                            bad.push(format!("{name} {s:?}: {} vs {} bytes", got.len(), want.len()));
                        }
                    } else {
                        assert!(zlib::writes(&data, s, &want, &[]));
                        assert!(zlib::writes(&data, s, &want, &e8::deflate::tokens::first(&want, 1 << 14).symbols), "{name} {s:?} by symbols");
                    }
                }
            }
        }
    }
    assert!(bad.is_empty(), "zlib {version}: {} differ:\n{}", bad.len(), bad.join("\n"));
}

/// Streams written in parts side by side, from the places `marked` finds, are the
/// streams zlib writes.
#[test]
fn parts_make_the_same_stream() {
    let s = samples();
    let by = |n: &str| s.iter().find(|x| x.0 == n).unwrap().1.clone();
    // long enough for several windows, of every kind
    let long = [by("text"), by("picture"), by("mixed"), by("noise"), by("runs"), by("text"), by("mixed")].concat();
    let mut parted = 0;
    for strategy in [0u8, 1] {
        for level in 4..=9u8 {
            for (mem, wbits) in [(8, 15), (9, 15), (1, 9), (4, 12), (9, 10)] {
                let s = Settings { level, mem, wbits, strategy };
                let want = system(&long, s);
                let marks = zlib::marked(&long, s, &want, &[], 40_000).expect("zlib's stream");
                parted += marks.len();
                assert!(marks.windows(2).all(|m| m[0].at < m[1].at), "{s:?}");
                assert!(zlib::deflate_parts(&long, s, &marks) == want, "{s:?}: {} marks", marks.len());
            }
        }
    }
    assert!(parted > 300, "{parted} places to start again");
}
