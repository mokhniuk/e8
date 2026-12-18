//! A binary range coder with adaptive bit probabilities (the scheme LZMA uses, with
//! 12-bit probabilities), and on top of it a coder for prediction residuals: whole
//! numbers that are mostly small, whose typical size drifts slowly.

const TOP: u32 = 1 << 24;
const PROB_BITS: u32 = 12;
/// A probability that favours neither bit.
pub const PROB_INIT: u16 = 1 << (PROB_BITS - 1);
/// How fast a probability follows the bits it sees: a 32nd of the way each time.
const RATE: u32 = 5;

pub struct Encoder {
    low: u64,
    range: u32,
    cache: u8,
    pending: u64,
    out: Vec<u8>,
}

impl Encoder {
    pub fn new(out: Vec<u8>) -> Self {
        Self { low: 0, range: u32::MAX, cache: 0, pending: 1, out }
    }

    fn shift_low(&mut self) {
        if self.low < 0xFF00_0000 || self.low > 0xFFFF_FFFF {
            let carry = (self.low >> 32) as u8;
            let mut byte = self.cache;
            loop {
                self.out.push(byte.wrapping_add(carry));
                byte = 0xFF;
                self.pending -= 1;
                if self.pending == 0 {
                    break;
                }
            }
            self.cache = (self.low >> 24) as u8;
        }
        self.pending += 1;
        self.low = (self.low & 0x00FF_FFFF) << 8;
    }

    #[inline]
    pub fn bit(&mut self, prob: &mut u16, bit: u32) {
        let bound = (self.range >> PROB_BITS) * *prob as u32;
        if bit == 0 {
            self.range = bound;
            *prob += ((1 << PROB_BITS) - *prob) >> RATE;
        } else {
            self.low += bound as u64;
            self.range -= bound;
            *prob -= *prob >> RATE;
        }
        while self.range < TOP {
            self.range <<= 8;
            self.shift_low();
        }
    }

    /// The low `count` bits of `value`, each as likely 0 as 1.
    #[inline]
    pub fn direct(&mut self, value: u32, count: u32) {
        for i in (0..count).rev() {
            self.range >>= 1;
            if (value >> i) & 1 != 0 {
                self.low += self.range as u64;
            }
            while self.range < TOP {
                self.range <<= 8;
                self.shift_low();
            }
        }
    }

    pub fn finish(mut self) -> Vec<u8> {
        for _ in 0..5 {
            self.shift_low();
        }
        self.out
    }
}

pub struct Decoder<'a> {
    src: &'a [u8],
    pos: usize,
    code: u32,
    range: u32,
}

impl<'a> Decoder<'a> {
    pub fn new(src: &'a [u8]) -> Self {
        let mut d = Self { src, pos: 0, code: 0, range: u32::MAX };
        for _ in 0..5 {
            d.code = (d.code << 8) | d.next() as u32;
        }
        d
    }

    #[inline]
    fn next(&mut self) -> u8 {
        let b = self.src.get(self.pos).copied().unwrap_or(0);
        self.pos += 1;
        b
    }

    /// True if more bytes were asked for than a whole stream ends with: the input was
    /// cut short or is not what the encoder wrote.
    pub fn overran(&self) -> bool {
        self.pos > self.src.len() + 4
    }

    #[inline]
    pub fn bit(&mut self, prob: &mut u16) -> u32 {
        // Which bit comes is as good as random to the processor, so both outcomes
        // are worked out and one is picked, without a jump it would guess wrong.
        use std::hint::select_unpredictable as pick;
        let (p, bound) = (*prob, (self.range >> PROB_BITS) * *prob as u32);
        let one = self.code >= bound;
        self.range = pick(one, self.range - bound, bound);
        self.code = pick(one, self.code.wrapping_sub(bound), self.code);
        *prob = pick(one, p - (p >> RATE), p + (((1 << PROB_BITS) - p) >> RATE));
        if self.range < TOP {
            self.range <<= 8;
            self.code = (self.code << 8) | self.next() as u32;
        }
        one as u32
    }

    #[inline]
    pub fn direct(&mut self, count: u32) -> u32 {
        let mut v = 0;
        for _ in 0..count {
            self.range >>= 1;
            let bit = (self.code >= self.range) as u32;
            self.code -= self.range & bit.wrapping_neg();
            v = (v << 1) | bit;
            while self.range < TOP {
                self.range <<= 8;
                self.code = (self.code << 8) | self.next() as u32;
            }
        }
        v
    }
}

/// A bit's probability, in 1/65536ths, that learns fast while it has seen few bits and
/// steadies with use: each bit moves it 1/(n + 1.5) of the way, n counting up to
/// `LIMIT`. For models with many contexts, most of which see few bits.
#[derive(Clone, Copy, Debug)]
pub struct Bit {
    p: u16,
    n: u16,
}

impl Bit {
    pub const NEW: Bit = Bit { p: 1 << 15, n: 0 };
}

impl Default for Bit {
    fn default() -> Self {
        Self::NEW
    }
}

/// How many bits a `Bit` counts before its rate stops slowing down.
const LIMIT: usize = 30;
/// 65536 / (n + 1.5).
const STEP_OF: [u32; LIMIT + 1] = {
    let mut t = [0u32; LIMIT + 1];
    let mut n = 0;
    while n <= LIMIT {
        t[n] = (131072 / (2 * n as u32 + 3)) as u32;
        n += 1;
    }
    t
};
/// Probabilities stay this far from 0 and 1, so that both bits stay codable.
const P_MIN: u32 = 48;

impl Bit {
    /// The chance of a 0, in 1/65536ths.
    pub fn p0(&self) -> u32 {
        self.p as u32
    }
    #[inline(always)]
    fn learn(&mut self, bit: u32) {
        let (p, step) = (self.p as u32, STEP_OF[self.n as usize]);
        let p = if bit == 0 { p + (((65536 - p) * step) >> 16) } else { p - ((p * step) >> 16) };
        self.p = p.clamp(P_MIN, 65536 - P_MIN) as u16;
        self.n += (self.n < LIMIT as u16) as u16;
    }
}

/// Something that codes bits: the encoder writes the bit it is given and returns it,
/// the decoder ignores it and returns the bit it reads. A model written once against
/// this trait packs and unpacks the same way.
pub trait Coder {
    fn code(&mut self, b: &mut Bit, bit: u32) -> u32;
}

impl Coder for Encoder {
    #[inline(always)]
    fn code(&mut self, b: &mut Bit, bit: u32) -> u32 {
        let bound = (self.range >> 16) * b.p as u32;
        if bit == 0 {
            self.range = bound;
        } else {
            self.low += bound as u64;
            self.range -= bound;
        }
        while self.range < TOP {
            self.range <<= 8;
            self.shift_low();
        }
        b.learn(bit);
        bit
    }
}

impl Coder for Decoder<'_> {
    #[inline(always)]
    fn code(&mut self, b: &mut Bit, _: u32) -> u32 {
        use std::hint::select_unpredictable as pick;
        let bound = (self.range >> 16) * b.p as u32;
        let one = self.code >= bound;
        self.range = pick(one, self.range - bound, bound);
        self.code = pick(one, self.code.wrapping_sub(bound), self.code);
        while self.range < TOP {
            self.range <<= 8;
            self.code = (self.code << 8) | self.next() as u32;
        }
        b.learn(one as u32);
        one as u32
    }
}

/// A range coder for [`Bit`]s with a range of 64 bits that is topped up 32 bits at
/// a time: that happens about once in 32 bits of output, where the byte-wise coder
/// above stops (at a jump the processor cannot guess) every 8.
pub struct WideEncoder {
    /// 64 bits and a carry
    low: u128,
    range: u64,
    cache: u32,
    pending: u64,
    out: Vec<u8>,
}

const WIDE_TOP: u64 = 1 << 32;

impl Default for WideEncoder {
    fn default() -> Self {
        Self::new()
    }
}

impl WideEncoder {
    pub fn new() -> Self {
        WideEncoder { low: 0, range: u64::MAX, cache: 0, pending: 1, out: Vec::new() }
    }

    fn shift_low(&mut self) {
        if (self.low as u64) < 0xFFFF_FFFF_0000_0000 || self.low >> 64 != 0 {
            let carry = (self.low >> 64) as u32;
            let mut word = self.cache;
            loop {
                self.out.extend_from_slice(&word.wrapping_add(carry).to_be_bytes());
                word = u32::MAX;
                self.pending -= 1;
                if self.pending == 0 {
                    break;
                }
            }
            self.cache = (self.low >> 32) as u32;
        }
        self.pending += 1;
        self.low = (self.low & 0xFFFF_FFFF) << 32;
    }

    pub fn finish(mut self) -> Vec<u8> {
        for _ in 0..3 {
            self.shift_low();
        }
        self.out
    }
}

impl Coder for WideEncoder {
    #[inline(always)]
    fn code(&mut self, b: &mut Bit, bit: u32) -> u32 {
        let bound = (self.range >> 16) * b.p as u64;
        if bit == 0 {
            self.range = bound;
        } else {
            self.low += bound as u128;
            self.range -= bound;
        }
        if self.range < WIDE_TOP {
            self.range <<= 32;
            self.shift_low();
        }
        b.learn(bit);
        bit
    }
}

pub struct WideDecoder<'a> {
    src: &'a [u8],
    pos: usize,
    code: u64,
    range: u64,
}

impl<'a> WideDecoder<'a> {
    pub fn new(src: &'a [u8]) -> Self {
        let mut d = WideDecoder { src, pos: 0, code: 0, range: u64::MAX };
        // (the first word is the encoder's empty cache)
        d.next();
        d.code = (d.next() as u64) << 32 | d.next() as u64;
        d
    }

    #[inline(always)]
    fn next(&mut self) -> u32 {
        let w = match self.src.get(self.pos..self.pos + 4) {
            Some(b) => u32::from_be_bytes(b.try_into().unwrap()),
            None => 0,
        };
        self.pos += 4;
        w
    }

    /// True if more was read than a whole stream ends with.
    pub fn overran(&self) -> bool {
        self.pos > self.src.len() + 8
    }
}

impl Coder for WideDecoder<'_> {
    #[inline(always)]
    fn code(&mut self, b: &mut Bit, _: u32) -> u32 {
        use std::hint::select_unpredictable as pick;
        let bound = (self.range >> 16) * b.p as u64;
        let one = self.code >= bound;
        self.range = pick(one, self.range - bound, bound);
        self.code = pick(one, self.code.wrapping_sub(bound), self.code);
        if self.range < WIDE_TOP {
            self.range <<= 32;
            self.code = (self.code << 32) | self.next() as u64;
        }
        b.learn(one as u32);
        one as u32
    }
}

/// Contexts by the typical size of recent residuals: the bit length of a running sum.
const SIZES: usize = 33;
/// The running mean spans about 2^MEAN_SPAN residuals.
const MEAN_SPAN: u32 = 4;
/// Bits below the leading one that get a probability of their own; the rest are noise.
const MODELLED: u32 = 3;

/// Codes residuals of one channel. A residual is folded to an unsigned number (0, -1,
/// 1, -2... become 0, 1, 2, 3...), whose bit length is coded with a tree of adaptive
/// bits chosen by how big recent residuals were; then the bits below the leading one,
/// the top three with probabilities, the rest plain.
pub struct Residuals {
    /// 2^MEAN_SPAN times a running mean of the folded residuals
    mean: u32,
    length: Vec<[u16; 64]>,
    top: Vec<[u16; 1 << MODELLED]>,
}

impl Default for Residuals {
    fn default() -> Self {
        Self::new()
    }
}

impl Residuals {
    pub fn new() -> Self {
        Self { mean: 0, length: vec![[PROB_INIT; 64]; SIZES], top: vec![[PROB_INIT; 1 << MODELLED]; 33] }
    }

    #[inline]
    fn context(&self) -> usize {
        (32 - self.mean.leading_zeros()) as usize
    }

    #[inline]
    fn seen(&mut self, u: u32) {
        // (a residual counts for at most 2^27, so the sum stays inside 32 bits)
        self.mean = self.mean - (self.mean >> MEAN_SPAN) + u.min(1 << 27);
    }

    #[inline]
    pub fn encode(&mut self, rc: &mut Encoder, e: i32) {
        let u = ((e << 1) ^ (e >> 31)) as u32;
        let ctx = self.context();
        let len = 32 - u.leading_zeros();
        let tree = &mut self.length[ctx];
        let mut node = 1usize;
        for i in (0..6).rev() {
            let bit = (len >> i) & 1;
            rc.bit(&mut tree[node], bit);
            node = (node << 1) | bit as usize;
        }
        if len >= 2 {
            let below = len - 1;
            let modelled = below.min(MODELLED);
            let probs = &mut self.top[len as usize];
            let mut node = 1usize;
            for i in (below - modelled..below).rev() {
                let bit = (u >> i) & 1;
                rc.bit(&mut probs[node], bit);
                node = (node << 1) | bit as usize;
            }
            rc.direct(u, below - modelled);
        }
        self.seen(u);
    }

    #[inline]
    pub fn decode(&mut self, rc: &mut Decoder) -> i32 {
        let ctx = self.context();
        let tree = &mut self.length[ctx];
        let mut node = 1usize;
        for _ in 0..6 {
            node = (node << 1) | rc.bit(&mut tree[node]) as usize;
        }
        // (a length over 32 is not something the encoder writes)
        let len = (node as u32 - 64).min(32);
        let u = if len >= 2 {
            let below = len - 1;
            let modelled = below.min(MODELLED);
            let probs = &mut self.top[len as usize];
            let mut node = 1usize;
            for _ in 0..modelled {
                node = (node << 1) | rc.bit(&mut probs[node]) as usize;
            }
            let high = (1u32 << modelled) | (node as u32 - (1 << modelled));
            let rest = below - modelled;
            (high << rest) | rc.direct(rest)
        } else {
            len
        };
        self.seen(u);
        ((u >> 1) as i32) ^ -((u & 1) as i32)
    }
}

/// Codes residuals of one byte each (-128 to 127), in a context the caller picks:
/// the bit length of the folded residual with a tree of adaptive bits, then the bits
/// below the leading one, the top three with probabilities.
pub struct ByteResiduals {
    length: Vec<[u16; 16]>,
    top: Vec<[u16; 1 << MODELLED]>,
}

impl ByteResiduals {
    pub fn new(contexts: usize) -> Self {
        Self { length: vec![[PROB_INIT; 16]; contexts], top: vec![[PROB_INIT; 1 << MODELLED]; contexts * 9] }
    }

    #[inline]
    pub fn encode(&mut self, rc: &mut Encoder, e: i32, ctx: usize) {
        let u = (((e << 1) ^ (e >> 31)) as u32) & 255;
        let len = 32 - u.leading_zeros();
        // (lengths 0 to 7 as three bits; the rare 8 is a 7 with one bit more)
        let tree = &mut self.length[ctx];
        let short = len.min(7);
        let mut node = 1usize;
        for i in (0..3).rev() {
            let bit = (short >> i) & 1;
            rc.bit(&mut tree[node], bit);
            node = (node << 1) | bit as usize;
        }
        if short == 7 {
            rc.bit(&mut tree[0], len - 7);
        }
        if len >= 2 {
            let below = len - 1;
            let modelled = below.min(MODELLED);
            let probs = &mut self.top[ctx * 9 + len as usize];
            let mut node = 1usize;
            for i in (below - modelled..below).rev() {
                let bit = (u >> i) & 1;
                rc.bit(&mut probs[node], bit);
                node = (node << 1) | bit as usize;
            }
            rc.direct(u, below - modelled);
        }
    }

    #[inline]
    pub fn decode(&mut self, rc: &mut Decoder, ctx: usize) -> i32 {
        let tree = &mut self.length[ctx];
        let mut node = 1usize;
        for _ in 0..3 {
            node = (node << 1) | rc.bit(&mut tree[node]) as usize;
        }
        let mut len = node as u32 - 8;
        if len == 7 {
            len += rc.bit(&mut tree[0]);
        }
        let u = if len >= 2 {
            let below = len - 1;
            let modelled = below.min(MODELLED);
            let probs = &mut self.top[ctx * 9 + len as usize];
            let mut node = 1usize;
            for _ in 0..modelled {
                node = (node << 1) | rc.bit(&mut probs[node]) as usize;
            }
            let high = (1u32 << modelled) | (node as u32 - (1 << modelled));
            let rest = below - modelled;
            (high << rest) | rc.direct(rest)
        } else {
            len
        };
        ((u >> 1) as i32) ^ -((u & 1) as i32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn residuals_of_every_size_survive() {
        let mut values: Vec<i32> = vec![0, 1, -1, 2, -2, 3, 255, -256, 65_535, -65_536, i32::MAX, i32::MIN, i32::MIN + 1];
        let mut s = 0x2545_F491_4F6C_DD1Du64;
        for i in 0..20_000 {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            // sizes that drift, as residuals do
            let bits = 1 + (i / 700) % 31;
            values.push((s as i32) >> (32 - bits));
        }
        let mut rc = Encoder::new(Vec::new());
        let mut m = Residuals::new();
        for &v in &values {
            m.encode(&mut rc, v);
        }
        rc.direct(0x2A5, 10);
        let packed = rc.finish();
        let mut rd = Decoder::new(&packed);
        let mut m = Residuals::new();
        for &v in &values {
            assert_eq!(m.decode(&mut rd), v);
        }
        assert_eq!(rd.direct(10), 0x2A5);
        assert!(!rd.overran());
        // one byte each, in a few contexts
        let mut rc = Encoder::new(Vec::new());
        let mut m = ByteResiduals::new(3);
        for e in -128..128 {
            m.encode(&mut rc, e, (e & 1) as usize * 2);
            m.encode(&mut rc, e / 16, 1);
        }
        let small = rc.finish();
        let mut rd = Decoder::new(&small);
        let mut m = ByteResiduals::new(3);
        for e in -128..128 {
            assert_eq!(m.decode(&mut rd, (e & 1) as usize * 2), e);
            assert_eq!(m.decode(&mut rd, 1), e / 16);
        }
        assert!(!rd.overran());
        // cut short: no panic, and the decoder says so
        let mut rd = Decoder::new(&packed[..packed.len() / 2]);
        let mut m = Residuals::new();
        for _ in &values {
            m.decode(&mut rd);
        }
        assert!(rd.overran());
    }
}
