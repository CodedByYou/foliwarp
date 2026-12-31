//! A8 coverage for the 300 dpi print profile. The page and box stay vector.
#[path = "gray.rs"]
mod gray;
use super::*;
use crate::draw_primitives::BoxShadow;
use krilla::image::Image;
use std::cell::RefCell;

const PX: f32 = 72.0 / 300.0;
const LIMIT: usize = 4_194_304;

#[derive(Clone, Copy, PartialEq)]
struct Shape {
    // Coordinates relative to the mask's integer origin, in device pixels.
    bounds: [f32; 4],
    radii: [[f32; 2]; 4],
    width: usize,
    height: usize,
    sigma: f32,
    inset: bool,
}

struct Kernel {
    widths: [usize; 3],
    border: usize,
    weight: u64,
    direct: Option<[u32; 5]>,
}

impl Kernel {
    fn new(sigma: f32) -> Self {
        if sigma < 2.0 {
            // Lindeberg's discrete Gaussian, exp(-v) I_n(v). The power
            // series converges quickly here since v < 4.
            let v = f64::from(sigma).powi(2);
            let mut taps = [0.0; 5];
            let mut lead = (-v).exp();
            let mut border = 0;
            for (n, tap) in taps.iter_mut().enumerate() {
                let mut term = lead;
                for k in 1..=24 {
                    *tap += term;
                    term *= v * v / (4.0 * (k * (k + n)) as f64);
                    if term < 1e-12 {
                        break;
                    }
                }
                if n > 0 && *tap <= 0.01 {
                    *tap = 0.0;
                    break;
                }
                border = n;
                lead *= v / (2.0 * (n + 1) as f64);
            }
            let norm = taps[0] + 2.0 * taps[1..].iter().sum::<f64>();
            let direct = Some(taps.map(|v| (65536.0 * v / norm).round() as u32));
            return Self {
                widths: [1; 3],
                border,
                weight: 0,
                direct,
            };
        }
        let n = (sigma.min(135.0) as f64 * 0.75 * (2.0 * std::f64::consts::PI).sqrt())
            .round()
            .max(1.0) as usize;
        let widths = [n, n, n | 1];
        let divisor = widths.iter().product::<usize>() as f64;
        let weight = (4294967296.0 / divisor).round() as u64;
        Self {
            widths,
            border: (widths.iter().sum::<usize>() - 3) / 2,
            weight,
            direct: None,
        }
    }

    // For small sigmas convolve vertically first, reducing fixed-point
    // products to 8.8 and rounding to A8 between passes.
    fn direct_scan(&self, input: &[u8], output: &mut [u8], work: &mut [u32]) {
        let taps = self.direct.unwrap();
        work[..output.len()].fill(128);
        for (i, &a) in input.iter().enumerate() {
            for j in 0..=2 * self.border {
                work[i + j] += (u32::from(a) * taps[j.abs_diff(self.border)]) >> 8;
            }
        }
        for (out, &sum) in output.iter_mut().zip(work.iter()) {
            *out = (sum >> 8).min(255) as u8;
        }
    }

    // Three cascaded moving sums. Normalize once per direction so the
    // intermediate passes never truncate low alpha values.
    fn sums(&self, input: &[u8], work: &mut [u32]) {
        let mut len = input.len();
        for (v, &a) in work.iter_mut().zip(input) {
            *v = u32::from(a);
        }
        for n in self.widths {
            let end = len + n - 1;
            let mut sum = 0u32;
            // Sweep right-to-left so the incoming values are still intact.
            // Padding the tail once removes both bounds branches in the loop.
            work[len..end].fill(0);
            for i in (n - 1..end).rev() {
                sum += work[i + 1 - n];
                let outgoing = work[i];
                work[i] = sum;
                sum -= outgoing;
            }
            for value in work[..n - 1].iter_mut().rev() {
                let outgoing = *value;
                *value = sum;
                sum -= outgoing;
            }
            len = end;
        }
    }
    fn scan(&self, input: &[u8], output: &mut [u8], work: &mut [u32]) {
        self.sums(input, work);
        for (dst, &sum) in output.iter_mut().zip(work.iter()) {
            *dst = ((u64::from(sum) * self.weight + (1 << 31)) >> 32) as u8;
        }
    }
}

// Reinsert identical rows with contiguous copies after filtering both axes.
fn expand_rows(output: &mut [u8], width: usize, at: usize, count: usize) {
    let start = at * width;
    let gap = count * width;
    output.copy_within(start..output.len() - gap, start + gap);
    let (head, tail) = output.split_at_mut(start);
    let row = &head[start - width..];
    for dst in tail[..gap].chunks_exact_mut(width) {
        dst.copy_from_slice(row);
    }
}

impl Shape {
    // Only coverage touches Skia. Keep blur, pagination, text, JPEG and PDF
    // emission on the same paths as the other lab worker.
    fn path_coverage(&self) -> Option<Vec<u8>> {
        use skia_safe::{ImageInfo, Paint, Path, RRect, Rect, Vector, surfaces};
        let [l, t, r, b] = self.bounds;
        let mut data = vec![0; self.width * self.height];
        let info = ImageInfo::new_a8((self.width as i32, self.height as i32));
        let mut surface = surfaces::wrap_pixels(&info, &mut data[..], self.width, None)?;
        let rect = Rect::new(l, t, r, b);
        let mut path = if l >= r || t >= b {
            Path::new()
        } else if self.radii == [[0.; 2]; 4] {
            Path::rect(rect, None)
        } else {
            let corners = self.radii.map(|[x, y]| Vector::new(x, y));
            Path::rrect(RRect::new_rect_radii(rect, &corners), None)
        };
        if self.inset {
            // A filled frame with a hole uses the general winding scan.
            let mut frame = skia_safe::PathBuilder::new();
            frame.set_fill_type(skia_safe::PathFillType::EvenOdd);
            frame.add_rect(
                Rect::from_wh(self.width as f32, self.height as f32),
                None,
                None,
            );
            frame.add_path(&path, None);
            path = frame.detach();
        }
        surface
            .canvas()
            .draw_path(&path, Paint::default().set_anti_alias(true));
        drop(surface);
        Some(data)
    }

    fn row(&self, y: usize, dst: &mut [u8]) {
        let [x0, y0, x1, y1] = self.bounds;
        let edge = |v: f32| (v * 4.0).round() * 0.25;
        let top = edge(y0);
        let bottom = edge(y1);
        let vertical = (bottom.min(y as f32 + 1.0) - top.max(y as f32)).clamp(0.0, 1.0);
        let (left, right) = (x0, x1);
        for (i, a) in dst.iter_mut().enumerate() {
            let x = i as f32;
            let horizontal = (right.min(x + 1.0) - left.max(x)).clamp(0.0, 1.0);
            let value = (horizontal * vertical * 255.0).round() as u8;
            *a = if self.inset { 255 - value } else { value };
        }
    }

    /// A rectangle has at most three distinct nonzero coverage rows.
    /// Filter those once. By linearity, the vertical sums are a weighted
    /// combination of those rows. Round only after the combination.
    fn rectangle(&self, kernel: &Kernel, work: &mut [u32], out: &mut [u8]) -> bool {
        let [left, top, right, bottom] = self.bounds;
        let first = ((top * 4.0).round() * 0.25).floor() as usize;
        let end = (((bottom * 4.0).round() * 0.25).ceil() as usize).min(self.height);
        if end < first + 3 || self.inset || self.radii != [[0.; 2]; 4] {
            return false;
        }
        let w = self.width + 2 * kernel.border;
        let h = self.height + 2 * kernel.border;
        let mut source = vec![0; self.width.max(self.height)];
        let mut rows = vec![0; 3 * w];
        let mut coefficients = vec![0u32; 3 * h];
        for (i, range) in [first..first + 1, first + 1..end - 1, end - 1..end]
            .into_iter()
            .enumerate()
        {
            self.row(range.start, &mut source[..self.width]);
            kernel.scan(&source[..self.width], &mut rows[i * w..(i + 1) * w], work);
            source[..self.height].fill(0);
            source[range].fill(1);
            let weights = &mut coefficients[i * h..(i + 1) * h];
            kernel.sums(&source[..self.height], weights);
        }
        let mid = (left.ceil() as usize + 2 * kernel.border).min(w);
        let end_mid = (right.floor() as usize).clamp(mid, w);
        let mut last = None;
        let (a, rest) = rows.split_at(w);
        let (b, c) = rest.split_at(w);
        for y in 0..h {
            let factors = (
                coefficients[y],
                coefficients[h + y],
                coefficients[2 * h + y],
            );
            if Some(factors) == last {
                out.copy_within((y - 1) * w..y * w, y * w);
                continue;
            }
            last = Some(factors);
            let (p, q, r) = factors;
            let row = &mut out[y * w..(y + 1) * w];
            let value = |i: usize| {
                let sum = u32::from(a[i]) * p + u32::from(b[i]) * q + u32::from(c[i]) * r;
                ((u64::from(sum) * kernel.weight + (1 << 31)) >> 32) as u8
            };
            for i in 0..mid {
                row[i] = value(i);
            }
            if end_mid > mid {
                row[mid..end_mid].fill(value(mid));
            }
            for i in end_mid..w {
                row[i] = value(i);
            }
        }
        true
    }

    fn image(self, kernel: &Kernel) -> Option<Image> {
        // The same shape may occur dozens of times in one report. Only
        // retain small encoded masks, never the source pixels or PDF pages.
        thread_local! {
            static RECENT: RefCell<Vec<(Shape, Image)>> = const { RefCell::new(Vec::new()) };
        }
        if let Some(hit) = RECENT.with_borrow(|cache| {
            cache
                .iter()
                .find(|(key, _)| key == &self)
                .map(|(_, image)| image.clone())
        }) {
            return Some(hit);
        }
        let w = self.width + 2 * kernel.border;
        let h = self.height + 2 * kernel.border;
        if w > 16384 || h > 16384 || w.checked_mul(h)? > LIMIT {
            return None;
        }
        let mut work = vec![0; w.max(h)];
        let mut output = vec![0u8; w * h];
        if kernel.direct.is_some() || !self.rectangle(kernel, &mut work, &mut output) {
            let coverage = if self.inset || self.radii != [[0.; 2]; 4] {
                Some(self.path_coverage()?)
            } else {
                None
            };
            let load = |y: usize, row: &mut [u8]| {
                if let Some(pixels) = &coverage {
                    row.copy_from_slice(&pixels[y * self.width..(y + 1) * self.width]);
                } else {
                    self.row(y, row);
                }
            };
            let mut src = vec![0; self.width.max(self.height)];
            let mut prev = vec![0; src.len()];
            let mut column = vec![0; h];
            if kernel.direct.is_some() {
                let mut tmp = vec![0; w * self.height];
                for (y, row) in tmp.chunks_exact_mut(w).enumerate() {
                    load(y, &mut row[..self.width]);
                }
                for x in 0..self.width {
                    for (v, row) in src.iter_mut().zip(tmp.chunks_exact(w)) {
                        *v = row[x];
                    }
                    kernel.direct_scan(&src[..self.height], &mut column, &mut work);
                    for (row, &v) in output.chunks_exact_mut(w).zip(&column) {
                        row[x] = v;
                    }
                }
                for row in output.chunks_exact_mut(w) {
                    src[..self.width].copy_from_slice(&row[..self.width]);
                    kernel.direct_scan(&src[..self.width], row, &mut work);
                }
            } else {
                // Rows and columns in the flat middle are equal. Copy whole
                // spans instead of filtering or comparing them one at a time.
                let [left, top, right, bottom] = self.bounds;
                let [tl, tr, br, bl] = self.radii;
                let row_start = (top + tl[1].max(tr[1])).ceil() as usize;
                let row_end = (bottom - bl[1].max(br[1])).floor() as usize;
                // A vertical sample depends on exactly 2 * border + 1 source
                // rows. Keep one complete window of identical middle rows.
                // Both edge transitions then see the original inputs, and
                // every omitted output is a copy of the last full window.
                let end = row_end.min(self.height);
                let skipped = end.saturating_sub(row_start).saturating_sub(2 * kernel.border + 1);
                let rows = self.height - skipped;
                let mut tmp = vec![0; w * rows];
                for y in 0..rows {
                    if y > row_start && y < end - skipped {
                        tmp.copy_within((y - 1) * w..y * w, y * w);
                        continue;
                    }
                    let source_y = if y < end - skipped { y } else { y + skipped };
                    load(source_y, &mut src[..self.width]);
                    if y > 0 && src[..self.width] == prev[..self.width] {
                        tmp.copy_within((y - 1) * w..y * w, y * w);
                    } else {
                        kernel.scan(&src[..self.width], &mut tmp[y * w..(y + 1) * w], &mut work);
                    }
                    std::mem::swap(&mut src, &mut prev);
                }
                let mid_start =
                    ((left + tl[0].max(bl[0])).ceil() as usize).min(w) + 2 * kernel.border;
                let mid_end = ((right - tr[0].max(br[0])).floor() as usize).min(w);
                for x in 0..w {
                    if x > mid_start && x < mid_end {
                        continue;
                    }
                    for (v, row) in src.iter_mut().zip(tmp.chunks_exact(w)) {
                        *v = row[x];
                    }
                    if x == 0 || src[..rows] != prev[..rows] {
                        kernel.scan(&src[..rows], &mut column[..h - skipped], &mut work);
                    }
                    for (row, &v) in output.chunks_exact_mut(w).zip(&column[..h - skipped]) {
                        if x == mid_start && mid_end > x {
                            row[x..mid_end].fill(v);
                        } else {
                            row[x] = v;
                        }
                    }
                    std::mem::swap(&mut src, &mut prev);
                }
                if skipped != 0 {
                    expand_rows(&mut output, w, end - skipped, skipped);
                }
            }
        }
        let bytes = gray::encode(&output, w, h);
        let cacheable = bytes.len() <= 65536;
        let image = Image::from_shadow_mask(bytes.into()).ok()?;
        if cacheable {
            RECENT.with_borrow_mut(|cache| {
                if cache.len() == 16 {
                    cache.remove(0);
                }
                cache.push((self, image.clone()));
            });
        }
        Some(image)
    }
}

pub(super) fn paint(
    canvas: &mut Canvas<'_, '_>,
    style: &BlockStyle,
    shadow: &BoxShadow,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
) -> Option<()> {
    if w <= 0.0 || h <= 0.0 {
        return Some(());
    }
    let inset = shadow.inset;
    let mut edges = style.border_radii.map(|p| p.map(crate::units::Pt::to_f32));
    if inset {
        // The caller already moved the origin to the padding box.
        // Apply the adjoining border widths to the corner axes too.
        let [t, r, b, l] = style.border_widths.map(crate::units::Pt::to_f32);
        for (pair, [dx, dy]) in edges.iter_mut().zip([[l, t], [r, t], [r, b], [l, b]]) {
            pair[0] = (pair[0] - dx).max(0.0);
            pair[1] = (pair[1] - dy).max(0.0);
            if pair[0] == 0.0 || pair[1] == 0.0 {
                *pair = [0.0; 2];
            }
        }
    }
    let spread = shadow.spread.to_f32() * if inset { -1.0 } else { 1.0 };
    let sigma = shadow.blur.to_f32() * 0.5 / PX;
    let kernel = Kernel::new(sigma);
    let dx = shadow.offset_x.to_f32();
    let dy = shadow.offset_y.to_f32();
    let mut x0 = (x + dx - spread) / PX;
    let mut y0 = (y + dy - spread) / PX;
    let mut x1 = (x + w + dx + spread) / PX;
    let mut y1 = (y + h + dy + spread) / PX;
    if !inset && (x1 <= x0 || y1 <= y0) {
        return Some(());
    }
    // CSS Backgrounds corner shaping. A small corner grows more slowly
    // than the spread, depending on how much of the box it covers.
    let radii = edges.map(|r| {
        if r[0] <= 0.0 || r[1] <= 0.0 {
            return [0.0; 2];
        }
        let coverage = 2.0 * (r[0] / w).min(r[1] / h);
        r.map(|v| {
            let correction = if spread > v && coverage < 1.0 {
                (1.0 - v / spread).powi(3) * (1.0 - coverage.powi(3))
            } else {
                0.0
            };
            (v + spread * (1.0 - correction)).max(0.0) / PX
        })
    });
    // CSS corner reduction uses one shared factor for all eight axes.
    let mut scale = 1.0f32;
    for (a, b, axis, extent) in [
        (0, 1, 0, x1 - x0),
        (3, 2, 0, x1 - x0),
        (0, 3, 1, y1 - y0),
        (1, 2, 1, y1 - y0),
    ] {
        let sum = radii[a][axis] + radii[b][axis];
        if sum > 0.0 {
            scale = scale.min(extent.max(0.0) / sum);
        }
    }
    let radii = radii.map(|pair| pair.map(|v| v * scale));
    if inset && sigma == 0.0 {
        // Hard insets are an even-odd vector fill through the padding clip.
        // Neither a JPEG nor a blur surface is needed for a sharp edge.
        let mut path = krilla::geom::PathBuilder::new();
        crate::draw_primitives::append_print_rect(&mut path, x, y, w, h, edges);
        let clip = path.finish()?;
        let mut path = krilla::geom::PathBuilder::new();
        path.push_rect(krilla::geom::Rect::from_xywh(
            x - 1.0,
            y - 1.0,
            w + 2.0,
            h + 2.0,
        )?);
        if w + 2.0 * spread > 0.0 && h + 2.0 * spread > 0.0 {
            crate::draw_primitives::append_print_rect(
                &mut path,
                x + dx - spread,
                y + dy - spread,
                w + 2.0 * spread,
                h + 2.0 * spread,
                radii.map(|pair| pair.map(|v| v * PX)),
            );
        }
        let shape = path.finish()?;
        let [red, green, blue, alpha] = shadow.color;
        canvas.surface.push_mask_clip(&clip);
        canvas.surface.set_fill(Some(krilla::paint::Fill {
            paint: krilla::color::rgb::Color::new(red, green, blue).into(),
            opacity: krilla::num::NormalizedF32::new(alpha as f32 / 255.0).unwrap(),
            rule: krilla::paint::FillRule::EvenOdd,
        }));
        canvas.surface.set_stroke(None);
        canvas.surface.draw_path(&shape);
        canvas.surface.pop();
        return Some(());
    }
    let margin = kernel.border as f32;
    let (l, t, r, b) = if inset {
        // Bound the inverse source by the clip expanded in local blur units.
        let margin = Kernel::new(shadow.blur.to_f32() / 1.5).border as f32;
        (
            (x / PX - margin).floor(),
            (y / PX - margin).floor(),
            ((x + w) / PX + margin).ceil(),
            ((y + h) / PX + margin).ceil(),
        )
    } else {
        (
            (x0 - 0.5).floor(),
            (y0 - 0.5).floor(),
            (x1 + 0.5).ceil(),
            (y1 + 0.5).ceil(),
        )
    };
    if !(r > l && b > t && r - l <= 16384.0 && b - t <= 16384.0) {
        return None;
    }
    x0 -= l;
    x1 -= l;
    y0 -= t;
    y1 -= t;
    let shape = Shape {
        bounds: [x0, y0, x1, y1],
        radii,
        width: (r - l) as usize,
        height: (b - t) as usize,
        sigma,
        inset,
    };
    let image = shape.image(&kernel)?;
    // Keep the mask image, its form bounds and its fill in integer device
    // coordinates. A separate transform avoids adding a rounded height
    // to a rounded top edge across a 300 or 600 dpi sample boundary.
    let (ox, oy) = (l - margin, t - margin);
    let (ow, oh) = (r - l + 2. * margin, b - t + 2. * margin);
    let size = krilla::geom::Size::from_wh(ow, oh)?;
    let rect = build_rect_path(ox, oy, ow, oh)?;
    let inner =
        if !inset && style.background_color.is_some_and(|c| c[3] == 255) && w > 1.5 && h > 1.5 {
            0.75
        } else {
            0.
        };
    let mut path = krilla::geom::PathBuilder::new();
    if !inset {
        path.push_rect(krilla::geom::Rect::from_xywh(
            (ox - 1.) * PX,
            (oy - 1.) * PX,
            (ow + 2.) * PX,
            (oh + 2.) * PX,
        )?);
    }
    if style.has_radius() {
        let radii = edges.map(|pair| pair.map(|v| (v - inner).max(0.)));
        crate::draw_primitives::append_print_rect(
            &mut path,
            x + inner,
            y + inner,
            w - 2. * inner,
            h - 2. * inner,
            radii,
        );
    } else {
        path.push_rect(krilla::geom::Rect::from_xywh(
            x + inner,
            y + inner,
            w - 2. * inner,
            h - 2. * inner,
        )?);
    }
    let clip = path.finish()?;
    let mut builder = canvas.surface.stream_builder();
    {
        let mut surface = builder.surface();
        surface.push_transform(&krilla::geom::Transform::from_translate(ox, oy));
        surface.draw_image(image, size);
        surface.pop();
        surface.finish();
    }
    let mask = Mask::new(builder.finish(), MaskType::Luminosity);
    let [red, green, blue, alpha] = shadow.color;
    canvas.surface.push_mask_clip(&clip);
    canvas
        .surface
        .push_transform(&krilla::geom::Transform::from_scale(PX, PX));
    canvas.surface.draw_masked_fill(
        mask,
        &rect,
        &krilla::paint::Fill {
            paint: krilla::color::rgb::Color::new(red, green, blue).into(),
            opacity: krilla::num::NormalizedF32::new(alpha as f32 / 255.0).unwrap(),
            rule: Default::default(),
        },
    );
    canvas.surface.pop();
    canvas.surface.pop();
    Some(())
}

#[cfg(test)]
mod tests {
    use super::{Kernel, expand_rows};

    #[test]
    fn repeated_rows_preserve_both_blur_transitions() {
        for sigma in [2.0, 2.5, 7.8125, 25.0, 135.0] {
            let kernel = Kernel::new(sigma);
            let window = 2 * kernel.border + 1;
            for extra in [0, 1, 2, 7, 16, 513] {
                let mut input = vec![11, 245, 83];
                input.resize(input.len() + window + extra, 117);
                input.extend_from_slice(&[39, 17, 244, 65]);
                let mut expected = vec![0; input.len() + 2 * kernel.border];
                let mut work = vec![0; expected.len()];
                kernel.scan(&input, &mut expected, &mut work);
                let at = 3 + window;
                input.drain(at..at + extra);
                let mut actual = vec![0; expected.len()];
                let rows = actual.len() - extra;
                kernel.scan(&input, &mut actual[..rows], &mut work);
                expand_rows(&mut actual, 1, at, extra);
                assert_eq!(expected, actual);
            }
        }
    }
}
