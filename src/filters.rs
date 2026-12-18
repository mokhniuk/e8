//! Reversible pre-filters applied to a block before compression.
//!
//! All filters are bijections: the decision whether to transform a position depends
//! only on bytes the filter never changes, so the decoder makes identical decisions.

use crate::format::Filter;

pub fn encode(f: Filter, buf: &mut [u8]) {
    match f {
        Filter::None => {}
        Filter::X86 => x86(buf, true),
        Filter::Arm64 => arm64(buf, true),
        Filter::Delta(d) => {
            let d = d as usize;
            for i in (d..buf.len()).rev() {
                buf[i] = buf[i].wrapping_sub(buf[i - d]);
            }
        }
    }
}

pub fn decode(f: Filter, buf: &mut [u8]) {
    match f {
        Filter::None => {}
        Filter::X86 => x86(buf, false),
        Filter::Arm64 => arm64(buf, false),
        Filter::Delta(d) => {
            let d = d as usize;
            for i in d..buf.len() {
                buf[i] = buf[i].wrapping_add(buf[i - d]);
            }
        }
    }
}

/// E8 (CALL rel32) / E9 (JMP rel32). Only operands that fit in a signed 25-bit value
/// (top byte 0x00 or 0xFF — i.e. near targets, true for real code) are converted, and
/// the conversion is done modulo 2^25 so the result again has top byte 0x00/0xFF.
/// That keeps the transform invertible while skipping most false positives in data.
fn x86(buf: &mut [u8], enc: bool) {
    const MASK: u32 = (1 << 25) - 1;
    let n = buf.len();
    let mut i = 0;
    while i + 5 <= n {
        let b = buf[i];
        if b == 0xE8 || b == 0xE9 {
            // Always skip the whole operand, converted or not: then every decision reads
            // only its own operand, which no other position ever modifies.
            if buf[i + 4] == 0x00 || buf[i + 4] == 0xFF {
                let v = u32::from_le_bytes(buf[i + 1..i + 5].try_into().unwrap()) & MASK;
                let pos = (i as u32).wrapping_add(5);
                let r = if enc { v.wrapping_add(pos) } else { v.wrapping_sub(pos) } & MASK;
                // sign-extend 25 -> 32 bits
                let r = ((r << 7) as i32 >> 7) as u32;
                buf[i + 1..i + 5].copy_from_slice(&r.to_le_bytes());
            }
            i += 5;
        } else {
            i += 1;
        }
    }
}

/// ARM64, every aligned word:
/// - BL imm26 (top 6 bits 100101): word offset -> absolute word address.
/// - ADRP (`1 immlo:2 10000 immhi:19 Rd:5`): page offset -> absolute page. Only
///   offsets fitting a signed 18-bit value are converted, modulo 2^18 with sign
///   extension, so the "fits" test gives the same answer before and after (bijective)
///   and random data that merely looks like ADRP is mostly left alone.
fn arm64(buf: &mut [u8], enc: bool) {
    const BL_MASK: u32 = (1 << 26) - 1;
    const ADRP_BITS: u32 = 18;
    const ADRP_MASK: u32 = (1 << ADRP_BITS) - 1;
    for (k, w) in buf.chunks_exact_mut(4).enumerate() {
        let x = u32::from_le_bytes(w.try_into().unwrap());
        let pc = k as u32; // word index; byte position = 4k
        if x >> 26 == 0x25 {
            let imm = x & BL_MASK;
            let r = if enc { imm.wrapping_add(pc) } else { imm.wrapping_sub(pc) } & BL_MASK;
            w.copy_from_slice(&(0x9400_0000 | r).to_le_bytes());
        } else if x & 0x9F00_0000 == 0x9000_0000 {
            let imm21 = ((x >> 3) & 0x001F_FFFC) | ((x >> 29) & 3);
            // sign-extend 21 -> 32 and test it fits in 18 bits
            let s = ((imm21 << 11) as i32) >> 11;
            if s >= -(1 << (ADRP_BITS - 1)) && s < (1 << (ADRP_BITS - 1)) {
                let page = pc >> 10; // 4096-byte pages = 1024 words
                let v = s as u32 & ADRP_MASK;
                let r = if enc { v.wrapping_add(page) } else { v.wrapping_sub(page) } & ADRP_MASK;
                let r = ((((r << (32 - ADRP_BITS)) as i32) >> (32 - ADRP_BITS)) as u32) & 0x1F_FFFF;
                let nx = (x & 0x9F00_001F) | ((r & 3) << 29) | ((r >> 2) << 5);
                w.copy_from_slice(&nx.to_le_bytes());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noise(n: usize, seed: u64) -> Vec<u8> {
        let mut s = seed | 1;
        (0..n)
            .map(|_| {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                // bias toward filter trigger bytes
                match s % 7 {
                    0 => 0xE8,
                    1 => 0x00,
                    2 => 0xFF,
                    3 => 0x94,
                    _ => (s >> 32) as u8,
                }
            })
            .collect()
    }

    #[test]
    fn filters_roundtrip() {
        for f in [Filter::X86, Filter::Arm64, Filter::Delta(1), Filter::Delta(4)] {
            for n in [0, 1, 4, 5, 6, 1000, 65537] {
                let orig = noise(n, n as u64 + 7);
                let mut b = orig.clone();
                encode(f, &mut b);
                decode(f, &mut b);
                assert_eq!(b, orig, "{f:?} n={n}");
            }
        }
    }
}
