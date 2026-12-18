//! The first symbols of a Deflate stream (literals and matches), read the way
//! [`super::zlib`] keeps them, so that settings that write something else can be told
//! apart after a few symbols instead of a whole block.

const MAX_BITS: usize = 15;

struct Bits<'a> {
    d: &'a [u8],
    pos: usize,
    buf: u64,
    n: u32,
}

impl Bits<'_> {
    #[inline]
    fn need(&mut self, k: u32) -> Option<()> {
        while self.n < k {
            let b = *self.d.get(self.pos)?;
            self.pos += 1;
            self.buf |= (b as u64) << self.n;
            self.n += 8;
        }
        Some(())
    }

    #[inline]
    fn get(&mut self, k: u32) -> Option<u32> {
        self.need(k)?;
        let v = (self.buf & ((1u64 << k) - 1)) as u32;
        self.buf >>= k;
        self.n -= k;
        Some(v)
    }
}

/// A canonical code: how many codes of each length, the symbols in code order.
struct Huff {
    count: [u16; MAX_BITS + 1],
    symbol: Vec<u16>,
}

impl Huff {
    fn new(lens: &[u8]) -> Option<Huff> {
        let mut count = [0u16; MAX_BITS + 1];
        for &l in lens {
            count[l as usize] += 1;
        }
        count[0] = 0;
        // (an over-subscribed code is no Deflate stream)
        let mut left = 1i32;
        for &c in &count[1..] {
            left = 2 * left - c as i32;
            if left < 0 {
                return None;
            }
        }
        let mut offs = [0u16; MAX_BITS + 2];
        for l in 1..=MAX_BITS {
            offs[l + 1] = offs[l] + count[l];
        }
        let mut symbol = vec![0u16; lens.len()];
        for (s, &l) in lens.iter().enumerate() {
            if l != 0 {
                symbol[offs[l as usize] as usize] = s as u16;
                offs[l as usize] += 1;
            }
        }
        Some(Huff { count, symbol })
    }

    fn decode(&self, b: &mut Bits) -> Option<u16> {
        let (mut code, mut first, mut index) = (0i32, 0i32, 0i32);
        for len in 1..=MAX_BITS {
            code |= b.get(1)? as i32;
            let count = self.count[len] as i32;
            if code - count < first {
                return self.symbol.get((index + code - first) as usize).copied();
            }
            index += count;
            first = (first + count) << 1;
            code <<= 1;
        }
        None
    }
}

const LBASE: [u16; 29] = [3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131, 163, 195, 227, 258];
const LEXT: [u8; 29] = [0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0];
const DBASE: [u16; 30] = [1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537, 2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577];
const DEXT: [u8; 30] = [0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13, 13];
const ORDER: [usize; 19] = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];

/// How a Deflate stream starts.
pub struct Start {
    /// up to `most` symbols from the start, each as `(distance, length - 3)` or
    /// `(0, literal)`; fewer where the stream ends, holds a stored block or cannot be
    /// read
    pub symbols: Vec<(u16, u8)>,
    /// how many symbols the first block holds, and whether it is the last (None: it
    /// is stored, or cannot be read; or holds more than 2^15)
    pub first_block: Option<(usize, bool)>,
}

/// How the raw Deflate stream `d` starts: its first `most` symbols, and its first
/// block.
pub fn first(d: &[u8], most: usize) -> Start {
    let mut s = Start { symbols: Vec::with_capacity(most.min(1 << 14)), first_block: None };
    let _ = read(d, most, &mut s);
    s
}

fn read(d: &[u8], most: usize, start: &mut Start) -> Option<()> {
    let out = &mut start.symbols;
    let mut b = Bits { d, pos: 0, buf: 0, n: 0 };
    // symbols of the first block, read whole (zlib's hold at most 2^15 - 1)
    let mut counted: Option<usize> = Some(0);
    loop {
        let last = b.get(1)?;
        let (lit, dist) = match b.get(2)? {
            1 => {
                let mut l = [8u8; 288];
                l[144..256].fill(9);
                l[256..280].fill(7);
                (Huff::new(&l)?, Huff::new(&[5u8; 30])?)
            }
            2 => {
                let nlen = b.get(5)? as usize + 257;
                let ndist = b.get(5)? as usize + 1;
                let ncode = b.get(4)? as usize + 4;
                let mut cl = [0u8; 19];
                for &o in &ORDER[..ncode] {
                    cl[o] = b.get(3)? as u8;
                }
                let ch = Huff::new(&cl)?;
                let mut lens = vec![0u8; nlen + ndist];
                let mut i = 0;
                while i < nlen + ndist {
                    let (v, rep) = match ch.decode(&mut b)? {
                        s @ 0..=15 => (s as u8, 1),
                        16 => (*lens.get(i.checked_sub(1)?)?, 3 + b.get(2)? as usize),
                        17 => (0, 3 + b.get(3)? as usize),
                        _ => (0, 11 + b.get(7)? as usize),
                    };
                    if i + rep > nlen + ndist {
                        return None;
                    }
                    lens[i..i + rep].fill(v);
                    i += rep;
                }
                (Huff::new(&lens[..nlen])?, Huff::new(&lens[nlen..])?)
            }
            // stored blocks: zlib's symbols are not in the stream
            _ => return None,
        };
        loop {
            if out.len() >= most && counted.is_none() {
                return Some(());
            }
            let s = lit.decode(&mut b)? as usize;
            let sym = if s < 256 {
                (0, s as u8)
            } else if s == 256 {
                break;
            } else {
                let k = s - 257;
                let len = *LBASE.get(k)? as u32 + b.get(*LEXT.get(k)? as u32)?;
                let ds = dist.decode(&mut b)? as usize;
                let dd = *DBASE.get(ds)? as u32 + b.get(*DEXT.get(ds)? as u32)?;
                (dd as u16, (len - 3) as u8)
            };
            if out.len() < most {
                out.push(sym);
            }
            if let Some(n) = &mut counted {
                *n += 1;
                if *n > 1 << 15 {
                    counted = None;
                }
            }
        }
        if let Some(n) = counted.take() {
            start.first_block = Some((n, last == 1));
        }
        if last == 1 {
            return Some(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deflate::zlib::{Settings, deflate};

    #[test]
    fn reads_what_zlib_tallied() {
        let text: Vec<u8> = (0..60_000u32).flat_map(|i| format!("line {} of {}\n", i % 977, i / 13).into_bytes()).collect();
        for level in [1, 6, 9] {
            let s = Settings { level, mem: 8, wbits: 15, strategy: 0 };
            let start = first(&deflate(&text, s), usize::MAX);
            assert_eq!(start.first_block, Some(((1 << 14) - 1, false)));
            let t = start.symbols;
            // the symbols give back the data
            let mut back: Vec<u8> = Vec::new();
            for (d, l) in t {
                if d == 0 {
                    back.push(l);
                } else {
                    for _ in 0..l as usize + 3 {
                        back.push(back[back.len() - d as usize]);
                    }
                }
            }
            assert_eq!(back, text, "level {level}");
        }
    }
}
