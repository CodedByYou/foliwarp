//! Pixels of a drawn page, and PNG files made of them.
use super::{deflate::Deflate, fail};
use crate::error::Result;

const WHITE: u32 = u32::MAX;

/// Opaque pixels of one page, borrowed from the drawing surface.
pub struct Pixels<'a> {
    pub width: usize,
    pub height: usize,
    pub row_bytes: usize,
    /// Four bytes per pixel. `bgr` tells the order of the first three.
    pub bytes: &'a [u8],
    pub bgr: bool,
    pub dpi: f32,
}

impl Pixels<'_> {
    pub fn rows(&self) -> impl Iterator<Item = &[u8]> {
        self.bytes.chunks(self.row_bytes).take(self.height).map(|r| &r[..self.width * 4])
    }

    /// Every row that differs from the one above, and how often it repeats.
    fn distinct(&self) -> impl Iterator<Item = (&[u8], usize)> {
        let mut rows = self.rows().peekable();
        std::iter::from_fn(move || {
            let row = rows.next()?;
            let mut more = 0;
            while rows.next_if(|next| *next == row).is_some() { more += 1 }
            Some((row, more))
        })
    }

    /// The page as a PNG. Pages with up to 256 colors store one byte per pixel.
    pub fn png(&self) -> Result<Vec<u8>> {
        for deep in [false, true] {
            let mut file = Png::new(self.width, deep);
            if file.add(self) { return file.finish(self.dpi) }
        }
        Err(fail("no color type for this page"))
    }
}

/// One PNG from one or more pages, each below the one before.
pub(super) struct Png {
    width: usize,
    height: usize,
    /// Three bytes per pixel instead of one.
    deep: bool,
    colors: Colors,
    data: Deflate,
}

impl Png {
    pub fn new(width: usize, deep: bool) -> Self {
        let pixel = if deep { 3 } else { 1 };
        Self { width, height: 0, deep, colors: Colors::default(), data: Deflate::new(width * pixel + 1, pixel) }
    }

    /// Add a page, in the middle if it is narrower. False if one byte per
    /// pixel is not enough: then nothing was added.
    pub fn add(&mut self, page: &Pixels<'_>) -> bool {
        self.colors.bgr = page.bgr;
        if self.deep {
            for (row, more) in page.distinct() { self.row(row, more) }
        } else {
            let Some(rows) = self.colors.learn(page, self.width > page.width, &self.data) else { return false };
            for (row, more) in rows { self.row(row, more) }
        }
        self.height += page.height;
        true
    }

    fn row(&mut self, row: &[u8], more: usize) {
        let spare = self.width - row.len() / 4;
        let to = self.data.space();
        // Filter 0: the bytes as they are.
        to[0] = 0;
        let to = &mut to[1..];
        if self.deep {
            if spare > 0 { to.fill(255) }
            let (red, blue) = if self.colors.bgr { (2, 0) } else { (0, 2) };
            for (q, p) in to[spare / 2 * 3..].chunks_exact_mut(3).zip(row.chunks_exact(4)) {
                q[0] = p[red];
                q[1] = p[1];
                q[2] = p[blue];
            }
        } else {
            if spare > 0 { to.fill(self.colors.place(WHITE).unwrap_or(255)) }
            self.colors.write(row, &mut to[spare / 2..]);
        }
        self.data.add();
        // Filter 2: the difference from the row above.
        self.data.repeat(2, more);
    }

    pub fn finish(self, dpi: f32) -> Result<Vec<u8>> {
        let side = |n: usize| i32::try_from(n).map(i32::to_be_bytes).map_err(|_| fail("the image is too large for a PNG file"));
        let (width, height) = (side(self.width)?, side(self.height)?);
        let palette = self.colors.palette();
        let data = self.data.finish();
        let mut out = Vec::with_capacity(data.len() + 1024);
        out.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        let mut chunk = |kind: &[u8; 4], body: &[&[u8]]| {
            let len: usize = body.iter().map(|b| b.len()).sum();
            out.extend_from_slice(&(len as u32).to_be_bytes());
            let from = out.len();
            out.extend_from_slice(kind);
            for part in body { out.extend_from_slice(part) }
            let sum = libdeflater::crc32(&out[from..]);
            out.extend_from_slice(&sum.to_be_bytes());
        };
        let kind = match (self.deep, palette.is_empty()) { (true, _) => 2, (_, true) => 0, _ => 3 };
        chunk(b"IHDR", &[&width, &height, &[8, kind, 0, 0, 0]]);
        // Viewers show the page at its real size.
        let per_meter = ((dpi / 0.0254).round() as u32).to_be_bytes();
        chunk(b"pHYs", &[&per_meter, &per_meter, &[1]]);
        if !palette.is_empty() { chunk(b"PLTE", &[&palette]) }
        for part in data.chunks(1 << 30) { chunk(b"IDAT", &[part]) }
        chunk(b"IEND", &[]);
        Ok(out)
    }
}

/// What the one byte of a pixel means: a gray, or a place in a palette.
#[derive(Default)]
struct Colors {
    /// Empty while all is gray. Otherwise a hash table of color and place.
    table: Vec<(u32, u8, bool)>,
    places: Vec<Option<[u8; 3]>>,
    bgr: bool,
}

impl Colors {
    /// Find a place for every color of the page. Returns its distinct rows, or
    /// nothing if there are more than 256 colors.
    fn learn<'a>(&mut self, page: &'a Pixels<'_>, white: bool, data: &Deflate) -> Option<Vec<(&'a [u8], usize)>> {
        let mut rows: Vec<(&[u8], usize)> = Vec::new();
        for (row, more) in page.distinct() {
            if self.table.is_empty() && row.chunks_exact(4).fold(0, |n, p| n | (p[0] ^ p[1]) | (p[1] ^ p[2])) != 0 {
                self.table = vec![(0, 0, false); 1024];
                self.places = vec![None; 256];
                // Pages written as grays stay right if each gray keeps its place.
                for (v, used) in (0..=255).zip(data.used()) {
                    if used { self.set(u32::from_ne_bytes([v, v, v, 255]), v) }
                }
                if !rows.iter().all(|(row, _)| self.meet(row)) { return None }
            }
            if !self.table.is_empty() && !self.meet(row) { return None }
            rows.push((row, more));
        }
        if white && !self.table.is_empty() && !self.meet(&WHITE.to_ne_bytes()) { return None }
        Some(rows)
    }

    /// Give new colors of a row a place. False if none is left.
    fn meet(&mut self, row: &[u8]) -> bool {
        let mut last = None;
        row.chunks_exact(4).all(|p| {
            let color = u32::from_ne_bytes([p[0], p[1], p[2], p[3]]);
            if last == Some(color) { return true }
            last = Some(color);
            self.place(color).is_some() || self.places.iter().position(|p| p.is_none()).map(|i| self.set(color, i as u8)).is_some()
        })
    }

    fn write(&self, row: &[u8], to: &mut [u8]) {
        if self.table.is_empty() {
            for (q, p) in to.iter_mut().zip(row.chunks_exact(4)) { *q = p[0] }
            return;
        }
        let (mut last, mut place) = (None, 0);
        for (q, p) in to.iter_mut().zip(row.chunks_exact(4)) {
            let color = u32::from_ne_bytes([p[0], p[1], p[2], p[3]]);
            if last != Some(color) {
                place = self.place(color).unwrap_or(0);
                last = Some(color);
            }
            *q = place;
        }
    }

    /// Slot of this color, or the empty one where it belongs.
    fn slot(&self, color: u32) -> usize {
        let mut slot = (color.wrapping_mul(0x9e37_79b1) >> 22) as usize;
        while self.table[slot].2 && self.table[slot].0 != color { slot = (slot + 1) & 1023 }
        slot
    }

    fn place(&self, color: u32) -> Option<u8> {
        if self.table.is_empty() { return None }
        let (_, place, known) = self.table[self.slot(color)];
        known.then_some(place)
    }

    fn set(&mut self, color: u32, place: u8) {
        let slot = self.slot(color);
        self.table[slot] = (color, place, true);
        let [a, g, b, _] = color.to_ne_bytes();
        self.places[usize::from(place)] = Some([a, g, b]);
    }

    fn palette(&self) -> Vec<u8> {
        let len = self.places.iter().rposition(|p| p.is_some()).map_or(0, |i| i + 1);
        self.places[..len].iter().flat_map(|p| {
            let [a, g, b] = p.unwrap_or_default();
            if self.bgr { [b, g, a] } else { [a, g, b] }
        }).collect()
    }
}
