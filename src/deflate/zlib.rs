//! A Deflate encoder that writes what zlib (1.2 and 1.3, the reference library that
//! nearly every program links) writes, bit for bit, for the same settings: the hash
//! chains, lazy matching, window sliding and block splitting of its `deflate.c`, and
//! the Huffman trees of its `trees.c`. With it, a Deflate stream that zlib made can be
//! made again from the data it holds, given the settings, which are found by trying.

/// What zlib was asked for: compression level (1 to 9), memory level (1 to 9: the
/// hash table and how many symbols a block holds), window size (2^9 to 2^15 bytes),
/// strategy (0 default, 1 filtered, 2 Huffman only, 3 run lengths, 4 fixed codes; 5
/// fixed codes as later versions choose them, which store a block that is smaller so
/// even where dynamic codes would be smaller still).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Settings {
    pub level: u8,
    pub mem: u8,
    pub wbits: u8,
    pub strategy: u8,
}

impl Settings {
    pub fn valid(&self) -> bool {
        (1..=9).contains(&self.level) && (1..=9).contains(&self.mem) && (9..=15).contains(&self.wbits) && self.strategy <= 5
    }
}

const MIN_MATCH: usize = 3;
const MAX_MATCH: usize = 258;
const MIN_LOOKAHEAD: usize = MAX_MATCH + MIN_MATCH + 1;
const TOO_FAR: usize = 4096;
const WIN_INIT: usize = MAX_MATCH;

const LENGTH_CODES: usize = 29;
const LITERALS: usize = 256;
const L_CODES: usize = LITERALS + 1 + LENGTH_CODES;
const D_CODES: usize = 30;
const BL_CODES: usize = 19;
const HEAP_SIZE: usize = 2 * L_CODES + 1;
const MAX_BITS: usize = 15;
const MAX_BL_BITS: usize = 7;
const END_BLOCK: usize = 256;
const REP_3_6: usize = 16;
const REPZ_3_10: usize = 17;
const REPZ_11_138: usize = 18;

const EXTRA_LBITS: [u8; LENGTH_CODES] = [0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0];
const EXTRA_DBITS: [u8; D_CODES] = [0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13, 13];
const EXTRA_BLBITS: [u8; BL_CODES] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 3, 7];
const BL_ORDER: [usize; BL_CODES] = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];

/// (good length, lazy length, nice length, chain length, lazy matching) of each level
const CONFIG: [(usize, usize, usize, usize, bool); 10] = [
    (0, 0, 0, 0, false),
    (4, 4, 8, 4, false),
    (4, 5, 16, 8, false),
    (4, 6, 32, 32, false),
    (4, 4, 16, 16, true),
    (8, 16, 32, 32, true),
    (8, 16, 128, 128, true),
    (8, 32, 128, 256, true),
    (32, 128, 258, 1024, true),
    (32, 258, 258, 4096, true),
];

/// The fixed tables of Deflate's codes.
struct Tables {
    length_code: [u8; 256],
    dist_code: [u8; 512],
    base_length: [u16; LENGTH_CODES],
    base_dist: [u16; D_CODES],
    static_ltree: [(u16, u8); L_CODES + 2],
    static_dtree: [(u16, u8); D_CODES],
}

fn reverse(code: u32, len: u32) -> u16 {
    (code.reverse_bits() >> (32 - len)) as u16
}

static TABLES: std::sync::LazyLock<Tables> = std::sync::LazyLock::new(|| {
    let mut t = Tables { length_code: [0; 256], dist_code: [0; 512], base_length: [0; LENGTH_CODES], base_dist: [0; D_CODES], static_ltree: [(0, 0); L_CODES + 2], static_dtree: [(0, 0); D_CODES] };
    let mut length = 0usize;
    for code in 0..LENGTH_CODES - 1 {
        t.base_length[code] = length as u16;
        for _ in 0..1 << EXTRA_LBITS[code] {
            t.length_code[length] = code as u8;
            length += 1;
        }
    }
    // (length 258 has a code of its own: put it in the place of 255)
    t.length_code[length - 1] = (LENGTH_CODES - 1) as u8;
    let mut dist = 0usize;
    for code in 0..16 {
        t.base_dist[code] = dist as u16;
        for _ in 0..1 << EXTRA_DBITS[code] {
            t.dist_code[dist] = code as u8;
            dist += 1;
        }
    }
    dist >>= 7;
    for code in 16..D_CODES {
        t.base_dist[code] = (dist << 7) as u16;
        for _ in 0..1 << (EXTRA_DBITS[code] - 7) {
            t.dist_code[256 + dist] = code as u8;
            dist += 1;
        }
    }
    let mut lens = [0u8; L_CODES + 2];
    let mut count = [0u16; MAX_BITS + 1];
    for (n, l) in lens.iter_mut().enumerate() {
        *l = match n {
            0..=143 => 8,
            144..=255 => 9,
            256..=279 => 7,
            _ => 8,
        };
        count[*l as usize] += 1;
    }
    let codes = gen_codes(&lens, L_CODES + 1, &count);
    for n in 0..L_CODES + 2 {
        t.static_ltree[n] = (codes[n], lens[n]);
    }
    for n in 0..D_CODES {
        t.static_dtree[n] = (reverse(n as u32, 5), 5);
    }
    t
});

/// The codes of a tree from its lengths (zlib's `gen_codes`), for codes 0 to `max_code`.
fn gen_codes(lens: &[u8], max_code: usize, bl_count: &[u16; MAX_BITS + 1]) -> Vec<u16> {
    let mut next = [0u32; MAX_BITS + 1];
    let mut code = 0u32;
    for bits in 1..=MAX_BITS {
        code = (code + bl_count[bits - 1] as u32) << 1;
        next[bits] = code;
    }
    let mut codes = vec![0u16; lens.len()];
    for n in 0..=max_code.min(lens.len() - 1) {
        let len = lens[n] as usize;
        if len != 0 {
            codes[n] = reverse(next[len], len as u32);
            next[len] += 1;
        }
    }
    codes
}

/// A dynamic tree as zlib keeps it: frequencies, lengths, codes, parents.
struct Tree {
    freq: Vec<u32>,
    len: Vec<u16>,
    code: Vec<u16>,
    dad: Vec<u16>,
    max_code: usize,
}

impl Tree {
    fn new(size: usize) -> Tree {
        Tree { freq: vec![0; size], len: vec![0; size], code: vec![0; size], dad: vec![0; size], max_code: 0 }
    }
}

/// What kind of tree, for `build_tree`: its static tree's lengths (if any), the extra
/// bits of its codes from `base`, how many codes, the longest a code may be.
struct Desc {
    stree: Option<Vec<u8>>,
    extra: &'static [u8],
    base: usize,
    elems: usize,
    max_length: usize,
}

struct Encoder<'a> {
    // ---- settings
    w_size: usize,
    w_mask: usize,
    window_size: usize,
    hash_mask: usize,
    hash_shift: u32,
    good_match: usize,
    max_lazy: usize,
    nice_match: usize,
    max_chain: usize,
    level: u8,
    strategy: u8,
    // ---- the window and the hash chains
    window: Vec<u8>,
    prev: Vec<u16>,
    head: Vec<u16>,
    ins_h: usize,
    input: &'a [u8],
    next_in: usize,
    strstart: usize,
    block_start: isize,
    lookahead: usize,
    insert: usize,
    match_start: usize,
    match_length: usize,
    prev_length: usize,
    prev_match: usize,
    match_available: bool,
    high_water: usize,
    // ---- the current block
    syms: Vec<(u16, u8)>,
    sym_end: usize,
    ltree: Tree,
    dtree: Tree,
    bltree: Tree,
    opt_len: u64,
    static_len: u64,
    heap: Vec<usize>,
    heap_len: usize,
    heap_max: usize,
    depth: Vec<u8>,
    bl_count: [u16; MAX_BITS + 1],
    // ---- output
    out: Vec<u8>,
    bi_buf: u64,
    bi_valid: u32,
    /// the stream to compare with: writing stops at the first difference
    want: Option<&'a [u8]>,
    checked: usize,
    differs: bool,
    /// the first symbols of the stream wanted, and how many have been tallied
    expect: &'a [(u16, u8)],
    tallied: usize,
    // ---- parts (see `marked`)
    /// places to start again found so far, about `every` bytes of input apart, the
    /// next one at `next_mark` or after
    marks: Vec<Mark>,
    every: usize,
    next_mark: usize,
    /// where a part stops: after the block that ends there
    until: Option<usize>,
    /// only the symbols are compared (see `starts`): stop, `matched`, once they all are
    probe: bool,
    matched: bool,
}

/// The window and hash tables, kept from one run to the next on a thread: many runs
/// stop after a few symbols, and would spend most of their time getting them. (zlib
/// clears only the hash heads too; what is left in the window and chains from before
/// is never read.)
#[derive(Default)]
struct Kept {
    window: Vec<u8>,
    prev: Vec<u16>,
    head: Vec<u16>,
}

thread_local! {
    static KEPT: std::cell::RefCell<Kept> = std::cell::RefCell::default();
}

impl<'a> Encoder<'a> {
    fn new(s: Settings, input: &'a [u8], want: Option<&'a [u8]>, expect: &'a [(u16, u8)]) -> Self {
        let w_size = 1usize << s.wbits;
        let hash_bits = s.mem as u32 + 7;
        let hash_size = 1usize << hash_bits;
        let lit_bufsize = 1usize << (s.mem + 6);
        let (good, lazy, nice, chain, _) = CONFIG[s.level as usize];
        let Kept { mut window, mut prev, mut head } = KEPT.with(|k| std::mem::take(&mut *k.borrow_mut()));
        window.resize(2 * w_size, 0);
        prev.resize(w_size, 0);
        head.clear();
        head.resize(hash_size, 0);
        Encoder {
            w_size,
            w_mask: w_size - 1,
            window_size: 2 * w_size,
            hash_mask: hash_size - 1,
            hash_shift: hash_bits.div_ceil(MIN_MATCH as u32),
            good_match: good,
            max_lazy: lazy,
            nice_match: nice,
            max_chain: chain,
            level: s.level,
            strategy: s.strategy,
            window,
            prev,
            head,
            ins_h: 0,
            input,
            next_in: 0,
            strstart: 0,
            block_start: 0,
            lookahead: 0,
            insert: 0,
            match_start: 0,
            match_length: MIN_MATCH - 1,
            prev_length: MIN_MATCH - 1,
            prev_match: 0,
            match_available: false,
            high_water: 0,
            syms: Vec::with_capacity(lit_bufsize),
            sym_end: lit_bufsize - 1,
            ltree: Tree::new(HEAP_SIZE),
            dtree: Tree::new(2 * D_CODES + 1),
            bltree: Tree::new(2 * BL_CODES + 1),
            opt_len: 0,
            static_len: 0,
            heap: vec![0; HEAP_SIZE],
            heap_len: 0,
            heap_max: 0,
            depth: vec![0; HEAP_SIZE],
            bl_count: [0; MAX_BITS + 1],
            out: Vec::with_capacity(want.map_or(input.len() / 2, |w| w.len() + 16)),
            bi_buf: 0,
            bi_valid: 0,
            want,
            checked: 0,
            differs: false,
            expect,
            tallied: 0,
            marks: Vec::new(),
            every: 0,
            next_mark: usize::MAX,
            until: None,
            probe: false,
            matched: false,
        }
    }

    /// Give the window and tables back, for the next run on this thread.
    fn keep(&mut self) {
        let (window, prev, head) = (std::mem::take(&mut self.window), std::mem::take(&mut self.prev), std::mem::take(&mut self.head));
        KEPT.with(|k| *k.borrow_mut() = Kept { window, prev, head });
    }

    /// Start at input `at`, output bit `bit`: right after a block that ends with a
    /// match (see `marked`), as zlib was there. The window is where zlib's would be
    /// (or a slide early, which comes to the same: zlib slides before it reads on),
    /// and holds every position before `at` that it holds, all in the hash chains.
    fn restart(&mut self, at: usize, bit: u64) {
        let w = self.w_size;
        let mut k = 0;
        while at - k * w > self.window_size - MIN_LOOKAHEAD {
            k += 1;
        }
        let (base, rel) = (k * w, at - k * w);
        let n = (self.input.len() - base).min(self.window_size);
        self.window[..n].copy_from_slice(&self.input[base..base + n]);
        self.next_in = base + n;
        self.strstart = rel;
        self.lookahead = self.next_in - at;
        self.block_start = rel as isize;
        self.high_water = self.window_size;
        self.ins_h = self.window[0] as usize;
        self.ins_h = self.update_hash(self.ins_h, self.window[1]);
        for p in 0..rel {
            self.insert_string(p);
        }
        self.match_length = MIN_MATCH - 1;
        self.prev_length = MIN_MATCH - 1;
        self.match_available = false;
        self.insert = 0;
        self.bi_buf = 0;
        self.bi_valid = (bit % 8) as u32;
    }

    /// After a block that ends with a match: note a place to start again, or stop
    /// there (true) if this part ends there. (At the first block that ends there or
    /// later: a part that started at a wrong place, from a damaged list, then stops
    /// soon all the same, and what it gives is refused: the wrong length, or the files'
    /// checksums.)
    fn after_match_block(&mut self) -> bool {
        let at = self.next_in - self.lookahead;
        if at >= self.next_mark && at + self.window_size + MIN_LOOKAHEAD < self.input.len() && self.insert == 0 {
            self.marks.push(Mark { at: at as u64, bit: self.out.len() as u64 * 8 + self.bi_valid as u64 });
            self.next_mark = at + self.every;
        }
        self.until.is_some_and(|u| at >= u)
    }

    fn max_dist(&self) -> usize {
        self.w_size - MIN_LOOKAHEAD
    }

    #[inline(always)]
    fn update_hash(&self, h: usize, c: u8) -> usize {
        ((h << self.hash_shift) ^ c as usize) & self.hash_mask
    }

    /// Put the string at `pos` in the hash table: the head of its chain before.
    #[inline(always)]
    fn insert_string(&mut self, pos: usize) -> usize {
        self.ins_h = self.update_hash(self.ins_h, self.window[pos + MIN_MATCH - 1]);
        let h = self.head[self.ins_h];
        self.prev[pos & self.w_mask] = h;
        self.head[self.ins_h] = pos as u16;
        h as usize
    }

    fn slide_hash(&mut self) {
        let w = self.w_size as u16;
        for m in self.head.iter_mut().chain(self.prev.iter_mut()) {
            *m = m.saturating_sub(w);
        }
    }

    fn fill_window(&mut self) {
        loop {
            let mut more = self.window_size - self.lookahead - self.strstart;
            if self.strstart >= self.w_size + self.max_dist() {
                let w = self.w_size;
                self.window.copy_within(w..w + w - more, 0);
                self.match_start = self.match_start.wrapping_sub(w);
                self.strstart -= w;
                self.block_start -= w as isize;
                if self.insert > self.strstart {
                    self.insert = self.strstart;
                }
                self.slide_hash();
                more += w;
            }
            if self.next_in == self.input.len() {
                break;
            }
            let n = more.min(self.input.len() - self.next_in);
            let at = self.strstart + self.lookahead;
            self.window[at..at + n].copy_from_slice(&self.input[self.next_in..self.next_in + n]);
            self.next_in += n;
            self.lookahead += n;
            if self.lookahead + self.insert >= MIN_MATCH {
                let mut str = self.strstart - self.insert;
                self.ins_h = self.window[str] as usize;
                self.ins_h = self.update_hash(self.ins_h, self.window[str + 1]);
                while self.insert > 0 {
                    self.ins_h = self.update_hash(self.ins_h, self.window[str + MIN_MATCH - 1]);
                    self.prev[str & self.w_mask] = self.head[self.ins_h];
                    self.head[self.ins_h] = str as u16;
                    str += 1;
                    self.insert -= 1;
                    if self.lookahead + self.insert < MIN_MATCH {
                        break;
                    }
                }
            }
            if self.lookahead >= MIN_LOOKAHEAD || self.next_in == self.input.len() {
                break;
            }
        }
        // (zero what follows the data, for the match search's look past its end)
        if self.high_water < self.window_size {
            let curr = self.strstart + self.lookahead;
            if self.high_water < curr {
                let init = (self.window_size - curr).min(WIN_INIT);
                self.window[curr..curr + init].fill(0);
                self.high_water = curr + init;
            } else if self.high_water < curr + WIN_INIT {
                let init = (curr + WIN_INIT - self.high_water).min(self.window_size - self.high_water);
                self.window[self.high_water..self.high_water + init].fill(0);
                self.high_water += init;
            }
        }
    }

    fn longest_match(&mut self, mut cur: usize) -> usize {
        let mut chain = self.max_chain;
        let scan = self.strstart;
        let mut best_len = self.prev_length;
        let mut nice = self.nice_match;
        let limit = if self.strstart > self.max_dist() { self.strstart - self.max_dist() } else { 0 };
        if self.prev_length >= self.good_match {
            chain >>= 2;
        }
        if nice > self.lookahead {
            nice = self.lookahead;
        }
        let (w, prev, w_mask) = (&self.window[..], &self.prev[..], self.w_mask);
        let pair = |at: usize| u16::from_le_bytes([w[at], w[at + 1]]);
        let start = pair(scan);
        let mut end = pair(scan + best_len - 1);
        // (no match reaches past the window: strstart is MIN_LOOKAHEAD before its end)
        let ahead = &w[scan + 3..scan + MAX_MATCH];
        loop {
            let m = cur;
            if pair(m + best_len - 1) == end && pair(m) == start {
                // The third byte is not compared: the hash says it is the same. The
                // rest are, eight at a time; the match is as long as they are the same.
                let back = &w[m + 3..m + MAX_MATCH];
                let mut same = 0;
                while same + 8 <= ahead.len() {
                    let x = u64::from_le_bytes(ahead[same..same + 8].try_into().unwrap()) ^ u64::from_le_bytes(back[same..same + 8].try_into().unwrap());
                    if x != 0 {
                        same += (x.trailing_zeros() / 8) as usize;
                        break;
                    }
                    same += 8;
                }
                if same + 8 > ahead.len() {
                    while same < ahead.len() && ahead[same] == back[same] {
                        same += 1;
                    }
                }
                let len = 3 + same;
                if len > best_len {
                    self.match_start = cur;
                    best_len = len;
                    if len >= nice {
                        break;
                    }
                    end = pair(scan + best_len - 1);
                }
            }
            cur = prev[cur & w_mask] as usize;
            if cur <= limit {
                break;
            }
            chain -= 1;
            if chain == 0 {
                break;
            }
        }
        best_len.min(self.lookahead)
    }

    // ---- symbols and blocks

    /// Compare a symbol with the one the stream wanted has there; true (as for a full
    /// block: time to stop) if it differs.
    #[inline(always)]
    fn expected(&mut self, sym: (u16, u8)) -> bool {
        if self.tallied < self.expect.len() {
            self.differs |= self.expect[self.tallied] != sym;
            self.tallied += 1;
            if self.probe && self.tallied == self.expect.len() && !self.differs {
                self.matched = true;
                self.differs = true;
            }
        }
        self.differs
    }

    #[inline(always)]
    fn tally_lit(&mut self, c: u8) -> bool {
        self.syms.push((0, c));
        self.ltree.freq[c as usize] += 1;
        self.expected((0, c)) | (self.syms.len() == self.sym_end)
    }

    #[inline(always)]
    fn tally_dist(&mut self, dist: usize, len: usize) -> bool {
        let t = &*TABLES;
        self.syms.push((dist as u16, len as u8));
        let d = dist - 1;
        self.ltree.freq[t.length_code[len] as usize + LITERALS + 1] += 1;
        self.dtree.freq[d_code(t, d)] += 1;
        self.expected((dist as u16, len as u8)) | (self.syms.len() == self.sym_end)
    }

    fn flush_block(&mut self, last: bool) {
        if self.differs {
            return;
        }
        let stored = if self.block_start >= 0 { Some(self.block_start as usize) } else { None };
        let len = (self.strstart as isize - self.block_start) as usize;
        self.tr_flush_block(stored, len, last);
        self.block_start = self.strstart as isize;
        self.compare();
    }

    /// Compare what is written so far with the stream wanted.
    fn compare(&mut self) {
        if let Some(want) = self.want {
            let n = self.out.len();
            if n > want.len() || self.out[self.checked..] != want[self.checked..n] {
                self.differs = true;
            }
            self.checked = n;
        }
    }

    fn deflate_fast(&mut self) {
        loop {
            if self.lookahead < MIN_LOOKAHEAD {
                self.fill_window();
                if self.lookahead == 0 {
                    break;
                }
            }
            let mut hash_head = 0;
            if self.lookahead >= MIN_MATCH {
                hash_head = self.insert_string(self.strstart);
            }
            if hash_head != 0 && self.strstart - hash_head <= self.max_dist() {
                self.match_length = self.longest_match(hash_head);
            }
            let bflush;
            if self.match_length >= MIN_MATCH {
                bflush = self.tally_dist(self.strstart - self.match_start, self.match_length - MIN_MATCH);
                self.lookahead -= self.match_length;
                if self.match_length <= self.max_lazy && self.lookahead >= MIN_MATCH {
                    self.match_length -= 1;
                    loop {
                        self.strstart += 1;
                        self.insert_string(self.strstart);
                        self.match_length -= 1;
                        if self.match_length == 0 {
                            break;
                        }
                    }
                    self.strstart += 1;
                } else {
                    self.strstart += self.match_length;
                    self.match_length = 0;
                    self.ins_h = self.window[self.strstart] as usize;
                    self.ins_h = self.update_hash(self.ins_h, self.window[self.strstart + 1]);
                }
            } else {
                bflush = self.tally_lit(self.window[self.strstart]);
                self.lookahead -= 1;
                self.strstart += 1;
            }
            if bflush {
                self.flush_block(false);
                if self.differs {
                    return;
                }
            }
        }
        self.flush_block(true);
    }

    fn deflate_slow(&mut self) {
        loop {
            if self.lookahead < MIN_LOOKAHEAD {
                self.fill_window();
                if self.lookahead == 0 {
                    break;
                }
            }
            let mut hash_head = 0;
            if self.lookahead >= MIN_MATCH {
                hash_head = self.insert_string(self.strstart);
            }
            self.prev_length = self.match_length;
            self.prev_match = self.match_start;
            self.match_length = MIN_MATCH - 1;
            if hash_head != 0 && self.prev_length < self.max_lazy && self.strstart - hash_head <= self.max_dist() {
                self.match_length = self.longest_match(hash_head);
                if self.match_length <= 5 && (self.strategy == 1 || (self.match_length == MIN_MATCH && self.strstart - self.match_start > TOO_FAR)) {
                    self.match_length = MIN_MATCH - 1;
                }
            }
            if self.prev_length >= MIN_MATCH && self.match_length <= self.prev_length {
                let max_insert = self.strstart + self.lookahead - MIN_MATCH;
                let bflush = self.tally_dist(self.strstart - 1 - self.prev_match, self.prev_length - MIN_MATCH);
                self.lookahead -= self.prev_length - 1;
                self.prev_length -= 2;
                loop {
                    self.strstart += 1;
                    if self.strstart <= max_insert {
                        self.insert_string(self.strstart);
                    }
                    self.prev_length -= 1;
                    if self.prev_length == 0 {
                        break;
                    }
                }
                self.match_available = false;
                self.match_length = MIN_MATCH - 1;
                self.strstart += 1;
                if bflush {
                    self.flush_block(false);
                    if self.differs || self.after_match_block() {
                        return;
                    }
                }
            } else if self.match_available {
                let bflush = self.tally_lit(self.window[self.strstart - 1]);
                if bflush {
                    self.flush_block(false);
                    if self.differs {
                        return;
                    }
                }
                self.strstart += 1;
                self.lookahead -= 1;
            } else {
                self.match_available = true;
                self.strstart += 1;
                self.lookahead -= 1;
            }
        }
        if self.match_available {
            self.tally_lit(self.window[self.strstart - 1]);
            self.match_available = false;
        }
        self.flush_block(true);
    }

    fn deflate_rle(&mut self) {
        loop {
            if self.lookahead <= MAX_MATCH {
                self.fill_window();
                if self.lookahead == 0 {
                    break;
                }
            }
            self.match_length = 0;
            if self.lookahead >= MIN_MATCH && self.strstart > 0 {
                let w = &self.window;
                let s = self.strstart - 1;
                let prev = w[s];
                if prev == w[s + 1] && prev == w[s + 2] && prev == w[s + 3] {
                    let end = self.strstart + MAX_MATCH;
                    let mut p = s + 3;
                    while p < end && w[p + 1] == prev {
                        p += 1;
                    }
                    // (zlib compares in steps of eight and stops at the end of the
                    // longest match)
                    self.match_length = (MAX_MATCH - (end - (p + 1).min(end))).min(self.lookahead);
                }
            }
            let bflush;
            if self.match_length >= MIN_MATCH {
                bflush = self.tally_dist(1, self.match_length - MIN_MATCH);
                self.lookahead -= self.match_length;
                self.strstart += self.match_length;
                self.match_length = 0;
            } else {
                bflush = self.tally_lit(self.window[self.strstart]);
                self.lookahead -= 1;
                self.strstart += 1;
            }
            if bflush {
                self.flush_block(false);
                if self.differs {
                    return;
                }
            }
        }
        self.flush_block(true);
    }

    fn deflate_huff(&mut self) {
        loop {
            if self.lookahead == 0 {
                self.fill_window();
                if self.lookahead == 0 {
                    break;
                }
            }
            self.match_length = 0;
            let bflush = self.tally_lit(self.window[self.strstart]);
            self.lookahead -= 1;
            self.strstart += 1;
            if bflush {
                self.flush_block(false);
                if self.differs {
                    return;
                }
            }
        }
        self.flush_block(true);
    }

    // ---- bits

    #[inline(always)]
    fn send_bits(&mut self, value: u32, len: u32) {
        self.bi_buf |= (value as u64) << self.bi_valid;
        self.bi_valid += len;
        while self.bi_valid >= 8 {
            self.out.push(self.bi_buf as u8);
            self.bi_buf >>= 8;
            self.bi_valid -= 8;
        }
    }

    fn bi_windup(&mut self) {
        if self.bi_valid > 0 {
            self.out.push(self.bi_buf as u8);
        }
        self.bi_buf = 0;
        self.bi_valid = 0;
    }

    // ---- trees

    fn init_block(&mut self) {
        for t in [&mut self.ltree, &mut self.dtree, &mut self.bltree] {
            t.freq.iter_mut().for_each(|f| *f = 0);
        }
        self.ltree.freq[END_BLOCK] = 1;
        self.opt_len = 0;
        self.static_len = 0;
        self.syms.clear();
    }

    fn tr_flush_block(&mut self, stored: Option<usize>, stored_len: usize, last: bool) {
        let t = &*TABLES;
        let ldesc = Desc { stree: Some(t.static_ltree.iter().map(|c| c.1).collect()), extra: &EXTRA_LBITS, base: LITERALS + 1, elems: L_CODES, max_length: MAX_BITS };
        let ddesc = Desc { stree: Some(t.static_dtree.iter().map(|c| c.1).collect()), extra: &EXTRA_DBITS, base: 0, elems: D_CODES, max_length: MAX_BITS };
        let mut ltree = std::mem::replace(&mut self.ltree, Tree::new(0));
        let mut dtree = std::mem::replace(&mut self.dtree, Tree::new(0));
        self.build_tree(&mut ltree, &ldesc);
        self.build_tree(&mut dtree, &ddesc);
        let max_blindex = self.build_bl_tree(&mut ltree, &mut dtree);
        let mut opt_lenb = (self.opt_len + 3 + 7) >> 3;
        let static_lenb = (self.static_len + 3 + 7) >> 3;
        if static_lenb <= opt_lenb || self.strategy == 5 {
            opt_lenb = static_lenb;
        }
        if let Some(at) = stored.filter(|_| stored_len as u64 + 4 <= opt_lenb) {
            self.send_bits(last as u32, 3);
            self.bi_windup();
            self.out.extend_from_slice(&(stored_len as u16).to_le_bytes());
            self.out.extend_from_slice(&(!(stored_len as u16)).to_le_bytes());
            let (w, s) = (&self.window, &mut self.out);
            s.extend_from_slice(&w[at..at + stored_len]);
        } else if static_lenb == opt_lenb || self.strategy >= 4 {
            self.send_bits((1 << 1) + last as u32, 3);
            let (l, d) = (t.static_ltree, t.static_dtree);
            self.compress_block(&|n| l[n], &|n| d[n]);
        } else {
            self.send_bits((2 << 1) + last as u32, 3);
            self.send_all_trees(&ltree, &dtree, ltree.max_code + 1, dtree.max_code + 1, max_blindex + 1);
            let lc: Vec<(u16, u8)> = ltree.code.iter().zip(&ltree.len).map(|(&c, &l)| (c, l as u8)).collect();
            let dc: Vec<(u16, u8)> = dtree.code.iter().zip(&dtree.len).map(|(&c, &l)| (c, l as u8)).collect();
            self.compress_block(&|n| lc[n], &|n| dc[n]);
        }
        self.ltree = ltree;
        self.dtree = dtree;
        self.init_block();
        if last {
            self.bi_windup();
        }
    }

    fn compress_block(&mut self, ltree: &dyn Fn(usize) -> (u16, u8), dtree: &dyn Fn(usize) -> (u16, u8)) {
        let t = &*TABLES;
        let syms = std::mem::take(&mut self.syms);
        for &(dist, lc) in &syms {
            if dist == 0 {
                let (c, l) = ltree(lc as usize);
                self.send_bits(c as u32, l as u32);
            } else {
                let code = t.length_code[lc as usize] as usize;
                let (c, l) = ltree(code + LITERALS + 1);
                self.send_bits(c as u32, l as u32);
                let extra = EXTRA_LBITS[code] as u32;
                if extra != 0 {
                    self.send_bits(lc as u32 - t.base_length[code] as u32, extra);
                }
                let d = dist as usize - 1;
                let code = d_code(t, d);
                let (c, l) = dtree(code);
                self.send_bits(c as u32, l as u32);
                let extra = EXTRA_DBITS[code] as u32;
                if extra != 0 {
                    self.send_bits((d - t.base_dist[code] as usize) as u32, extra);
                }
            }
        }
        self.syms = syms;
        let (c, l) = ltree(END_BLOCK);
        self.send_bits(c as u32, l as u32);
    }

    fn smaller(tree: &Tree, depth: &[u8], n: usize, m: usize) -> bool {
        tree.freq[n] < tree.freq[m] || (tree.freq[n] == tree.freq[m] && depth[n] <= depth[m])
    }

    fn pqdownheap(&mut self, tree: &Tree, mut k: usize) {
        let v = self.heap[k];
        let mut j = k << 1;
        while j <= self.heap_len {
            if j < self.heap_len && Self::smaller(tree, &self.depth, self.heap[j + 1], self.heap[j]) {
                j += 1;
            }
            if Self::smaller(tree, &self.depth, v, self.heap[j]) {
                break;
            }
            self.heap[k] = self.heap[j];
            k = j;
            j <<= 1;
        }
        self.heap[k] = v;
    }

    fn build_tree(&mut self, tree: &mut Tree, desc: &Desc) {
        let elems = desc.elems;
        let mut max_code: isize = -1;
        self.heap_len = 0;
        self.heap_max = HEAP_SIZE;
        for n in 0..elems {
            if tree.freq[n] != 0 {
                self.heap_len += 1;
                self.heap[self.heap_len] = n;
                max_code = n as isize;
                self.depth[n] = 0;
            } else {
                tree.len[n] = 0;
            }
        }
        // (at least two codes of non-zero frequency)
        while self.heap_len < 2 {
            let node = if max_code < 2 {
                max_code += 1;
                max_code as usize
            } else {
                0
            };
            self.heap_len += 1;
            self.heap[self.heap_len] = node;
            tree.freq[node] = 1;
            self.depth[node] = 0;
            self.opt_len = self.opt_len.wrapping_sub(1);
            if let Some(s) = &desc.stree {
                self.static_len = self.static_len.wrapping_sub(s[node] as u64);
            }
        }
        tree.max_code = max_code as usize;
        for n in (1..=self.heap_len / 2).rev() {
            self.pqdownheap(tree, n);
        }
        let mut node = elems;
        loop {
            let n = self.heap[1];
            self.heap[1] = self.heap[self.heap_len];
            self.heap_len -= 1;
            self.pqdownheap(tree, 1);
            let m = self.heap[1];
            self.heap_max -= 1;
            self.heap[self.heap_max] = n;
            self.heap_max -= 1;
            self.heap[self.heap_max] = m;
            tree.freq[node] = tree.freq[n] + tree.freq[m];
            self.depth[node] = self.depth[n].max(self.depth[m]) + 1;
            tree.dad[n] = node as u16;
            tree.dad[m] = node as u16;
            self.heap[1] = node;
            node += 1;
            self.pqdownheap(tree, 1);
            if self.heap_len < 2 {
                break;
            }
        }
        self.heap_max -= 1;
        self.heap[self.heap_max] = self.heap[1];
        self.gen_bitlen(tree, desc);
        let lens: Vec<u8> = tree.len.iter().map(|&l| l as u8).collect();
        let codes = gen_codes(&lens, tree.max_code, &self.bl_count);
        tree.code[..=tree.max_code].copy_from_slice(&codes[..=tree.max_code]);
    }

    fn gen_bitlen(&mut self, tree: &mut Tree, desc: &Desc) {
        let max_code = tree.max_code;
        let max_length = desc.max_length;
        self.bl_count = [0; MAX_BITS + 1];
        // (lengths are taken from the root down: a node's parent has one before it)
        let mut blen = vec![0u16; tree.len.len()];
        blen[self.heap[self.heap_max]] = 0;
        let mut overflow = 0i32;
        let mut h = self.heap_max + 1;
        while h < HEAP_SIZE {
            let n = self.heap[h];
            let mut bits = blen[tree.dad[n] as usize] as usize + 1;
            if bits > max_length {
                bits = max_length;
                overflow += 1;
            }
            blen[n] = bits as u16;
            h += 1;
            if n > max_code {
                continue;
            }
            tree.len[n] = bits as u16;
            self.bl_count[bits] += 1;
            let xbits = if n >= desc.base { desc.extra[n - desc.base] as u64 } else { 0 };
            let f = tree.freq[n] as u64;
            self.opt_len = self.opt_len.wrapping_add(f * (bits as u64 + xbits));
            if let Some(s) = &desc.stree {
                self.static_len = self.static_len.wrapping_add(f * (s[n] as u64 + xbits));
            }
        }
        if overflow == 0 {
            return;
        }
        loop {
            let mut bits = max_length - 1;
            while self.bl_count[bits] == 0 {
                bits -= 1;
            }
            self.bl_count[bits] -= 1;
            self.bl_count[bits + 1] += 2;
            self.bl_count[max_length] -= 1;
            overflow -= 2;
            if overflow <= 0 {
                break;
            }
        }
        let mut h = HEAP_SIZE;
        for bits in (1..=max_length).rev() {
            let mut n = self.bl_count[bits];
            while n != 0 {
                h -= 1;
                let m = self.heap[h];
                if m > max_code {
                    continue;
                }
                if tree.len[m] as usize != bits {
                    self.opt_len = self.opt_len.wrapping_add((bits as u64).wrapping_sub(tree.len[m] as u64).wrapping_mul(tree.freq[m] as u64));
                    tree.len[m] = bits as u16;
                }
                n -= 1;
            }
        }
    }

    /// Count the code lengths of a tree, as runs, in the tree of code lengths.
    fn scan_tree(bl: &mut Tree, tree: &mut Tree) {
        let max_code = tree.max_code;
        let mut prevlen: i32 = -1;
        let mut nextlen = tree.len[0] as i32;
        let mut count = 0;
        let (mut max_count, mut min_count) = (7, 4);
        if nextlen == 0 {
            (max_count, min_count) = (138, 3);
        }
        tree.len[max_code + 1] = 0xFFFF;
        for n in 0..=max_code {
            let curlen = nextlen;
            nextlen = tree.len[n + 1] as i32;
            count += 1;
            if count < max_count && curlen == nextlen {
                continue;
            } else if count < min_count {
                bl.freq[curlen as usize] += count as u32;
            } else if curlen != 0 {
                if curlen != prevlen {
                    bl.freq[curlen as usize] += 1;
                }
                bl.freq[REP_3_6] += 1;
            } else if count <= 10 {
                bl.freq[REPZ_3_10] += 1;
            } else {
                bl.freq[REPZ_11_138] += 1;
            }
            count = 0;
            prevlen = curlen;
            if nextlen == 0 {
                (max_count, min_count) = (138, 3);
            } else if curlen == nextlen {
                (max_count, min_count) = (6, 3);
            } else {
                (max_count, min_count) = (7, 4);
            }
        }
    }

    fn build_bl_tree(&mut self, ltree: &mut Tree, dtree: &mut Tree) -> usize {
        let mut bl = std::mem::replace(&mut self.bltree, Tree::new(0));
        Self::scan_tree(&mut bl, ltree);
        Self::scan_tree(&mut bl, dtree);
        let desc = Desc { stree: None, extra: &EXTRA_BLBITS, base: 0, elems: BL_CODES, max_length: MAX_BL_BITS };
        self.build_tree(&mut bl, &desc);
        let mut max_blindex = BL_CODES - 1;
        while max_blindex >= 3 {
            if bl.len[BL_ORDER[max_blindex]] != 0 {
                break;
            }
            max_blindex -= 1;
        }
        self.opt_len = self.opt_len.wrapping_add(3 * (max_blindex as u64 + 1) + 5 + 5 + 4);
        self.bltree = bl;
        max_blindex
    }

    fn send_tree(&mut self, tree: &Tree, max_code: usize) {
        let bl = std::mem::replace(&mut self.bltree, Tree::new(0));
        let send = |s: &mut Self, c: usize| s.send_bits(bl.code[c] as u32, bl.len[c] as u32);
        let mut prevlen: i32 = -1;
        let mut nextlen = tree.len[0] as i32;
        let mut count = 0;
        let (mut max_count, mut min_count) = (7, 4);
        if nextlen == 0 {
            (max_count, min_count) = (138, 3);
        }
        for n in 0..=max_code {
            let curlen = nextlen;
            nextlen = tree.len[n + 1] as i32;
            count += 1;
            if count < max_count && curlen == nextlen {
                continue;
            } else if count < min_count {
                for _ in 0..count {
                    send(self, curlen as usize);
                }
            } else if curlen != 0 {
                if curlen != prevlen {
                    send(self, curlen as usize);
                    count -= 1;
                }
                send(self, REP_3_6);
                self.send_bits(count - 3, 2);
            } else if count <= 10 {
                send(self, REPZ_3_10);
                self.send_bits(count - 3, 3);
            } else {
                send(self, REPZ_11_138);
                self.send_bits(count - 11, 7);
            }
            count = 0;
            prevlen = curlen;
            if nextlen == 0 {
                (max_count, min_count) = (138, 3);
            } else if curlen == nextlen {
                (max_count, min_count) = (6, 3);
            } else {
                (max_count, min_count) = (7, 4);
            }
        }
        self.bltree = bl;
    }

    fn send_all_trees(&mut self, ltree: &Tree, dtree: &Tree, lcodes: usize, dcodes: usize, blcodes: usize) {
        self.send_bits(lcodes as u32 - 257, 5);
        self.send_bits(dcodes as u32 - 1, 5);
        self.send_bits(blcodes as u32 - 4, 4);
        for &o in &BL_ORDER[..blcodes] {
            let l = self.bltree.len[o] as u32;
            self.send_bits(l, 3);
        }
        self.send_tree(ltree, lcodes - 1);
        self.send_tree(dtree, dcodes - 1);
    }
}

#[inline(always)]
fn d_code(t: &Tables, dist: usize) -> usize {
    if dist < 256 { t.dist_code[dist] as usize } else { t.dist_code[256 + (dist >> 7)] as usize }
}

/// Deflate `input` as zlib does with `s` (the raw stream, without a zlib header).
pub fn deflate(input: &[u8], s: Settings) -> Vec<u8> {
    run(input, s, None, &[], 0).unwrap().0
}

/// Whether zlib with `s` writes `want` from `input`: stops at the first block that
/// differs, or the first symbol that differs from `symbols` (the stream's first ones,
/// see [`super::tokens`]; as many as are known).
pub fn writes(input: &[u8], s: Settings, want: &[u8], symbols: &[(u16, u8)]) -> bool {
    marked(input, s, want, symbols, 0).is_some()
}

/// A place in a stream where zlib can start again without what came before (see
/// [`Mark`]s in [`marked`]): where the input is, and the output (in bits).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mark {
    pub at: u64,
    pub bit: u64,
}

/// As [`writes`], and if it does, places about `every` bytes of input apart (0: none)
/// where writing can start again: see [`deflate_parts`].
///
/// zlib's lazy matching (levels 4-9, the default and filtered strategies) puts every
/// position in its hash chains, so what they hold at a place follows from the input
/// alone; and right after a block that ends with a match, nothing else carries over
/// but the window, whose place is a multiple of its half size. There a part can
/// start: from the input, and the bit the block ends at.
pub fn marked(input: &[u8], s: Settings, want: &[u8], symbols: &[(u16, u8)], every: usize) -> Option<Vec<Mark>> {
    let every = if restartable(s) { every } else { 0 };
    let (out, marks) = run(input, s, Some(want), symbols, every)?;
    (out.len() == want.len()).then_some(marks)
}

/// Whether zlib with `s` starts with `symbols` from `input` (which may be only the
/// start of what the stream holds: `symbols` should then stop well before its end).
pub fn starts(input: &[u8], s: Settings, symbols: &[(u16, u8)]) -> bool {
    assert!(s.valid());
    if symbols.is_empty() {
        return false;
    }
    let mut e = Encoder::new(s, input, None, symbols);
    e.probe = true;
    e.init_block();
    match (s.strategy, CONFIG[s.level as usize].4) {
        (2, _) => e.deflate_huff(),
        (3, _) => e.deflate_rle(),
        (_, false) => e.deflate_fast(),
        (_, true) => e.deflate_slow(),
    }
    e.keep();
    e.matched
}

/// Whether streams written with `s` can be written in parts (see [`marked`]).
pub fn restartable(s: Settings) -> bool {
    s.strategy <= 1 && CONFIG[s.level as usize].4
}

/// Deflate `input` with `s` as [`deflate`] does, in parts side by side, starting at
/// the `marks` that [`marked`] found (in order). The same stream, if they are right:
/// check it.
pub fn deflate_parts(input: &[u8], s: Settings, marks: &[Mark]) -> Vec<u8> {
    use rayon::prelude::*;
    if marks.is_empty() || !restartable(s) {
        return deflate(input, s);
    }
    let starts: Vec<Option<Mark>> = std::iter::once(None).chain(marks.iter().copied().map(Some)).collect();
    let parts: Vec<Vec<u8>> = (0..starts.len())
        .into_par_iter()
        .map(|k| part(input, s, starts[k], marks.get(k).map(|m| m.at as usize)))
        .collect();
    let mut out = Vec::with_capacity(parts.iter().map(|p| p.len()).sum());
    for (k, p) in parts.into_iter().enumerate() {
        // a part starts inside the byte the one before it ends in
        match (k, out.last_mut()) {
            (0, _) | (_, None) => out.extend_from_slice(&p),
            (_, Some(last)) if starts[k].is_some_and(|m| m.bit % 8 != 0) && !p.is_empty() => {
                *last |= p[0];
                out.extend_from_slice(&p[1..]);
            }
            _ => out.extend_from_slice(&p),
        }
    }
    out
}

/// One part of [`deflate_parts`]: from `from` (None: the start) to the block that
/// ends at input `until` (None: the end), its last byte as far as it is written.
fn part(input: &[u8], s: Settings, from: Option<Mark>, until: Option<usize>) -> Vec<u8> {
    let mut e = Encoder::new(s, input, None, &[]);
    e.init_block();
    if let Some(m) = from {
        e.restart(m.at as usize, m.bit);
    }
    e.until = until;
    e.deflate_slow();
    if e.until.is_some() && e.bi_valid > 0 {
        e.out.push(e.bi_buf as u8);
    }
    e.keep();
    e.out
}

fn run(input: &[u8], s: Settings, want: Option<&[u8]>, symbols: &[(u16, u8)], every: usize) -> Option<(Vec<u8>, Vec<Mark>)> {
    assert!(s.valid());
    let mut e = Encoder::new(s, input, want, symbols);
    e.init_block();
    if every > 0 {
        e.every = every;
        e.next_mark = every;
    }
    match (s.strategy, CONFIG[s.level as usize].4) {
        (2, _) => e.deflate_huff(),
        (3, _) => e.deflate_rle(),
        (_, false) => e.deflate_fast(),
        (_, true) => e.deflate_slow(),
    }
    let _ = e.level;
    e.keep();
    if e.differs { None } else { Some((e.out, e.marks)) }
}
