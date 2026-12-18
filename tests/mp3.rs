//! MP3 repacking: made-up streams of every kind come back exactly, their frames are
//! modeled, and long ones are cut into lanes.
use e8::mp3::sample::{Kind, file, stream};

fn round_trip(data: &[u8]) -> Vec<u8> {
    let packed = e8::mp3::encode(data).unwrap();
    let back = e8::mp3::decode(&packed, data.len()).unwrap();
    assert!(back == data, "not the same after unpacking ({} bytes)", data.len());
    packed
}

const KINDS: [Kind; 8] = [
    Kind { version: 0, rate: 0, mono: false, crc: false, bitrate: Some(9) },
    Kind { version: 0, rate: 1, mono: true, crc: true, bitrate: Some(5) },
    Kind { version: 0, rate: 2, mono: false, crc: true, bitrate: None },
    Kind { version: 1, rate: 0, mono: false, crc: false, bitrate: Some(8) },
    Kind { version: 1, rate: 1, mono: true, crc: false, bitrate: None },
    Kind { version: 1, rate: 2, mono: false, crc: true, bitrate: Some(14) },
    Kind { version: 2, rate: 0, mono: false, crc: false, bitrate: Some(6) },
    Kind { version: 2, rate: 2, mono: true, crc: true, bitrate: None },
];

#[test]
fn streams_of_every_kind_come_back_and_are_modeled() {
    for (i, k) in KINDS.iter().enumerate() {
        let data = stream(*k, 300, 1 + i as u64);
        let s = e8::mp3::stats(&data);
        assert_eq!((s.frames, s.modeled), (300, 300), "kind {i}");
        round_trip(&data);
    }
}

#[test]
fn files_with_tags_and_other_bytes_between_them() {
    let mut block = Vec::new();
    for (i, k) in KINDS.iter().enumerate() {
        block.extend(file(*k, 40 + 9 * i, 10 + i as u64));
        block.extend(b"some bytes between files");
    }
    let s = e8::mp3::stats(&block);
    assert_eq!(s.frames, s.modeled);
    assert_eq!(s.frames, (0..8).map(|i| 40 + 9 * i).sum::<usize>());
    round_trip(&block);
}

#[test]
fn long_streams_are_cut_into_lanes() {
    // (more than three lanes' worth, of several files)
    let mut block = Vec::new();
    for i in 0..3 {
        block.extend(file(KINDS[i * 3 % 8], 2500, 20 + i as u64));
    }
    let packed = round_trip(&block);
    assert!(e8::mp3::lanes_of(&packed).unwrap() >= 4, "{} bytes", block.len());
}

#[test]
fn frames_that_do_not_read_are_kept_as_they_are() {
    let mut data = stream(KINDS[0], 200, 30);
    // damage the side information of some frames (their CRC no longer holds either),
    // and the main data of others
    let mut at = 0;
    let mut n = 0;
    while at + 4 <= data.len() {
        let len = 417 + ((data[at + 2] >> 1) & 1) as usize;
        if n % 7 == 3 {
            data[at + 6] ^= 0x5A;
        }
        if n % 11 == 5 && at + 200 < data.len() {
            data[at + 150] ^= 0xFF;
        }
        at += len;
        n += 1;
    }
    let s = e8::mp3::stats(&data);
    assert!(s.modeled < s.frames, "{s:?}");
    round_trip(&data);
}

#[test]
fn short_runs_and_cut_frames_are_raw() {
    let full = stream(KINDS[3], 50, 40);
    let mut data = full[..full.len() - 100].to_vec();
    data.extend_from_slice(&full[..300]);
    round_trip(&data);
    round_trip(&full[..1000]);
    round_trip(b"\xFF\xFB\x90\x00 not a frame");
    round_trip(&[]);
}

#[test]
fn damaged_blocks_are_refused_not_a_panic() {
    let data = file(KINDS[2], 120, 50);
    let good = e8::mp3::encode(&data).unwrap();
    let mut r = e8::mp3::sample::Rng(99);
    let iters = std::env::var("E8_FUZZ_ITERS").ok().and_then(|v| v.parse().ok()).unwrap_or(400);
    for i in 0..iters {
        let mut b = good.clone();
        for _ in 0..1 + r.below(4) {
            let p = if r.below(2) == 0 { r.below(32) as usize } else { r.below(b.len() as u32) as usize };
            b[p] = r.next() as u8;
        }
        if i % 5 == 0 {
            b.truncate(r.below(b.len() as u32) as usize);
        }
        let len = if i % 7 == 0 { r.below(2 * data.len() as u32) as usize } else { data.len() };
        if let Ok(out) = e8::mp3::decode(&b, len) {
            assert_eq!(out.len(), len);
        }
    }
}

