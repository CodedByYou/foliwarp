//! Compression for page rows. Pages are mostly blank paper and lines of the
//! same letters, so this looks for a repeated row first, then for a repeated
//! pixel, then for the same letter edge earlier on. Output is plain zlib.

/// How far back a match may point.
const WINDOW: usize = 1 << 15;
/// Bytes readable past the end of a row, so that comparing needs no care.
const SPARE: usize = 64;
/// Matches and single bytes that share one set of codes.
const BLOCK: usize = 1 << 14;
const ORDER: u32 = 15;
const PRIME: u32 = 65521;

pub struct Deflate {
    /// Bytes to a row, and to a pixel.
    row: usize,
    pixel: usize,
    out: Vec<u8>,
    bits: u64,
    count: u32,
    /// A byte, or the length and distance of a match.
    tokens: Vec<u32>,
    lengths: [u32; 286],
    distances: [u32; 30],
    /// Bytes that occur in rows of blocks already written.
    used: [bool; 256],
    /// Recent rows end at `at`. Their first byte is number `gone` of all rows.
    recent: Vec<u8>,
    at: usize,
    gone: u32,
    /// Bytes of the repeated rows since the last full one.
    calm: usize,
    /// The last two places of every four bytes, by hash.
    places: Vec<[u32; 2]>,
    sum: (u32, u32),
}

impl Deflate {
    pub fn new(row: usize, pixel: usize) -> Self {
        Self {
            row, pixel, out: vec![0x78, 0x01], bits: 0, count: 0,
            tokens: Vec::with_capacity(BLOCK + 1024), lengths: [0; 286], distances: [0; 30], used: [false; 256],
            recent: vec![0; 4 * WINDOW + 2 * row + SPARE], at: 0, gone: 0, calm: 0,
            places: vec![[0; 2]; 1 << ORDER], sum: (1, 0),
        }
    }

    /// Bytes that rows hold so far, and perhaps a few more.
    pub fn used(&self) -> [bool; 256] {
        std::array::from_fn(|i| self.used[i] || self.lengths[i] > 0)
    }

    /// Room for the next row. `add` takes it from there.
    pub fn space(&mut self) -> &mut [u8] {
        if self.at + self.row + SPARE > self.recent.len() {
            let from = self.at - WINDOW.max(self.row).min(self.at);
            self.recent.copy_within(from..self.at, 0);
            self.at -= from;
            self.gone = self.gone.wrapping_add(from as u32);
        }
        &mut self.recent[self.at..self.at + self.row]
    }

    pub fn add(&mut self) {
        let sum = libdeflater::adler32(&self.recent[self.at..self.at + self.row]);
        self.check((sum & 0xffff) + PRIME - 1, (sum >> 16) + PRIME - self.row as u32 % PRIME);
        // From here back to the last row that was written in full.
        let row = self.row + self.calm;
        self.calm = 0;
        let end = self.at + self.row;
        let mut i = self.at;
        // Bytes in a row without a match. Photos have few: look less often.
        let mut lonely = 0;
        while i < end {
            // Repeating a pixel takes far fewer bits than pointing a row back.
            let run = if i >= self.pixel { self.same(i, self.pixel, end) } else { 0 };
            if run >= 64 {
                self.copy(run, self.pixel);
                i += run;
                continue;
            }
            let above = if row <= WINDOW.min(i) { self.same(i, row, end) } else { 0 };
            let (mut len, mut back) = if above > run + 2 { (above, row) } else { (run, self.pixel) };
            if len < 24 {
                let (long, far) = self.find(i, end);
                if long > len + 2 { (len, back) = (long, far) }
                if (4..24).contains(&len) && i + 1 < end {
                    // One byte on its own can make room for a longer match.
                    let (long, far) = self.find(i + 1, end);
                    if long > len + 1 {
                        self.byte(self.recent[i]);
                        i += 1;
                        (len, back) = (long, far);
                    }
                }
                if len < 4 {
                    let next = (i + 1 + lonely / 32).min(end);
                    lonely += 1;
                    for at in i..next { self.byte(self.recent[at]) }
                    i = next;
                    continue;
                }
            }
            lonely = 0;
            self.copy(len, back);
            for at in i + 1..(i + len).min(i + 8) { self.note(at); }
            i += len;
        }
        self.at = end;
        if self.tokens.len() >= BLOCK { self.block(false) }
    }

    /// Rows that equal the last one. PNG writes them as `mark` and zeros.
    pub fn repeat(&mut self, mark: u8, rows: usize) {
        // Codes made for nothing but zeros are the shortest.
        let alone = rows * self.row >= 1 << 20;
        if alone && !self.tokens.is_empty() { self.block(false) }
        for _ in 0..rows {
            self.check(mark.into(), (self.row as u64 * u64::from(mark) % u64::from(PRIME)) as u32);
            if self.calm >= WINDOW + self.row {
                // The window already looks as it would after one more.
                self.gone = self.gone.wrapping_add(self.row as u32);
                self.calm += self.row;
            } else {
                let to = self.space();
                to.fill(0);
                to[0] = mark;
                self.at += self.row;
                self.calm += self.row;
            }
            self.byte(mark);
            let zeros = self.row - 1;
            if zeros > 3 {
                self.byte(0);
                self.copy(zeros - 1, 1);
            } else {
                for _ in 0..zeros { self.byte(0) }
            }
            if self.tokens.len() >= BLOCK { self.block(false) }
        }
        if alone { self.block(false) }
    }

    pub fn finish(mut self) -> Vec<u8> {
        self.block(true);
        if self.count > 0 { self.out.push(self.bits as u8) }
        self.out.extend_from_slice(&(self.sum.1 << 16 | self.sum.0).to_be_bytes());
        self.out
    }

    /// Add a row to the checksum, given its own sums without the starting 1.
    fn check(&mut self, one: u32, two: u32) {
        let (a, b) = self.sum;
        let carried = (self.row as u64 * u64::from(a) % u64::from(PRIME)) as u32;
        self.sum = ((a + one) % PRIME, (b + carried + two) % PRIME);
    }

    fn byte(&mut self, value: u8) {
        self.lengths[usize::from(value)] += 1;
        self.tokens.push(value.into());
    }

    fn copy(&mut self, mut len: usize, back: usize) {
        self.distances[code_of(back as u32 - 1, 1)] += len.div_ceil(258) as u32;
        while len > 0 {
            // One or two bytes cannot be a match of their own.
            let part = if len <= 258 { len } else { 258.min(len - 3) };
            len -= part;
            self.lengths[257 + length_code(part)] += 1;
            self.tokens.push(1 << 31 | (part as u32) << 16 | (back as u32 - 1));
        }
    }

    /// Equal bytes from `at` on, compared with those `back` before.
    #[inline(always)]
    fn same(&self, at: usize, back: usize, end: usize) -> usize {
        let part = |i: usize| -> [u8; 8] { self.recent[i..i + 8].try_into().unwrap() };
        let mut n = 0;
        while at + n < end {
            let differ = u64::from_le_bytes(part(at + n)) ^ u64::from_le_bytes(part(at + n - back));
            if differ != 0 { return (n + differ.trailing_zeros() as usize / 8).min(end - at) }
            n += 8;
            // Blank paper goes on for long.
            while at + n < end && self.recent[at + n..at + n + 32] == self.recent[at + n - back..at + n - back + 32] { n += 32 }
        }
        end - at
    }

    /// Remember this place, and return the two before it with the same hash.
    #[inline(always)]
    fn note(&mut self, at: usize) -> [u32; 2] {
        let word = u32::from_le_bytes(self.recent[at..at + 4].try_into().unwrap());
        let slot = &mut self.places[(word.wrapping_mul(0x9e37_79b1) >> (32 - ORDER)) as usize];
        let old = *slot;
        *slot = [self.gone.wrapping_add(at as u32), old[0]];
        old
    }

    /// The longest match of at least four bytes: its length and distance.
    #[inline(always)]
    fn find(&mut self, at: usize, end: usize) -> (usize, usize) {
        let mut best = (0, 0);
        for place in self.note(at) {
            let back = self.gone.wrapping_add(at as u32).wrapping_sub(place) as usize;
            if back == 0 || back > WINDOW.min(at) { continue }
            let len = self.same(at, back, end);
            if len >= 4 && len > best.0 { best = (len, back) }
        }
        best
    }

    fn put(&mut self, value: u64, count: u32) {
        self.bits |= value << self.count;
        self.count += count;
        while self.count >= 8 {
            self.out.push(self.bits as u8);
            self.bits >>= 8;
            self.count -= 8;
        }
    }

    fn block(&mut self, last: bool) {
        for (used, n) in self.used.iter_mut().zip(self.lengths) { *used |= n > 0 }
        self.lengths[256] = 1;
        let mut wide = [0; 286];
        let mut far = [0; 30];
        code_lengths(&self.lengths, &mut wide, 15);
        code_lengths(&self.distances, &mut far, 15);
        let wides = wide.iter().rposition(|l| *l > 0).unwrap_or(0).max(256) + 1;
        let fars = far.iter().rposition(|l| *l > 0).unwrap_or(0) + 1;
        let parts = shorten(wide[..wides].iter().chain(&far[..fars]).copied().collect());
        let mut uses = [0; 19];
        for part in &parts { uses[part.0] += 1 }
        let mut small = [0; 19];
        code_lengths(&uses, &mut small, 7);
        const PLACES: [usize; 19] = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];
        let smalls = PLACES.iter().rposition(|i| small[*i] > 0).unwrap_or(0).max(3) + 1;
        self.put(u64::from(last) | 2 << 1, 3);
        self.put((wides - 257) as u64 | (fars as u64 - 1) << 5 | (smalls as u64 - 4) << 10, 14);
        for i in &PLACES[..smalls] { self.put(small[*i].into(), 3) }
        let short = codes(&small);
        for (code, extra, n) in parts {
            self.put(short[code], small[code].into());
            self.put(extra, n);
        }

        // Every match length and distance code with its extra bits in place.
        let (long, near) = (codes(&wide), codes(&far));
        let mut length = [(0u64, 0u32); 259];
        for (len, entry) in length.iter_mut().enumerate().skip(3) {
            let code = length_code(len);
            let bits = u32::from(wide[257 + code]);
            let (first, extra) = if len == 258 { (255, 0) } else { first_of(code as u32, 2) };
            *entry = (long[257 + code] | (len as u64 - 3 - u64::from(first)) << bits, bits + extra);
        }
        let tokens = std::mem::take(&mut self.tokens);
        let mut at = self.out.len();
        self.out.resize(at + tokens.len() * 8 + 8, 0);
        let (mut bits, mut count) = (self.bits, self.count);
        for token in &tokens {
            if token >> 31 == 0 {
                bits |= long[*token as usize] << count;
                count += u32::from(wide[*token as usize]);
            } else {
                let (value, n) = length[(token >> 16 & 0x7fff) as usize];
                bits |= value << count;
                count += n;
                let back = token & 0xffff;
                let code = code_of(back, 1);
                let (first, extra) = first_of(code as u32, 1);
                bits |= (near[code] | u64::from(back - first) << far[code]) << count;
                count += u32::from(far[code]) + extra;
            }
            // At most 7 bits wait and a match takes 48, so 8 bytes hold them.
            self.out[at..at + 8].copy_from_slice(&bits.to_le_bytes());
            at += (count / 8) as usize;
            bits >>= count & !7;
            count &= 7;
        }
        self.out.truncate(at);
        (self.bits, self.count) = (bits, count);
        self.put(long[256], wide[256].into());
        self.tokens = tokens;
        self.tokens.clear();
        self.lengths = [0; 286];
        self.distances = [0; 30];
    }
}

/// Codes stand for ever wider ranges: each doubling is split in `1 << fine`.
fn code_of(value: u32, fine: u32) -> usize {
    if value < 2 << fine { return value as usize }
    let extra = value.ilog2() - fine;
    ((extra << fine) + (value >> extra)) as usize
}

/// The first value of a code, and how many extra bits tell the rest.
fn first_of(code: u32, fine: u32) -> (u32, u32) {
    if code < 2 << fine { return (code, 0) }
    let extra = (code >> fine) - 1;
    (((1 << fine) + (code & ((1 << fine) - 1))) << extra, extra)
}

fn length_code(len: usize) -> usize {
    if len == 258 { 28 } else { code_of(len as u32 - 3, 2) }
}

/// Runs of equal code lengths: code, extra bits and their number.
fn shorten(lengths: Vec<u8>) -> Vec<(usize, u64, u32)> {
    let mut out = Vec::new();
    for run in lengths.chunk_by(|a, b| a == b) {
        let mut left = run.len();
        if run[0] > 0 {
            out.push((run[0].into(), 0, 0));
            left -= 1;
        }
        while left > 0 {
            let part = left.min(if run[0] > 0 { 6 } else { 138 });
            let extra = |least: usize| (part - least) as u64;
            out.push(match (run[0], part) {
                (length, ..3) => { left -= 1; out.push((length.into(), 0, 0)); continue }
                (0, ..11) => (17, extra(3), 3),
                (0, _) => (18, extra(11), 7),
                _ => (16, extra(3), 2),
            });
            left -= part;
        }
    }
    out
}

/// Lengths of the best codes that have at most `limit` bits.
fn code_lengths(uses: &[u32], out: &mut [u8], limit: usize) {
    let mut order: Vec<usize> = (0..uses.len()).filter(|i| uses[*i] > 0).collect();
    // Decoders want at least two codes.
    for i in 0..2 {
        if order.len() < 2 && !order.contains(&i) { order.push(i) }
    }
    order.sort_by_key(|i| uses[*i]);
    // Join the two rarest until one is left. Joined ones also come in rising order.
    let n = order.len();
    let mut weight: Vec<u64> = order.iter().map(|i| uses[*i].into()).collect();
    let mut parent = vec![0; 2 * n - 1];
    let (mut single, mut joined) = (0, n);
    for next in n..2 * n - 1 {
        let mut sum = 0;
        for _ in 0..2 {
            let from = if single < n && (joined == next || weight[single] <= weight[joined]) { &mut single } else { &mut joined };
            parent[*from] = next;
            sum += weight[*from];
            *from += 1;
        }
        weight.push(sum);
    }
    let mut depth = vec![0; 2 * n - 1];
    let mut counts = vec![0; limit + 1];
    for i in (0..2 * n - 2).rev() {
        depth[i] = depth[parent[i]] + 1;
        if i < n { counts[limit.min(depth[i])] += 1 }
    }
    // Codes cut short take too much room. Lengthen others until all fit.
    let mut room: usize = (1..=limit).map(|l| counts[l] << (limit - l)).sum();
    while room > 1 << limit {
        let Some(l) = (1..limit).rev().find(|l| counts[*l] > 0) else { break };
        counts[l] -= 1;
        counts[l + 1] += 2;
        counts[limit] -= 1;
        room -= 1;
    }
    let mut rarest = order.iter();
    for l in (1..=limit).rev() {
        for i in rarest.by_ref().take(counts[l]) { out[*i] = l as u8 }
    }
}

/// The codes for these lengths, first bit lowest.
fn codes(lengths: &[u8]) -> Vec<u64> {
    let mut counts = [0u16; 16];
    for l in lengths { counts[usize::from(*l)] += u16::from(*l > 0) }
    let mut next = [0u16; 16];
    for l in 1..16 { next[l] = (next[l - 1] + counts[l - 1]) << 1 }
    lengths.iter().map(|l| {
        if *l == 0 { return 0 }
        let code = &mut next[usize::from(*l)];
        *code += 1;
        u64::from((*code - 1).reverse_bits() >> (16 - l))
    }).collect()
}
