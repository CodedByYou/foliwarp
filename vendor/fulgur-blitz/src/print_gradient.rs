//! Printing fallbacks for non-vector gradient shaders. See SkPDFShader::make_fallback_shader.
use super::*;

use krilla::image::{GradientBand, Image};
use krilla::paint::Stop;
use std::cell::RefCell;

#[derive(PartialEq, Copy, Clone)]
enum Samples {
    Ramp {
        horizontal: bool,
        reverse: bool,
        start: f32,
        sample_start: f32,
        length: f32,
        band: (u32, u32),
    },
    Tile {
        angle: f32,
        tile: (f32, f32),
        origin: (f32, f32),
        scale: (f32, f32),
        patch: (u32, u32, u32, u32),
    },
}

// Keep the two most recent small shaders. Table rows can evict one
// another before a template repeats, so retain a bounded second tier for
// small opaque tiles. No cache for arbitrary images or page geometry.
// No PDF resources, asset data, document handles or fonts are held here.
type CachedShader = (Samples, Vec<Stop>, GradientBand);
fn sampled_image(
    key: Samples,
    stops: &[Stop],
    width: u32,
    height: u32,
    render: impl FnOnce() -> Option<GradientBand>,
) -> Option<GradientBand> {
    const MAX_TILE_PIXELS: u32 = 16 * 1024 / 3;
    const MAX_TILES: usize = 32;
    thread_local! {
        static RECENT: RefCell<Vec<CachedShader>> = const { RefCell::new(Vec::new()) };
        static TILES: RefCell<std::collections::VecDeque<CachedShader>> =
            const { RefCell::new(std::collections::VecDeque::new()) };
    }
    let samples = match key {
        Samples::Tile {
            patch: (_, _, w, h),
            ..
        } => w.saturating_mul(h),
        Samples::Ramp {
            horizontal: true, ..
        } => width,
        Samples::Ramp { band, .. } => band.1 - band.0,
    };
    let small = samples <= 16384 && stops.len() <= 16;
    if small
        && let Some(hit) = RECENT.with_borrow(|items| {
            items
                .iter()
                .find(|(k, s, im)| *k == key && im.size() == (width, height) && s == stops)
                .map(|(_, _, im)| im.clone())
        })
    {
        return Some(hit);
    }
    // Up to 32 × 16 KiB of tile samples per worker. Compare the exact
    // transform, clip, dimensions and stops before reusing a dithered band.
    let tile =
        matches!(key, Samples::Tile { .. }) && samples <= MAX_TILE_PIXELS && stops.len() <= 16;
    if tile
        && let Some(hit) = TILES.with_borrow(|items| {
            items
                .iter()
                .find(|(k, s, im)| *k == key && im.size() == (width, height) && s == stops)
                .map(|(_, _, im)| im.clone())
        })
    {
        return Some(hit);
    }
    let image = render()?;
    if small {
        RECENT.with_borrow_mut(|items| {
            if items.len() == 2 {
                let old = items.remove(0);
                if let Samples::Tile {
                    patch: (_, _, w, h),
                    ..
                } = old.0
                    && w.saturating_mul(h) <= MAX_TILE_PIXELS
                {
                    TILES.with_borrow_mut(|tiles| {
                        if tiles.len() == MAX_TILES {
                            tiles.pop_front();
                        }
                        tiles.push_back(old);
                    });
                }
            }
            items.push((key, stops.to_vec(), image.clone()));
        });
    }
    Some(image)
}

fn draw_sampled_gradient(
    surface: &mut krilla::surface::Surface<'_>,
    clip: &krilla::geom::Path,
    origin: (f32, f32),
    size: krilla::geom::Size,
    image: GradientBand,
    edge: Option<(Image, f32)>,
) {
    let mut sb = surface.stream_builder();
    {
        let mut stream = sb.surface();
        if let Some((strip, dx)) = edge {
            stream.push_transform(&krilla::geom::Transform::from_translate(dx, 0.));
            stream.draw_gradient_band(image, size);
            stream.pop();
            if let Some(extent) = krilla::geom::Size::from_wh(dx, size.height()) {
                stream.draw_image(strip, extent);
            }
        } else {
            stream.draw_gradient_band(image, size);
        }
        stream.finish();
    }
    let pattern = krilla::paint::Pattern {
        stream: sb.finish(),
        transform: krilla::geom::Transform::from_translate(origin.0, origin.1),
        width: size.width() + 2.,
        height: size.height() + 2.,
    };
    surface.set_stroke(None);
    surface.set_fill(Some(krilla::paint::Fill {
        paint: pattern.into(),
        rule: Default::default(),
        opacity: krilla::num::NormalizedF32::ONE,
    }));
    surface.draw_gradient_rect(clip);
    surface.set_fill(None);
}

pub(super) fn draw_table_tile(
    surface: &mut krilla::surface::Surface<'_>,
    clip: &krilla::geom::Path,
    angle: f32,
    stops: &[crate::draw_primitives::GradientStop],
    (ox, oy, ow, oh): (f32, f32, f32, f32),
    (x, y, w, h): (f32, f32, f32, f32),
) -> Option<()> {
    use skia_safe::{Color, FilterMode, Paint, PictureRecorder, Rect, TileMode, gradient};
    let t = surface.pdf_transform();
    if t.kx() != 0. || t.ky() != 0. || t.sx() <= 0. || t.sy() >= 0. {
        return None;
    }
    let tw = ow / 0.75;
    let th = oh / 0.75;
    let (a, b, len) = match angle.to_degrees().rem_euclid(360.) {
        180. => ((0., 0.), (0., th), th),
        90. => ((0., 0.), (tw, 0.), tw),
        0. => ((0., th), (0., 0.), th),
        270. => ((tw, 0.), (0., 0.), tw),
        _ => return None,
    };
    let stops = resolve_gradient_stops(stops, (len * 0.75).as_pt().in_px(), false)?;
    if stops
        .windows(2)
        .any(|s| s[0].offset.get() >= s[1].offset.get())
    {
        return None;
    }
    let sx = t.sx();
    let sy = -t.sy();
    // Nested transforms do not have the page coordinate system of this fast path.
    let local = surface.cur_transform();
    if local.tx() != 0. || local.ty() != 0. {
        return None;
    }
    let [vx, vy, vw, vh] = surface.shader_bounds()?;
    let left = vx.floor();
    let top = (vy - t.ty()).floor();
    // Keep both physical page spans. Cropping either axis changes the
    // image phase in readers that snap sample grids.
    if y * sy - t.ty() < top || (y + h) * sy - t.ty() > (vy + vh - t.ty()).ceil() {
        return None;
    }
    let width = (vx + vw).ceil() - left;
    let height = (vy + vh - t.ty()).ceil() - top;
    if width * height > 1048576. || tw * th * sx * sy > 1048576. || width < 1. || height < 1. {
        return None;
    }
    let inverse_x = 1. / (0.75 * sx);
    let inverse_y = 1. / (0.75 * sy);
    let dx = ox * sx + t.tx();
    let dy = oy * sy - t.ty();
    let orig_x = left * inverse_x - dx * inverse_x;
    let orig_y = top * inverse_y - dy * inverse_y;
    let scale = (
        width / (((left + width) * inverse_x - dx * inverse_x) - orig_x),
        height / (((top + height) * inverse_y - dy * inverse_y) - orig_y),
    );
    // Keep the shader origin and output grid fixed. Only the portion inside
    // the cell plus a two-sample guard band can contribute through its clip.
    let px = ((x * sx + t.tx()).floor() - left - 2.).max(0.);
    let py = ((y * sy - t.ty()).floor() - top - 2.).max(0.);
    let pw = (((x + w) * sx + t.tx()).ceil() - left + 2.).min(width) - px;
    let ph = (((y + h) * sy - t.ty()).ceil() - top + 2.).min(height) - py;
    if pw < 1. || ph < 1. {
        return None;
    }
    let patch = (px as u32, py as u32, pw as u32, ph as u32);
    let key = Samples::Tile {
        angle,
        tile: (tw, th),
        origin: (orig_x, orig_y),
        scale,
        patch,
    };
    let image = sampled_image(key, &stops, width as u32, height as u32, || {
        let mut colors = Vec::with_capacity(stops.len());
        let mut positions = Vec::with_capacity(stops.len());
        for s in &stops {
            let krilla::color::Color::Regular(krilla::color::RegularColor::Rgb(c)) = s.color else {
                return None;
            };
            if s.opacity.get() != 1. {
                return None;
            }
            colors.push(Color::from_rgb(c.red(), c.green(), c.blue()).into());
            positions.push(s.offset.get());
        }
        let bounds = Rect::from_wh(tw, th);
        let mut recorder = PictureRecorder::new();
        let shader = gradient::shaders::linear_gradient(
            (a, b),
            &gradient::Gradient::new(
                gradient::Colors::new(&colors, Some(&positions), TileMode::Clamp, None),
                gradient::Interpolation::default(),
            ),
            None,
        )?;
        let mut paint = Paint::default();
        paint.set_shader(shader).set_dither(true);
        recorder
            .begin_recording(bounds, false)
            .draw_rect(bounds, &paint);
        let pic = recorder.finish_recording_as_picture(None)?;
        let tile = pic.to_shader(
            (TileMode::Repeat, TileMode::Repeat),
            FilterMode::Linear,
            None,
            Some(&bounds),
        );
        let dims = (pw as i32, ph as i32);
        let info = skia_safe::ImageInfo::new(
            dims,
            skia_safe::ColorType::RGBA8888,
            skia_safe::AlphaType::Premul,
            None,
        );
        let mut bitmap = skia_safe::surfaces::raster(&info, Some(info.min_row_bytes()), None)?;
        let mut paint = Paint::default();
        paint.set_shader(tile);
        bitmap
            .canvas()
            .translate((-px, -py))
            .scale(scale)
            .translate((-orig_x, -orig_y))
            .draw_paint(&paint);
        let pixels = bitmap.peek_pixels()?;
        GradientBand::from_patch(
            (width as u32, height as u32),
            patch,
            pixels.bytes()?,
            a.1 == b.1,
        )
    })?;
    let size = krilla::geom::Size::from_wh(width / sx, height / sy)?;
    let origin = ((left - t.tx()) / sx, (top + t.ty()) / sy);
    draw_sampled_gradient(surface, clip, origin, size, image, None);
    Some(())
}

pub(super) fn draw_print_fade(
    surface: &mut krilla::surface::Surface<'_>,
    stops: &[krilla::paint::Stop],
    (x1, y1, x2, y2): (f32, f32, f32, f32),
    (x, y, w, h): (f32, f32, f32, f32),
) -> bool {
    use krilla::color::{Color, RegularColor};
    if stops.len() < 2 {
        return false;
    }
    let horizontal = y1 == y2;
    let t = surface.pdf_transform();
    if (!horizontal && x1 != x2) || t.kx() != 0. || t.ky() != 0. || t.sx() <= 0. || t.sy() >= 0. {
        return false;
    }
    let (start, length, reverse) = if horizontal {
        (x * t.sx() + t.tx(), w * t.sx(), x1 > x2)
    } else {
        (-y * t.sy() - t.ty(), -h * t.sy(), y1 > y2)
    };
    let n = ((start + length).ceil() - start.floor()) as usize;
    if !(1..=16384).contains(&n) || length <= 0. {
        return false;
    }
    let left = (x * t.sx() + t.tx()).floor();
    let top = (-y * t.sy() - t.ty()).floor();
    let width = (((x + w) * t.sx() + t.tx()).ceil() - left) as usize;
    let height = ((-(y + h) * t.sy() - t.ty()).ceil() - top) as usize;
    if width.saturating_mul(height) > 1048576
        || width == 0
        || height == 0
        || (if horizontal { width } else { height }) != n
    {
        return false;
    }
    // SkPDFShader rasterizes against the outward-rounded device bounds.
    // A row repeated in the orthogonal direction must still have that extent
    // in the PDF: changing the aspect ratio changes reader filtering.
    let mut band = (0, height as u32);
    let mut top = top;
    let mut height = height;
    if let Some([_, vy, _, vh]) = surface.shader_bounds() {
        let lo = (vy - t.ty()).floor();
        let hi = (vy + vh - t.ty()).ceil();
        if lo <= top && hi >= top + height as f32 && (hi - lo) * width as f32 <= 1048576. {
            // Share bands across nearby paints while omitting unobservable
            // rows far outside the clip. Include two samples for filtering.
            let first = (top - lo) as u32;
            let last = first + height as u32;
            band = (first.saturating_sub(2), (last + 2).min((hi - lo) as u32));
            top = lo;
            height = (hi - lo) as usize;
        }
    }
    let origin = ((left - t.tx()) / t.sx(), -(top + t.ty()) / t.sy());
    let Some(size) = krilla::geom::Size::from_wh(width as f32 / t.sx(), -(height as f32) / t.sy())
    else {
        return false;
    };
    let Some(path) = build_rect_path(x, y, w, h) else {
        return false;
    };
    // Cache sampling across nearby placements, but pack only rows actually
    // exposed by this particular paint (including the sampling guard).
    let clip_band = band;
    let band = if horizontal {
        (
            band.0 / 128 * 128,
            band.1.next_multiple_of(128).min(height as u32),
        )
    } else {
        band
    };
    // Sample the clamped colors on both sides of a vertical fade. Readers
    // can filter the first and last visible rows against their neighbors.
    let (sample_start, n) = if horizontal {
        (start.floor(), n)
    } else {
        (top + band.0 as f32, (band.1 - band.0) as usize)
    };
    let key = Samples::Ramp {
        horizontal,
        reverse,
        start,
        sample_start,
        length,
        band,
    };
    let Some(image) = sampled_image(key, stops, width as u32, height as u32, || {
        // Match Skia's N32 premultiplied sampling, then unassociate for the
        // PDF color image and soft mask. Sample each axis position only once.
        let mut rgba = vec![0u8; n * 4];
        let mut idx = 0;
        for i in 0..n {
            let pos = if reverse { n - i - 1 } else { i };
            let u = (sample_start + pos as f32 + 0.5 - start) / length;
            let u = if reverse { 1. - u } else { u };
            while idx + 2 < stops.len() && stops[idx + 1].offset.get() <= u {
                idx += 1;
            }
            let a = &stops[idx];
            let b = &stops[idx + 1];
            let span = b.offset.get() - a.offset.get();
            let k = if span > 0. {
                ((u - a.offset.get()) / span).clamp(0., 1.)
            } else {
                f32::from(u >= b.offset.get())
            };
            let Color::Regular(RegularColor::Rgb(c)) = a.color else {
                return None;
            };
            let Color::Regular(RegularColor::Rgb(d)) = b.color else {
                return None;
            };
            let left = (1. - k) * a.opacity.get();
            let right = k * b.opacity.get();
            let alpha = ((left + right) * 255.).round() as u32;
            let pixel = &mut rgba[pos * 4..pos * 4 + 4];
            for (channel, (r, s)) in pixel.iter_mut().zip([
                (c.red(), d.red()),
                (c.green(), d.green()),
                (c.blue(), d.blue()),
            ]) {
                let p = (r as f32 * left + s as f32 * right).round() as u32;
                *channel = p.min(alpha) as u8;
            }
            pixel[3] = alpha as u8;
        }
        // SkPDFBitmap reads N32 through Skia's unpremultiply pipeline.
        // Integer half-up division gives different colors at low coverage.
        use skia_safe::{AlphaType, ColorType, ImageInfo, Pixmap};
        let info = |at| ImageInfo::new((n as i32, 1), ColorType::RGBA8888, at, None);
        let source = Pixmap::new(&info(AlphaType::Premul), &mut rgba, n * 4)?;
        let mut rgba = vec![0u8; n * 4];
        if !source.read_pixels(&info(AlphaType::Unpremul), &mut rgba, n * 4, (0, 0)) {
            return None;
        }
        // Nearest nontransparent neighbors keep resampling from adding dark
        // fringes. Repeated rows/columns reduce the 3x3 average to two taps.
        for i in 0..n {
            if rgba[i * 4 + 3] != 0 {
                continue;
            }
            let mut sum = [0u16; 3];
            let mut count = 0;
            for j in [i.checked_sub(1), (i + 1 < n).then_some(i + 1)]
                .into_iter()
                .flatten()
            {
                if rgba[j * 4 + 3] == 0 {
                    continue;
                }
                for c in 0..3 {
                    sum[c] += rgba[j * 4 + c] as u16;
                }
                count += 1;
            }
            if count != 0 {
                for c in 0..3 {
                    rgba[i * 4 + c] = (sum[c] / count) as u8;
                }
            }
        }
        if horizontal {
            GradientBand::new(rgba, height as u32, band)
        } else {
            GradientBand::vertical(rgba, (width as u32, height as u32), band)
        }
    }) else {
        return false;
    };
    let Some(image) = image.clipped(clip_band) else {
        return false;
    };
    // Skia maps the integer bounds through the inverse shader transform,
    // then maps the result back. A positive residual exposes a clamp strip.
    let edge = (|| {
        if !horizontal || reverse {
            return None;
        }
        let scale = 0.75 * t.sx();
        let inv = scale.recip();
        let local = left * inv - start * inv;
        let dx = (start + scale * local - left) / t.sx();
        if dx <= 0. || dx >= 1. {
            return None;
        }
        let Color::Regular(RegularColor::Rgb(c)) = stops[0].color else {
            return None;
        };
        if stops[0].opacity.get() != 1. {
            return None;
        }
        let color = [c.red(), c.green(), c.blue()];
        thread_local! {
            static EDGE:RefCell<Option<([u8;3],Image)>>=const{RefCell::new(None)};
        }
        let strip = EDGE.with_borrow_mut(|last| {
            if let Some((rgb, image)) = last
                && *rgb == color
            {
                return image.clone();
            }
            let image = Image::from_rgba8(vec![color[0], color[1], color[2], 255], 1, 1);
            *last = Some((color, image.clone()));
            image
        });
        Some((strip, dx))
    })();
    draw_sampled_gradient(surface, &path, origin, size, image, edge);
    true
}
