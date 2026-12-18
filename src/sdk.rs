//! LZMA2 encoding with 7-Zip's own encoder (LZMA SDK, public domain).
//!
//! It is faster than liblzma's (match finder runs in its own thread) and finds
//! slightly better parses. The output is a standard raw LZMA2 stream; it is decoded
//! with the SDK's decoder as well, straight into the output buffer.
//!
//! Payload: LZMA2 dictionary property byte, then the raw LZMA2 stream.

use anyhow::{Result, bail, ensure};
use lzma_sdk_sys as sdk;

/// The SDK's allocator hook, backed by Rust's allocator (so the big tables are mapped
/// directly, see [`crate::mem`]). The size is kept in a 16-byte header before the block;
/// blocks stay 16-byte aligned, as with malloc.
struct Allocator(sdk::ISzAlloc);

const HEAD: usize = 16;

unsafe extern "C" fn sz_alloc(_: sdk::ISzAllocPtr, size: usize) -> *mut std::ffi::c_void {
    let Some(total) = size.checked_add(HEAD) else { return std::ptr::null_mut() };
    let Ok(layout) = std::alloc::Layout::from_size_align(total, HEAD) else { return std::ptr::null_mut() };
    // SAFETY: layout has non-zero size; the header fits in front of the block.
    unsafe {
        let p = std::alloc::alloc(layout);
        if p.is_null() {
            return std::ptr::null_mut();
        }
        (p as *mut usize).write(total);
        p.add(HEAD) as *mut std::ffi::c_void
    }
}

unsafe extern "C" fn sz_free(_: sdk::ISzAllocPtr, address: *mut std::ffi::c_void) {
    if address.is_null() {
        return;
    }
    // SAFETY: `address` came from `sz_alloc`, which stored the layout size in front.
    unsafe {
        let p = (address as *mut u8).sub(HEAD);
        let total = (p as *const usize).read();
        std::alloc::dealloc(p, std::alloc::Layout::from_size_align_unchecked(total, HEAD));
    }
}

impl Default for Allocator {
    fn default() -> Self {
        Allocator(sdk::ISzAlloc { Alloc: Some(sz_alloc), Free: Some(sz_free) })
    }
}

impl AsRef<sdk::ISzAlloc> for Allocator {
    fn as_ref(&self) -> &sdk::ISzAlloc {
        &self.0
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Params {
    pub lc: i32,
    pub lp: i32,
    pub pb: i32,
    /// "fast bytes" (nice length), 5..=273.
    pub fb: i32,
    /// Threads inside one LZMA stream (1 or 2: match finder thread).
    pub threads: i32,
    /// SDK level 1..=9 (5 = 7-Zip "normal", 9 = "ultra").
    pub level: i32,
    /// Largest dictionary; the actual one is the input size rounded up, capped by this.
    pub dict_max: u32,
    /// 1 = one solid stream. More = the SDK splits the input into independent blocks
    /// (4x dictionary) and encodes that many at once: faster, slightly bigger.
    pub block_threads: i32,
    /// Bytes the match finder hashes (4 or 5); 0 = the level's own choice (4). Five is
    /// markedly faster on large inputs and loses only the rare 4-byte match.
    pub hash_bytes: i32,
    /// Use a hash table a step or two smaller than the SDK's default for dictionaries
    /// of 16 MiB and more: 32-64 MiB less memory for a few percent more time.
    pub lean_hash: bool,
    /// Find matches with hash chains instead of a binary tree: several times faster on
    /// data that hardly repeats (samples, pixels, compressed files), a little bigger.
    pub chain: bool,
}

impl Params {
    /// Strongest settings: level 9, 128 MiB dictionary, one solid stream.
    pub fn max(lc: i32, lp: i32, pb: i32) -> Self {
        Params { lc, lp, pb, fb: 128, threads: 2, level: 9, dict_max: 1 << 27, block_threads: 1, hash_bytes: 0, lean_hash: false, chain: false }
    }
}

/// The dictionary used for `size` input bytes: the smallest size LZMA2 can declare
/// (2^n or 3 * 2^n) that covers the input, at most `max`.
pub fn dict_size(size: u64, max: u32) -> u32 {
    let max = max.max(1 << 16);
    let want = size.clamp(1 << 16, max as u64) as u32;
    let pow = want.next_power_of_two();
    let three_quarters = pow / 4 * 3;
    (if three_quarters >= want { three_quarters } else { pow }).min(max)
}

fn lean_hash_bits(p: &Params, dict: u32) -> Option<u32> {
    (p.lean_hash && dict >= 1 << 24).then(|| match dict >> 20 {
        0..=16 => 22,
        17..=64 => 23,
        _ => 24,
    })
}

/// Rough peak memory of the encoder for `size` input bytes (match finder tree and hash
/// table plus working buffers; the input itself is not counted).
pub fn encoder_mem(p: &Params, size: u64) -> u64 {
    let dict = dict_size(size, p.dict_max) as u64;
    let hash = match lean_hash_bits(p, dict as u32) {
        Some(bits) => 4u64 << bits,
        None => (dict * 2).min(4 << 25),
    };
    dict * if p.chain { 4 } else { 8 } + hash + (16 << 20)
}

pub fn encode(data: &[u8], p: &Params) -> Result<Vec<u8>> {
    match encode_until(data, p, &|_, _| false)? {
        Some(out) => Ok(out),
        None => bail!("lzma sdk: encode stopped"),
    }
}

/// The encoder's progress callback: a C vtable entry followed by our closure.
#[repr(C)]
struct Progress<'a> {
    vt: sdk::ICompressProgress_,
    stop: &'a (dyn Fn(u64, u64) -> bool + Sync),
}

unsafe extern "C" fn on_progress(p: sdk::ICompressProgressPtr, in_size: u64, out_size: u64) -> sdk::SRes {
    // SAFETY: `p` is the first field of a live `Progress` (repr(C)), see encode_until.
    let me = unsafe { &*(p as *const Progress) };
    if (me.stop)(in_size, out_size) { 10 } else { 0 } // SZ_ERROR_PROGRESS
}

/// Like [`encode`], but `stop(bytes_in, bytes_out)` is asked now and then whether to
/// give up; returns `None` if it said yes. Lets a caller racing two compressors drop
/// the one that can no longer win.
pub fn encode_until(data: &[u8], p: &Params, stop: &(dyn Fn(u64, u64) -> bool + Sync)) -> Result<Option<Vec<u8>>> {
    let alloc = Allocator::default();
    let a: *const sdk::ISzAlloc = alloc.as_ref();
    // SAFETY: handle created/destroyed here; buffers valid for the sizes passed.
    unsafe {
        let progress = Progress { vt: sdk::ICompressProgress_ { Progress: Some(on_progress) }, stop };
        let enc = sdk::Lzma2Enc_Create(a, a);
        ensure!(!enc.is_null(), "lzma sdk: out of memory");
        configure(enc, p, data.len() as u64)?;
        let prop = sdk::Lzma2Enc_WriteProperties(enc);
        let cap = data.len() + data.len() / 64 + 4096;
        let mut out = vec![0u8; cap + 1];
        out[0] = prop;
        let mut size = cap;
        let r = sdk::Lzma2Enc_Encode2(
            enc,
            std::ptr::null(),
            out[1..].as_mut_ptr(),
            &mut size,
            std::ptr::null(),
            data.as_ptr(),
            data.len(),
            // the whole struct, not `&progress.vt`: the callback reads `stop` through it
            &progress as *const Progress as sdk::ICompressProgressPtr,
        );
        sdk::Lzma2Enc_Destroy(enc);
        if r == 10 {
            return Ok(None);
        }
        ensure!(r == 0, "lzma sdk encode failed ({r})");
        out.truncate(size + 1);
        Ok(Some(out))
    }
}

/// Apply `p` to a fresh encoder. `size` is the input size (exact, or the best guess for
/// a stream). Destroys the encoder on failure.
///
/// # Safety
/// `enc` must be a live handle from `Lzma2Enc_Create`.
unsafe fn configure(enc: sdk::CLzma2EncHandle, p: &Params, size: u64) -> Result<()> {
    unsafe {
        let mut props: sdk::CLzma2EncProps = Default::default();
        sdk::Lzma2EncProps_Init(&mut props);
        props.lzmaProps.level = p.level;
        let dict = dict_size(size, p.dict_max);
        props.lzmaProps.dictSize = dict;
        props.lzmaProps.lc = p.lc;
        props.lzmaProps.lp = p.lp;
        props.lzmaProps.pb = p.pb;
        if p.fb > 0 {
            props.lzmaProps.fb = p.fb;
        }
        if p.level >= 7 {
            props.lzmaProps.algo = 1;
            props.lzmaProps.btMode = 1;
            props.lzmaProps.numHashBytes = 4;
        }
        props.lzmaProps.numThreads = p.threads;
        props.lzmaProps.reduceSize = size;
        if p.block_threads > 1 {
            props.blockSize = 0; // LZMA2_ENC_PROPS_BLOCK_SIZE_AUTO: 4x dictionary
            props.numBlockThreads_Max = p.block_threads;
            props.numBlockThreads_Reduced = p.block_threads;
            props.numTotalThreads = p.block_threads * p.threads;
        } else {
            // one solid stream: never split into independent blocks
            props.blockSize = u64::MAX; // LZMA2_ENC_PROPS_BLOCK_SIZE_SOLID
            props.numBlockThreads_Max = 1;
            props.numBlockThreads_Reduced = 1;
            props.numTotalThreads = p.threads;
        }
        if p.hash_bytes > 0 {
            props.lzmaProps.numHashBytes = p.hash_bytes;
        }
        if p.chain {
            props.lzmaProps.btMode = 0;
        }
        if let Some(bits) = lean_hash_bits(p, dict) {
            props.lzmaProps.numHashOutBits = bits;
        }
        sdk::Lzma2EncProps_Normalize(&mut props);
        let r = sdk::Lzma2Enc_SetProps(enc, &props);
        if r != 0 {
            sdk::Lzma2Enc_Destroy(enc);
            bail!("lzma sdk: bad props ({r})");
        }
        Ok(())
    }
}

#[repr(C)]
struct InStream<'a> {
    vt: sdk::ISeqInStream_,
    r: &'a mut dyn std::io::Read,
    err: Option<std::io::Error>,
}

unsafe extern "C" fn in_read(p: sdk::ISeqInStreamPtr, buf: *mut std::ffi::c_void, size: *mut usize) -> sdk::SRes {
    // SAFETY: `p` points at the `vt` field of a live, exclusively borrowed `InStream`
    // (repr(C), first field); `buf` is valid for `*size` bytes.
    unsafe {
        let me = &mut *(p as *mut InStream);
        // The encoder offers all the room left in its window (tens of MiB) and takes
        // whatever comes. The room is cleared before it is lent out as a slice, so lend
        // a few MiB at a time: a reader that returns little would pay for it all.
        let len = (*size).min(4 << 20);
        std::ptr::write_bytes(buf as *mut u8, 0, len);
        let dst = std::slice::from_raw_parts_mut(buf as *mut u8, len);
        loop {
            match me.r.read(dst) {
                Ok(n) => {
                    *size = n;
                    return 0;
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => {
                    me.err = Some(e);
                    *size = 0;
                    return 8; // SZ_ERROR_READ
                }
            }
        }
    }
}

#[repr(C)]
struct OutStream<'a> {
    vt: sdk::ISeqOutStream_,
    w: &'a mut dyn std::io::Write,
    err: Option<std::io::Error>,
}

unsafe extern "C" fn out_write(p: sdk::ISeqOutStreamPtr, buf: *const std::ffi::c_void, size: usize) -> usize {
    // SAFETY: as in `in_read`; `buf` is valid for `size` bytes.
    unsafe {
        let me = &mut *(p as *mut OutStream);
        match me.w.write_all(std::slice::from_raw_parts(buf as *const u8, size)) {
            Ok(()) => size,
            Err(e) => {
                me.err = Some(e);
                0 // short write: the encoder stops with SZ_ERROR_WRITE
            }
        }
    }
}

/// Like [`encode`], but the payload (property byte, then the stream) goes straight to
/// `w` instead of into a buffer.
pub fn encode_to(data: &[u8], p: &Params, w: &mut dyn std::io::Write) -> Result<()> {
    let alloc = Allocator::default();
    let a: *const sdk::ISzAlloc = alloc.as_ref();
    let mut output = OutStream { vt: sdk::ISeqOutStream_ { Write: Some(out_write) }, w, err: None };
    // SAFETY: handle created/destroyed here; `data` and `output` outlive the call, and
    // `output` is only touched through the callback while it runs.
    let r = unsafe {
        let enc = sdk::Lzma2Enc_Create(a, a);
        ensure!(!enc.is_null(), "lzma sdk: out of memory");
        configure(enc, p, data.len() as u64)?;
        let prop = sdk::Lzma2Enc_WriteProperties(enc);
        if let Err(e) = output.w.write_all(&[prop]) {
            sdk::Lzma2Enc_Destroy(enc);
            return Err(e.into());
        }
        let r = sdk::Lzma2Enc_Encode2(
            enc,
            &mut output as *mut OutStream as sdk::ISeqOutStreamPtr,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null(),
            data.as_ptr(),
            data.len(),
            std::ptr::null(),
        );
        sdk::Lzma2Enc_Destroy(enc);
        r
    };
    if let Some(e) = output.err.take() {
        return Err(e.into());
    }
    ensure!(r == 0, "lzma sdk encode failed ({r})");
    Ok(())
}

/// Encode from a reader to a writer without holding the data in memory (for files too
/// big to load). Returns the LZMA2 dictionary property byte; the raw LZMA2 stream goes
/// to `w`. `size_hint` picks the dictionary size.
pub fn encode_stream(r: &mut dyn std::io::Read, w: &mut dyn std::io::Write, p: &Params, size_hint: u64) -> Result<u8> {
    let alloc = Allocator::default();
    let a: *const sdk::ISzAlloc = alloc.as_ref();
    let mut input = InStream { vt: sdk::ISeqInStream_ { Read: Some(in_read) }, r, err: None };
    let mut output = OutStream { vt: sdk::ISeqOutStream_ { Write: Some(out_write) }, w, err: None };
    // SAFETY: handle created/destroyed here; the stream structs outlive the call and are
    // only touched through the callbacks while it runs.
    let (prop, r) = unsafe {
        let enc = sdk::Lzma2Enc_Create(a, a);
        ensure!(!enc.is_null(), "lzma sdk: out of memory");
        configure(enc, p, size_hint)?;
        let prop = sdk::Lzma2Enc_WriteProperties(enc);
        let r = sdk::Lzma2Enc_Encode2(
            enc,
            &mut output as *mut OutStream as sdk::ISeqOutStreamPtr,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut input as *mut InStream as sdk::ISeqInStreamPtr,
            std::ptr::null(),
            0,
            std::ptr::null(),
        );
        sdk::Lzma2Enc_Destroy(enc);
        (prop, r)
    };
    if let Some(e) = input.err.take().or(output.err.take()) {
        return Err(e.into());
    }
    ensure!(r == 0, "lzma sdk encode failed ({r})");
    Ok(prop)
}

pub fn decode(mut data: &[u8], raw_len: usize, mem_limit: u64) -> Result<Vec<u8>> {
    let mut out = vec![0u8; raw_len];
    decode_into(&mut data, &mut out, mem_limit)?;
    Ok(out)
}

/// Decode a payload read from `src` (piece by piece, so the packed bytes never have to
/// be in memory at once) into `out`, which must be exactly the unpacked size. `out`
/// doubles as the decoder's dictionary, so decoding needs no memory beyond it, whatever
/// dictionary size the payload declares; `mem_limit` still bounds that declaration, to
/// reject payloads no writer of ours would produce. `src` must end where the payload ends.
pub fn decode_into(src: &mut dyn std::io::Read, out: &mut [u8], mem_limit: u64) -> Result<()> {
    struct Dec(sdk::CLzma2Dec, Allocator);
    impl Drop for Dec {
        fn drop(&mut self) {
            // SAFETY: frees only the probability tables the SDK allocated; `dic` is ours.
            unsafe { sdk::LzmaDec_FreeProbs(&mut self.0.decoder, self.1.as_ref()) }
        }
    }
    let mut read = |buf: &mut [u8]| loop {
        match src.read(buf) {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            r => return r,
        }
    };
    let mut input = vec![0u8; 1 << 18];
    let mut have = read(&mut input)?;
    ensure!(have >= 1 && input[0] <= 40, "lzma block corrupt");
    let p = input[0] as u64;
    let dict = if p == 40 { u32::MAX as u64 } else { (2 | (p & 1)) << (p / 2 + 11) };
    ensure!(dict <= mem_limit, "lzma block asks for too much memory");
    let raw_len = out.len();
    let mut dec = Dec(Default::default(), Allocator::default());
    dec.0.decoder.dic = std::ptr::null_mut();
    dec.0.decoder.probs = std::ptr::null_mut();
    // SAFETY: `dec` is a constructed decoder; `out` outlives it, and the decoder never
    // writes past `dicBufSize`; `input[pos..have]` is initialised.
    unsafe {
        ensure!(sdk::Lzma2Dec_AllocateProbs(&mut dec.0, input[0], dec.1.as_ref()) == 0, "lzma block corrupt");
        dec.0.decoder.dic = out.as_mut_ptr();
        dec.0.decoder.dicBufSize = raw_len;
        sdk::Lzma2Dec_Init(&mut dec.0);
        let mut pos = 1usize;
        loop {
            if pos == have {
                have = read(&mut input)?;
                pos = 0;
            }
            let mut used = have - pos;
            let mut status = sdk::ELzmaStatus::LZMA_STATUS_NOT_SPECIFIED;
            let r = sdk::Lzma2Dec_DecodeToDic(
                &mut dec.0,
                raw_len,
                input.as_ptr().add(pos),
                &mut used,
                sdk::ELzmaFinishMode::LZMA_FINISH_END,
                &mut status,
            );
            ensure!(r == 0, "lzma block corrupt");
            pos += used;
            match status {
                sdk::ELzmaStatus::LZMA_STATUS_FINISHED_WITH_MARK => break,
                // wants more input: fine unless there is none left (cut short), or it
                // made no progress on what it was given
                sdk::ELzmaStatus::LZMA_STATUS_NEEDS_MORE_INPUT if have > 0 && (used > 0 || pos == have) => {}
                _ => bail!("lzma block corrupt"),
            }
        }
        // nothing may follow the end marker, and the output must be complete
        ensure!(pos == have && read(&mut input)? == 0 && dec.0.decoder.dicPos == raw_len, "lzma block corrupt");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn roundtrip() {
        let mut data = Vec::new();
        for i in 0..80_000u32 {
            data.extend_from_slice(format!("{} {}\n", i % 1777, i.wrapping_mul(2654435761) % 97).as_bytes());
        }
        for threads in [1, 2] {
            let p = Params { threads, fb: 64, ..Params::max(3, 0, 2) };
            let enc = encode(&data, &p).unwrap();
            assert!(enc.len() < data.len() / 4);
            assert_eq!(decode(&enc, data.len(), 1 << 30).unwrap(), data);
            assert!(decode(&enc[..enc.len() - 3], data.len(), 1 << 30).is_err());
        }
        let p = Params::max(3, 0, 2);
        // lower level + block threads still round-trips
        let q = Params { level: 5, fb: 0, dict_max: 1 << 16, block_threads: 3, ..p };
        assert_eq!(decode(&encode(&data, &q).unwrap(), data.len(), 1 << 30).unwrap(), data);
        assert_eq!(decode(&encode(b"", &p).unwrap(), 0, 1 << 30).unwrap(), b"");
        // streaming gives a stream the same decoder reads
        for q in [p, Params { level: 5, fb: 0, threads: 1, ..p }] {
            let mut packed = Vec::new();
            let prop = encode_stream(&mut &data[..], &mut packed, &q, data.len() as u64).unwrap();
            packed.insert(0, prop);
            assert!(packed.len() < data.len() / 4);
            assert_eq!(decode(&packed, data.len(), 1 << 30).unwrap(), data);
        }
        // a failing reader or writer is reported, not swallowed
        struct Broken;
        impl std::io::Read for Broken {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("disk gone"))
            }
        }
        impl std::io::Write for Broken {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("disk full"))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        assert!(format!("{:#}", encode_stream(&mut Broken, &mut Vec::new(), &p, 0).unwrap_err()).contains("disk gone"));
        assert!(format!("{:#}", encode_stream(&mut &data[..], &mut Broken, &p, 0).unwrap_err()).contains("disk full"));
    }
}
