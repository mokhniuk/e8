//! A coder for sound kept as plain samples (PCM): every sample is predicted from the
//! ones before it, in its own channel and the other one of a stereo pair, by filters
//! that keep adapting to the signal, and only the prediction error is stored
//! ([`crate::rc::Residuals`]). Decoding runs the same filters on the samples it has
//! already rebuilt, so the two sides agree exactly: all arithmetic is in whole numbers
//! and wraps around.

use crate::rc::{Decoder, Encoder, Residuals};
use anyhow::{Result, bail, ensure};

/// How samples lie in the bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Layout {
    /// bytes per sample, 1 to 4
    pub bytes: u8,
    /// samples per frame, 1 to 8
    pub channels: u8,
    pub big_endian: bool,
    /// 8-bit WAV counts from 0, not from -128
    pub unsigned: bool,
}

impl Layout {
    pub fn frame(&self) -> usize {
        self.bytes as usize * self.channels as usize
    }

    fn valid(&self) -> bool {
        (1..=4).contains(&self.bytes) && (1..=8).contains(&self.channels)
    }

    #[inline]
    fn read(&self, b: &[u8]) -> i32 {
        let n = self.bytes as usize;
        let mut v = 0u32;
        if self.big_endian {
            for &x in &b[..n] {
                v = (v << 8) | x as u32;
            }
        } else {
            for &x in b[..n].iter().rev() {
                v = (v << 8) | x as u32;
            }
        }
        if self.unsigned {
            v ^= 1 << (8 * n - 1);
        }
        let spare = 32 - 8 * n as u32;
        ((v << spare) as i32) >> spare
    }

    #[inline]
    fn write(&self, s: i32, b: &mut [u8]) {
        let n = self.bytes as usize;
        let mut v = s as u32;
        if self.unsigned {
            v ^= 1 << (8 * n - 1);
        }
        if self.big_endian {
            for (i, x) in b[..n].iter_mut().enumerate() {
                *x = (v >> (8 * (n - 1 - i))) as u8;
            }
        } else {
            for (i, x) in b[..n].iter_mut().enumerate() {
                *x = (v >> (8 * i)) as u8;
            }
        }
    }
}

/// Taps on the channel's own past, and on its partner's.
const OWN: usize = 24;
const OTHER: usize = 8;
/// Taps of the second, quicker filter, which works on what the first one left.
const SHORT: usize = 32;
/// Weights are in 2^-24ths: an update is often a millionth of a weight.
const WEIGHT_BITS: u32 = 24;
/// Step sizes: the long filter moves a 2^-LONG_STEP part of the way that would cancel
/// the error at once, the short one a 2^-SHORT_STEP part.
const LONG_STEP: u32 = 4;
const SHORT_STEP: u32 = 4;
/// History kept in front of the newest value before it is moved back to the start.
const ROOM: usize = 4096;

/// The last values of a signal, newest last, as one slice.
struct History {
    buf: Vec<i32>,
    end: usize,
    keep: usize,
    /// sum of squares of the kept values
    energy: i64,
    /// bits dropped from each value before it is kept: 0, or 6 for samples of 4
    /// bytes, so that sums of products with weights always fit 64 bits
    down: u32,
}

impl History {
    fn new(keep: usize, down: u32) -> Self {
        Self { buf: vec![0; keep + ROOM], end: keep, keep, energy: 0, down }
    }

    #[inline]
    fn last(&self) -> &[i32] {
        &self.buf[self.end - self.keep..self.end]
    }

    #[inline]
    fn push(&mut self, v: i32) {
        // (only a damaged stream gets near these bounds)
        let v = (v >> self.down).clamp(-(1 << 26), 1 << 26);
        if self.end == self.buf.len() {
            self.buf.copy_within(self.end - self.keep.., 0);
            self.end = self.keep;
        }
        let old = self.buf[self.end - self.keep] as i64;
        self.energy = self.energy - old * old + v as i64 * v as i64;
        self.buf[self.end] = v;
        self.end += 1;
    }
}

#[inline]
fn dot(w: &[i32], x: &[i32]) -> i64 {
    let mut sum = 0i64;
    for (a, b) in w.iter().zip(x) {
        sum = sum.wrapping_add((*a as i64).wrapping_mul(*b as i64));
    }
    sum
}

/// The usual size of the error is a mean over about 2^USUAL_SPAN samples.
const USUAL_SPAN: u32 = 8;
/// Errors count as no more than this many times the usual.
const OUTLIER: i64 = 16;

/// Weights stay within 16 either way.
const WEIGHT_MAX: i64 = 16 << WEIGHT_BITS;

/// A sum of products as a prediction: weights are in 2^-`shift`ths.
#[inline]
fn scaled(sum: i64, shift: u32) -> i32 {
    (sum >> shift).clamp(i32::MIN as i64, i32::MAX as i64) as i32
}

/// Normalised least-mean-squares step: each weight moves in proportion to its input
/// and the error, divided by the energy of all inputs.
#[inline]
fn adapt(w: &mut [i32], x: &[i32], (gain, shift): (i64, u32), step: u32) {
    let shift = shift - WEIGHT_BITS + step;
    for (a, b) in w.iter_mut().zip(x) {
        // (kept within bounds no sound needs: weights that ran away, after a stretch
        // that is not sound, would make predictions that do not fit a number, and
        // then never find their way back)
        *a = (*a as i64 + ((gain * *b as i64) >> shift)).clamp(-WEIGHT_MAX, WEIGHT_MAX) as i32;
    }
}

/// err / energy as a number and the count of bits after its binary point (at least
/// `WEIGHT_BITS`). The energy is first cut to its top 24 bits, so the result is as
/// exact for loud and wide samples as for quiet and narrow ones.
#[inline]
fn gain(err: i32, energy: i64, down: u32) -> (i64, u32) {
    let energy = energy + 64;
    let cut = (40 - energy.leading_zeros() as i32).max(0) as u32;
    ((((err as i64) << (31 - down)) / (energy >> cut)).clamp(-(1 << 31), 1 << 31), 31 + cut)
}

/// The predictor of one channel.
struct Channel {
    /// the sample before this one
    prev: i32,
    /// the signal with most of its slow part taken out, which the filters work on
    own: History,
    w_own: [i32; OWN],
    w_other: [i32; OTHER],
    /// what the long filter left
    left: History,
    w_short: [i32; SHORT],
    residuals: Residuals,
    /// 2^USUAL_SPAN times a running mean of the size of the final error
    usual: i64,
    // what `predict` found, for `update`
    base: i32,
    p_long: i32,
    p_short: i32,
}

impl Channel {
    fn new(down: u32) -> Self {
        Self {
            prev: 0,
            own: History::new(OWN, down),
            w_own: [0; OWN],
            w_other: [0; OTHER],
            left: History::new(SHORT, down),
            w_short: [0; SHORT],
            residuals: Residuals::new(),
            usual: 0,
            base: 0,
            p_long: 0,
            p_short: 0,
        }
    }

    /// The expected sample, given the partner's recent values (its newest one is of
    /// this very frame if the partner comes first in the frame).
    #[inline]
    fn predict(&mut self, other: &[i32]) -> i32 {
        // a first guess: the sample before
        self.base = self.prev;
        let long = dot(&self.w_own, self.own.last()).wrapping_add(dot(&self.w_other, other));
        let shift = WEIGHT_BITS - self.own.down;
        self.p_long = scaled(long, shift);
        self.p_short = scaled(dot(&self.w_short, self.left.last()), shift);
        self.base.wrapping_add(self.p_long).wrapping_add(self.p_short)
    }

    /// Learn from the sample that came.
    #[inline]
    fn update(&mut self, sample: i32, other: &[i32], other_energy: i64) {
        let x = sample.wrapping_sub(self.base);
        let e_long = x.wrapping_sub(self.p_long);
        let e_short = e_long.wrapping_sub(self.p_short);
        // An error far beyond the usual teaches nothing good: it is the first sample
        // of a sudden sound, or no sound at all (a file's header, between two
        // files' samples). The filters learn from it as from a merely large one, so
        // that such a stretch does not undo what they know.
        let most = (self.usual >> USUAL_SPAN) * OUTLIER + 1;
        self.usual += (e_short as i64).abs().min(1 << 32) - (self.usual >> USUAL_SPAN);
        let g = gain((e_long as i64).clamp(-most, most) as i32, self.own.energy + other_energy, self.own.down);
        adapt(&mut self.w_own, self.own.last(), g, LONG_STEP);
        adapt(&mut self.w_other, other, g, LONG_STEP);
        let g = gain((e_short as i64).clamp(-most, most) as i32, self.left.energy, self.left.down);
        adapt(&mut self.w_short, self.left.last(), g, SHORT_STEP);
        self.own.push(x);
        self.left.push(e_long);
        self.prev = sample;
    }
}

/// The partner's values a channel may look at, and their energy. Channels pair up as
/// 0 with 1, 2 with 3...; the second of a pair sees the first one's value of the
/// current frame.
struct Partners {
    hist: Vec<History>,
}

const NONE: [i32; OTHER] = [0; OTHER];

impl Partners {
    fn of(&self, c: usize) -> (&[i32], i64) {
        match self.hist.get(c ^ 1) {
            Some(h) => (h.last(), h.energy),
            None => (&NONE, 0),
        }
    }
}

struct Model {
    channels: Vec<Channel>,
    partners: Partners,
}

impl Model {
    fn new(layout: Layout) -> Self {
        let n = layout.channels as usize;
        let down = if layout.bytes == 4 { 6 } else { 0 };
        // (a partner's values come from its own history, already cut down)
        Self { channels: (0..n).map(|_| Channel::new(down)).collect(), partners: Partners { hist: (0..n).map(|_| History::new(OTHER, 0)).collect() } }
    }
}

/// Frames in a run: a stretch that is checked for low bits that are always zero.
const RUN: usize = 128;

/// For each channel, how many low bits of its samples are zero in the current run,
/// and how likely that is to change from one run to the next.
struct Spare {
    bits: Vec<u32>,
    same: Vec<u16>,
}

impl Spare {
    fn new(layout: Layout) -> Self {
        Self { bits: vec![0; layout.channels as usize], same: vec![crate::rc::PROB_INIT; layout.channels as usize] }
    }

    /// The prediction, rounded to the nearest number the channel's samples can be.
    #[inline]
    fn round(&self, p: i32, c: usize) -> i32 {
        let bits = self.bits[c];
        p.wrapping_add((1i32 << bits) >> 1) & (-1i32).wrapping_shl(bits)
    }
}

/// Bytes in front of the first whole frame, 0 to frame - 1, for a block that starts
/// `raw_start` bytes into a stream whose frames begin at `phase` (mod frame).
pub fn lead(layout: Layout, phase: u64, raw_start: u64, len: usize) -> usize {
    let frame = layout.frame() as u64;
    (((phase % frame) + frame - raw_start % frame) % frame).min(len as u64) as usize
}

/// Pack a block of sample frames. `lead` bytes at the start belong to a frame cut by
/// the block's edge; they and such a part at the end are kept as they are.
pub fn encode(data: &[u8], layout: Layout, lead: usize) -> Result<Vec<u8>> {
    ensure!(layout.valid() && lead < layout.frame() && lead <= data.len(), "bad sample layout");
    let frame = layout.frame();
    let frames = (data.len() - lead) / frame;
    let tail = &data[lead + frames * frame..];
    let mut out = Vec::with_capacity(data.len() / 2 + 64);
    out.push(layout.bytes);
    out.push(layout.channels | (layout.big_endian as u8) << 4 | (layout.unsigned as u8) << 5);
    out.push(lead as u8);
    out.extend_from_slice(&data[..lead]);
    out.extend_from_slice(tail);
    let mut rc = Encoder::new(out);
    let mut m = Model::new(layout);
    let size = layout.bytes as usize;
    let mut spare = Spare::new(layout);
    for run in data[lead..lead + frames * frame].chunks(RUN * frame) {
        // Low bits that are zero in every sample of a channel all through this run
        // (16-bit sound kept in 24 bits, say) are not coded: the prediction is
        // rounded to the numbers that can occur. A run of silence says nothing.
        for c in 0..m.channels.len() {
            let any = run.chunks_exact(frame).fold(0u32, |any, f| any | layout.read(&f[c * size..]) as u32);
            let bits = if any == 0 { spare.bits[c] } else { any.trailing_zeros() };
            rc.bit(&mut spare.same[c], (bits != spare.bits[c]) as u32);
            if bits != spare.bits[c] {
                rc.direct(bits, 5);
                spare.bits[c] = bits;
            }
        }
        for f in run.chunks_exact(frame) {
            for c in 0..m.channels.len() {
                let s = layout.read(&f[c * size..]);
                let (other, energy) = m.partners.of(c);
                let ch = &mut m.channels[c];
                let (p, bits) = (spare.round(ch.predict(other), c), spare.bits[c]);
                ch.residuals.encode(&mut rc, s.wrapping_sub(p) >> bits);
                ch.update(s, other, energy);
                let x = *ch.own.last().last().unwrap();
                m.partners.hist[c].push(x);
            }
        }
    }
    Ok(rc.finish())
}

/// Unpack a block made by [`encode`] into exactly `raw_len` bytes.
pub fn decode(packed: &[u8], raw_len: usize) -> Result<Vec<u8>> {
    ensure!(packed.len() >= 3, "sample block cut short");
    let layout = Layout { bytes: packed[0], channels: packed[1] & 15, big_endian: packed[1] & 16 != 0, unsigned: packed[1] & 32 != 0 };
    let lead = packed[2] as usize;
    ensure!(layout.valid() && packed[1] < 64 && lead < layout.frame() && lead <= raw_len, "sample block corrupt");
    let frame = layout.frame();
    let frames = (raw_len - lead) / frame;
    let tail = raw_len - lead - frames * frame;
    let head = 3;
    ensure!(packed.len() >= head + lead + tail, "sample block cut short");
    let mut out = vec![0u8; raw_len];
    out[..lead].copy_from_slice(&packed[head..head + lead]);
    out[raw_len - tail..].copy_from_slice(&packed[head + lead..head + lead + tail]);
    let mut rc = Decoder::new(&packed[head + lead + tail..]);
    let mut m = Model::new(layout);
    let size = layout.bytes as usize;
    let mut spare = Spare::new(layout);
    for run in out[lead..lead + frames * frame].chunks_mut(RUN * frame) {
        // (a stream cut short is given up on as soon as it shows, not at the end of a
        // block that may claim any length)
        ensure!(!rc.overran(), "sample block cut short");
        for c in 0..m.channels.len() {
            if rc.bit(&mut spare.same[c]) != 0 {
                spare.bits[c] = rc.direct(5);
            }
        }
        for f in run.chunks_exact_mut(frame) {
            for c in 0..m.channels.len() {
                let (other, energy) = m.partners.of(c);
                let ch = &mut m.channels[c];
                let (p, bits) = (spare.round(ch.predict(other), c), spare.bits[c]);
                let s = p.wrapping_add(ch.residuals.decode(&mut rc).wrapping_shl(bits));
                layout.write(s, &mut f[c * size..]);
                // (what was written, in case the stream is damaged and the number does
                // not fit a sample: the two sides must go on from the same value)
                let s = layout.read(&f[c * size..]);
                ch.update(s, other, energy);
                let x = *ch.own.last().last().unwrap();
                m.partners.hist[c].push(x);
            }
        }
    }
    if rc.overran() {
        bail!("sample block cut short");
    }
    Ok(out)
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

    /// Two channels of drifting tones with a little hiss, in the given layout.
    fn sound(layout: Layout, frames: usize) -> Vec<u8> {
        let hiss = noise(frames * 8, 5);
        let top = (1i64 << (8 * layout.bytes as u32 - 1)) as f64;
        let mut out = vec![0u8; frames * layout.frame()];
        for (t, f) in out.chunks_exact_mut(layout.frame()).enumerate() {
            for c in 0..layout.channels as usize {
                let tone = (t as f64 / (40.0 + c as f64 * 3.0)).sin() * 0.4 + (t as f64 / 7.3).sin() * 0.1 * (t as f64 / 9000.0).cos();
                let s = (tone * top) as i32 + (hiss[t * 8 + c] as i32 - 128) / if layout.bytes == 1 { 64 } else { 8 };
                layout.write(s, &mut f[c * layout.bytes as usize..]);
            }
        }
        out
    }

    #[test]
    fn every_layout_survives_and_shrinks() {
        for bytes in 1..=4u8 {
            for channels in [1u8, 2, 3, 6] {
                for (big_endian, unsigned) in [(false, false), (true, false), (false, true)] {
                    let layout = Layout { bytes, channels, big_endian, unsigned };
                    let mut data = sound(layout, 6000);
                    for lead in [0, layout.frame() - 1] {
                        // a cut frame at each end
                        data.splice(0..0, noise(lead, 9));
                        data.extend_from_slice(&noise(lead.min(2), 10));
                        let packed = encode(&data, layout, lead).unwrap();
                        assert_eq!(decode(&packed, data.len()).unwrap(), data, "{layout:?} lead {lead}");
                        // (one byte: the hiss is most of it; four: the weights are too
                        // coarse for the last bits of so big a signal)
                        let most = [100, 70, 70, 90][bytes as usize - 1];
                        assert!(packed.len() * 100 < data.len() * most, "{layout:?}: {} of {}", packed.len(), data.len());
                    }
                }
            }
        }
    }

    #[test]
    fn empty_low_bits_cost_nothing() {
        // 16-bit sound in 24 and in 32 bits: the same numbers with zeros below
        let narrow = Layout { bytes: 2, channels: 2, big_endian: false, unsigned: false };
        let data = sound(narrow, 8000);
        let small = encode(&data, narrow, 0).unwrap().len();
        for (bytes, big_endian) in [(3u8, false), (3, true), (4, false)] {
            let wide = Layout { bytes, channels: 2, big_endian, unsigned: false };
            let mut padded = vec![0u8; 8000 * wide.frame()];
            for (i, s) in data.chunks_exact(2).enumerate() {
                let v = narrow.read(s) << (8 * (bytes as u32 - 2));
                wide.write(v, &mut padded[i * bytes as usize..]);
            }
            // (a file's header comes first, and is not sound: the run it ends in is
            // coded in full)
            padded[..100].fill(0x55);
            let packed = encode(&padded, wide, 0).unwrap();
            assert_eq!(decode(&packed, padded.len()).unwrap(), padded);
            assert!(packed.len() <= small + small / 50 + RUN * 4 + 100, "{wide:?}: {} against {small}", packed.len());
        }
    }

    #[test]
    fn noise_and_silence_survive() {
        let layout = Layout { bytes: 2, channels: 2, big_endian: false, unsigned: false };
        for data in [noise(40_001, 3), vec![0u8; 40_000], vec![0x80; 3], Vec::new()] {
            for lead in [0usize, 3] {
                let lead = lead.min(data.len());
                let packed = encode(&data, layout, lead).unwrap();
                assert_eq!(decode(&packed, data.len()).unwrap(), data);
            }
        }
        // noise costs a little more than itself (the caller then keeps the plain bytes)
        assert!(encode(&noise(40_000, 4), layout, 0).unwrap().len() < 46_000);
    }

    #[test]
    fn damaged_blocks_do_not_panic() {
        let layout = Layout { bytes: 3, channels: 2, big_endian: true, unsigned: false };
        let data = sound(layout, 3000);
        let packed = encode(&data, layout, 0).unwrap();
        for i in 0..packed.len().min(400) {
            let mut bad = packed.clone();
            bad[i] ^= 0x5A;
            let _ = decode(&bad, data.len());
            let _ = decode(&bad[..i], data.len());
        }
        let _ = decode(&packed, data.len() + 1000);
        assert!(decode(&packed[..packed.len() / 2], data.len()).is_err());
    }
}
