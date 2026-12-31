//! Draw finished pages with Skia, without writing or reading a PDF.
//!
//! The PDF writer has already resolved print rounding, pagination and glyph
//! positions into a short list of page instructions. Playing back that list
//! keeps one source of truth: a page image cannot drift from the PDF.
//! An instruction that is not supported here is an error, never skipped.
mod deflate;
mod letters;
mod picture;
mod png;
mod reader;

use crate::error::{Error, Result};
use krilla::replay::{Form, Line, Link, Piece, Ramp, Replay, Sheet, Tile};
use letters::{Shapes, Strike};
use picture::Album;
use png::Png;
pub use png::Pixels;
use reader::{Item, Reader};
use skia_safe::{
    AlphaType, BlendMode, Canvas, ClipOp, Color, Color4f, ColorType, FilterMode, Font, FontHinting, IRect, ImageInfo,
    Matrix, MipmapMode, Paint, PaintCap, PaintJoin, PaintStyle, PathBuilder, PathEffect, PathFillType, PixelGeometry,
    Point, Rect, RoundOut, SamplingOptions, Shader, SurfaceProps, SurfacePropsFlags, TileMode,
    canvas::SaveLayerRec, color_filters, font::Edging, gradient::{Colors, Gradient, Interpolation, shaders},
};
use std::{collections::HashMap, rc::Rc};

#[derive(Clone, Copy, Debug)]
pub struct Options {
    /// Pixels to the inch. 96 gives CSS pixels.
    pub dpi: f32,
}

impl Default for Options {
    fn default() -> Self { Self { dpi: 96. } }
}

/// Forms inside forms. Documents stay far below this.
const DEPTH: usize = 48;
/// Cells of one repeating background.
const CELLS: f64 = 1e6;

fn fail(what: impl std::fmt::Display) -> Error {
    Error::PdfGeneration(format!("page image: {what}"))
}

/// Pixels of one page, 1 GB of memory. More is a mistake in the resolution.
const PIXELS: i64 = 1 << 28;

/// Width and height of every page in pixels. Refuses what cannot be drawn
/// before any memory is taken: a failed allocation would end the process.
fn sizes(replay: &Replay, options: &Options) -> Result<Vec<(i32, i32)>> {
    if !(options.dpi > 0. && options.dpi.is_finite()) { return Err(fail("resolution must be positive")) }
    // The page box fills the whole pixels of the image, as in PDF viewers.
    let edge = |pt: f32| (f64::from(pt) * f64::from(options.dpi) / 72.).ceil().max(1.) as i32;
    replay.pages.iter().enumerate().map(|(index, page)| {
        let (width, height) = (edge(page.width), edge(page.height));
        if i64::from(width) * i64::from(height) <= PIXELS { return Ok((width, height)) }
        Err(fail(format!("page {} is too large at this resolution: {width} x {height} pixels", index + 1)))
    }).collect()
}

/// Draw all pages into one PNG, each below the one before. Narrower pages stay in the middle.
pub fn draw_one(replay: &Replay, options: &Options) -> Result<Vec<u8>> {
    let sizes = sizes(replay, options)?;
    if sizes.iter().map(|(_, height)| i64::from(*height)).sum::<i64>() > i32::MAX.into() {
        return Err(fail("all pages together are too tall for one PNG at this resolution"));
    }
    let width = sizes.iter().map(|(width, _)| *width).max().unwrap_or(1) as usize;
    // One byte per pixel until a page needs more colors. Then start again with three.
    for deep in [false, true] {
        let mut file = Png::new(width, deep);
        let mut fits = true;
        let drawn = draw(replay, options, |_, page| {
            fits = file.add(&page);
            if fits { Ok(()) } else { Err(fail("too many colors")) }
        });
        if fits {
            drawn?;
            return file.finish(options.dpi);
        }
    }
    Err(fail("no color type for these pages"))
}

/// Draw every page in order. Only one page of pixels is alive at a time.
pub fn draw(
    replay: &Replay, options: &Options, mut each: impl FnMut(usize, Pixels<'_>) -> Result<()>,
) -> Result<()> {
    let sizes = sizes(replay, options)?;
    let mut stage = Stage {
        replay, strikes: replay.pieces.iter().map(|_| None).collect(), album: Album::default(), depth: 0,
    };
    let mut paper = None;
    for (index, (page, (width, height))) in replay.pages.iter().zip(sizes).enumerate() {
        if paper.as_ref().is_none_or(|p: &skia_safe::Surface| (p.width(), p.height()) != (width, height)) {
            drop(paper.take());
            paper = surface(width, height);
        }
        let surface = paper.as_mut().ok_or_else(|| fail("no memory for this page size and resolution"))?;
        let canvas = surface.canvas();
        canvas.restore_to_count(1);
        canvas.save();
        canvas.clear(Color::WHITE);
        let (x, y) = (f64::from(width) / f64::from(page.width), f64::from(height) / f64::from(page.height));
        Player::new(canvas, &mut stage, &page.sheet, State::new([x, 0., 0., -y, 0., f64::from(height)])).run()?;
        let map = surface.peek_pixels().ok_or_else(|| fail("no pixels"))?;
        each(index, Pixels {
            width: width as usize,
            height: height as usize,
            row_bytes: map.row_bytes(),
            bytes: map.bytes().ok_or_else(|| fail("no pixels"))?,
            bgr: ColorType::N32 == ColorType::BGRA8888,
            dpi: options.dpi,
        })?;
    }
    Ok(())
}

fn surface(width: i32, height: i32) -> Option<skia_safe::Surface> {
    // Fixed settings, so that every system shades letter edges alike.
    let letters = SurfaceProps::new_with_text_properties(SurfacePropsFlags::empty(), PixelGeometry::Unknown, 0., 1.);
    let info = ImageInfo::new((width, height), ColorType::N32, AlphaType::Premul, None);
    skia_safe::surfaces::raster(&info, None, Some(&letters))
}

type Affine = [f64; 6];
const STILL: Affine = [1., 0., 0., 1., 0., 0.];

/// `a` first, then `b`.
fn then(a: Affine, b: Affine) -> Affine {
    [
        a[0] * b[0] + a[1] * b[2], a[0] * b[1] + a[1] * b[3],
        a[2] * b[0] + a[3] * b[2], a[2] * b[1] + a[3] * b[3],
        a[4] * b[0] + a[5] * b[2] + b[4], a[4] * b[1] + a[5] * b[3] + b[5],
    ]
}

fn back([a, b, c, d, e, f]: Affine) -> Option<Affine> {
    let size = a * d - b * c;
    let out = [d, -b, -c, a, c * f - d * e, b * e - a * f].map(|v| v / size);
    out.iter().all(|v| v.is_finite()).then_some(out)
}

fn matrix(m: Affine) -> Matrix {
    let [a, b, c, d, e, f] = m.map(|v| v as f32);
    Matrix::new_all(a, c, e, b, d, f, 0., 0., 1.)
}

/// Sides stay parallel to the pixel rows, apart from rounding noise.
fn upright([a, b, c, d, ..]: Affine) -> bool {
    let none = |v: f64, other: f64| v.abs() <= other.abs() * 1e-6;
    (none(b, a) && none(c, d)) || (none(a, b) && none(d, c))
}

/// The upright rectangle around a mapped one, `[left, top, right, bottom]`.
fn around(m: Affine, [x0, y0, x1, y1]: [f64; 4]) -> [f64; 4] {
    let mut out = [f64::MAX, f64::MAX, f64::MIN, f64::MIN];
    for (x, y) in [(x0, y0), (x1, y0), (x1, y1), (x0, y1)] {
        let (x, y) = (m[0] * x + m[2] * y + m[4], m[1] * x + m[3] * y + m[5]);
        out = [out[0].min(x), out[1].min(y), out[2].max(x), out[3].max(y)];
    }
    out
}

fn rect(r: [f64; 4]) -> Rect {
    let [a, b, c, d] = r.map(|v| v as f32);
    Rect::new(a, b, c, d)
}

/// What all pages and forms of one document share.
struct Stage<'a> {
    replay: &'a Replay,
    /// Fonts that were already used, by their piece.
    strikes: Vec<Option<Rc<Strike<'a>>>>,
    album: Album,
    depth: usize,
}

/// A color, or the piece that brings the colors.
#[derive(Clone, Copy)]
enum Ink {
    Plain(Color),
    Pattern(usize),
}

#[derive(Clone)]
struct State {
    ctm: Affine,
    fill: Ink,
    stroke: Ink,
    alpha: f32,
    stroke_alpha: f32,
    blend: BlendMode,
    /// The mask, and the matrix that was current when it was set.
    mask: Option<(usize, Affine)>,
    width: f32,
    miter: f32,
    cap: PaintCap,
    join: PaintJoin,
    dash: Option<Rc<(Vec<f32>, f32)>>,
    font: Option<usize>,
    size: f32,
    mode: i32,
    /// Extra space after each letter, and the height above the line.
    space: f32,
    rise: f32,
}

impl State {
    fn new(ctm: Affine) -> Self {
        Self {
            ctm, fill: Ink::Plain(Color::BLACK), stroke: Ink::Plain(Color::BLACK), alpha: 1., stroke_alpha: 1.,
            blend: BlendMode::SrcOver, mask: None, width: 1., miter: 10., cap: PaintCap::Butt, join: PaintJoin::Miter,
            dash: None, font: None, size: 0., mode: 0, space: 0., rise: 0.,
        }
    }
}

/// Plays the instructions of one page, form, pattern cell or letter.
struct Player<'c, 'a> {
    canvas: &'c Canvas,
    stage: &'c mut Stage<'a>,
    sheet: &'a Sheet,
    reader: Reader<'a>,
    /// Where patterns start: the matrix this sheet began with.
    base: Affine,
    state: State,
    saved: Vec<State>,
    path: PathBuilder,
    /// Corners of the current path while it is one plain polygon.
    corners: Option<Vec<Point>>,
    clip: Option<PathFillType>,
    line: Affine,
    pen: f64,
    glyphs: Vec<u16>,
    spots: Vec<Point>,
}

impl<'c, 'a> Player<'c, 'a> {
    fn new(canvas: &'c Canvas, stage: &'c mut Stage<'a>, sheet: &'a Sheet, state: State) -> Self {
        Self {
            canvas, stage, sheet, reader: Reader::new(&sheet.content), base: state.ctm, state, saved: Vec::new(),
            path: PathBuilder::new(), corners: Some(Vec::new()), clip: None, line: STILL, pen: 0.,
            glyphs: Vec::new(), spots: Vec::new(),
        }
    }

    fn run(mut self) -> Result<()> {
        if self.stage.depth == DEPTH { return Err(fail("forms nested too deeply")) }
        self.stage.depth += 1;
        self.place();
        while let Some(op) = self.reader.next()? { self.operator(op)? }
        self.stage.depth -= 1;
        if !self.saved.is_empty() || !self.glyphs.is_empty() { return Err(fail("unfinished page")) }
        Ok(())
    }

    /// Give the canvas the current matrix.
    fn place(&self) { self.canvas.set_matrix(&matrix(self.state.ctm).into()); }

    /// The object that the last name stands for.
    fn piece(&self) -> Result<(usize, &'a Piece)> {
        let name = self.reader.name;
        let index = self.stage.replay.find(self.sheet, name)
            .ok_or_else(|| fail(format!("unsupported object {}", String::from_utf8_lossy(name))))?;
        Ok((index, &self.stage.replay.pieces[index]))
    }

    fn follow(&self, link: Link) -> Result<(usize, &'a Piece)> {
        let index = self.stage.replay.follow(link).ok_or_else(|| fail("unsupported object in a mask or pattern"))?;
        Ok((index, &self.stage.replay.pieces[index]))
    }

    fn operator(&mut self, op: &str) -> Result<()> {
        // These move the next letters, but not the ones already collected.
        match op {
            "Tj" | "TJ" => return self.show(),
            "Td" => {
                let [x, y] = self.reader.take()?.map(f64::from);
                self.line = then([1., 0., 0., 1., x, y], self.line);
                self.pen = 0.;
                return Ok(());
            }
            "Tm" => {
                let next = self.reader.take::<6>()?.map(f64::from);
                if next[..4] != self.line[..4] { self.flush()? }
                self.line = next;
                self.pen = 0.;
                return Ok(());
            }
            "Tc" => { [self.state.space] = self.reader.take()?; return Ok(()) }
            "Ts" => { [self.state.rise] = self.reader.take()?; return Ok(()) }
            "BT" => {
                self.flush()?;
                self.line = STILL;
                self.pen = 0.;
                return Ok(());
            }
            // Marks for copying and reading aloud. They have no ink.
            "BMC" | "BDC" | "EMC" => return Ok(()),
            _ => self.flush()?,
        }
        match op {
            "ET" => {}
            "Tf" => {
                [self.state.size] = self.reader.take()?;
                let (index, piece) = self.piece()?;
                let Piece::Face(face) = piece else { return Err(fail("text without a font")) };
                if self.stage.strikes[index].is_none() {
                    self.stage.strikes[index] = Some(Rc::new(Strike::new(face)?));
                }
                self.state.font = Some(index);
            }
            "Tr" => {
                let [mode] = self.reader.take()?;
                self.state.mode = mode as i32;
                if !(0..=3).contains(&self.state.mode) { return Err(fail("unsupported text clip")) }
            }
            "q" => {
                self.saved.push(self.state.clone());
                self.canvas.save();
            }
            "Q" => {
                self.state = self.saved.pop().ok_or_else(|| fail("unbalanced Q"))?;
                self.canvas.restore();
            }
            "cm" => {
                self.state.ctm = then(self.reader.take::<6>()?.map(f64::from), self.state.ctm);
                self.place();
            }
            "gs" => {
                let (_, Piece::State(change)) = self.piece()? else { return Err(fail("unsupported graphics state")) };
                self.state.alpha = change.fill.unwrap_or(self.state.alpha);
                self.state.stroke_alpha = change.stroke.unwrap_or(self.state.stroke_alpha);
                if let Some(mode) = change.blend { self.state.blend = blending(mode) }
                if let Some(mask) = change.mask { self.state.mask = Some((self.follow(mask)?.0, self.state.ctm)) }
            }
            "rg" => self.state.fill = Ink::Plain(rgb(self.reader.take()?)),
            "RG" => self.state.stroke = Ink::Plain(rgb(self.reader.take()?)),
            "g" => { let [v] = self.reader.take()?; self.state.fill = Ink::Plain(rgb([v; 3])) }
            "G" => { let [v] = self.reader.take()?; self.state.stroke = Ink::Plain(rgb([v; 3])) }
            "cs" => self.state.fill = self.space()?,
            "CS" => self.state.stroke = self.space()?,
            "scn" => self.state.fill = self.color()?,
            "SCN" => self.state.stroke = self.color()?,
            "w" => [self.state.width] = self.reader.take()?,
            "M" => [self.state.miter] = self.reader.take()?,
            "J" => self.state.cap = match self.reader.take()? { [0.] => PaintCap::Butt, [1.] => PaintCap::Round, _ => PaintCap::Square },
            "j" => self.state.join = match self.reader.take()? { [0.] => PaintJoin::Miter, [1.] => PaintJoin::Round, _ => PaintJoin::Bevel },
            "d" => {
                let (phase, list) = self.reader.numbers.split_last().ok_or_else(|| fail("wrong number of operands"))?;
                let mut list = list.to_vec();
                if list.len() % 2 == 1 { list.extend_from_within(..) }
                self.state.dash = (list.iter().sum::<f32>() > 0.).then(|| Rc::new((list, *phase)));
            }
            "m" => {
                let [x, y] = self.reader.take()?;
                if !self.path.is_empty() { self.corners = None }
                self.path.move_to((x, y));
                self.corner(x, y);
            }
            "l" => {
                let [x, y] = self.reader.take()?;
                self.path.line_to((x, y));
                self.corner(x, y);
            }
            "c" => {
                let [a, b, c, d, x, y] = self.reader.take()?;
                self.path.cubic_to((a, b), (c, d), (x, y));
                self.corners = None;
            }
            "h" => { self.path.close(); }
            "re" => {
                let [x, y, w, h] = self.reader.take()?;
                let first = self.path.is_empty();
                for (i, (x, y)) in [(x, y), (x + w, y), (x + w, y + h), (x, y + h)].into_iter().enumerate() {
                    if i == 0 { self.path.move_to((x, y)); } else { self.path.line_to((x, y)); }
                    self.corner(x, y);
                }
                self.path.close();
                if !first { self.corners = None }
            }
            "Do" => match self.piece()? {
                (index, Piece::Image(source)) => self.picture(index, source)?,
                (_, Piece::Form(form)) => self.form(form)?,
                _ => return Err(fail("unsupported object")),
            },
            "sh" => {
                let (_, Piece::Ramp(ramp)) = self.piece()? else { return Err(fail("unsupported gradient")) };
                let shader = gradient(ramp, STILL)?;
                let area = self.reach();
                self.masked(area, |me| {
                    let mut paint = me.plain(false);
                    paint.set_shader(shader);
                    me.canvas.draw_paint(&paint);
                    Ok(())
                })?;
            }
            "W" => self.clip = Some(PathFillType::Winding),
            "W*" => self.clip = Some(PathFillType::EvenOdd),
            "n" => self.paint(None, false)?,
            "f" => self.paint(Some(PathFillType::Winding), false)?,
            "f*" => self.paint(Some(PathFillType::EvenOdd), false)?,
            "S" => self.paint(None, true)?,
            "B" => self.paint(Some(PathFillType::Winding), true)?,
            "B*" => self.paint(Some(PathFillType::EvenOdd), true)?,
            // The letter brings its own colors.
            "d0" => {}
            _ => return Err(fail(format!("unsupported instruction {op}"))),
        }
        Ok(())
    }

    /// Black in the color space that the last name stands for.
    fn space(&self) -> Result<Ink> {
        if self.reader.name != b"Pattern" && !matches!(self.piece()?.1, Piece::Space(_)) {
            return Err(fail("unsupported color space"));
        }
        Ok(Ink::Plain(Color::BLACK))
    }

    fn color(&self) -> Result<Ink> {
        Ok(match self.reader.numbers[..] {
            [] => Ink::Pattern(self.piece()?.0),
            [v] => Ink::Plain(rgb([v; 3])),
            [r, g, b] => Ink::Plain(rgb([r, g, b])),
            _ => return Err(fail("unsupported color space")),
        })
    }

    /// Everything that can still change, in pixels.
    fn reach(&self) -> Rect { self.canvas.device_clip_bounds().map_or(Rect::new_empty(), Rect::from) }

    /// Draw in pixels instead of page units.
    fn device(&self, draw: impl FnOnce(&Canvas)) {
        self.canvas.reset_matrix();
        draw(self.canvas);
        self.place();
    }

    /// Start a layer. `Canvas::restore` puts it on the page.
    fn layer(&self, area: Rect, paint: &Paint) {
        self.canvas.reset_matrix();
        self.canvas.save_layer(&SaveLayerRec::default().bounds(&area.with_outset((1., 1.))).paint(paint));
        self.place();
    }

    /// Draw something within `area` through the current mask.
    fn masked(&mut self, area: Rect, draw: impl FnOnce(&mut Self) -> Result<()>) -> Result<()> {
        let Some((index, start)) = self.state.mask.take() else { return draw(self) };
        let Piece::Mask(link, bright) = &self.stage.replay.pieces[index] else { return Err(fail("unsupported mask")) };
        let (_, Piece::Form(form)) = self.follow(*link)? else { return Err(fail("unsupported mask")) };
        let mut over = Paint::default();
        over.set_blend_mode(std::mem::replace(&mut self.state.blend, BlendMode::SrcOver));
        self.layer(area, &over);
        draw(self)?;
        let mut keep = Paint::default();
        keep.set_blend_mode(BlendMode::DstIn);
        if *bright {
            // Brightness becomes opacity. Nothing drawn means black.
            let mut weights = [0.; 20];
            weights[15..18].copy_from_slice(&[0.3, 0.59, 0.11]);
            keep.set_color_filter(color_filters::matrix_row_major(&weights, None));
        }
        self.layer(area, &keep);
        if *bright { self.canvas.clear(Color::BLACK); }
        self.nested(&form.sheet, State::new(start), Some(form.bbox))?;
        self.canvas.restore();
        self.canvas.restore();
        self.place();
        self.state.mask = Some((index, start));
        self.state.blend = over.as_blend_mode().unwrap_or(BlendMode::SrcOver);
        Ok(())
    }

    /// Play another sheet, visible only within `area` of its own units.
    fn nested(&mut self, sheet: &'a Sheet, state: State, area: Option<[f32; 4]>) -> Result<()> {
        self.canvas.save();
        if let Some(area) = area {
            if upright(state.ctm) {
                let edge = rect(around(state.ctm, area.map(f64::from)));
                self.device(|c| { c.clip_irect(RoundOut::<IRect>::round_out(&edge), ClipOp::Intersect); });
            } else {
                self.canvas.set_matrix(&matrix(state.ctm).into());
                self.canvas.clip_rect(Rect::new(area[0], area[1], area[2], area[3]), ClipOp::Intersect, true);
            }
        }
        Player::new(self.canvas, &mut *self.stage, sheet, state).run()?;
        self.canvas.restore();
        self.place();
        Ok(())
    }

    fn form(&mut self, form: &'a Form) -> Result<()> {
        if !form.group { return self.nested(&form.sheet, self.state.clone(), Some(form.bbox)) }
        let area = rect(around(self.state.ctm, form.bbox.map(f64::from)));
        self.masked(area, |me| {
            let mut state = me.state.clone();
            (state.alpha, state.stroke_alpha, state.blend) = (1., 1., BlendMode::SrcOver);
            let whole = me.plain(false);
            let layer = form.isolated || me.state.alpha < 1. || me.state.blend != BlendMode::SrcOver;
            if layer { me.layer(area, &whole) }
            me.nested(&form.sheet, state, Some(form.bbox))?;
            if layer {
                me.canvas.restore();
                me.place();
            }
            Ok(())
        })
    }

    fn picture(&mut self, index: usize, source: &'a krilla::image::Image) -> Result<()> {
        let ctm = self.state.ctm;
        let area = around(ctm, [0., 0., 1., 1.]);
        self.masked(rect(area), |me| {
            let paint = me.plain(false);
            let limit = me.canvas.image_info().dimensions();
            // Every pixel that the picture touches, apart from rounding noise.
            let [left, top, right, bottom] = [area[0] + 1e-3, area[1] + 1e-3, area[2] - 1e-3, area[3] - 1e-3];
            let (left, top) = (left.floor(), top.floor());
            let (width, height) = ((right.ceil() - left).max(1.), (bottom.ceil() - top).max(1.));
            // A picture far larger than the page is sampled where it shows.
            let fits = width * height <= 4. * f64::from(limit.width) * f64::from(limit.height);
            if upright(ctm) && fits {
                // Quarter turns and mirrored pictures map whole pixels to whole pixels.
                let turned = ctm[0].abs() < ctm[1].abs();
                let (wide, high) = if turned { (height, width) } else { (width, height) };
                let image = me.stage.album.sized(index, source, wide as usize, high as usize)?;
                let [a, b, c, d] = if turned {
                    [0., ctm[1].signum(), -ctm[2].signum(), 0.]
                } else {
                    [ctm[0].signum(), 0., 0., -ctm[3].signum()]
                };
                let start = |a: f64, b: f64, from: f64, size: f64| if a + b < 0. { from + size } else { from };
                let place = [a, b, c, d, start(a, c, left, width), start(b, d, top, height)];
                me.canvas.set_matrix(&matrix(place).into());
                me.canvas.draw_image(&image, (0, 0), Some(&paint));
                me.place();
            } else {
                let image = me.stage.album.open(index, source)?.image()?;
                // The PDF puts the first row at the top of its unit square.
                let place = then([1. / f64::from(image.width()), 0., 0., -1. / f64::from(image.height()), 0., 1.], ctm);
                me.canvas.set_matrix(&matrix(place).into());
                let smooth = SamplingOptions::new(FilterMode::Linear, MipmapMode::Linear);
                me.canvas.draw_image_with_sampling_options(&image, (0, 0), smooth, Some(&paint));
                me.place();
            }
            Ok(())
        })
    }

    fn corner(&mut self, x: f32, y: f32) {
        match &mut self.corners {
            Some(list) if list.len() < 5 => list.push(Point::new(x, y)),
            other => *other = None,
        }
    }

    /// The current path as a rectangle in pixels.
    fn device_rect(&self) -> Option<Rect> {
        let list = self.corners.as_ref()?;
        let p = match list.as_slice() {
            [p @ .., last] if p.len() == 4 && *last == p[0] => p,
            p if p.len() == 4 => p,
            _ => return None,
        };
        let turn = |i: usize, j: usize| (p[i].x == p[j].x, p[i].y == p[j].y);
        let sides = [turn(0, 1), turn(1, 2), turn(2, 3), turn(3, 0)];
        let axis = sides.iter().all(|&(x, y)| x || y)
            && p[0].x.min(p[2].x) == p[1].x.min(p[3].x) && p[0].x.max(p[2].x) == p[1].x.max(p[3].x)
            && p[0].y.min(p[2].y) == p[1].y.min(p[3].y) && p[0].y.max(p[2].y) == p[1].y.max(p[3].y);
        (axis && upright(self.state.ctm))
            .then(|| rect(around(self.state.ctm, [p[0].x, p[0].y, p[2].x, p[2].y].map(f64::from))))
    }

    fn paint(&mut self, fill: Option<PathFillType>, stroke: bool) -> Result<()> {
        let rect = self.device_rect();
        let mut path = self.path.detach();
        self.corners = Some(Vec::new());
        if let Some(rule) = fill {
            path.set_fill_type(rule);
            let whole = rect.filter(|_| !stroke).map(whole_pixels);
            let area = whole.map_or_else(|| matrix(self.state.ctm).map_rect(path.bounds()).0, Rect::from);
            self.masked(area, |me| {
                if let Some(tile) = me.tile(me.state.fill) {
                    me.canvas.save();
                    match whole {
                        Some(area) => me.device(|c| { c.clip_irect(area, ClipOp::Intersect); }),
                        None => { me.canvas.clip_path(&path, ClipOp::Intersect, true); }
                    }
                    let paint = me.plain(false);
                    me.tiles(tile, area, &paint)?;
                    me.canvas.restore();
                    me.place();
                    return Ok(());
                }
                match whole {
                    Some(area) => {
                        let mut paint = me.ink(false, STILL)?;
                        paint.set_anti_alias(false);
                        if paint.shader().is_none() && paint.alpha() == 255 && me.state.blend == BlendMode::SrcOver {
                            paint.set_blend_mode(BlendMode::Src);
                        }
                        me.device(|c| { c.draw_irect(area, &paint); });
                    }
                    None => { me.canvas.draw_path(&path, &me.ink(false, me.state.ctm)?); }
                }
                Ok(())
            })?;
        }
        if stroke {
            let edge = f64::from(self.state.width.max(1.) * self.state.miter.max(1.5));
            let b = path.bounds();
            let area = around(self.state.ctm, [
                f64::from(b.left) - edge, f64::from(b.top) - edge, f64::from(b.right) + edge, f64::from(b.bottom) + edge,
            ]);
            self.masked(self::rect(area), |me| me.inked(true, |c, paint| { c.draw_path(&path, paint); }))?;
        }
        if let Some(rule) = self.clip.take() {
            match rect {
                Some(rect) => {
                    let area: IRect = rect.round_out();
                    self.device(|c| { c.clip_irect(area, ClipOp::Intersect); });
                }
                None => {
                    path.set_fill_type(rule);
                    self.canvas.clip_path(&path, ClipOp::Intersect, true);
                }
            }
        }
        Ok(())
    }

    /// Opacity and blending alone.
    fn plain(&self, stroke: bool) -> Paint {
        let mut paint = Paint::default();
        paint.set_anti_alias(true).set_blend_mode(self.state.blend)
            .set_alpha_f(if stroke { self.state.stroke_alpha } else { self.state.alpha });
        paint
    }

    /// The current color or gradient for a canvas with the matrix `under`.
    fn ink(&self, stroke: bool, under: Affine) -> Result<Paint> {
        let mut paint = self.plain(stroke);
        match if stroke { self.state.stroke } else { self.state.fill } {
            Ink::Plain(color) => {
                let alpha = paint.alpha_f();
                paint.set_color(color).set_alpha_f(alpha);
            }
            Ink::Pattern(index) => {
                let Piece::Shade(link, place) = &self.stage.replay.pieces[index] else {
                    return Err(fail("unsupported pattern"));
                };
                let (_, Piece::Ramp(ramp)) = self.follow(*link)? else { return Err(fail("unsupported gradient")) };
                // Without area there is nothing to color.
                if let Some(up) = back(under) {
                    paint.set_shader(gradient(ramp, then(then(place.map(f64::from), self.base), up))?);
                }
            }
        }
        if stroke {
            let [a, b, c, d, ..] = self.state.ctm;
            // Thin lines keep one full pixel instead of fading out.
            let unit = 2. / (a.hypot(b) + c.hypot(d));
            paint.set_style(PaintStyle::Stroke)
                .set_stroke_width(self.state.width.max(unit as f32)).set_stroke_miter(self.state.miter)
                .set_stroke_cap(self.state.cap).set_stroke_join(self.state.join);
            if let Some(dash) = &self.state.dash { paint.set_path_effect(PathEffect::dash(&dash.0, dash.1)); }
        }
        Ok(paint)
    }

    fn tile(&self, ink: Ink) -> Option<&'a Tile> {
        match ink {
            Ink::Pattern(index) => match &self.stage.replay.pieces[index] { Piece::Tile(tile) => Some(tile), _ => None },
            Ink::Plain(_) => None,
        }
    }

    /// Draw strokes or letters in the current matrix with any kind of ink.
    fn inked(&mut self, stroke: bool, draw: impl FnOnce(&Canvas, &Paint)) -> Result<()> {
        let ink = if stroke { self.state.stroke } else { self.state.fill };
        let Some(tile) = self.tile(ink) else {
            draw(self.canvas, &self.ink(stroke, self.state.ctm)?);
            return Ok(());
        };
        // Repeating drawings fill the shape after it was drawn in black.
        let area = self.reach();
        self.layer(area, &self.plain(stroke));
        let before = self.state.clone();
        (self.state.alpha, self.state.stroke_alpha, self.state.blend) = (1., 1., BlendMode::SrcOver);
        (self.state.fill, self.state.stroke) = (Ink::Plain(Color::BLACK), Ink::Plain(Color::BLACK));
        draw(self.canvas, &self.ink(stroke, self.state.ctm)?);
        self.state = before;
        let mut within = Paint::default();
        within.set_blend_mode(BlendMode::SrcIn);
        self.tiles(tile, area, &within)?;
        self.canvas.restore();
        self.place();
        Ok(())
    }

    /// Cover `area` with a repeating drawing.
    fn tiles(&mut self, tile: &'a Tile, area: Rect, paint: &Paint) -> Result<()> {
        let mut area = area;
        if !area.intersect(self.reach()) { return Ok(()) }
        let place = then(tile.matrix.map(f64::from), self.base);
        let up = back(place).ok_or_else(|| fail("flat pattern"))?;
        let (wide, high) = (f64::from(tile.width), f64::from(tile.height));
        let seen = around(up, [area.left, area.top, area.right, area.bottom].map(f64::from));
        let range = |low: f64, high: f64, step: f64| ((low / step + 1e-4).floor(), (high / step - 1e-4).ceil());
        let ((x0, x1), (y0, y1)) = (range(seen[0], seen[2], wide), range(seen[1], seen[3], high));
        let count = (x1 - x0) * (y1 - y0);
        if !(count <= CELLS) { return Err(fail("pattern repeats too often")) }
        let cells = (y0 as i64..y1 as i64).flat_map(|y| (x0 as i64..x1 as i64).map(move |x| (x as f64, y as f64)));
        let cell = around(place, [0., 0., wide, high]);
        let small = count > 4. && (cell[2] - cell[0]) * (cell[3] - cell[1]) < f64::from(area.width() * area.height());
        let over = paint.alpha() < 255 || paint.as_blend_mode() != Some(BlendMode::SrcOver);
        if over { self.layer(area, paint) }
        if small && !upright(place) {
            // Turned cells would show their seams, so one image repeats without any.
            // Twice the resolution keeps it sharp.
            let edge = |x: f64, y: f64, size: f64| (x.hypot(y) * size * 2.).ceil().max(1.);
            let (w, h) = (edge(place[0], place[1], wide), edge(place[2], place[3], high));
            let mut paper = surface(w as i32, h as i32).ok_or_else(|| fail("no memory"))?;
            let state = State::new([w / wide, 0., 0., h / high, 0., 0.]);
            Player::new(paper.canvas(), &mut *self.stage, &tile.sheet, state).run()?;
            let fit = then([wide / w, 0., 0., high / h, 0., 0.], place);
            let smooth = SamplingOptions::new(FilterMode::Linear, MipmapMode::Linear);
            let mut paint = Paint::default();
            paint.set_shader(paper.image_snapshot().to_shader((TileMode::Repeat, TileMode::Repeat), smooth, &matrix(fit)));
            self.device(|c| { c.draw_paint(&paint); });
        } else if small {
            // Cells meet at whole pixels, so a cell has up to four sizes.
            let mut sizes: HashMap<(i32, i32), skia_safe::Image> = HashMap::new();
            for (x, y) in cells {
                let [left, top, right, bottom] =
                    around(place, [x * wide, y * high, (x + 1.) * wide, (y + 1.) * high]).map(f64::round);
                let size = ((right - left) as i32, (bottom - top) as i32);
                if size.0 < 1 || size.1 < 1 { continue }
                let image = match sizes.entry(size) {
                    std::collections::hash_map::Entry::Occupied(known) => known.into_mut(),
                    std::collections::hash_map::Entry::Vacant(empty) => {
                        let mut paper = surface(size.0, size.1).ok_or_else(|| fail("no memory"))?;
                        let fit = [
                            f64::from(size.0) / (cell[2] - cell[0]), 0., 0., f64::from(size.1) / (cell[3] - cell[1]), 0., 0.,
                        ];
                        let ctm = then(then(place, [1., 0., 0., 1., -cell[0], -cell[1]]), fit);
                        Player::new(paper.canvas(), &mut *self.stage, &tile.sheet, State::new(ctm)).run()?;
                        empty.insert(paper.image_snapshot())
                    }
                };
                self.device(|c| { c.draw_image(&*image, (left as i32, top as i32), None); });
            }
        } else {
            for (x, y) in cells {
                let ctm = then([1., 0., 0., 1., x * wide, y * high], place);
                self.nested(&tile.sheet, State::new(ctm), Some([0., 0., tile.width, tile.height]))?;
            }
        }
        if over {
            self.canvas.restore();
            self.place();
        }
        Ok(())
    }

    fn strike(&self) -> Result<&Rc<Strike<'a>>> {
        self.state.font.and_then(|index| self.stage.strikes[index].as_ref()).ok_or_else(|| fail("text without a font"))
    }

    fn show(&mut self) -> Result<()> {
        let strike = self.strike()?.clone();
        let (size, space, rise) = (f64::from(self.state.size), f64::from(self.state.space), f64::from(self.state.rise));
        let [a, b, c, d, e, f] = self.line;
        for item in &self.reader.items {
            let text = match item {
                Item::Number(n) => {
                    self.pen -= f64::from(*n) / 1000. * size;
                    continue;
                }
                Item::Text(range) => &self.reader.strings[range.clone()],
            };
            let mut put = |cid: usize| -> Result<()> {
                let width = *strike.widths.get(cid).ok_or_else(|| fail("letter outside its font"))?;
                self.glyphs.push(cid as u16);
                self.spots.push(Point::new((e + a * self.pen + c * rise) as f32, (f + b * self.pen + d * rise) as f32));
                self.pen += f64::from(width) * size + space;
                Ok(())
            };
            match strike.short {
                Some(first) => for &b in text { put(usize::from(b.wrapping_sub(first)))? },
                None => for pair in text.chunks_exact(2) { put(usize::from(pair[0]) << 8 | usize::from(pair[1]))? },
            }
        }
        Ok(())
    }

    /// Draw the letters collected since the last change of font or color.
    fn flush(&mut self) -> Result<()> {
        if self.glyphs.is_empty() { return Ok(()) }
        let (glyphs, spots) = (std::mem::take(&mut self.glyphs), std::mem::take(&mut self.spots));
        let strike = self.strike()?.clone();
        let (mode, ctm) = (self.state.mode, self.state.ctm);
        let [a, b, c, d, ..] = self.line;
        let typeface = match strike.shapes {
            Shapes::Outlines(ref typeface) => typeface.clone(),
            Shapes::Drawings(list, em) => {
                if mode == 3 { return Ok(()) }
                let size = f64::from(self.state.size / em);
                for (glyph, spot) in glyphs.iter().zip(&spots) {
                    let place = [a * size, b * size, c * size, d * size, f64::from(spot.x), f64::from(spot.y)];
                    let state = State { ctm: then(place, ctm), ..self.state.clone() };
                    self.nested(&list[usize::from(*glyph)], state, None)?;
                }
                return Ok(());
            }
        };
        let mut font = Font::from_typeface(typeface, self.state.size);
        font.set_subpixel(true).set_linear_metrics(true).set_hinting(FontHinting::None).set_edging(Edging::AntiAlias);
        for stroke in [false, true] {
            // 0 fills, 1 strokes, 2 does both, 3 is invisible.
            if mode == 3 || mode == i32::from(!stroke) { continue }
            let area = self.reach();
            self.masked(area, |me| me.inked(stroke, |canvas, paint| {
                if [a, b, c, d] == [1., 0., 0., -1.] {
                    canvas.draw_glyphs_at(&glyphs, &spots[..], (0., 0.), &font, paint);
                    return;
                }
                for (glyph, spot) in glyphs.iter().zip(&spots) {
                    let place = then([a, b, -c, -d, f64::from(spot.x), f64::from(spot.y)], ctm);
                    canvas.set_matrix(&matrix(place).into());
                    canvas.draw_glyphs_at(&[*glyph], &[Point::new(0., 0.)][..], (0., 0.), &font, paint);
                }
                canvas.set_matrix(&matrix(ctm).into());
            }))?;
        }
        Ok(())
    }
}

fn gradient(ramp: &Ramp, place: Affine) -> Result<Shader> {
    let colors: Vec<Color4f> = ramp.stops.iter().map(|(_, [r, g, b])| Color4f::new(*r, *g, *b, 1.)).collect();
    let offsets: Vec<f32> = ramp.stops.iter().map(|(offset, _)| *offset).collect();
    let ends = match ramp.repeat { None => TileMode::Clamp, Some(false) => TileMode::Repeat, Some(true) => TileMode::Mirror };
    let gradient = Gradient::new(Colors::new(&colors, Some(&offsets), ends, None), Interpolation::default());
    let place = Some(&matrix(place));
    match ramp.line {
        Line::Axis([a, b, c, d]) => shaders::linear_gradient(((a, b), (c, d)), &gradient, place),
        Line::Circles([a, b, r, c, d, s]) => shaders::two_point_conical_gradient(((a, b), r), ((c, d), s), &gradient, place),
        Line::Turn([x, y, from, to]) => shaders::sweep_gradient((x, y), (from, to), &gradient, place),
    }.ok_or_else(|| fail("gradient without a size"))
}

fn blending(mode: krilla::blend::BlendMode) -> BlendMode {
    use krilla::blend::BlendMode as From;
    match mode {
        From::Normal => BlendMode::SrcOver,
        From::Multiply => BlendMode::Multiply,
        From::Screen => BlendMode::Screen,
        From::Overlay => BlendMode::Overlay,
        From::Darken => BlendMode::Darken,
        From::Lighten => BlendMode::Lighten,
        From::ColorDodge => BlendMode::ColorDodge,
        From::ColorBurn => BlendMode::ColorBurn,
        From::HardLight => BlendMode::HardLight,
        From::SoftLight => BlendMode::SoftLight,
        From::Difference => BlendMode::Difference,
        From::Exclusion => BlendMode::Exclusion,
        From::Hue => BlendMode::Hue,
        From::Saturation => BlendMode::Saturation,
        From::Color => BlendMode::Color,
        From::Luminosity => BlendMode::Luminosity,
    }
}

fn rgb(c: [f32; 3]) -> Color {
    let [r, g, b] = c.map(|v| (v.clamp(0., 1.) * 255.).round() as u8);
    Color::from_rgb(r, g, b)
}

/// The nearest whole-pixel rectangle that keeps the size, one pixel at least.
fn whole_pixels(r: Rect) -> IRect {
    let side = |low: f32, high: f32| {
        let (mut from, mut to) = (low.floor() as i32, high.ceil() as i32);
        let size = (high - low).ceil() as i32;
        if size < 1 && from == to { to += 1 }
        if to - from > size.max(1) {
            if low - from as f32 > to as f32 - high { from += 1 } else { to -= 1 }
        }
        (from, to)
    };
    let ((left, right), (top, bottom)) = (side(r.left, r.right), side(r.top, r.bottom));
    IRect::new(left, top, right, bottom)
}
