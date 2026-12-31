//! Pictures, unpacked and brought to the size they are drawn at.
use super::fail;
use crate::error::Result;
use skia_safe::{AlphaType, ColorSpace, ColorType, Data, Image, ImageInfo, images::raster_from_data};
use std::collections::HashMap;

/// Bytes of sized pictures to keep for later pages.
const KEPT: usize = 64 << 20;

/// The picture unpacked last, and the sizes that were already drawn.
#[derive(Default)]
pub(super) struct Album {
    open: Option<(usize, Bitmap)>,
    sized: HashMap<(usize, usize, usize), Image>,
    bytes: usize,
}

impl Album {
    /// The whole picture. `index` tells the pictures of a document apart.
    pub(super) fn open(&mut self, index: usize, source: &krilla::image::Image) -> Result<&Bitmap> {
        if self.open.as_ref().is_none_or(|(known, _)| *known != index) {
            self.open = None;
            self.open = Some((index, Bitmap::new(source)?));
        }
        Ok(&self.open.as_ref().unwrap().1)
    }

    pub(super) fn sized(
        &mut self, index: usize, source: &krilla::image::Image, width: usize, height: usize,
    ) -> Result<Image> {
        let key = (index, width, height);
        if let Some(known) = self.sized.get(&key) { return Ok(known.clone()) }
        let image = self.open(index, source)?.resize(width, height).image()?;
        self.bytes += width * height * 4;
        if self.bytes > KEPT {
            self.sized.clear();
            self.bytes = width * height * 4;
        }
        self.sized.insert(key, image.clone());
        Ok(image)
    }
}

pub(super) struct Bitmap {
    width: usize,
    height: usize,
    rgb: Vec<u8>,
    alpha: Option<Vec<u8>>,
    smooth: bool,
}

impl Bitmap {
    fn new(source: &krilla::image::Image) -> Result<Self> {
        let samples = source.samples().map_err(fail)?;
        let (width, height) = source.size();
        let mut bitmap = Self {
            width: width as usize, height: height as usize, rgb: samples.rgb, alpha: samples.alpha,
            smooth: source.interpolate(),
        };
        if let Some(profile) = samples.profile {
            let space = ColorSpace::new_icc(&profile).ok_or_else(|| fail("unknown color profile in a picture"))?;
            if !space.is_srgb() { bitmap.convert(space)? }
        }
        Ok(bitmap)
    }

    /// Bring the colors of another profile to sRGB.
    fn convert(&mut self, from: ColorSpace) -> Result<()> {
        let info = |space| ImageInfo::new(
            (self.width as i32, self.height as i32), ColorType::RGBA8888, AlphaType::Unpremul, Some(space),
        );
        let mut bytes = Vec::with_capacity(self.width * self.height * 4);
        for p in self.rgb.chunks_exact(3) { bytes.extend_from_slice(&[p[0], p[1], p[2], 255]) }
        let row = self.width * 4;
        let source = raster_from_data(&info(from), Data::new_copy(&bytes), row).ok_or_else(|| fail("picture"))?;
        let to = info(ColorSpace::new_srgb());
        if !source.read_pixels(&to, &mut bytes, row, (0, 0), skia_safe::image::CachingHint::Disallow) {
            return Err(fail("color profile"));
        }
        for (p, q) in bytes.chunks_exact(4).zip(self.rgb.chunks_exact_mut(3)) { q.copy_from_slice(&p[..3]) }
        Ok(())
    }

    /// Shrinking takes the average of the area under each pixel, so the
    /// modules of a QR code keep their true weight. Growing far keeps the
    /// edges hard, unless the PDF asks for interpolation.
    fn resize(&self, width: usize, height: usize) -> Bitmap {
        let smooth = self.smooth || width * height < self.width * self.height * 8;
        let (x, y) = (shares(self.width, width, smooth), shares(self.height, height, smooth));
        Bitmap {
            width, height, smooth,
            rgb: scale(&self.rgb, self.width, 3, &x, &y),
            alpha: self.alpha.as_ref().map(|a| scale(a, self.width, 1, &x, &y)),
        }
    }

    pub(super) fn image(&self) -> Result<Image> {
        let mut bytes = Vec::with_capacity(self.width * self.height * 4);
        for (i, p) in self.rgb.chunks_exact(3).enumerate() {
            bytes.extend_from_slice(&[p[0], p[1], p[2], self.alpha.as_ref().map_or(255, |a| a[i])]);
        }
        let kind = if self.alpha.is_some() { AlphaType::Unpremul } else { AlphaType::Opaque };
        let info = ImageInfo::new((self.width as i32, self.height as i32), ColorType::RGBA8888, kind, None);
        raster_from_data(&info, Data::new_copy(&bytes), self.width * 4).ok_or_else(|| fail("picture"))
    }
}

/// For every target pixel: the first source pixel and the share of each.
fn shares(from: usize, to: usize, smooth: bool) -> Vec<(usize, Vec<f32>)> {
    let step = from as f64 / to as f64;
    (0..to).map(|i| {
        if step < 1. {
            let center = (i as f64 + 0.5) * step;
            if !smooth { return ((center as usize).min(from - 1), vec![1.]) }
            let first = (center - 0.5).max(0.);
            let part = first.fract() as f32;
            let first = (first as usize).min(from - 1);
            return if first + 1 < from { (first, vec![1. - part, part]) } else { (first, vec![1.]) };
        }
        let (low, high) = (i as f64 * step, ((i + 1) as f64 * step).min(from as f64));
        let first = (low as usize).min(from - 1);
        let last = (high.ceil() as usize).clamp(first + 1, from);
        (first, (first..last).map(|s| ((high.min(s as f64 + 1.) - low.max(s as f64)) / (high - low)) as f32).collect())
    }).collect()
}

fn scale(data: &[u8], width: usize, channels: usize, x: &[(usize, Vec<f32>)], y: &[(usize, Vec<f32>)]) -> Vec<u8> {
    let row = x.len() * channels;
    // Each source row is narrowed once, then added to the rows it touches.
    let narrow = |line: usize, out: &mut [f32]| {
        let line = &data[line * width * channels..][..width * channels];
        for (to, (first, parts)) in out.chunks_exact_mut(channels).zip(x) {
            to.fill(0.);
            for (p, part) in line[first * channels..].chunks_exact(channels).zip(parts) {
                for (t, &v) in to.iter_mut().zip(p) { *t += f32::from(v) * part }
            }
        }
    };
    let (mut out, mut sum, mut current) = (Vec::with_capacity(row * y.len()), vec![0f32; row], vec![0f32; row]);
    let mut loaded = None;
    for (first, parts) in y {
        sum.fill(0.);
        for (i, part) in parts.iter().enumerate() {
            if loaded != Some(first + i) {
                narrow(first + i, &mut current);
                loaded = Some(first + i);
            }
            for (s, v) in sum.iter_mut().zip(&current) { *s += v * part }
        }
        out.extend(sum.iter().map(|v| v.round() as u8));
    }
    out
}
