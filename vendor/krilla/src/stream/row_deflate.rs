// Zlib member for densely repeated page content. The sliding window is
// local to a single small page. A long hash skips common PDF delimiters
// while a short index catches short repeats without a chain search.
// One independent dynamic block per page. A failed eligibility check
// always leaves the original input available to the regular encoder.
const MAX_MATCHES: usize = 8192;
const MAX_PAGE: usize = u16::MAX as usize;
const WINDOW: usize = 32 * 1024;

// A match follows the literals between the previous match end and start.
// Lengths and distances use DEFLATE's zero-based representation here.
#[derive(Default, Clone, Copy)]
struct Token {
    start: u16,
    length_code: u8,
    distance_code: u8,
    length_minus_three: u8,
    distance_minus_one: u16,
}

#[derive(Clone, Copy, Default)]
struct Code {
    bits: u32,
    n: u32,
}
impl Code {
    #[inline]
    fn cat(self, b: Self) -> Self {
        Self {
            bits: self.bits | (b.bits << self.n),
            n: self.n + b.n,
        }
    }
}

struct Bits {
    out: Vec<u8>,
    acc: u64,
    n: u32,
}
impl Bits {
    #[inline]
    fn push(&mut self, v: u32, n: u32) {
        self.acc |= u64::from(v) << self.n;
        self.n += n;
        if self.n >= 32 {
            self.out.extend_from_slice(&(self.acc as u32).to_le_bytes());
            self.acc >>= 32;
            self.n -= 32;
        }
    }
    #[inline]
    fn put(&mut self, c: Code) {
        self.push(c.bits, c.n);
    }
}

// Canonical Huffman codes, in DEFLATE bit order. The sorted leaves
// and the parents built in increasing order form two priority queues.
// Reweight a skewed tree if its lengths exceed the representation limit.
// Rounding frequencies up after halving preserves all present symbols.
fn tree<const N: usize>(freq: &[u16; N], limit: u32) -> Option<[Code; N]> {
    if !freq.iter().any(|&v| v != 0) {
        return None;
    }
    let mut weights = *freq;
    // Halving u16 weights at most 16 times leaves a balanced tree.
    for _ in 0..=16 {
        if let Some(codes) = build_tree(&weights, limit) {
            return Some(codes);
        }
        weights = weights.map(|v| v.div_ceil(2));
    }
    None
}

fn build_tree<const N: usize>(freq: &[u16; N], limit: u32) -> Option<[Code; N]> {
    let mut codes = [Code::default(); N];
    // At most 286 leaves and 285 internal nodes. A u16 count fits:
    // at least one match replaces four or more bytes before the end code.
    let mut work = [0u32; 2 * 286];
    let mut n = 0;
    for (i, &v) in freq.iter().enumerate() {
        if v != 0 {
            work[n] = (u32::from(v) << 16) | i as u32;
            n += 1;
        }
    }
    debug_assert!(n > 0);
    if n == 1 {
        codes[(work[0] & 65535) as usize].n = 1;
        return Some(codes);
    }
    work[..n].sort_unstable();
    let (mut head, mut inner) = (0, n);
    for root in n..(2 * n - 1) {
        let mut sum = 0u32;
        for _ in 0..2 {
            let c = if head < n && (inner == root || work[head] <= work[inner]) {
                head += 1;
                head - 1
            } else {
                inner += 1;
                inner - 1
            };
            sum += work[c] & 0xffff0000;
            work[c] = ((root as u32) << 16) | (work[c] & 65535);
        }
        work[root] = sum;
    }
    work[2 * n - 2] = 0;
    let mut counts = [0u32; 16];
    for i in (0..2 * n - 2).rev() {
        let depth = work[(work[i] >> 16) as usize] + 1;
        if depth > limit {
            return None;
        }
        if i < n {
            codes[(work[i] & 65535) as usize].n = depth;
            counts[depth as usize] += 1;
        }
        work[i] = depth;
    }
    let mut a = 0;
    for v in &mut counts[1..] {
        let x = *v;
        *v = a;
        a = (a + x) * 2;
    }
    for c in &mut codes {
        if c.n > 0 {
            let x = &mut counts[c.n as usize];
            c.bits = x.reverse_bits() >> (32 - c.n);
            *x += 1;
        }
    }
    Some(codes)
}

// RFC 1951, section 3.2.7. Run-length encode the literal/length
// and distance trees together, including runs crossing their boundary.
fn header(w: &mut Bits, ll: &[Code; 286], dd: &[Code; 30]) -> Option<()> {
    const ORDER: [usize; 19] = [
        16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
    ];
    let nl = ll.iter().rposition(|v| v.n != 0)? + 1;
    let nd = dd.iter().rposition(|v| v.n != 0)? + 1;
    let mut rle = [(0usize, 0u32, 0u32); 316];
    let mut n = 0;
    let mut freq = [0u16; 19];
    let mut emit = |sym: usize, bits: u32, count: u32| {
        freq[sym] += 1;
        rle[n] = (sym, bits, count);
        n += 1;
    };
    let mut values = ll[..nl].iter().chain(&dd[..nd]).map(|x| x.n).peekable();
    while let Some(v) = values.next() {
        let mut run = 1;
        while values.peek() == Some(&v) {
            run += 1;
            values.next();
        }
        if v == 0 {
            while run >= 11 {
                let len = run.min(138);
                emit(18, len - 11, 7);
                run -= len;
            }
            if run >= 3 {
                emit(17, run - 3, 3);
                run = 0;
            }
        } else {
            emit(v as usize, 0, 0);
            run -= 1;
            while run >= 3 {
                let len = run.min(6);
                emit(16, len - 3, 2);
                run -= len;
            }
        }
        for _ in 0..run {
            emit(v as usize, 0, 0);
        }
    }
    if freq.iter().filter(|v| **v != 0).count() < 2 {
        return None;
    }
    let hc = tree(&freq, 7)?;
    let nc = (ORDER.iter().rposition(|&i| hc[i].n > 0)? + 1).max(4);
    w.push(5, 3); // BFINAL = 1, BTYPE = 10 (dynamic Huffman).
    w.push((nl - 257) as u32, 5);
    w.push((nd - 1) as u32, 5);
    w.push((nc - 4) as u32, 4);
    for &i in &ORDER[..nc] {
        w.push(hc[i].n, 3);
    }
    for &(i, b, k) in &rle[..n] {
        w.put(hc[i]);
        w.push(b, k);
    }
    Some(())
}

// Length codes have four slots per doubling, distances have two.
// The power of two determines how many low bits follow the code.
#[inline]
fn slot(v: usize, m: u32) -> usize {
    let e = usize::BITS.saturating_sub(v.leading_zeros() + m + 1);
    ((e as usize) << m) + (v >> e)
}

#[inline]
fn load(b: &[u8], i: usize) -> u64 {
    u64::from_le_bytes(b[i..][..8].try_into().unwrap())
}

#[inline]
fn hash(a: u64) -> usize {
    (a.wrapping_mul(0x9e3779b185ebca87) >> 50) as usize
}

#[inline]
fn tag(a: u64) -> usize {
    (a as u32).wrapping_mul(0x9e3779b1).wrapping_shr(20) as usize
}

#[inline]
fn match_len(b: &[u8], i: usize, j: usize) -> usize {
    let n = 258.min(b.len() - i);
    let mut l = 0;
    let (x, y) = (&b[i..i+n], &b[j..j+n]);
    while l + 16 <= n {
        let lo = load(x, l) ^ load(y, l);
        let hi = load(x, l+8) ^ load(y, l+8);
        if lo | hi != 0 {
            return l + if lo == 0 { 8 + (hi.trailing_zeros() >> 3) as usize }
                        else { (lo.trailing_zeros() >> 3) as usize };
        }
        l += 16;
    }
    if l + 8 <= n {
        let z = load(x, l) ^ load(y, l);
        if z != 0 { return l + (z.trailing_zeros() >> 3) as usize; }
        l += 8;
    }
    while l < n && b[i + l] == b[j + l] {
        l += 1;
    }
    l
}

/// Owned by one document's compression worker. The existing page and
/// match limits bound both vectors, including aborted compression attempts.
#[derive(Default)]
pub(crate) struct PageScratch {
    back: Vec<u16>,
    tokens: Vec<Token>,
    encoded: Vec<u8>,
}

#[cfg(test)]
fn compress(b: &[u8]) -> Option<Vec<u8>> {
    PageScratch::default().compress(b).map(<[u8]>::to_vec)
}

impl PageScratch {
    pub(super) fn compress(&mut self, b: &[u8]) -> Option<&[u8]> {
        compress_into(b, &mut self.back, &mut self.tokens, &mut self.encoded)?;
        Some(&self.encoded)
    }
}

fn compress_into(b: &[u8], back: &mut Vec<u16>, tokens: &mut Vec<Token>, encoded: &mut Vec<u8>) -> Option<()> {
    if !(16384..=MAX_PAGE).contains(&b.len()) {
        return None;
    }
    let mut heads = [0u16; 16384];
    let mut short_heads = [0u16; 4096];
    // Position zero is the end of a chain. Every link points strictly
    // backwards. Keep distances inside the 32 KiB DEFLATE window.
    // Both indices start empty. A link is reachable only after the
    // corresponding position has been indexed on this page.
    if back.len() < b.len() {
        back.resize(b.len(), 0);
    }
    let mut ll = [0u16; 286];
    ll[256] = 1;
    let mut dd = [0u16; 30];
    let mut i = 0;
    let mut unmatched = 0;
    tokens.clear();
    tokens.reserve(b.len() / 24);
    while i + 8 < b.len() {
        let mut best = 3;
        let mut off = 0;
        let mut start = i;
        // Look one byte ahead only after a short match. Probing beyond
        // long matches costs more than it saves on repeating graphics.
        for a in i..=i + 1 {
            let word = load(b, a);
            let key = hash(word);
            let mut j = heads[key] as usize;
            let short = tag(word);
            let prev = short_heads[short] as usize;
            if a == i {
                short_heads[short] = i as u16;
                back[i] = j as u16;
                heads[key] = i as u16;
            }
            let min = a.saturating_sub(WINDOW).max(1);
            if prev >= min && a + best < b.len() && b[prev + best] == b[a + best] {
                let n = match_len(b, a, prev);
                // The two indices often point to the same glyph sequence.
                // Its full length is known, so skip the duplicate probe.
                if j == prev {
                    j = back[j] as usize;
                }
                if n > best + (a - start) {
                    best = n;
                    off = a - prev;
                    start = a;
                }
            }
            // Use the same early exit for either index.
            if best >= 80 {
                break;
            }
            // All links in the chain compare against the same suffix until
            // a longer match wins. Keep the probe in a register across misses.
            // For short matches use the full eight bytes of the index key.
            if j >= min && a + best < b.len() {
                let mut suffix = best.saturating_sub(7);
                let mut probe = load(b, a + suffix);
                for _ in 0..11 {
                    if load(b, j + suffix) == probe {
                        let z = match_len(b, a, j);
                        if z > best + (a - start) {
                            best = z;
                            off = a - j;
                            start = a;
                            if best >= 80 || a + best >= b.len() {
                                break;
                            }
                            suffix = best.saturating_sub(7);
                            probe = load(b, a + suffix);
                        }
                    }
                    j = back[j] as usize;
                    if j < min {
                        break;
                    }
                }
            }
            if best >= 48 || best < 4 {
                break;
            }
        }
        if off == 0 {
            start = i + 1;
        }
        for &v in &b[i..start] {
            ll[v as usize] += 1;
        }
        if off == 0 {
            // Reject literal-heavy pages early. Searching hash chains on
            // high-entropy text costs more than the general compressor.
            unmatched += 1;
            if unmatched > 1024 + i / 4 {
                return None;
            }
            i += 1;
            continue;
        }
        let distance_code = slot(off - 1, 1);
        dd[distance_code] += 1;
        let length_code = if best == 258 { 28 } else { slot(best - 3, 2) };
        ll[257 + length_code] += 1;
        tokens.push(Token {
            start: start as u16,
            length_code: length_code as u8,
            distance_code: distance_code as u8,
            length_minus_three: (best - 3) as u8,
            distance_minus_one: (off - 1) as u16,
        });
        if tokens.len() >= MAX_MATCHES {
            return None;
        }
        // Short operands can recur at any byte alignment. Index them
        // densely. Long runs already have a representative in the window:
        // keep its chain intact instead of reinserting the same template.
        let end = start + best;
        if best <= 64 {
            let stride = if best <= 16 { 1 } else { 2 };
            let mut j = i + 1;
            let until = end.min(b.len() - 7);
            while j + stride < until {
                let first = load(b, j);
                let second = load(b, j + stride);
                let ka = hash(first);
                let kb = hash(second);
                short_heads[tag(first)] = j as u16;
                short_heads[tag(second)] = (j + stride) as u16;
                back[j] = heads[ka];
                heads[ka] = j as u16;
                back[j + stride] = heads[kb];
                heads[kb] = (j + stride) as u16;
                j += stride * 2;
            }
            if j < until {
                let word = load(b, j);
                let key = hash(word);
                short_heads[tag(word)] = j as u16;
                back[j] = heads[key];
                heads[key] = j as u16;
            }
        }
        i = end;
    }
    for &v in &b[i..] {
        ll[v as usize] += 1;
    }
    if tokens.is_empty() {
        return None;
    }
    let ll = tree(&ll, 15)?;
    let dd = tree(&dd, 15)?;
    // A worker owns at most one encoded page. The PDF stream borrows it
    // until the next job, including when a later page falls back.
    encoded.clear();
    encoded.reserve(b.len() / 7);
    let mut w = Bits {
        out: std::mem::take(encoded),
        acc: 0,
        n: 0,
    };
    w.out.extend_from_slice(&[0x78, 0x01]);
    header(&mut w, &ll, &dd)?;
    let mut from = 0;
    for t in tokens.iter() {
        for &v in &b[from..t.start as usize] {
            w.put(ll[v as usize]);
        }
        let l = t.length_code as usize;
        let d = t.distance_code as usize;
        let el = if l == 28 {
            0
        } else {
            (l as u32 >> 2).saturating_sub(1)
        };
        let ed = (d as u32 >> 1).saturating_sub(1);
        let x = (t.length_minus_three as u32) & ((1 << el) - 1);
        let y = (t.distance_minus_one as u32) & ((1 << ed) - 1);
        let length = ll[257 + l].cat(Code { bits: x, n: el });
        let distance = dd[d].cat(Code { bits: y, n: ed });
        // Emit a whole back-reference with one accumulator update when
        // it fits. Longer length/distance pairs keep both full codes.
        if length.n + distance.n <= 32 {
            w.put(length.cat(distance));
        } else {
            w.put(length);
            w.put(distance);
        }
        from = t.start as usize + t.length_minus_three as usize + 3;
    }
    for &v in &b[from..] {
        w.put(ll[v as usize]);
    }
    w.put(ll[256]);
    w.out
        .extend_from_slice(&w.acc.to_le_bytes()[..w.n.div_ceil(8) as usize]);
    w.out
        .extend_from_slice(&libdeflater::adler32(b).to_be_bytes());
    *encoded = w.out;
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(data: &[u8]) {
        let encoded = compress(data).expect("repeating page");
        let mut decoded = vec![0; data.len()];
        let count = libdeflater::Decompressor::new()
            .zlib_decompress(&encoded, &mut decoded)
            .expect("valid zlib member");
        assert_eq!(count, data.len());
        assert_eq!(decoded, data);
    }

    #[test]
    fn bounds_and_incompressible_fall_back() {
        for n in [0, 16383, 65536, 131072] {
            assert!(compress(&vec![0; n]).is_none());
        }
        let mut state = 1u32;
        let random: Vec<_> = (0..65535)
            .map(|_| {
                state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                (state >> 24) as u8
            })
            .collect();
        assert!(compress(&random).is_none());
    }

    #[test]
    fn shorter_page_reuses_only_the_previous_allocation() {
        let mut scratch = PageScratch::default();
        let long = b"BT 1 0 0 1 40 60 Tm (first page) Tj ET ".repeat(1500);
        let short = b"q 0 0 10 10 re f Q ".repeat(1000);
        let len = scratch.compress(&long).unwrap().len();
        let ptr = scratch.encoded.as_ptr();
        let expected = compress(&short).unwrap();
        assert!(expected.len() < len);
        assert!(scratch.compress(&[]).is_none());
        let bytes = scratch.compress(&short).unwrap();
        assert_eq!(bytes.as_ptr(), ptr);
        assert_eq!(bytes, expected);
    }

    #[test]
    fn workspace_reuse_matches_fresh_after_aborted_and_short_pages() {
        let mut scratch = PageScratch::default();
        let mut state = 29u32;
        let noise: Vec<_> = (0..65535)
            .map(|_| {
                state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                (state >> 24) as u8
            })
            .collect();
        for n in [16384, 65535, 32768, 32769, 16383, 65536, 32767] {
            let page: Vec<_> = noise[..n % 317 + 5].iter().copied().cycle().take(n).collect();
            assert_eq!(scratch.compress(&page), compress(&page).as_deref());
            assert!(scratch.compress(&noise).is_none());
            assert_eq!(scratch.compress(&page), compress(&page).as_deref());
        }
    }

    #[test]
    fn overlapping_matches_and_window_boundaries() {
        for n in [16384, 32767, 32768, 32769, 65534, 65535] {
            round_trip(&vec![0; n]);
            let mut page: Vec<_> = (0u8..=255).cycle().take(n).collect();
            for start in [1, 32769] {
                if start + 258 <= n {
                    page[start..start + 258].fill(7);
                }
            }
            round_trip(&page);
        }
    }

    #[test]
    fn skewed_frequencies_keep_all_symbols() {
        let weights = [
            1, 1, 2, 3, 5, 8, 13, 21, 34, 55, 89, 144, 233, 377, 610, 987, 0, 0, 0,
        ];
        let codes = tree(&weights, 7).unwrap();
        assert!(codes[..16].iter().all(|c| (1..=7).contains(&c.n)));
        assert!(codes[16..].iter().all(|c| c.n == 0));
        assert_eq!(codes[..16].iter().map(|c| 128 >> c.n).sum::<u32>(), 128);
    }

    #[test]
    fn varying_text_and_binary_operands() {
        for seed in 1..=48 {
            let mut page = Vec::new();
            for row in 0..1200u32 {
                page.extend_from_slice(b"BT 1 0 0 1 110 ");
                page.extend_from_slice((row % seed).to_string().as_bytes());
                page.extend_from_slice(b" Tm (");
                page.extend_from_slice(&(row * seed).to_be_bytes());
                page.extend_from_slice(b") Tj ET\n");
            }
            round_trip(&page);
        }
    }
}
