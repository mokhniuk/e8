//! Long-range match pass (in the spirit of rzip / srep).
//!
//! PPMd predicts bytes from the last few dozen bytes of context, so it cannot
//! exploit a repeat that is megabytes back (e.g. a second version of the same
//! source file). This pass finds such long repeats anywhere earlier in the block
//! and replaces them with (distance, length) commands. The remaining literals —
//! the genuinely new text — go to PPMd; the commands go to a small side stream.
//!
//! Matching: every `WIN`-aligned window is put in a hash table; a rolling hash of
//! the window at each position looks it up. Any repeat at least `2*WIN` long
//! contains a whole aligned window, so it is always found, then extended both ways.

use anyhow::{Context, Result, ensure};

const WIN: usize = 32;
const BASE: u64 = 0x0000_0100_0000_01B3;

pub struct Parsed {
    pub matches: u64,
    /// (literal_len, distance, match_len) varint triples.
    pub cmds: Vec<u8>,
    pub lits: Vec<u8>,
}

pub fn put_uv(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

pub fn get_uv(buf: &[u8], pos: &mut usize) -> Result<u64> {
    let mut v = 0u64;
    for shift in (0..64).step_by(7) {
        let b = *buf.get(*pos).context("long-range stream truncated")?;
        *pos += 1;
        v |= ((b & 0x7f) as u64) << shift;
        if b & 0x80 == 0 {
            return Ok(v);
        }
    }
    anyhow::bail!("bad varint in long-range stream")
}

fn window_hash(w: &[u8]) -> u64 {
    w.iter().fold(0u64, |h, &b| h.wrapping_mul(BASE).wrapping_add(b as u64 + 1))
}

/// How often, on average, [`encode_marked`] looks a window up.
const MARK_EVERY: usize = 16;

/// As [`encode`], about four times quicker, for data with few long repeats: a window
/// is looked up and kept only where its hash marks it (one in [`MARK_EVERY`] on
/// average, decided by its bytes, so a repeat bears the same marks as what it
/// repeats), and the table holds the last window of each hash. A repeat of `min_len`
/// bytes is missed only when it bears no mark (one in 30,000 at 192 bytes), or when
/// another window took its place in the table.
pub fn encode_marked(data: &[u8], min_len: usize) -> Parsed {
    let min_len = min_len.max(2 * WIN);
    let n = data.len();
    let mut p = Parsed { matches: 0, cmds: Vec::new(), lits: Vec::with_capacity(n) };
    if n < min_len {
        p.lits.extend_from_slice(data);
        return p;
    }
    let bits = (n / MARK_EVERY).next_power_of_two().clamp(1 << 12, 1 << 24).trailing_zeros();
    let mut table = vec![0u32; 1 << bits];
    let top = (0..WIN - 1).fold(1u64, |a, _| a.wrapping_mul(BASE)); // BASE^(WIN-1)
    let (mut i, mut lit_start) = (0usize, 0usize);
    let mut h = window_hash(&data[..WIN]);
    while i + WIN <= n {
        // the bits just below the slot's decide the mark, independently of the slot
        let x = h.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        if (x >> (64 - bits - 4)) & (MARK_EVERY as u64 - 1) == 0 {
            let slot = (x >> (64 - bits)) as usize;
            let c = table[slot];
            table[slot] = i as u32 + 1;
            if c != 0 {
                let q = (c - 1) as usize; // put in earlier: q < i
                if data[q..q + WIN] == data[i..i + WIN] {
                    let mut len = WIN;
                    while i + len < n && data[q + len] == data[i + len] {
                        len += 1;
                    }
                    let mut back = 0;
                    while back < i - lit_start && back < q && data[q - back - 1] == data[i - back - 1] {
                        back += 1;
                    }
                    let (start, len) = (i - back, len + back);
                    if len >= min_len {
                        p.lits.extend_from_slice(&data[lit_start..start]);
                        put_uv(&mut p.cmds, (start - lit_start) as u64);
                        put_uv(&mut p.cmds, (i - q) as u64);
                        put_uv(&mut p.cmds, len as u64);
                        p.matches += 1;
                        i = start + len;
                        lit_start = i;
                        if i + WIN <= n {
                            h = window_hash(&data[i..i + WIN]);
                        }
                        continue;
                    }
                }
            }
        }
        if i + WIN < n {
            h = h
                .wrapping_sub((data[i] as u64 + 1).wrapping_mul(top))
                .wrapping_mul(BASE)
                .wrapping_add(data[i + WIN] as u64 + 1);
        }
        i += 1;
    }
    p.lits.extend_from_slice(&data[lit_start..]);
    p
}

pub fn encode(data: &[u8], min_len: usize) -> Parsed {
    let min_len = min_len.max(2 * WIN);
    let n = data.len();
    let mut p = Parsed { matches: 0, cmds: Vec::new(), lits: Vec::with_capacity(n) };
    if n < min_len {
        p.lits.extend_from_slice(data);
        return p;
    }
    let bits = (n / WIN).next_power_of_two().clamp(1 << 12, 1 << 24).trailing_zeros();
    let mut table = vec![0u32; 1 << bits];
    let slot = |h: u64| (h.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> (64 - bits)) as usize;
    let top = (0..WIN - 1).fold(1u64, |a, _| a.wrapping_mul(BASE)); // BASE^(WIN-1)

    let mut i = 0usize;
    let mut lit_start = 0usize;
    let mut next_insert = 0usize;
    let mut h = window_hash(&data[..WIN]);
    while i + WIN <= n {
        // index every aligned window that lies completely before i
        while next_insert + WIN <= i {
            table[slot(window_hash(&data[next_insert..next_insert + WIN]))] = next_insert as u32 + 1;
            next_insert += WIN;
        }
        let c = table[slot(h)];
        if c != 0 {
            let q = (c - 1) as usize; // q + WIN <= i, so q < i
            if data[q..q + WIN] == data[i..i + WIN] {
                let mut len = WIN;
                while i + len < n && data[q + len] == data[i + len] {
                    len += 1;
                }
                let mut back = 0;
                while back < i - lit_start && back < q && data[q - back - 1] == data[i - back - 1] {
                    back += 1;
                }
                let (start, len) = (i - back, len + back);
                if len >= min_len {
                    p.lits.extend_from_slice(&data[lit_start..start]);
                    put_uv(&mut p.cmds, (start - lit_start) as u64);
                    put_uv(&mut p.cmds, (i - q) as u64);
                    put_uv(&mut p.cmds, len as u64);
                    p.matches += 1;
                    i = start + len;
                    lit_start = i;
                    if i + WIN <= n {
                        h = window_hash(&data[i..i + WIN]);
                    }
                    continue;
                }
            }
        }
        if i + WIN < n {
            h = h
                .wrapping_sub((data[i] as u64 + 1).wrapping_mul(top))
                .wrapping_mul(BASE)
                .wrapping_add(data[i + WIN] as u64 + 1);
        }
        i += 1;
    }
    p.lits.extend_from_slice(&data[lit_start..]);
    p
}

pub fn decode(matches: u64, cmds: &[u8], lits: &[u8], raw_len: usize) -> Result<Vec<u8>> {
    let mut out: Vec<u8> = Vec::with_capacity(raw_len);
    let (mut cp, mut lp) = (0usize, 0usize);
    for _ in 0..matches {
        let ll = get_uv(cmds, &mut cp)? as usize;
        let dist = get_uv(cmds, &mut cp)? as usize;
        let ml = get_uv(cmds, &mut cp)? as usize;
        // out.len() <= raw_len holds before and after every step (checked, never wraps)
        ensure!(ll <= lits.len() - lp && ll <= raw_len - out.len(), "long-range literals overrun");
        out.extend_from_slice(&lits[lp..lp + ll]);
        lp += ll;
        ensure!(dist >= 1 && dist <= out.len(), "long-range distance out of range");
        ensure!(ml <= raw_len - out.len(), "long-range output overrun");
        let start = out.len() - dist;
        if dist >= ml {
            out.extend_from_within(start..start + ml);
        } else {
            for k in 0..ml {
                out.push(out[start + k]);
            }
        }
    }
    ensure!(cp == cmds.len(), "trailing long-range commands");
    ensure!(lits.len() - lp == raw_len - out.len(), "long-range size mismatch");
    out.extend_from_slice(&lits[lp..]);
    Ok(out)
}

/// [`get_uv`] from a reader.
pub fn read_uv(r: &mut dyn std::io::Read) -> Result<u64> {
    let mut v = 0u64;
    for shift in (0..64).step_by(7) {
        let mut b = [0u8];
        r.read_exact(&mut b).context("long-range stream truncated")?;
        v |= ((b[0] & 0x7f) as u64) << shift;
        if b[0] & 0x80 == 0 {
            return Ok(v);
        }
    }
    anyhow::bail!("bad varint in long-range stream")
}

/// [`decode`] without a second buffer: `out` is the whole block, with the `nlits`
/// literal bytes sitting at its end. Output is written from the front; it can never
/// catch up with the literals still to be read, because the gap between the two is
/// exactly the match bytes still to come (checked at every step, so a corrupt stream
/// fails instead of overwriting literals).
pub fn decode_in_place(matches: u64, cmds: &[u8], out: &mut [u8], nlits: usize) -> Result<()> {
    let n = out.len();
    ensure!(nlits <= n, "long-range literals overrun");
    let (mut w, mut r) = (0usize, n - nlits);
    let mut cp = 0usize;
    for _ in 0..matches {
        let ll = get_uv(cmds, &mut cp)? as usize;
        let dist = get_uv(cmds, &mut cp)? as usize;
        let ml = get_uv(cmds, &mut cp)? as usize;
        // w <= r <= n holds before and after every step
        ensure!(ll <= n - r, "long-range literals overrun");
        out.copy_within(r..r + ll, w);
        w += ll;
        r += ll;
        ensure!(dist >= 1 && dist <= w, "long-range distance out of range");
        ensure!(ml <= r - w, "long-range output overrun");
        let start = w - dist;
        if dist >= ml {
            out.copy_within(start..start + ml, w);
        } else {
            for k in 0..ml {
                out[w + k] = out[start + k];
            }
        }
        w += ml;
    }
    ensure!(cp == cmds.len(), "trailing long-range commands");
    // the rest is literals, already in place
    ensure!(w == r, "long-range size mismatch");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rnd(n: usize, mut s: u64) -> Vec<u8> {
        (0..n)
            .map(|_| {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                b'a' + (s % 26) as u8
            })
            .collect()
    }

    #[test]
    fn roundtrip_and_finds_repeats() {
        let a = rnd(100_000, 11);
        let mut data = a.clone();
        data.extend(rnd(50_000, 12));
        data.extend_from_slice(&a[1000..90_000]); // long repeat far back
        data.extend(b"xyz".repeat(10_000)); // overlapping self-repeat
        let p = encode(&data, 256);
        assert!(p.matches >= 2);
        assert!(p.lits.len() < 160_000, "lits {}", p.lits.len());
        assert_eq!(decode(p.matches, &p.cmds, &p.lits, data.len()).unwrap(), data);
        let in_place = |p: &Parsed, len: usize| {
            let mut out = vec![0u8; len];
            let at = len.checked_sub(p.lits.len())?;
            out[at..].copy_from_slice(&p.lits);
            decode_in_place(p.matches, &p.cmds, &mut out, p.lits.len()).ok().map(|_| out)
        };
        assert_eq!(in_place(&p, data.len()).unwrap(), data);
        // wrong output size, or a match longer than the room left, must fail
        assert!(in_place(&p, data.len() + 1).is_none());
        assert!(in_place(&p, data.len() - 1).is_none());
        for n in [0, 1, 63, 64, 65, 1000] {
            let d = rnd(n, n as u64 + 1);
            let p = encode(&d, 64);
            assert_eq!(decode(p.matches, &p.cmds, &p.lits, d.len()).unwrap(), d);
            assert_eq!(in_place(&p, d.len()).unwrap(), d);
        }
        // literals claiming more than raw_len must fail (found by fuzzing: used to
        // underflow `raw_len - out.len()`)
        let lits = vec![b'x'; 100];
        let mut cmds = Vec::new();
        put_uv(&mut cmds, 100);
        put_uv(&mut cmds, 1);
        put_uv(&mut cmds, 1_000_000);
        assert!(decode(1, &cmds, &lits, 10).is_err());
        assert!(decode(0, &[], &lits, 10).is_err());
        // corrupt commands must fail, not panic
        let mut bad = p.cmds.clone();
        bad.push(5);
        assert!(decode(p.matches + 1, &bad, &p.lits, data.len()).is_err());
    }
}
