//! A coder for pictures kept as plain pixels of one byte a sample: every sample is
//! predicted from its neighbours to the left and above, in its own colour channel and
//! the ones before it in the pixel, and only the error is stored
//! ([`crate::rc::ByteResiduals`]), in a context chosen by how busy the neighbourhood
//! is. Several simple predictions are blended with weights that keep adapting, as in
//! [`crate::pcm`]; all arithmetic is in whole numbers, the same on both sides.

use crate::rc::{ByteResiduals, Decoder, Encoder};
use anyhow::{Result, bail, ensure};

/// How pixels lie in the bytes: rows of `width` pixels of `channels` bytes, a row
/// every `stride` bytes (what is left of a row after its pixels is padding).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Layout {
    pub channels: u8,
    pub width: u32,
    pub stride: u32,
}

/// Rows longer than this are not worth the trouble (and bound the decoder's memory).
pub const MAX_STRIDE: u32 = 1 << 22;

impl Layout {
    pub fn valid(&self) -> bool {
        (1..=4).contains(&self.channels) && self.width >= 1 && self.stride <= MAX_STRIDE && self.width as u64 * self.channels as u64 <= self.stride as u64
    }
}

/// Predictions blended per sample, as differences from the first guess.
const INPUTS: usize = 8;
/// Weight sets per channel, by how busy the neighbourhood is.
const MOODS: usize = 3;
/// Weights are in 1/65536ths.
const WEIGHT_BITS: u32 = 16;
/// The blend moves a 2^-STEP part of the way that would cancel the error at once.
const STEP: u32 = 4;
/// Contexts of the residual coder per channel: levels of local activity.
const LEVELS: usize = 12;
/// Upper bounds of those levels.
const BOUNDS: [i32; LEVELS - 1] = [1, 3, 6, 10, 16, 24, 36, 54, 80, 120, 200];
/// The level of each activity up to 255 (more is the last level).
const LEVEL_OF: [u8; 256] = {
    let mut table = [0u8; 256];
    let mut i = 0;
    while i < 256 {
        let mut level = 0;
        while level < LEVELS - 1 && i as i32 > BOUNDS[level] {
            level += 1;
        }
        table[i] = level as u8;
        i += 1;
    }
    table
};
/// 65536 / n, rounded, for the mean of n errors (n below 64).
const SHARE: [i32; 64] = {
    let mut table = [0i32; 64];
    let mut n = 1;
    while n < 64 {
        table[n] = ((65536 + n / 2) / n) as i32;
        n += 1;
    }
    table
};

#[inline]
fn med(a: i32, b: i32, c: i32) -> i32 {
    // the middle one of a, b and a + b - c: follows an edge instead of blurring it
    let (lo, hi) = if a < b { (a, b) } else { (b, a) };
    (a + b - c).clamp(lo, hi)
}

struct Model {
    weights: Vec<[i32; INPUTS]>,
    /// running sum of errors and their count, per bias context
    bias: Vec<(i32, i32)>,
    residuals: ByteResiduals,
    padding: ByteResiduals,
}

/// What is known about a sample before it is coded.
struct Guess {
    pred: i32,
    /// the blend of predictions, before the context's bias is taken off
    blended: i32,
    inputs: [i32; INPUTS],
    set: usize,
    bias: usize,
    level: usize,
    /// nothing to blend or learn: see `guess`
    flat: bool,
}

impl Model {
    fn new(layout: Layout) -> Self {
        let ch = layout.channels as usize;
        Self {
            weights: vec![[0; INPUTS]; ch * MOODS],
            bias: vec![(0, 0); ch * LEVELS * 8],
            // (the levels of each channel, then one context a channel for flat places)
            residuals: ByteResiduals::new(ch * LEVELS + ch),
            padding: ByteResiduals::new(1),
        }
    }

    /// Predict the sample at `p` of `buf` (channel `c` of pixel `x` in its row) from
    /// the bytes before it. `buf` has a row of zeros in front, so every neighbour
    /// exists; `first` says the row above is not part of the block, `errs` holds the
    /// size of the error made at each earlier sample.
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    fn guess(&self, buf: &[u8], errs: &[u8], p: usize, c: usize, x: usize, layout: Layout, first: bool, seen: usize) -> Guess {
        let (d, stride) = (layout.channels as usize, layout.stride as usize);
        let at = |i: usize| buf[i] as i32;
        // neighbours of the same channel: left, above, above left, above right
        let left = x > 0 && seen >= d;
        let (w, n, nw, ne);
        if first {
            w = if left { at(p - d) } else { 0 };
            (n, nw, ne) = (w, w, w);
        } else {
            n = at(p - stride);
            w = if left { at(p - d) } else { n };
            nw = if left { at(p - stride - d) } else { n };
            ne = if x + 1 < layout.width as usize { at(p - stride + d) } else { n };
        }
        // how well it went on the left, above, and on the channel before this one
        // in the pixel
        let (ew, en) = (if left { errs[p - d] as i32 } else { 0 }, if first { 0 } else { errs[p - stride] as i32 });
        let ec = if c > 0 && seen >= 1 { errs[p - 1] as i32 } else { 0 };
        // A flat place, where every guess so far was right (an unused channel, a
        // drawing's background): the same value again, most likely. No need to
        // blend anything, and nothing to learn; this is most of the time saved on
        // pictures that are not photographs.
        if w == n && n == nw && n == ne && ew | en | ec == 0 {
            return Guess { pred: w, blended: w, inputs: [0; INPUTS], set: 0, bias: 0, level: layout.channels as usize * LEVELS + c, flat: true };
        }
        let base = med(w, n, nw);
        let mut inputs = [w - base, n - base, ne - n, 0, 0, 0, 0, 0];
        // the same, relative to the channels before this one in the pixel: colours
        // mostly move together
        for k in 1..=c.min(2) {
            if seen >= k {
                let (w1, n1, nw1) = if first {
                    let w1 = if left { at(p - d - k) } else { 0 };
                    (w1, w1, w1)
                } else {
                    let n1 = at(p - stride - k);
                    (if left { at(p - d - k) } else { n1 }, n1, if left { at(p - stride - d - k) } else { n1 })
                };
                inputs[2 + k] = at(p - k) + med(w - w1, n - n1, nw - nw1) - base;
            }
        }
        // the plane through the three neighbours, which `med` only takes when it
        // lies between them
        inputs[5] = if first { 0 } else { w + n - nw - base };
        // the slopes two steps back, carried on
        if x >= 2 && seen >= 2 * d {
            inputs[6] = 2 * w - at(p - 2 * d) - base;
        }
        if seen >= 2 * stride {
            inputs[7] = 2 * n - at(p - 2 * stride) - base;
        }
        // how busy it is here: differences among the neighbours, and the sizes of the
        // errors made nearby
        let activity = (w - nw).abs() + (n - nw).abs() + (ne - n).abs();
        let mood = if activity < 12 { 0 } else if activity < 48 { 1 } else { 2 };
        let set = c * MOODS + mood;
        let wts = &self.weights[set];
        let mut sum = 0i64;
        for i in 0..INPUTS {
            sum += wts[i] as i64 * inputs[i] as i64;
        }
        // (where one colour was hard to predict, the next one is too)
        let energy = activity + 2 * ew + en + 4 * ec;
        let level = LEVEL_OF[energy.min(255) as usize] as usize;
        // bias context: the level, and whether the neighbours lie above the guess
        let blended = base + (sum >> WEIGHT_BITS) as i32;
        let bias = (c * LEVELS + level) * 8 + ((w > blended) as usize) * 4 + ((n > blended) as usize) * 2 + (ne > blended) as usize;
        // (the mean of the errors seen in this context, near enough)
        let (total, count) = self.bias[bias];
        let correction = (total * SHARE[count as usize] + (1 << 15)) >> 16;
        Guess { pred: (blended + correction).clamp(0, 255), blended, inputs, set, bias, level: c * LEVELS + level, flat: false }
    }

    #[inline(always)]
    fn learn(&mut self, g: &Guess, sample: i32) {
        if g.flat {
            return;
        }
        // blend: a normalised least-mean-squares step towards the sample
        let err = sample - g.blended;
        let energy: i32 = g.inputs.iter().map(|v| v * v).sum::<i32>() + 16;
        // (divided by the energy rounded up to a power of two)
        let gain = ((err as i64) << 20) >> (32 - energy.leading_zeros());
        let wts = &mut self.weights[g.set];
        for i in 0..INPUTS {
            wts[i] = (wts[i] as i64 + ((gain * g.inputs[i] as i64) >> (20 - WEIGHT_BITS + STEP))).clamp(-(8 << WEIGHT_BITS), 8 << WEIGHT_BITS) as i32;
        }
        // bias: what the blend gets wrong on average in this context
        let b = &mut self.bias[g.bias];
        b.0 += err.clamp(-255, 255);
        b.1 += 1;
        if b.1 >= 64 {
            b.0 /= 2;
            b.1 /= 2;
        }
    }
}

/// Where in its row the first byte of a block lies, for a block that starts
/// `raw_start` bytes into a stream whose rows begin at `phase` (mod stride).
pub fn row_start(layout: Layout, phase: u64, raw_start: u64) -> u32 {
    let stride = layout.stride as u64;
    ((raw_start % stride + stride - phase % stride) % stride) as u32
}

/// Walks the bytes of a block: for each, its place in the row.
struct Walk {
    layout: Layout,
    row_pos: usize,
    /// bytes of the block since its start that belong to whole pixels' worth of
    /// history (a block may start in the middle of a pixel)
    seen: usize,
    first: bool,
}

enum Place {
    /// channel, pixel in the row
    Sample(usize, usize),
    Padding,
}

impl Walk {
    fn new(layout: Layout, row_pos: u32) -> Self {
        Self { layout, row_pos: row_pos as usize, seen: 0, first: true }
    }

    #[inline]
    fn place(&self) -> Place {
        let d = self.layout.channels as usize;
        if self.row_pos < self.layout.width as usize * d { Place::Sample(self.row_pos % d, self.row_pos / d) } else { Place::Padding }
    }

    #[inline]
    fn step(&mut self) {
        self.seen += 1;
        self.row_pos += 1;
        if self.row_pos == self.layout.stride as usize {
            self.row_pos = 0;
        }
        if self.seen == self.layout.stride as usize {
            self.first = false;
        }
    }
}

/// Pack a block of pixel rows whose first byte lies `row_pos` bytes into a row.
pub fn encode(data: &[u8], layout: Layout, row_pos: u32) -> Result<Vec<u8>> {
    ensure!(layout.valid() && row_pos < layout.stride, "bad pixel layout");
    let stride = layout.stride as usize;
    let mut out = Vec::with_capacity(data.len() / 2 + 64);
    out.push(layout.channels);
    out.extend_from_slice(&layout.width.to_le_bytes());
    out.extend_from_slice(&layout.stride.to_le_bytes());
    out.extend_from_slice(&row_pos.to_le_bytes());
    let mut rc = Encoder::new(out);
    let mut m = Model::new(layout);
    let mut buf = vec![0u8; stride + data.len()];
    buf[stride..].copy_from_slice(data);
    let mut errs = vec![0u8; stride + data.len()];
    let mut walk = Walk::new(layout, row_pos);
    for p in stride..buf.len() {
        let s = buf[p] as i32;
        match walk.place() {
            Place::Sample(c, x) => {
                let g = m.guess(&buf, &errs, p, c, x, layout, walk.first, walk.seen);
                let e = (((s - g.pred) + 128) & 255) - 128;
                m.residuals.encode(&mut rc, e, g.level);
                errs[p] = e.unsigned_abs().min(255) as u8;
                m.learn(&g, s);
            }
            Place::Padding => {
                let above = if walk.first { 0 } else { buf[p - stride] as i32 };
                m.padding.encode(&mut rc, (((s - above) + 128) & 255) - 128, 0);
            }
        }
        walk.step();
    }
    Ok(rc.finish())
}

/// Unpack a block made by [`encode`] into exactly `raw_len` bytes.
pub fn decode(packed: &[u8], raw_len: usize) -> Result<Vec<u8>> {
    ensure!(packed.len() >= 13, "pixel block cut short");
    let num = |o: usize| u32::from_le_bytes(packed[o..o + 4].try_into().unwrap());
    let layout = Layout { channels: packed[0], width: num(1), stride: num(5) };
    let row_pos = num(9);
    ensure!(layout.valid() && row_pos < layout.stride, "pixel block corrupt");
    let stride = layout.stride as usize;
    let mut rc = Decoder::new(&packed[13..]);
    let mut m = Model::new(layout);
    let mut buf = vec![0u8; stride + raw_len];
    let mut errs = vec![0u8; stride + raw_len];
    let mut walk = Walk::new(layout, row_pos);
    for p in stride..buf.len() {
        // (a stream cut short is given up on as soon as it shows, not at the end of a
        // block that may claim any length)
        if p & 0xFFFF == 0 {
            ensure!(!rc.overran(), "pixel block cut short");
        }
        match walk.place() {
            Place::Sample(c, x) => {
                let g = m.guess(&buf, &errs, p, c, x, layout, walk.first, walk.seen);
                let e = m.residuals.decode(&mut rc, g.level);
                let s = (g.pred + e) & 255;
                buf[p] = s as u8;
                errs[p] = e.unsigned_abs().min(255) as u8;
                m.learn(&g, s);
            }
            Place::Padding => {
                let above = if walk.first { 0 } else { buf[p - stride] as i32 };
                buf[p] = ((above + m.padding.decode(&mut rc, 0)) & 255) as u8;
            }
        }
        walk.step();
    }
    if rc.overran() {
        bail!("pixel block cut short");
    }
    buf.drain(..stride);
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noise(n: usize, seed: u64) -> Vec<u8> {
        let mut s = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        (0..n)
            .map(|_| {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                (s >> 24) as u8
            })
            .collect()
    }

    /// Soft gradients and an edge, with a little grain, colours moving together.
    fn picture(layout: Layout, rows: usize) -> Vec<u8> {
        let grain = noise(rows * layout.stride as usize, 3);
        let mut out = vec![0u8; rows * layout.stride as usize];
        for (y, row) in out.chunks_exact_mut(layout.stride as usize).enumerate() {
            for x in 0..layout.width as usize {
                let light = (x / 3 + y / 2 + if x > y { 40 } else { 0 }) as i32;
                for c in 0..layout.channels as usize {
                    let i = x * layout.channels as usize + c;
                    row[i] = (light + c as i32 * 17 + (grain[y * layout.stride as usize + i] as i32 & 3)).clamp(0, 255) as u8;
                }
            }
        }
        out
    }

    #[test]
    fn every_layout_survives_and_shrinks() {
        for channels in 1..=4u8 {
            for (width, pad) in [(1u32, 0u32), (7, 3), (200, 0), (333, 1)] {
                let layout = Layout { channels, width, stride: width * channels as u32 + pad };
                let data = picture(layout, 120);
                for row_pos in [0, layout.stride / 2, layout.stride - 1] {
                    // blocks start and end anywhere in a row
                    let cut = &data[row_pos as usize..data.len() - 5.min(data.len() - row_pos as usize)];
                    let packed = encode(cut, layout, row_pos).unwrap();
                    assert_eq!(decode(&packed, cut.len()).unwrap(), cut, "{layout:?} from {row_pos}");
                    if width >= 200 {
                        assert!(packed.len() * 2 < cut.len(), "{layout:?}: {} of {}", packed.len(), cut.len());
                    }
                }
            }
        }
    }

    #[test]
    fn noise_and_blank_survive() {
        let layout = Layout { channels: 3, width: 100, stride: 300 };
        for data in [noise(30_001, 3), vec![0u8; 30_000], vec![0xFF; 7], Vec::new()] {
            let packed = encode(&data, layout, 299).unwrap();
            assert_eq!(decode(&packed, data.len()).unwrap(), data);
        }
        assert!(encode(&noise(30_000, 4), layout, 0).unwrap().len() < 33_000);
        assert!(encode(&vec![7u8; 30_000], layout, 0).unwrap().len() < 400);
    }

    #[test]
    fn damaged_blocks_do_not_panic() {
        let layout = Layout { channels: 3, width: 64, stride: 192 };
        let data = picture(layout, 40);
        let packed = encode(&data, layout, 0).unwrap();
        for i in 0..packed.len().min(300) {
            let mut bad = packed.clone();
            bad[i] ^= 0x5A;
            let _ = decode(&bad, data.len());
            let _ = decode(&bad[..i], data.len());
        }
        assert!(decode(&packed[..packed.len() / 2], data.len()).is_err());
        // a layout no encoder writes
        let mut bad = packed.clone();
        bad[5..9].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(decode(&bad, data.len()).is_err());
    }
}
