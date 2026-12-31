//! Preserve the PDF sampler's device extent without allocating the whole page.
//! An opaque tile supplies a clipped patch with a guard band. A horizontal
//! fade supplies one scanline. The expanded image never escapes the paint clip.
use super::*;

/// A sampled gradient and the rows visible through its clip.
/// A band is immutable and never contains a PDF document reference.
#[derive(Clone)]
pub struct GradientBand(Arc<Band>, u32, u32);

#[derive(Clone, Copy)]
enum Layout {
    Row,
    Column,
    Patch { x: u32, horizontal: bool },
}

struct Band {
    size: (u32, u32),
    first: u32,
    last: u32,
    rgb: Vec<u8>,
    layout: Layout,
    alpha: Vec<u8>,
    pixels: u128,
    single: std::sync::OnceLock<Image>,
}

impl GradientBand {
    /// Build a clipped horizontal ramp. Include all filter support in the band.
    pub fn new(row: Vec<u8>, height: u32, band: (u32, u32)) -> Option<Self> {
        let width = u32::try_from(row.len() / 4).ok()?;
        Self::ramp(row, (width, height), band, Layout::Row)
    }

    /// Store one sample per row, including the placement's guard rows.
    pub fn vertical(column: Vec<u8>, size: (u32, u32), band: (u32, u32)) -> Option<Self> {
        Self::ramp(column, size, band, Layout::Column)
    }

    fn ramp(row: Vec<u8>, size: (u32, u32), band: (u32, u32), layout: Layout) -> Option<Self> {
        let (width, height) = size;
        if width == 0
            || band.0 >= band.1
            || band.1 > height
            || row.len() % 4 != 0
            || width.checked_mul(height)? > 1048576
        {
            return None;
        }
        let count = match layout {
            Layout::Row => width,
            Layout::Column => band.1 - band.0,
            _ => return None,
        };
        if row.len() / 4 != count as usize {
            return None;
        }
        let mut rgb = Vec::with_capacity(count as usize * 3);
        let mut alpha = Vec::with_capacity(count as usize);
        for p in row.chunks_exact(4) {
            rgb.extend_from_slice(&p[..3]);
            alpha.push(p[3]);
        }

        let pixels = if matches!(layout, Layout::Row) {
            row.sip_hash()
        } else {
            ("column", row.sip_hash()).sip_hash()
        };
        Some(Self(
            Arc::new(Band {
                size,
                first: band.0,
                last: band.1,
                rgb,
                layout,
                alpha,
                pixels,
                single: Default::default(),
            }),
            band.0,
            band.1,
        ))
    }
    /// Dimensions of the underlying device grid.
    pub fn size(&self) -> (u32, u32) {
        self.0.size
    }
    /// Narrow an immutable worker-cache entry to this placement's guarded clip.
    pub fn clipped(mut self, (first, last): (u32, u32)) -> Option<Self> {
        if !matches!(self.0.layout, Layout::Row) {
            return ((first, last) == (self.1, self.2)).then_some(self);
        }
        if first < self.0.first || last > self.0.last || first >= last {
            return None;
        }
        (self.1, self.2) = (first, last);
        Some(self)
    }
    pub(crate) fn key(&self) -> u128 {
        ("gradient-band", self.0.size, self.1, self.2, self.0.pixels).sip_hash()
    }
}

// Bands are collected in paint order. A later draw can share a PDF XObject
// only when the full device grid agrees and its filter footprint is clear.
pub(crate) struct Sheet {
    pub(crate) id: Ref,
    bands: Vec<GradientBand>,
}

impl Sheet {
    pub(crate) fn new(id: Ref, band: GradientBand) -> Self {
        Self {
            id,
            bands: vec![band],
        }
    }
    pub(crate) fn append(&mut self, b: &GradientBand) -> bool {
        let last = self.bands.last().unwrap();
        if last.size() != b.size()
            || last.2 > b.1
            || std::mem::discriminant(&last.0.layout) != std::mem::discriminant(&b.0.layout)
            || (matches!(b.0.layout, Layout::Row) && b.0.rgb.len() > 32768)
        {
            return false;
        }
        self.bands.push(b.clone());
        true
    }
    fn encode_columns(&self) -> Image {
        let (width, height) = self.bands[0].size();
        let mut color = Runs::new();
        let mut mask = Runs::new();
        let mut last = 0;
        for slot in &self.bands {
            let b = &slot.0;
            let gap = ((b.first - last) * width) as usize;
            color.zeros(gap * 3);
            mask.zeros(gap);
            for (rgb, a) in b.rgb.chunks_exact(3).zip(&b.alpha) {
                color.rows(rgb, width);
                mask.rows(std::slice::from_ref(a), width);
            }
            last = b.last;
        }
        let tail = ((height - last) * width) as usize;
        color.zeros(tail * 3);
        mask.zeros(tail);
        Image::gradient((width, height), color.finish(), Some(mask.finish()))
    }

    fn encode_patches(&self) -> Image {
        let (width, height) = self.bands[0].size();
        // Horizontal tiles can have different colors at every pixel. Let
        // the general encoder find matches across rows in dense patches.
        let dense = self.bands.iter().any(|slot| {
            matches!(
                slot.0.layout,
                Layout::Patch {
                    horizontal: true,
                    ..
                }
            ) && slot.0.rgb.len() > 4096 * 3
        });
        let mut full = dense.then(|| vec![0; (width * height * 3) as usize]);
        let mut z = Runs::new();
        let mut end = 0;
        for slot in &self.bands {
            let b = &slot.0;
            let Layout::Patch { x, .. } = b.layout else {
                unreachable!()
            };
            let stride = b.rgb.len() / (b.last - b.first) as usize;
            let mut start = ((width * b.first + x) * 3) as usize;
            for row in b.rgb.chunks_exact(stride) {
                if let Some(buf) = &mut full {
                    buf[start..start + stride].copy_from_slice(row);
                } else {
                    z.zeros(start - end);
                    z.tile_row(row);
                }
                end = start + stride;
                start += width as usize * 3;
            }
        }
        let data = if let Some(buf) = full {
            deflate_encode(&buf)
        } else {
            z.zeros((width * height * 3) as usize - end);
            z.finish()
        };
        Image::gradient((width, height), data, None)
    }
    pub(crate) fn image(self) -> Image {
        let b = &self.bands[0].0;
        if !matches!(b.layout, Layout::Row) {
            let encode = || {
                if matches!(b.layout, Layout::Column) {
                    self.encode_columns()
                } else {
                    self.encode_patches()
                }
            };
            if self.bands.len() == 1 {
                return b.single.get_or_init(encode).clone();
            }
            return encode();
        }
        // Keep the single-image worker cache when every placement fits
        // in the same cached band and has the same pixel values.
        if self
            .bands
            .iter()
            .all(|slot| slot.0.pixels == b.pixels && slot.2 <= b.last)
        {
            return b
                .single
                .get_or_init(|| {
                    let span = (b.first, b.last);
                    let mask = b
                        .alpha
                        .iter()
                        .any(|&a| a != 255)
                        .then(|| repeat(&b.alpha, b.size.1, span));
                    Image::gradient(b.size, repeat(&b.rgb, b.size.1, span), mask)
                })
                .clone();
        }
        let (width, height) = b.size;
        if self.bands.iter().all(|slot| slot.0.pixels == b.pixels) {
            let span = (self.bands[0].1, self.bands.last().unwrap().2);
            let mask = b
                .alpha
                .iter()
                .any(|&a| a != 255)
                .then(|| repeat(&b.alpha, height, span));
            return Image::gradient(b.size, repeat(&b.rgb, height, span), mask);
        }
        let mut rgb = Runs::new();
        let mut top = 0;
        let same_alpha = self.bands.iter().all(|x| x.0.alpha == b.alpha);
        let mut alpha = (!same_alpha).then(Runs::new);
        for slot in &self.bands {
            let row = &slot.0;
            let gap = ((slot.1 - top) * width) as usize;
            let count = slot.2 - slot.1;
            rgb.zeros(gap * 3);
            rgb.rows(&row.rgb, count);
            if let Some(a) = &mut alpha {
                a.zeros(gap);
                a.rows(&row.alpha, count);
            }
            top = slot.2;
        }
        let tail = ((height - top) * width) as usize;
        rgb.zeros(tail * 3);
        let mask = if let Some(mut a) = alpha {
            a.zeros(tail);
            Some(a.finish())
        } else {
            b.alpha
                .iter()
                .any(|&v| v != 255)
                .then(|| repeat(&b.alpha, height, (0, height)))
        };
        Image::gradient(b.size, rgb.finish(), mask)
    }
}

impl GradientBand {
    /// Place an opaque RGBA patch in a clipped RGB device image.
    pub fn from_patch(
        size: (u32, u32),
        (x, y, w, h): (u32, u32, u32, u32),
        rgba: &[u8],
        horizontal: bool,
    ) -> Option<Self> {
        let (width, height) = size;
        if w == 0
            || h == 0
            || width.checked_mul(height)? > 1048576
            || x.checked_add(w)? > width
            || y.checked_add(h)? > height
            || rgba.len() != (w * h * 4) as usize
        {
            return None;
        }
        let mut rgb = vec![0; (w * h * 3) as usize];
        let mut alpha = 255;
        for (src, dst) in rgba.chunks_exact(4).zip(rgb.chunks_exact_mut(3)) {
            alpha &= src[3];
            dst.copy_from_slice(&src[..3]);
        }
        if alpha != 255 {
            return None;
        }
        let pixels = ("tile", x, rgb.sip_hash()).sip_hash();
        Some(Self(
            Arc::new(Band {
                size,
                first: y,
                last: y + h,
                rgb,
                layout: Layout::Patch { x, horizontal },
                alpha: Vec::new(),
                pixels,
                single: Default::default(),
            }),
            y,
            y + h,
        ))
    }
}

impl Image {
    fn gradient(size: (u32, u32), color_channel: Vec<u8>, alpha_channel: Option<Vec<u8>>) -> Self {
        let sip = (
            "gradient",
            size,
            color_channel.sip_hash(),
            alpha_channel.as_ref().map(|v| v.sip_hash()),
        )
            .sip_hash();
        let bits_per_component = BitsPerComponent::Eight;
        let metadata = ImageMetadata {
            has_alpha: alpha_channel.is_some(),
            size,
            bits_per_component,
            color_space: ImageColorspace::Rgb,
            icc: None,
        };
        Self(Arc::new(ImageRepr {
            inner: Deferred::new(move || {
                Ok(Repr::Sampled(SampledRepr { color_predictor: 0, alpha_predictor: 0,
                    color_channel,
                    alpha_channel,
                    bits_per_component,
                }))
            }),
            metadata,
            sip,
            interpolate: false,
        }))
    }
}

fn repeat(row: &[u8], height: u32, band: (u32, u32)) -> Vec<u8> {
    let (first, last) = band;
    if row.len() > 32768 || last - first < 4 {
        return deflate_encode(&row.repeat(height as usize));
    }
    let mut z = Runs::new();
    // Prepending zero rows changes only the second Adler sum.
    let prefix = first as usize * row.len();
    z.zeros(prefix);
    z.rows(row, last - first);
    z.zeros((height - last) as usize * row.len());
    z.finish()
}

// RFC 1951 fixed Huffman codes for the patch. Only literal bytes, runs of zeros
// and known complete row copies are needed. No dictionary search or scan
// of the expanded data. The 1 MP input bound keeps both sums within u64.
struct Runs {
    bytes: Vec<u8>,
    bits: u64,
    used: u32,
    a: u64,
    b: u64,
}
impl Runs {
    fn new() -> Self {
        Self {
            bytes: vec![0x78, 0x01],
            bits: 2,
            used: 3,
            a: 1,
            b: 0,
        }
    }
    fn put(&mut self, value: u32, n: u32) {
        self.bits |= u64::from(value) << self.used;
        self.used += n;
        if self.used >= 32 {
            self.bytes
                .extend_from_slice(&(self.bits as u32).to_le_bytes());
            self.bits >>= 32;
            self.used -= 32;
        }
    }
    fn symbol(&mut self, s: u32) {
        let (code, n) = match s {
            0..=143 => (48 + s, 8),
            144..=255 => (400 + s - 144, 9),
            256..=279 => (s - 256, 7),
            _ => (192 + s - 280, 8),
        };
        self.put(code.reverse_bits() >> (32 - n), n);
    }
    fn literal(&mut self, row: &[u8]) {
        for &v in row {
            self.a += u64::from(v);
            self.b += self.a;
            self.symbol(u32::from(v));
        }
    }
    // A smooth ramp often quantizes several adjacent pixels to one
    // RGB triplet. Use the previous pixel as a distance-three match.
    fn scanline(&mut self, row: &[u8]) {
        let mut i = 0;
        while i < row.len() {
            let pixel = &row[i..i + 3];
            self.literal(pixel);
            i += 3;
            let start = i;
            while row.get(i..i + 3) == Some(pixel) {
                i += 3;
            }
            let n = i - start;
            if n != 0 {
                let count = (n / 3) as u64;
                let [r, g, b] = [pixel[0] as u64, pixel[1] as u64, pixel[2] as u64];
                let sum = r + g + b;
                self.b +=
                    count * (3 * self.a + 3 * r + 2 * g + b) + 3 * sum * count * (count - 1) / 2;
                self.a += count * sum;
                self.copy(3, n);
            }
        }
    }
    // Skia's dither often repeats at a period of four or eight pixels.
    // Find exact byte matches only. Filtering can break a run anywhere.
    fn tile_row(&mut self, row: &[u8]) {
        if row.len() < 30 {
            self.literal(row);
            return;
        }
        if row[3..] == row[..row.len() - 3] {
            self.rows(row, 1);
            return;
        }
        // Concatenate the row checksum, removing the initial Adler value
        // of one modulo 65521. Defer reducing the second sum until finish().
        let adler = libdeflater::adler32(row);
        self.b += (self.a + 65520) * row.len() as u64 + u64::from(adler >> 16);
        self.a = (self.a + u64::from(adler & 65535) + 65520) % 65521;
        let mut i = 0;
        while i < row.len() {
            let mut n = 0;
            let mut distance = 0;
            for stride in [24, 12, 6, 3] {
                if i < stride {
                    continue;
                }
                let mut k = i;
                while k + 8 <= row.len() {
                    let a = u64::from_le_bytes(row[k..k + 8].try_into().unwrap());
                    let b = u64::from_le_bytes(row[k - stride..k - stride + 8].try_into().unwrap());
                    k += ((a ^ b).trailing_zeros() / 8) as usize;
                    if a != b {
                        break;
                    }
                }
                while k < row.len() && row[k] == row[k - stride] {
                    k += 1;
                }
                if k - i > n {
                    distance = stride;
                    n = k - i;
                }
                if n >= 24 {
                    break;
                }
            }
            if n >= 3 {
                self.copy(distance, n);
                i += n;
            } else {
                self.symbol(row[i] as u32);
                i += 1;
            }
        }
    }
    fn rows(&mut self, row: &[u8], count: u32) {
        let uniform = row.len() % 3 == 0 && row[3..] == row[..row.len() - 3];
        let n = u64::from(count) * if uniform { (row.len() / 3) as u64 } else { 1 };
        let samples = if uniform { &row[..3] } else { row };
        let stride = samples.len() as u64;
        let a = self.a;
        let b = self.b;
        if samples.len() % 3 == 0 && samples.len() >= 48 {
            self.scanline(samples)
        } else {
            self.literal(samples);
        }
        // Adler-32 concatenation for copies starting at a nonzero prefix.
        let sum = self.a - a;
        self.b = b + (self.b - b) * n + stride * sum * (n * (n - 1) / 2);
        self.a = a + sum * n;
        let copy = (stride * (n - 1)) as usize;
        if copy >= 3 {
            self.copy(stride as usize, copy)
        } else {
            for _ in 1..n {
                for &v in samples {
                    self.symbol(v as u32)
                }
            }
        }
    }
    fn zeros(&mut self, n: usize) {
        self.b += self.a * n as u64;
        if n < 4 {
            for _ in 0..n {
                self.symbol(0)
            }
        } else {
            self.symbol(0);
            self.copy(1, n - 1);
        }
    }
    fn copy(&mut self, distance: usize, mut n: usize) {
        debug_assert!(n >= 3 && (1..=32768).contains(&distance));
        let d = distance as u32 - 1;
        let extra = if d < 4 { 0 } else { d.ilog2() - 1 };
        let code = (d >> extra) + 2 * extra;
        let dist = (code.reverse_bits() >> 27) | ((d & ((1 << extra) - 1)) << 5);
        // Symbol 285 encodes exactly 258 bytes. Leave at least three
        // bytes in the final match, even for lengths 259 and 260.
        // Long runs only need two literal/length symbols (end and 258)
        // and one distance. Switch blocks to avoid emitting thousands of
        // redundant fixed-code bits for clipped areas.
        // A two-symbol block saves 11 bits per full match even at
        // distance one. Fifteen matches cover the header and both ends.
        if n >= 4096 {
            let count = (n - 3) / 258;
            self.symbol(256);
            self.put(4, 3); // non-final, dynamic
            self.put(29, 5); // codes 0..285
            self.put(code, 5);
            self.put(14, 4);
            // Code-length alphabet: 1 -> 0, 0 -> 10, 18 -> 11.
            for i in 0..18 {
                self.put(
                    match i {
                        2 | 3 => 2,
                        17 => 1,
                        _ => 0,
                    },
                    3,
                );
            }
            let zeros = |s: &mut Self, v: u32| {
                if v >= 11 {
                    s.put(3, 2);
                    s.put(v - 11, 7);
                } else {
                    for _ in 0..v {
                        s.put(1, 2);
                    }
                }
            };
            zeros(self, 138);
            zeros(self, 118);
            self.put(0, 1); // 256
            zeros(self, 28);
            self.put(0, 1); // 285
            zeros(self, code);
            self.put(0, 1); // distance
            let pair = 1 | ((dist >> 5) << 2);
            let bits = 2 + extra;
            let group = 32 / bits;
            let packed = (0..group).fold(0, |a, _| (a << bits) | pair);
            for _ in 0..count / group as usize {
                self.put(packed, group * bits);
            }
            for _ in 0..count % group as usize {
                self.put(pair, bits);
            }
            self.put(0, 1);
            self.put(2, 3); // end, resume fixed block
            n -= count * 258;
        }
        while n >= 261 || n == 258 {
            self.put(0xa3 | (dist << 8), 13 + extra);
            n -= 258;
        }
        const LEN: [usize; 28] = [
            3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99,
            115, 131, 163, 195, 227,
        ];
        while n != 0 {
            let len = if n > 258 { 255 } else { n };
            let i = LEN.partition_point(|&x| x <= len) - 1;
            self.symbol(257 + i as u32);
            self.put((len - LEN[i]) as u32, (i as u32 / 4).saturating_sub(1));
            self.put(dist, 5 + extra);
            n -= len;
        }
    }
    fn finish(mut self) -> Vec<u8> {
        self.symbol(256);
        self.put(3, 10); // Empty final fixed block, including end-of-block.
        self.bytes
            .extend_from_slice(&self.bits.to_le_bytes()[..self.used.div_ceil(8) as usize]);
        let checksum = ((self.b % 65521) << 16) | (self.a % 65521);
        self.bytes
            .extend_from_slice(&(checksum as u32).to_be_bytes());
        self.bytes
    }
}
