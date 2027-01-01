//! A low-level abstraction over a single content stream.

#[path = "positioned.rs"]
pub(crate) mod positioned;
pub use positioned::PositionedText;

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::Arc;

use float_cmp::approx_eq;
use pdf_writer::types::TextRenderingMode;
use pdf_writer::{BinaryStr, Content, Finish, Name, Ref, TextStr};
use tiny_skia_path::{Path, PathSegment, PathVerb};

use crate::color::rgb;
use crate::configure::ValidationError;
#[cfg(feature = "raster-images")]
use crate::geom::Size;
use crate::geom::{Point, Rect, Transform};
use crate::graphics::color::{Color, ColorSpace};
use crate::graphics::graphics_state::{ExtGState, GraphicsStates};
#[cfg(feature = "raster-images")]
use crate::graphics::image::Image;
use crate::graphics::mask::Mask;
use crate::graphics::paint::{Fill, FillRule, InnerPaint, LineCap, LineJoin, Paint, Stroke};
use crate::graphics::shading_function::{
    GradientProperties, GradientPropertiesExt, ShadingFunction,
};
use crate::graphics::shading_pattern::ShadingPattern;
use crate::graphics::tiling_pattern::TilingPattern;
use crate::graphics::xobject::XObject;
use crate::interchange::tagging::ContentTag;
use crate::num::NormalizedF32;
use crate::resource;
use crate::resource::{Resource, ResourceDictionaryBuilder};
use crate::serialize::{MaybeDeviceColorSpace, SerializeContext};
use crate::stream::Stream;
use crate::text::group::{use_text_spanner, GlyphGroup, GlyphGrouper, GlyphSpan, GlyphSpanner};
use crate::text::type3::ColoredGlyph;
use crate::text::{Font, FontContainer, FontIdentifier, PdfFont, PDF_UNITS_PER_EM};
use crate::text::{Glyph, GlyphId};
use crate::util::{calculate_stroke_bbox, NameExt};

struct HexPair([u8; 2]);

impl pdf_writer::Primitive for HexPair {
    fn write(self, buf: &mut pdf_writer::Buf) {
        const HEX: &[u8; 16] = b"0123456789ABCDEF";
        let [a, b] = self.0;
        buf.extend([b'<', HEX[(a >> 4) as usize], HEX[(a & 15) as usize],
            HEX[(b >> 4) as usize], HEX[(b & 15) as usize], b'>']);
    }
}

pub(crate) struct Decimal<'a>(pub(crate) &'a str);

// Skia emits DeviceRGB operands at four decimal places. Some readers
// truncate before compositing, so preserve that precision for each
// channel. Keep the common achromatic path cheap.
#[inline]
fn print_rgb([r, g, b]: [f32; 3]) -> [f32; 3] {
    let dec = |v: f32| (v * 10000.).round() / 10000.;
    if r == g && g == b {
        return [if r == 0. || r == 1. { r } else { dec(r) }; 3];
    }
    [dec(r), dec(g), dec(b)]
}

impl pdf_writer::Primitive for Decimal<'_> {
    fn write(self, buf: &mut pdf_writer::Buf) { buf.extend(self.0.bytes()); }
}

// Preserve nine significant digits without using PDF-invalid exponents.
pub(crate) fn decimal_f32(value: f32) -> String {
    if value == 0.0 { return String::from("0"); }
    let places = (8 - value.abs().log10().floor() as i32).max(0) as usize;
    format!("{value:.places$}")
}

// Use one token for a sheet edge in the page dictionary, clip and
// coordinate flip. Matching f32 values alone is insufficient for Poppler.
pub(crate) fn print_edge(pt: f32) -> String {
    let exponent = ((pt.to_bits() >> 23) as i32 - 126) as f64;
    let mut places = 8 - (exponent * std::f64::consts::LOG10_2).floor() as i32;
    if (pt as f64 * 10_f64.powi(places)).round() >= 10. * (1 << 24) as f64 {
        places += 1;
    }
    let places = places.max(0) as usize;
    format!("{pt:.places$}")
}

#[derive(Default)]
struct PrintPen {
    cid: bool,
    fractional_cid: bool,
    next_origin: Option<(f32, f32)>,
    fixed_advances: bool,
    fixed: i64,
    previous: Option<(f32,f32)>,
}

#[derive(Clone, Copy, PartialEq)]
enum PaintUnits {
    Points,
    Css,
    Device,
    Stitched,
    Sideways(f32, f32),
    Scroll(f32, f32),
    Translated(f32, f32),
    ImageDevice([f32; 6]),
}

// A page clip can include its exact top-level paint matrix. All other
// transforms remain inside the operation's private graphics state.
#[derive(Clone, Copy, PartialEq)]
enum DeviceScope {
    Closed,
    Device,
    Css,
    Stitched,
}

struct PrintGrid {
    start: f32,
    local_y: f32,
    matrix: String,
    inner_matrix: String,
    scroll: Option<(f32, f32)>,
    translated: Option<(f32, f32)>,
}

// Batch a horizontal move and show without changing the exact operand
// spelling. Only memoize fractional advances, leaving integer limits and
// literal string accounting to pdf-writer on every invocation.
struct CidStep<'a> {
    advance: f32,
    cid: u16,
    steps: &'a mut StepCache,
}

impl pdf_writer::Primitive for CidStep<'_> {
    fn write(self, buf: &mut pdf_writer::Buf) {
        write_horizontal_step(buf, self.steps, self.advance, false);
        buf.extend(b"\n");
        BinaryStr(&self.cid.to_be_bytes()).write(buf);
    }
}

// A reverse run is safe to replace only when its clusters tile a
// single nonempty source range. Do not infer intervening characters
// across font changes, bidi boundaries or omitted content.
fn descending_cluster_text<'a>(glyphs: &[impl Glyph], text: &'a str) -> Option<&'a str> {
    let mut previous = glyphs.first()?.text_range();
    let end = previous.end;
    if previous.is_empty() || previous.start <= glyphs.last()?.text_range().start {
        return None;
    }
    for glyph in &glyphs[1..] {
        let next = glyph.text_range();
        if next != previous && (next.is_empty() || next.end != previous.start) {
            return None;
        }
        previous = next;
    }
    text.get(previous.start..end)
}

fn known_cids(fonts: &FontContainer, glyphs: &[impl Glyph], text: &str, cids: &mut [u16]) -> bool {
    debug_assert_eq!(glyphs.len(), cids.len());
    let cid = fonts.cid_font();
    // The dense table can already cover an entire one-byte run. Validate
    // the current mapping, glyph ID and contiguous cluster ranges together.
    // Any miss uses the ordinary lookup below to populate missing entries.
    if let Some(lookup) = cid.ascii_entries().filter(|_| glyphs.len() == text.len()) {
        let covered = glyphs.iter().zip(text.bytes()).zip(cids.iter_mut()).enumerate()
            .all(|(i, ((g, b), dst))| {
                let Some(entry) = lookup.get(b as usize) else { return false };
                let pair = entry.get();
                if pair == 0 || pair >> 16 != g.glyph_id().to_u32()
                    || g.text_range() != (i..i + 1)
                    || g.y_offset(1.) != 0. || g.y_advance(1.) != 0.
                {
                    return false;
                }
                *dst = pair as u16;
                true
            });
        if covered { return true; }
    }
    let mut end = 0;
    glyphs.iter().zip(cids.iter_mut()).all(|(g, slot)| {
        let r = g.text_range();
        if g.glyph_id().to_u32() > u16::MAX as u32 || r.start < end || r.is_empty() || g.y_offset(1.) != 0. || g.y_advance(1.) != 0. {
            return false;
        }
        end = r.end;
        if r.len() == 1 {
            let Some(&b) = text.as_bytes().get(r.start) else { return false };
            if let Some(id) = cid.verified_ascii(g.glyph_id(), b) {
                *slot = id;
                return true;
            }
            return false;
        }
        cid.get_cid(g.glyph_id()).is_some_and(|id| {
            *slot = id;
            id != 0 && cid.get_codepoints(id).is_some_and(|s| text.get(r) == Some(s))
        })
    })
}

fn binary_em(font: &Font) -> bool {
    (font.units_per_em() as u32).is_power_of_two()
}

/// What interrupts a string before the glyph at an index.
#[derive(Clone, Copy)]
enum Jump {
    /// A new line origin, relative to the previous one.
    Move(f32),
    /// A correction inside the same show, in thousandths of an em.
    Adjust(f32),
}
type Jumps = smallvec::SmallVec<[(usize, Jump); 4]>;

struct Nominal {
    /// Pen of the last glyph.
    last: f32,
    /// Right edge of the widest reaching advance.
    reach: f32,
}

// Fonts with a power-of-two em show whole strings with their own widths.
// Follow the ordinary writer: a 16.16 pen that moves the line wherever the
// widths miss it, or TJ corrections once the shaper has offset a glyph.
fn nominal_run(
    glyphs: &[impl Glyph], cids: &[u16], font: &Font, widths: &[f32], size: f32, x: f32,
    text: &str, jumps: &mut Jumps,
) -> Option<Nominal> {
    let em = font.units_per_em();
    let mut run = Nominal { last: 0., reach: 0. };
    if glyphs.iter().any(|g| g.x_advance(1.) < 0.) {
        return None;
    }
    if glyphs.iter().all(|g| g.x_offset(1.) == 0.) {
        let stepped = (size * 65536. / em).fract() != 0.;
        let mut pen = 0i64;
        let mut reset = false;
        let mut previous = 0.;
        for (index, (g, &cid)) in glyphs.iter().zip(cids).enumerate() {
            run.last = pen as f32 / 65536.;
            if reset {
                jumps.push((index, Jump::Move(run.last - previous)));
                previous = run.last;
            }
            let width = widths[cid as usize] / em;
            let unit = g.x_advance(1.);
            let base = width * em;
            let kern = unit * em - base;
            let advance = if kern.abs() > 0.5 && (kern - kern.round()).abs() < 0.001
                && base.fract() == 0. && unit > 0.
            {
                let factor = size * 65536. / em;
                ((base * factor).trunc() + (kern.round() * factor).round()) / 65536.
            } else {
                (g.x_advance(size) * 65536.).trunc() / 65536.
            };
            run.reach = run.reach.max(run.last + width * size);
            reset = stepped || ((unit - width) * PDF_UNITS_PER_EM).abs() > 0.001;
            pen += (advance * 65536.) as i64;
        }
        return Some(run);
    }
    let (mut pen, mut origin, mut adjustment) = (x, x, 0.);
    let mut previous_space = false;
    for (index, (g, &cid)) in glyphs.iter().zip(cids).enumerate() {
        let scale = |v: f32| v * PDF_UNITS_PER_EM;
        let width = Some(widths[cid as usize]).filter(|w| *w != 0.)
            .or_else(|| font.advance_width(g.glyph_id()));
        let space = text.as_bytes().get(g.text_range().start) == Some(&b' ');
        let offset = scale(g.x_offset(1.));
        adjustment += offset;
        if !approx_eq!(f32, adjustment, 0., epsilon = 0.001) {
            jumps.push((index, if offset == 0. && pen > origin && (previous_space || space) {
                let step = pen - origin;
                origin = pen;
                Jump::Move(step)
            } else {
                Jump::Adjust(-(adjustment / PDF_UNITS_PER_EM * PDF_UNITS_PER_EM))
            }));
            adjustment = 0.;
        }
        run.last = pen - x;
        if let Some(width) = width {
            adjustment += scale(g.x_advance(1.)) - scale(width / em);
            run.reach = run.reach.max(run.last + g.x_offset(size) + width / em * size);
        }
        previous_space = space;
        adjustment -= offset;
        pen += g.x_advance(size);
    }
    Some(run)
}

fn show_nominal(content: &mut Content, ids: &[u16], jumps: &[(usize, Jump)], short: bool) {
    struct Part<'a>(&'a [u16], &'a [(usize, Jump)], usize, bool);
    impl pdf_writer::Primitive for Part<'_> {
        fn write(self, buf: &mut pdf_writer::Buf) {
            let Self(ids, jumps, mut start, short) = self;
            let mut string = |buf: &mut pdf_writer::Buf, ids: &[u16]| {
                if short {
                    ShortCodes(ids, u64::MAX).write(buf);
                } else {
                    EncodedSequence(ids, u64::MAX).write(buf);
                }
            };
            if jumps.is_empty() {
                return string(buf, ids);
            }
            buf.extend(b"[");
            let base = start;
            for &(end, jump) in jumps {
                if end > start {
                    string(buf, &ids[start - base..end - base]);
                }
                if let Jump::Adjust(amount) = jump {
                    amount.write(buf);
                }
                start = end;
            }
            string(buf, &ids[start - base..]);
            buf.extend(b"]");
        }
    }
    let (mut start, mut at) = (0, 0);
    loop {
        let stop = jumps[at..].iter().position(|j| matches!(j.1, Jump::Move(_))).map(|i| i + at);
        let end = stop.map_or(ids.len(), |i| jumps[i].0);
        let inner = &jumps[at..stop.unwrap_or(jumps.len())];
        content.before_string();
        let part = Part(&ids[start..end], inner, start, short);
        if inner.is_empty() {
            content.show_delimited(part);
        } else {
            content.show_array(part);
        }
        let Some(i) = stop else { return };
        let Jump::Move(step) = jumps[i].1 else { unreachable!() };
        content.op("Td").operand(step).operand(0);
        (start, at) = (end, i + 1);
    }
}

fn print_size(size: f32) -> f32 {
    let nearest = (size * 100.).round() / 100.;
    if (nearest - size).abs() <= size * f32::EPSILON { nearest } else { size }
}

// Recover integral design widths before scaling. Computing px/em first
// can cross a 16.16 truncation boundary.
#[inline]
fn print_step(g: &impl Glyph, size: f32, em: f32) -> i64 {
    let raw = g.x_advance(1.) * em;
    let px = if (raw - raw.round()).abs() < 0.001 {
        (raw.round() as f64 * size as f64 / em as f64) as f32
    } else {
        g.x_advance(size)
    };
    (px * 65536.).trunc() as i64
}

// Parley rounds GPOS adjustments separately from the nominal callback.
// Reconstruct that split for integral design advances at the print size.
// Fractional advances, including tracking, keep the ordinary print path.
#[inline]
fn row_step(g: &impl Glyph, size: f32, em: f32, face: Option<&Font>) -> Option<i64> {
    let face = face?;
    if em != PDF_UNITS_PER_EM || face.units_per_em() != em
        || !face.variation_coordinates().is_empty()
    {
        return None;
    }
    let raw = g.x_advance(1.) * em;
    let nominal = face.advance_width(g.glyph_id())?;
    if nominal.fract() != 0. || nominal <= 0. || raw <= 0.
        || (raw - raw.round()).abs() >= 0.001
    {
        return None;
    }
    let scaled = (nominal as f64 * size as f64 / 1000.) as f32;
    let adjustment = (raw.round() - nominal) * (size * 65536.).trunc() / 1000.;
    Some((scaled * 65536.).trunc() as i64 + adjustment.round() as i64)
}

// Both the ordinary writer and a deferred band must position the same
// validated horizontal run. Convert the fixed pen and GPOS offset separately.
#[inline]
fn horizontal_steps(
    glyphs: &[impl Glyph], moves: &mut [f32], size: f32, em: f32, mut cursor: Option<&mut f32>,
    row_face: Option<&Font>,
) -> (i64, f32, f32) {
    let mut fixed = 0i64;
    let mut previous = 0.;
    let mut right = 0.0f32;
    for (slot, g) in moves.iter_mut().zip(glyphs) {
        let offset = (g.x_offset(size) * 65536.).round() as i64;
        let origin = (fixed as f32 + offset as f32) / 65536.;
        *slot = origin - previous;
        previous = origin;
        right = right.max(origin);
        fixed += row_step(g, size, em, row_face)
            .unwrap_or_else(|| print_step(g, size, em));
        if let Some(x) = &mut cursor {
            **x += g.x_advance(size);
        }
    }
    (fixed, previous, right)
}

// A PDF text line matrix uses Td at every explicitly positioned CID.
// Batch encoding those instructions preserves the exact decimal operands.
// Using one nominal Tj for the run would accumulate the font's /W widths.
#[derive(Clone, Copy, Default)]
struct EncodedStep {
    key: u32,
    len: u8,
    bytes: [u8; 27],
}

type StepCache = [EncodedStep; 64];

// Both serializers use the same exact decimal token. A run also needs the
// previous text-show operator. Only the spelling is cached, never the pen,
// the CID, or the PDF text state. Collisions simply reformat the operand.
#[inline]
fn write_horizontal_step(buf: &mut pdf_writer::Buf, steps: &mut StepCache, advance: f32, run: bool) {
    use pdf_writer::Primitive;
    let key = advance.to_bits();
    let entry = &mut steps[(key.wrapping_mul(0x9e3779b9) >> 26) as usize];
    if entry.key == key && entry.len > 0 {
        let offset = if run { 0 } else { 3 };
        buf.extend(&entry.bytes[offset..entry.len as usize]);
        return;
    }
    if run { buf.extend(b"Tj\n"); }
    let start = buf.as_slice().len();
    GlyphNumber(advance).write(buf);
    buf.extend(b" 0 Td");
    let bytes = &buf.as_slice()[start..];
    // Integers always go through pdf-writer's limits accounting.
    if advance.trunc() != advance && bytes.len() + 3 <= entry.bytes.len() {
        entry.bytes[..3].copy_from_slice(b"Tj\n");
        entry.bytes[3..3 + bytes.len()].copy_from_slice(bytes);
        entry.key = key;
        entry.len = (bytes.len() + 3) as u8;
    }
}


// Each TJ carries a single string. A trailing number moves only the
// text pen. Td still
// advances from the last *line* origin, so it must include the steps
// skipped since that anchor.
#[derive(Clone, Copy, PartialEq)]
struct RunOrigin {
    x: f32,
    relative: f32,
    size: f32,
}

// The selected PDF font resource determines the byte width for every
// operand, including the strings inside TJ arrays. Keep this in the
// cached program key: a growing subset can outlive its compact CMap.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RunEncoding {
    Identity,
    Compact,
}

impl RunEncoding {
    #[inline]
    fn write_single(self, cid: u16, buf: &mut pdf_writer::Buf) {
        match self {
            Self::Identity => pdf_writer::Primitive::write(HexPair(cid.to_be_bytes()), buf),
            Self::Compact => buf.extend([b'(', crate::text::short_code(cid), b')']),
        }
    }
}

struct AdjustedRun<'a> {
    ids: &'a [u16],
    moves: &'a [f32],
    join: u64,
    encoding: RunEncoding,
    adjustments: [Option<i32>; 64],
}

impl<'a> AdjustedRun<'a> {
    fn plan(
        ids: &'a [u16],
        moves: &'a [f32],
        widths: &[f32],
        em: f32,
        origin: RunOrigin,
    ) -> Option<Self> {
        let mut run = Self::adjusted(ids, moves, widths, em, origin);
        if em == PDF_UNITS_PER_EM {
            // SkPDFDevice::writeGlyph accumulates scaled advances from the
            // last Td. Multiplying the width before dividing is not equivalent.
            // Keep the original Td on any mismatch or required TJ correction.
            let scale = origin.size / em;
            let mut natural = 0.;
            let mut pen = 0.;
            for (i, &step) in moves.iter().skip(1).enumerate() {
                natural += widths[ids[i] as usize] * scale;
                pen += step;
                if step > 0. && pen == natural
                    && run.as_ref().is_none_or(|r| r.adjustments[i].unwrap_or(0) == 0)
                {
                    let r = run.get_or_insert_with(|| Self {
                        ids, moves, encoding: RunEncoding::Identity, join: 0, adjustments: [None; 64],
                    });
                    r.join |= 1 << i;
                } else {
                    natural = 0.;
                    pen = 0.;
                }
            }
        }
        run
    }

    fn adjusted(
        ids: &'a [u16],
        moves: &'a [f32],
        widths: &[f32],
        em: f32,
        origin: RunOrigin,
    ) -> Option<Self> {
        let RunOrigin { x, relative, size } = origin;
        let (num, den, _) = GlyphNumber(size).magnitude()?;
        let printed_size = num / den;
        if !(1.0..=64.).contains(&size) || printed_size as f32 != size {
            return None;
        }
        let mut result = Self { ids, moves, encoding: RunEncoding::Identity, join: 0, adjustments: [None; 64] };
        let mut offset = 0.;
        let mut line = 0.;
        let mut wide = 0.;
        let mut printed_line = 0.;
        let mut count = 0;
        for (i, &step) in moves.iter().skip(1).enumerate() {
            let next = offset + step;
            // Keep the entire relative and absolute trajectory in the
            // region where 16.16 coordinates fit a binary32 mantissa.
            if !(step > 0.)
                || (step * 65536.).fract() != 0.
                || x.abs().max(relative.abs()) + next >= 256.
            {
                return None;
            }
            let w = widths[ids[i] as usize] / em * PDF_UNITS_PER_EM;
            // A correction is expressed in thousandths of text space.
            // Search only on admission to the bounded phrase cache. Try
            // shorter decimal spellings first, then both neighboring
            // 1e-5 values. Every spelling must pass the same pen checks.
            let correction = (w as f64 - step as f64 * 1000. / printed_size) * 100_000.;
            let check = |units: i32| {
                let printed = units as f64 / 100_000.;
                let k = printed as f32;
                // PDFium applies the nominal width, then separately subtracts
                // the adjustment. Some readers scale the width first.
                let width = w * size / 1000.;
                let adjust = k * size / 1000.;
                let scaled = (w * 0.001) * size;
                let scaled_k = (k * 0.001) * size;
                let exact = |pen: f32| {
                    (pen + width) - adjust == pen + step && (pen + scaled) - scaled_k == pen + step
                };
                let end = wide + (w as f64 - printed) * printed_size / 1000.;
                if w > 0.
                    && w.fract() == 0.
                    && printed.abs() <= 100.
                    && exact(offset)
                    && exact(x + offset)
                    && exact(relative + offset)
                    && (end - next as f64).abs() < 0.5 / 65536.
                {
                    Some((units, end))
                } else {
                    None
                }
            };
            let nearest = correction.round();
            let neighbor = if nearest < correction { nearest + 1. } else { nearest - 1. };
            let candidate = [100_000., 10_000., 1_000., 100., 10.]
                .into_iter()
                .map(|scale| ((correction / scale).round() * scale) as i32)
                .chain([nearest as i32, neighbor as i32])
                .find_map(check);
            if let Some((units, end)) = candidate {
                result.adjustments[i] = Some(units);
                wide = end;
                count += 1;
            } else {
                let distance = next - line;
                let (n, d, _) = GlyphNumber(distance).magnitude()?;
                if (n / d) as f32 != distance {
                    return None;
                }
                printed_line += n / d;
                if (printed_line - next as f64).abs() >= 0.5 / 65536. {
                    return None;
                }
                line = next;
                wide = printed_line;
            }
            offset = next;
        }
        (count > 0).then_some(result)
    }
}

struct CidSpan<'a>(&'a [u16], RunEncoding);

impl pdf_writer::Primitive for CidSpan<'_> {
    fn write(self, buf: &mut pdf_writer::Buf) {
        if self.1 == RunEncoding::Compact {
            buf.extend([b'(']);
            buf.extend(self.0.iter().copied().map(crate::text::short_code));
            buf.extend([b')']);
        } else if let [id] = self.0 {
            LiteralCid(id.to_be_bytes()).write(buf);
        } else {
            EncodedSequence(self.0, u64::MAX).write(buf);
        }
    }
}

struct LiteralCid([u8; 2]);

impl pdf_writer::Primitive for LiteralCid {
    fn write(self, buf: &mut pdf_writer::Buf) {
        if self.0.iter().any(|b| matches!(b, b'(' | b')' | b'\\' | b'\r' | b'\n')) {
            HexPair(self.0).write(buf);
        } else {
            buf.extend([b'(', self.0[0], self.0[1], b')']);
        }
    }
}

impl pdf_writer::Primitive for AdjustedRun<'_> {
    fn write(self, buf: &mut pdf_writer::Buf) {
        let mut line = 0.;
        let mut pen = 0.;
        let mut start = 0;
        for (i, &step) in self.moves.iter().skip(1).enumerate() {
            pen += step;
            if self.join & (1 << i) != 0 {
                continue;
            }
            let part = CidSpan(&self.ids[start..=i], self.encoding);
            start = i + 1;
            if let Some(units) = self.adjustments[i] {
                if units != 0 {
                    buf.extend([b'[']);
                }
                part.write(buf);
                if units == 0 {
                    buf.extend(b"Tj");
                } else {
                    if units.abs() < 100_000 {
                        if units < 0 {
                            buf.extend([b'-']);
                        }
                        buf.extend([b'.']);
                        let mut rem = units.abs();
                        let mut divisor = 10_000;
                        while rem != 0 {
                            buf.extend([b'0' + (rem / divisor) as u8]);
                            rem %= divisor;
                            divisor /= 10;
                        }
                    } else {
                        MicroUnits(units * 10).write(buf);
                    }
                    buf.extend(b"]TJ");
                }
            } else {
                part.write(buf);
                buf.extend(b"Tj\n");
                GlyphNumber(pen - line).write(buf);
                buf.extend(b" 0 Td");
                line = pen;
            }
        }
        CidSpan(&self.ids[start..], self.encoding).write(buf);
    }
}

// Cache encoded operands, never a text object or its graphics state.
// This key includes the actual assigned CIDs and all pen movements.
// TJ depends on font widths, size and the two starting pens.
pub(crate) struct Phrase {
    repeats: u16,
    form: Option<Box<CellForm>>,
    encoding: RunEncoding,
    font: Font,
    origin: Option<RunOrigin>,
    ids: Box<[u16]>,
    moves: Box<[f32]>,
    content: Content,
}

struct CellForm {
    shift: f32,
    base: f32,
    dictionary: pdf_writer::Ref,
    form: resource::RowForm,
    call: Content,
}

impl Phrase {
    fn slot(ids: &[u16]) -> usize {
        ((ids[0] as usize * 7) ^ ids[1] as usize ^ ids.len()) & 15
    }

    // Reuse only an already encoded, explicitly positioned sequence.
    // The outer font and spacing stay live across ET/BT. A form establishes
    // its own font, spacing, rise and horizontal pen.
    #[allow(clippy::too_many_arguments)]
    fn form<'a>(
        sc: &'a mut SerializeContext, font: &Font, ids: &[u16], moves: &[f32],
        size: f32, shift: f32, x: f32, base: f32, reference: pdf_writer::Ref,
    ) -> Option<&'a CellForm> {
        let index = Self::slot(ids);
        let rows = sc.row_forms.as_mut()?;
        let entry = rows.phrases[index].as_mut()?;
        let origin = RunOrigin { x, relative: x - base, size };
        if entry.encoding != RunEncoding::Compact || entry.ids.as_ref() != ids
            || entry.moves.as_ref() != moves || entry.origin != Some(origin)
            || entry.font != *font || entry.content.position() < 112
        {
            return None;
        }
        if entry.form.is_some() {
            let cached = sc.row_forms.as_ref()?.phrases[index].as_ref()?.form.as_deref()?;
            return (cached.shift == shift && cached.base == base).then_some(cached);
        }
        // A few isolated occurrences normally compress well inline. Wait
        // for sustained reuse before adding a font dictionary and stream.
        entry.repeats = entry.repeats.saturating_add(1);
        if entry.repeats < 12 || !rows.large_row_stream || !rows.stitched {
            return None;
        }
        let mut inner = Content::with_capacity(entry.content.position() + 128);
        inner.transform([0.1875, 0., 0., 0.1875, shift * 0.1875, 0.]);
        inner.begin_text();
        inner.op("Tf").operand(Name(b"f0")).operand(GlyphNumber(size));
        inner.op("Tm").operand(Decimal("1 0 0 -1")).operand(GlyphNumber(base)).operand(0);
        inner.op("Td").operand(GlyphNumber(x - base)).operand(0);
        inner.op("Tc").operand(0);
        inner.op("Ts").operand(0);
        inner.append_balanced(&entry.content);
        inner.end_text();
        let data = inner.finish();
        sc.register_limits(data.limits());
        let bbox = pdf_writer::Rect::new(-512., -512., 512., 512.);
        let (dict, form) = sc.add_row_form(data.into_vec(), bbox, Box::new([reference]))?;
        // Express the local coordinates at one quarter of the point scale.
        // A power-of-two change of units keeps the original horizontal
        // transform inside the form and preserves extraction across Do.
        // Keeping the full reciprocal matters to double-precision readers.
        let mut call = Content::with_capacity(80);
        call.end_text();
        call.save_state();
        call.op("cm").operand(Decimal("5.333333333333333 0 0 5.333333333333333"))
            .operand(-shift).operand(0);
        call.x_object(Name(&resource::row_name(form.index)));
        call.restore_state();
        call.begin_text();
        let rows = sc.row_forms.as_mut()?;
        rows.has_cell_forms = true;
        let entry = rows.phrases[index].as_mut()?;
        entry.form = Some(Box::new(CellForm { shift, base, dictionary: dict, form, call }));
        entry.form.as_deref()
    }
}

struct HorizontalRun<'a> {
    encoding: RunEncoding,
    counter_cuts: Option<&'a mut Vec<usize>>,
    steps: &'a mut StepCache,
    moves: &'a [f32],
    cids: &'a [u16],
}

impl HorizontalRun<'_> {
    fn show(
        self,
        dst: &mut Content,
        forms: Option<&mut crate::serialize::RowForms>,
        font: &Font,
        widths: &[f32],
        origin: Option<RunOrigin>,
    ) {
        if let Some(forms) = forms.filter(|_| self.cids.len() >= 5) {
            let i = Phrase::slot(self.cids);
            let entry = &mut forms.phrases[i];
            if let Some(hit) = entry {
                if hit.encoding == self.encoding
                    && hit.ids.as_ref() == self.cids
                    && hit.moves.as_ref() == self.moves
                    && hit.origin == origin
                    && hit.font == *font
                {
                    dst.append_balanced(&hit.content);
                    return;
                }
            } else {
                let mut content = Content::with_capacity(self.cids.len() * 32);
                let encoding = self.encoding;
                let ids = self.cids.into();
                let moves = self.moves.into();
                if let Some(mut run) = origin.and_then(|o| {
                    AdjustedRun::plan(self.cids, self.moves, widths, font.units_per_em(), o)
                }) {
                    run.encoding = encoding;
                    content.op("Tj").operand(run);
                } else {
                    content.op("Tj").operand(self);
                }
                dst.append_balanced(&content);
                *entry = Some(Phrase {
                    repeats: 0, form: None, encoding, ids, moves, content, origin, font: font.clone(),
                });
                return;
            }
        }
        dst.op("Tj").operand(self);
    }
}

impl pdf_writer::Primitive for HorizontalRun<'_> {
    fn write(self, buf: &mut pdf_writer::Buf) {
        let Some((&first, rest)) = self.cids.split_first() else { return };
        let mut cuts = self.counter_cuts;
        self.encoding.write_single(first, buf);
        for (&advance, &cid) in self.moves[1..].iter().zip(rest) {
            // Each cached or fresh step starts with Tj and a newline.
            // Split only after that complete operator. Keep the following
            // move and the next glyph in the same segment.
            if let Some(out) = cuts.as_deref_mut() {
                out.push(buf.as_slice().len() + b"Tj\n".len());
            }
            write_horizontal_step(buf, self.steps, advance, true);
            self.encoding.write_single(cid, buf);
        }
    }
}

struct ShortCodes<'a>(&'a [u16], u64);
impl pdf_writer::Primitive for ShortCodes<'_> {
    #[inline]
    fn write(self, buf: &mut pdf_writer::Buf) {
        // Ordinary fixed-pitch cells often need a separate show at every
        // glyph. Patch a short command tape, then append the span once.
        // The surrounding content writer supplies the final Tj.
        if self.0.len() <= 16 {
            // For a fully anchored cell the program is constant except for
            // one byte per glyph. Patch just the operands and write once.
            let n = self.0.len();
            if self.1 == 1 << (n - 1) {
                let mut tape = *b"( )Tj( )Tj( )Tj( )Tj( )Tj( )Tj( )Tj( )Tj( )Tj( )Tj( )Tj( )Tj( )Tj( )Tj( )Tj( )Tj";
                for (slot, &cid) in tape.chunks_exact_mut(5).zip(self.0) {
                    slot[1] = crate::text::short_code(cid);
                }
                buf.extend(&tape[..n * 5 - 2]);
                return;
            }
            // Copy each literal and its candidate separator in one pass.
            // An accepted join overwrites that separator on the next step.
            let mut tape = [0; 1 + 16 * 5];
            tape[0] = b'(';
            let mut at = 1;
            let mut mask = self.1;
            for &id in self.0 {
                tape[at..at + 5].copy_from_slice(&[
                    crate::text::short_code(id), b')', b'T', b'j', b'(',
                ]);
                at += 5 - (mask as usize & 1) * 4;
                mask >>= 1;
            }
            // The final bit is set, leaving the closing parenthesis at at.
            buf.extend(&tape[..=at]);
            return;
        }
        let mut mask = self.1;
        buf.extend([b'(']);
        for &cid in self.0 {
            let b = crate::text::short_code(cid);
            if mask & 1 != 0 {
                buf.extend([b]);
            } else {
                buf.extend([b, b')', b'T', b'j', b'(']);
            }
            mask >>= 1;
        }
        buf.extend(b")");
    }
}

#[test]
fn anchored_short_code_tapes_match_individual_shows() {
    // Exercise both sides of the fixed tape cutoff, all code values
    // and the largest run mask.
    for count in [2, 3, 7, 15, 16, 17, 32, 64] {
        for first in 0..crate::text::SHORT_CAPACITY {
            let ids: Vec<_> = (first..first + count)
                .map(|v| (v % crate::text::SHORT_CAPACITY) as u16)
                .collect();
            let mut program = pdf_writer::Content::new();
            program.show_delimited(ShortCodes(&ids, 1u64 << (count - 1)));
            let expected: Vec<_> = ids.iter().flat_map(|&id| {
                [b'(', 0x80 + id as u8, b')', b'T', b'j']
            }).collect();
            assert_eq!(program.finish().as_slice(), expected);
        }
    }
}

// A set bit keeps the literal open after that CID. The last bit
// is always set so the caller can append the final Tj exactly once.
// Escape each byte independently, including CR/LF normalization.
struct EncodedSequence<'a>(&'a [u16], u64);
impl pdf_writer::Primitive for EncodedSequence<'_> {
    #[inline]
    fn write(self, buf: &mut pdf_writer::Buf) {
        const ESC: u128 = (1 << 10) | (1 << 13) | (1 << 40) | (1 << 41) | (1 << 92);
        let mut mask = self.1;
        buf.extend([b'(']);
        for &cid in self.0 {
            if cid >= 128 || ESC & (1 << cid) != 0 {
                for b in cid.to_be_bytes() {
                    match b {
                        10 => buf.extend(b"\\n"),
                        13 => buf.extend(b"\\r"),
                        b'(' | b')' | b'\\' => buf.extend([b'\\', b]),
                        _ => buf.extend([b]),
                    }
                }
                if mask & 1 == 0 {
                    buf.extend(b")Tj(");
                }
            } else if mask & 1 != 0 {
                buf.extend([0, cid as u8]);
            } else {
                buf.extend([0, cid as u8, b')', b'T', b'j', b'(']);
            }
            mask >>= 1;
        }
        buf.extend(b")");
    }
}

// PDFium infers text direction from the distribution of text boxes.
// Joining even a geometrically exact pair can change extraction on sparse
// layouts. Require four well-separated rows with substantial horizontal
// coverage before considering any pairs. This is a conservative screen.
#[derive(Default)]
struct Strips {
    base: f32,
    end: f32,
    width: f32,
    size: f32,
    lines: u8,
}
impl Strips {
    fn observe(&mut self, sheet: f32, x: f32, y: f32, w: f32, size: f32) {
        let dy = y - self.base;
        if dy.abs() > size * 0.5 {
            if dy >= self.size * 2. && self.width * 0.75 * dy > sheet * self.size {
                self.lines += 1;
            } else {
                self.lines = 0;
            }
            self.base = y;
            self.size = size;
            self.end = x;
            self.width = 0.;
        }
        self.width += (x + w - x.max(self.end)).max(0.);
        self.end = self.end.max(x + w);
        self.size = self.size.max(size);
    }
}

// A reader applies the font width and Tc separately at every glyph.
// A single advance can equal the shaped step, yet a sequence may drift
// when the addition to a nonzero local pen rounds before Tc is applied.
#[derive(Clone, Copy, PartialEq)]
struct TextAdvance {
    step: f32,
    nominal: f32,
    spacing: f32,
}

impl TextAdvance {
    #[inline]
    fn next(self, pen: f32) -> f32 {
        (pen + self.nominal) + self.spacing
    }
}

#[test]
fn equal_first_advances_can_diverge_inside_a_string() {
    // Both fonts reach the same 16.16 step with one glyph. At the 23rd
    // glyph the nominal width crosses a binary32 half-way point before
    // the spacing correction. The run needs a fresh placement anchor.
    let step = 6. + 1. / 65536.;
    let a = TextAdvance { step, nominal: step, spacing: 0. };
    let b = TextAdvance { step, nominal: step + 1. / 131072., spacing: -1. / 131072. };
    let mut pen = 0.;
    for _ in 0..22 {
        assert_eq!(a.next(pen), b.next(pen));
        pen = a.next(pen);
    }
    assert_ne!(a.next(pen), b.next(pen));
    assert!(a != b);
}

#[derive(Clone, Copy, PartialEq)]
struct CellKey {
    sheet: f32,
    x: f32,
    shift: f32,
    size: f32,
    advance: TextAdvance,
}

// A cell is a series of candidate text-show boundaries. At a given
// snapped column origin most extensions fail the matrix test immediately.
// Store the surviving edges densely, rather than spending one bit per
// (start, length) pair. A full plan falls back to explicit shows for any
// uncovered suffix. The live subset supplies the ink bounds for each CID.
pub(crate) struct CellPlan {
    font: Font,
    key: CellKey,
    limit: usize,
    starts: u64,
    offsets: [u8; 64],
    known: u64,
    ink: u64,
    accepts: [u64; 64],
}

// Geometry in text and page space must already be identical. At the two
// high-resolution probes also require identical device-space floats. For
// smaller type at screen resolutions, allow only differences that keep
// both the fine pixel phase and the LCD subpixel unchanged. This is an
// admission test only. It never rounds a coordinate in the PDF.
#[inline]
fn same_device_pen(left: f32, right: f32, em: f32, screen: bool) -> bool {
    left == right
        || (screen
            && em < 48.
            && (left * 256.).floor() == (right * 256.).floor()
            && (left * 256.).round() == (right * 256.).round()
            && (left * 3.).floor() == (right * 3.).floor()
            && (left * 3.).round() == (right * 3.).round())
}

#[test]
fn joins_preserve_screen_phase_and_print_coordinates() {
    let x = 24.125_f32;
    let nearby = f32::from_bits(x.to_bits() + 1);
    assert!(same_device_pen(x, x, 62., false));
    assert!(same_device_pen(x, nearby, 16., true));
    assert!(!same_device_pen(x, nearby, 16., false));
    assert!(!same_device_pen(x, nearby, 48., true));

    // Cross a fine-grid edge, the half step and an LCD third.
    for edge in [24.125_f32, 24.125 + 1. / 512., 24. + 1. / 3.] {
        let before = f32::from_bits(edge.to_bits() - 2);
        let after = f32::from_bits(edge.to_bits() + 2);
        assert!(!same_device_pen(before, after, 16., true));
    }
}

impl CellPlan {
    #[inline(never)]
    fn compile(key: CellKey, font: &Font, limit: usize) -> Self {
        let CellKey { sheet, x, shift, size, advance } = key;
        let step = advance.step;
        let scale = 0.23999999 * 3.125_f32;
        let tx = (shift * 3.125) * 0.23999999;
        let positions = [96., 144., 300., 600.]
            .map(|dpi| (f64::from(sheet) * (dpi / 72.)).ceil() as f32 / sheet);
        let mut starts = 0;
        let mut offsets = [0; 64];
        let mut next = 0;
        for i in 0..limit - 1 {
            let start = x + i as f32 * step;
            let from = start * scale + tx;
            let mut pen = i as f32 * step;
            let mut local = 0_f32;
            for k in 1..limit - i {
                let dx = k as f32 * step;
                let target = x + (i + k) as f32 * step;
                pen += step;
                local = advance.next(local);
                let p = target * scale + tx;
                // The text cursor advances relative to Tm. LinePen::delta
                // already bounds any inherited Td displacement. Adding
                // each step to the absolute page X would round twice in
                // columns beyond 256px. Still compare every projected pen.
                if target >= 1024.
                    || pen >= 256.
                    || local != dx
                    || x + pen != target
                    || from + dx * scale != p
                    || !positions.iter().enumerate().all(|(index, &a)| {
                        same_device_pen(a * p, a * from + (scale * a) * dx, a * size * scale, index < 2)
                    })
                {
                    break;
                }
                starts |= 1 << i;
                next += 1;
                if next == 64 {
                    break;
                }
            }
            offsets[i + 1] = next;
            if next == 64 {
                break;
            }
        }
        Self {
            font: font.clone(),
            key,
            limit,
            starts,
            offsets,
            known: 0,
            ink: 0,
            accepts: [0; 64],
        }
    }

    #[inline(never)]
    fn measure(&mut self, g: &impl Glyph, id: u16) {
        self.known |= 1 << id;
        let Some(b) = self.font.glyph_metrics().bounds(g.glyph_id().to_skrifa()) else {
            return;
        };
        if b.x_min >= b.x_max {
            return;
        }
        self.ink |= 1 << id;
        let CellKey { x, shift, size, advance, .. } = self.key;
        let step = advance.step;
        let scale = 0.23999999 * 3.125_f32;
        let tx = (shift * 3.125) * 0.23999999;
        let mut starts = self.starts;
        while starts != 0 {
            let i = starts.trailing_zeros() as usize;
            starts &= starts - 1;
            let from = (x + i as f32 * step) * scale + tx;
            for slot in self.offsets[i]..self.offsets[i + 1] {
                let dx = (slot - self.offsets[i] + 1) as f32 * step;
                let to = dx * scale + from;
                if [b.x_min, b.x_max].into_iter().all(|v| {
                    let a = v * (size / 1000.);
                    a * scale + to == (a + dx) * scale + from
                }) {
                    self.accepts[id as usize] |= 1 << slot;
                }
            }
        }
    }

    fn mask(&mut self, ids: &[u16], glyphs: &[impl Glyph], terminal: bool) -> u64 {
        // Only the dense streamed row path can share its final glyph.
        // Sparse text keeps a separate extraction anchor at the end.
        let end = ids.len().saturating_sub(usize::from(!terminal));
        if end < 2 {
            return 0;
        }
        if ids.len() > self.limit {
            *self = Self::compile(self.key, &self.font, ids.len().next_power_of_two());
        }
        let mut starts = self.starts & ((1u64 << (end - 1)) - 1);
        let mut joins = 0;
        while starts != 0 {
            let i = starts.trailing_zeros() as usize;
            starts &= starts - 1;
            let a = ids[i];
            if a >= 64 {
                continue;
            }
            if self.known & (1 << a) == 0 {
                self.measure(&glyphs[i], a);
            }
            if self.ink & (1 << a) == 0 {
                continue;
            }
            let slots = self.offsets[i]..self.offsets[i + 1];
            for (j, slot) in (i + 1..end).zip(slots) {
                let b = ids[j];
                if b >= 64 {
                    break;
                }
                if self.known & (1 << b) == 0 {
                    self.measure(&glyphs[j], b);
                }
                if self.accepts[b as usize] & (1 << slot) == 0 {
                    break;
                }
                joins |= 1 << (j - 1);
                starts &= !(1 << j);
            }
        }
        joins
    }
}

// Retain the existing spelling for short documents.
struct SpacedRun<'a>(&'a [u16]);

impl pdf_writer::Primitive for SpacedRun<'_> {
    fn write(self, buf: &mut pdf_writer::Buf) {
        // A small subset normally uses only the low byte. A single
        // bit set identifies all bytes requiring hexadecimal spelling.
        const ESCAPED: u128 = (1 << b'(') | (1 << b')') | (1 << b'\\') | (1 << 10) | (1 << 13);
        for (i, cid) in self.0.iter().enumerate() {
            // PDF literal strings are binary. Avoid delimiters, escapes and
            // line-ending normalization by using hex for those byte pairs.
            let pair = cid.to_be_bytes();
            let special = |b: u8| b < 128 && ESCAPED & (1 << b) != 0;
            if special(pair[1]) || (pair[0] != 0 && special(pair[0])) {
                if i != 0 {
                    buf.extend(b"Tj\n");
                }
                HexPair(pair).write(buf);
            } else if i == 0 {
                buf.extend([b'(', pair[0], pair[1], b')']);
            } else {
                buf.extend([b'T', b'j', b'\n', b'(', pair[0], pair[1], b')']);
            }
        }
    }
}

// Many rows alternate a single fractional correction with zero. Keep
// only the most recent nonzero operand in this page's scratch space.
struct Correction<'a>(f32, &'a mut EncodedStep);

impl pdf_writer::Primitive for Correction<'_> {
    fn write(self, buf: &mut pdf_writer::Buf) {
        let Self(value, entry) = self;
        if entry.key == value.to_bits() && entry.len != 0 {
            buf.extend(&entry.bytes[..entry.len as usize]);
            return;
        }
        let start = buf.as_slice().len();
        GlyphNumber(value).write(buf);
        let bytes = &buf.as_slice()[start..];
        if bytes.len() <= entry.bytes.len() {
            entry.bytes[..bytes.len()].copy_from_slice(bytes);
            entry.key = value.to_bits();
            entry.len = bytes.len() as u8;
        }
    }
}

// Width and spacing belong to a face and a measured advance. The
// device rounding check also depends on the origin. Separate them so
// variable-length cells reuse the same proof for every shorter prefix.
#[derive(Clone, Copy, PartialEq)]
struct AdvanceKey {
    size: f32,
    width: f32,
    advance: f32,
}

#[derive(Clone, Copy)]
struct WidthStep {
    fixed: i64,
    advance: TextAdvance,
    other: f32,
    fused: f32,
    drift: f64,
}

#[derive(Default)]
struct AdvanceProofs {
    metric: Option<(AdvanceKey, Option<WidthStep>)>,
    origins: [f32; 8],
    lengths: [u8; 8],
}

impl AdvanceProofs {
    #[inline]
    fn check(&mut self, p: WidthStep, x: f32, n: usize) -> Option<(TextAdvance, i64, f32)> {
        let intervals = n - 1;
        if p.fixed > (1 << 24) / intervals as i64
            || p.drift * intervals as f64 >= 0.5 / 65536.
        {
            return None;
        }
        let step = p.fixed as f32 / 65536.;
        if p.other != step || p.fused != step {
            let mut i = (x.to_bits().wrapping_mul(0x9e3779b9) >> 29) as usize;
            if self.origins[i] != x && self.lengths[i] != 0 {
                i = (i + 1) & 7;
            }
            if self.origins[i] != x || (self.lengths[i] as usize) < n {
                let mut pen = x;
                for _ in 1..n {
                    let next = pen + step;
                    if pen + p.other != next || pen + p.fused != next {
                        return None;
                    }
                    pen = next;
                }
                self.origins[i] = x;
                self.lengths[i] = n as u8;
            }
        }
        Some((p.advance, p.fixed * n as i64, step * intervals as f32))
    }
}

#[inline]
fn uniform_run(
    glyphs: &[impl Glyph], ids: &[u16], widths: &[f32], em: f32, size: f32, x: f32,
    proofs: &mut AdvanceProofs,
) -> Option<(TextAdvance, i64, f32)> {
    let n = ids.len();
    if !(2..=64).contains(&n) {
        return None;
    }
    let first = &glyphs[0];
    // The caller checks the actual CID widths even after digit substitution.
    let key = AdvanceKey { size, width: widths[ids[0] as usize], advance: first.x_advance(1.) };
    let step = match proofs.metric {
        Some((old, step)) if old == key => step,
        _ => {
            let step = width_step(first, key, em);
            proofs.metric = Some((key, step));
            proofs.lengths = [0; 8];
            step
        }
    };
    proofs.check(step?, x, n)
}

#[inline(never)]
fn width_step(first: &impl Glyph, key: AdvanceKey, em: f32) -> Option<WidthStep> {
    let AdvanceKey { size, width, advance } = key;
    // Only take the integral-design-width branch of print_step. Up to
    // 2^24 fixed units, every intermediate origin converts exactly to f32.
    let raw = advance * PDF_UNITS_PER_EM;
    if (raw - raw.round()).abs() >= 0.001 {
        return None;
    }
    let fixed = print_step(first, size, PDF_UNITS_PER_EM);
    if fixed <= 0 || fixed > 1 << 24 {
        return None;
    }
    let w = width / em * PDF_UNITS_PER_EM;
    if w.fract() != 0. || w <= 0. {
        return None;
    }
    let step = fixed as f32 / 65536.;
    // Match PDFium's multiply-then-divide order. Its text position and
    // explicit line position then accumulate identical binary32 increments.
    let nominal = w * size / PDF_UNITS_PER_EM;
    let spacing = step - nominal;
    if nominal + spacing != step || spacing.abs() > 1. {
        return None;
    }
    // Readers with a wider pen use the printed decimal size. Even at
    // the last origin the new advance must round to the same 16.16 pen.
    // Tiny corrections contribute less than 1e-12 of serialization
    // error. For tracked text include the actual printed Tc, and check
    // that reading it back still produces the exact binary32 operand.
    let (digits, scale, _) = GlyphNumber(size).magnitude()?;
    let adjustment = if spacing.abs() > 1. / 65536. {
        let (num, den, _) = GlyphNumber(spacing).magnitude()?;
        let printed = (num / den).copysign(spacing as f64);
        if printed as f32 != spacing { return None; }
        printed
    } else {
        spacing as f64
    };
    let wide = w as f64 * (digits / scale) / 1000. + adjustment;
    let drift = (wide - step as f64).abs() + 1e-12;
    // Also check readers which scale widths first and advance an absolute
    // text matrix. An ulp in the advance can cross a rounding boundary.
    let scaled = w * 0.001;
    let other = scaled * size + spacing;
    let fused = scaled.mul_add(size, spacing);
    let advance = TextAdvance { step, nominal, spacing };
    Some(WidthStep { fixed, advance, other, fused, drift })
}

// Names belong to one resource dictionary. Keep the resolved subset
// and its page-local name together, but always check the current CID
// mapping. A font can acquire new glyphs while a page is being painted.
struct BandFace {
    volume: u16,
    proofs: AdvanceProofs,
    correction: EncodedStep,
    font: Font,
    subset: Rc<RefCell<FontContainer>>,
    select: Option<(f32, bool, Content)>,
}

// Colors repeat in both layers. Format the exact four-place device
// components once and reuse the complete operation on this page.
#[derive(Default)]
struct Palette(smallvec::SmallVec<[(rgb::Color, Content); 4]>);

impl Palette {
    fn set(&mut self, content: &mut Content, color: rgb::Color) {
        self.select(content, color, false)
    }

    fn select(&mut self, content: &mut Content, color: rgb::Color, compact: bool) {
        if let Some((_, op)) = self.0.iter().find(|(c, _)| *c == color) {
            content.append_balanced(op);
            return;
        }
        let [r, g, b] = print_rgb(color.to_pdf_color());
        if self.0.len() >= 8 {
            content.set_fill_rgb(r, g, b);
        } else {
            let mut op = Content::with_capacity(32);
            op.set_fill_rgb(r, g, b);
            if compact {
                op.compact_numeric_ops();
            }
            content.append_balanced(&op);
            self.0.push((color, op));
        }
    }
}

// A relative move is the difference between two *printed* operands.
// Converting a floating-point difference back through GlyphNumber can
// give a different last decimal, e.g. 499.70313 - 439.78125 = 59.92188.
struct MicroUnits(i32);

impl pdf_writer::Primitive for MicroUnits {
    fn write(self, buf: &mut pdf_writer::Buf) {
        if self.0 < 0 {
            buf.extend([b'-']);
        }
        let n = self.0.unsigned_abs();
        pdf_writer::Primitive::write((n / 1_000_000) as i32, buf);
        let mut rem = n % 1_000_000;
        if rem != 0 {
            buf.extend([b'.']);
            let mut divisor = 100_000;
            while rem != 0 {
                buf.extend([b'0' + (rem / divisor) as u8]);
                rem %= divisor;
                divisor /= 10;
            }
        }
    }
}

#[derive(Clone, Copy)]
struct LinePen {
    base: f32,
    x: f32,
    y: f32,
}

impl LinePen {
    // On this interval every 1/64 CSS pixel has at most six decimals.
    // Only odd multiples of 1/64 can lose the sixth decimal when the
    // normal printer switches to five places. Use its actual rounding.
    #[inline]
    fn adjustment(x: f32) -> i32 {
        debug_assert!(x.abs() <= 1024. && (x * 64.).fract() == 0.);
        // The sixth digit disappears at the GlyphNumber magnitude cutoff
        // (10 * 2^24 millionths). At an odd grid coordinate it is always
        // five, so the only possible adjustment is five millionths.
        if x.abs() >= 167.77216 && (x * 64.) as i32 & 1 != 0 {
            if x < 0. { -5 } else { 5 }
        } else {
            0
        }
    }

    fn delta(self, x: f32, y: f32, distance: f32, moves: &[f32], limit: f32) -> Option<(f32, i32, f32)> {
        // PDFium accumulates advances in text space, then applies Tm.
        // All intermediate 16.16 pens must fit the binary32 mantissa.
        // A unit of headroom bounds rounding of the distance estimate.
        let relative = x - self.base;
        if relative.abs() + distance > limit
            || moves.iter().any(|v| (v * 65536.).fract() != 0.)
        {
            return None;
        }
        let dx = x - self.x;
        let extra = Self::adjustment(x) - Self::adjustment(self.x);
        let shift = (dx as f64 + extra as f64 * 0.000001) as f32;
        // Check readers with either a relative or absolute line pen.
        if (self.x - self.base) + shift != relative || self.x + shift != x {
            return None;
        }
        Some((dx, extra, self.y - y))
    }
}

#[test]
fn snapped_line_adjustment_matches_glyph_writer() {
    // Tm origins are at most 1024. Two line updates sharing a Tm
    // can differ by at most 2 * 255.
    for i in -65536..=65536 {
        let x = i as f32 / 64.;
        let expected = if x.fract() == 0. {
            0
        } else {
            let (n, scale, _) = GlyphNumber(x).magnitude().unwrap();
            ((n / scale * 1_000_000.).copysign(x as f64)
                - x as f64 * 1_000_000.).round() as i32
        };
        assert_eq!(LinePen::adjustment(x), expected, "x = {x}");
    }
}

// A band of horizontal runs can follow later rectangles if all of
// their ink is strictly to the left or above those rectangles. Keep order
// within each layer, and stop at the first possible intersection.
struct TextBand {
    // In this band the CTM owns the integral baseline, so both ordinary
    // text and form calls use the same row-local coordinate system.
    local_rows: bool,
    heading: Option<(usize, usize, usize)>,
    checked_heading: bool,
    baseline: f32,
    line: Option<LinePen>,
    origins: StepCache,
    palette: Palette,
    faces: smallvec::SmallVec<[BandFace; 4]>,
    content: Content,
    translation: (f32, f32),
    // Current strip's right edge, all deferred ink's lower edge, and
    // the lower edge of strips before this one, in PDF points.
    right: f32,
    bottom: f32,
    prior_bottom: f32,
    strips: Strips,
    // Byte offsets are local to this open text band. Never infer a
    // boundary by scanning binary operands for operator-like strings.
    pending_joins: smallvec::SmallVec<[usize; 32]>,
    runs: u8,
    /// Length of the operators before the first `BT`.
    setup: usize,
    spacing: f32,
    fill: Option<rgb::Color>,
    font: Option<(usize, f32, bool)>,
}

// The opening strip may repeat across pages. Keep the text pen, the
// literal glyph bytes and all horizontal transforms inside a Form. Only
// the two vertical placements vary. Subtracting the stitched origin from
// the rise here would round at a different point in PDF readers.
fn replay_heading(
    sc: &mut SerializeContext, content: &mut Content, (start, rise, end): (usize, usize, usize),
    fonts: &[pdf_writer::Ref], translation: (f32, f32), baseline: f32,
) -> Option<(pdf_writer::Ref, resource::RowForm)> {
    let bytes = content.as_bytes();
    // Avoid a new resource for tiny labels. Reject coordinates where
    // converting the integer rise to eighths could lose information.
    if !(384..=4096).contains(&bytes.len()) || fonts.len() > 16
        || end >= bytes.len() || baseline.abs() >= (1 << 24) as f32 / 25.
    {
        return None;
    }
    let (dict, form) = sc.heading_form(
        translation.0, &bytes[start..rise], &bytes[end..], fonts,
    )?;
    content.end_text();
    content.restore_state();
    let old = std::mem::replace(content, Content::with_capacity(0)).finish();
    sc.register_limits(old.limits());
    *content = Content::with_storage(old.into_vec());
    content.save_state();
    // Use the same decimal conversion as the original transform. A
    // different round-trip spelling of a large offset can move a whole
    // scanline in Quartz. The reciprocal undoes the page's 72/300 scale
    // at the Form boundary, before the inner print transform is replayed.
    content.op("cm").operand(Decimal("1 0 0 1 0")).operand(translation.1 * 3.125);
    content.op("cm").operand(Decimal("4.16666684 0 0 4.16666684 0"))
        .operand(GlyphNumber(baseline * 3.125));
    content.x_object(Name(&resource::row_name(form.index)));
    content.restore_state();
    Some((dict, form))
}

impl TextBand {
    fn move_baseline(content: &mut Content, local: bool, previous: f32, next: f32) {
        if local {
            content.end_text();
            content.op("cm").operand(Decimal("1 0 0 1 0")).operand(GlyphNumber(next - previous));
            content.begin_text();
        } else {
            content.op("Ts").operand(GlyphNumber(-next));
        }
    }

    fn new() -> Self {
        Self {
            baseline: 0.,
            line: None,
            heading: None,
            checked_heading: false,
            local_rows: false,
            setup: 0,
            origins: [EncodedStep::default(); 64],
            palette: Palette::default(),
            faces: smallvec::SmallVec::new(),
            content: Content::with_capacity(2048),
            translation: (0., 0.),
            right: f32::NEG_INFINITY,
            bottom: f32::NEG_INFINITY,
            prior_bottom: f32::NEG_INFINITY,
            strips: Strips::default(),
            pending_joins: smallvec::SmallVec::new(),
            runs: 0,
            spacing: 0.,
            fill: None,
            font: None,
        }
    }
}

// Ordered, lossless key. All coordinates passed the integer-device
// test before packing. Byte arrays avoid padding and per-field hashing.
pub(crate) type RectOp = [u8; 11];

// Axis-aligned fills may get an integer device rectangle in PDFium.
// These projections only decide reuse. They never snap PDF coordinates.
fn scanlines(start: f32, end: f32) -> (f32, f32) {
    let mut first = start.floor();
    let mut last = end.ceil();
    let count = (end - start).ceil().max(1.);
    if last - first > count {
        if start - first > last - end {
            first += 1.;
        } else {
            last -= 1.;
        }
    }
    (first, last)
}

// Touching fills cover the pixels of their union only if no end was rounded
// for its own width. Bit i of the result ends a piece at edge i + 1. Prefer
// the longest pieces, since the outer edges of a table often agree.
fn join_columns(sheet: f32, origin: i32, edges: &[i16]) -> u32 {
    let cells = edges.len() - 1;
    let all = u32::MAX >> (32 - cells);
    if !sheet.is_finite() || sheet <= 0. {
        return all;
    }
    let shift = origin as f32 * 3.125;
    let scales = [96., 144., 300., 600.]
        .map(|dpi: f64| (f64::from(sheet) * (dpi / 72.)).ceil() as f32 / sheet);
    let cover = |scale: f32, i: usize, j: usize| {
        let edge = |v: i16| {
            (i32::from(v) - origin) as f32 * (3.125 * 0.23999999 * scale) + shift * 0.23999999 * scale
        };
        scanlines(edge(edges[i]), edge(edges[j]))
    };
    let mut cuts = 0;
    let mut start = 0;
    while start < cells {
        let end = (start + 2..=cells).rev().find(|&end| scales.iter().all(|&scale| {
            let mut last = cover(scale, start, start + 1);
            let first = last.0;
            for i in start + 1..end {
                let next = cover(scale, i, i + 1);
                if last.1 < next.0 {
                    return false;
                }
                last = next;
            }
            cover(scale, start, end) == (first, last.1)
        })).unwrap_or(start + 1);
        cuts |= 1 << (end - 1);
        start = end;
    }
    cuts
}

// Moving a common Y into cm is exact in real arithmetic, but changes
// the order of the binary32 operations at both ends of that rectangle.
// Use the original coordinates whenever this changes a covered scanline.
fn can_translate_row(sheet: f32, origin: i16, ops: &[RectOp]) -> bool {
    if origin <= 0 || !sheet.is_finite() || sheet <= 0. {
        return false;
    }
    let origin = f32::from(origin);
    let shifted = sheet - (origin * 3.125) * 0.23999999;
    let projections = [96., 144., 300., 600.].map(|dpi: f64| {
        let height = (f64::from(sheet) * (dpi / 72.)).ceil() as f32;
        let scale = height / sheet;
        (0.23999999 * 3.125 * scale, height - sheet * scale, height - shifted * scale)
    });
    let mut seen = [(0i16, 0i16); 4];
    let mut n = 0;
    for op in ops {
        let [_, y, _, v] = rect_edges(op);
        if seen[..n].contains(&(y, v)) {
            continue;
        }
        if n < seen.len() {
            seen[n] = (y, v);
            n += 1;
        }
        let (y, v) = (f32::from(y), f32::from(v));
        for (step, full, local) in projections {
            if scanlines(y * step + full, v * step + full)
                != scanlines((y - origin) * step + local, (v - origin) * step + local)
            {
                return false;
            }
        }
    }
    true
}


pub(crate) fn rect_edges(op: &RectOp) -> [i16; 4] {
    let [_, _, _, x0, x1, y0, y1, u0, u1, v0, v1] = *op;
    [[x0, x1], [y0, y1], [u0, u1], [v0, v1]].map(i16::from_le_bytes)
}

#[test]
fn translated_fills_preserve_device_coverage() {
    fn rect(y: i16, h: i16) -> RectOp {
        let [a, b] = y.to_le_bytes();
        let [c, d] = (y + h).to_le_bytes();
        [0, 0, 0, 0, 0, a, b, 10, 0, c, d]
    }
    // A single-pixel border can move one line at 600 or 144 DPI.
    assert!(!can_translate_row(780., 390, &[rect(390, 1)]));
    assert!(!can_translate_row(820.07996, 306, &[rect(325, 1)]));
    // This fill changes thickness even when its top still appears aligned.
    assert!(!can_translate_row(841.91998, 11, &[rect(11, 24)]));
    assert!(can_translate_row(841.91998, 82, &[rect(82, 1), rect(83, 22)]));
}

fn paint_rects(rects: &[RectOp], content: &mut Content, palette: &mut Palette) {
    let mut color = None;
    for op in rects {
        let rgb = rgb::Color::new(op[0], op[1], op[2]);
        if color != Some(rgb) {
            palette.set(content, rgb);
            color = Some(rgb);
        }
        let [x, y, u, v] = rect_edges(op).map(i32::from);
        content.fill_int_rect(x, y, u - x, v - y);
    }
}

// Local to one resource dictionary. Never send the mutable subset or
// reuse a name across page builders. Numeric substitutions are looked up
// in the live subset even when this selection is still valid.
struct CellFace {
    font: Font,
    subset: Rc<RefCell<FontContainer>>,
    name: smallvec::SmallVec<[u8; 8]>,
}

pub(crate) struct ContentBuilder {
    pub(crate) page_text: Option<Box<PageText>>,
    cell_face: Option<Box<CellFace>>,
    rd_builder: ResourceDictionaryBuilder,
    content: Content,
    validation_errors: HashSet<ValidationError>,
    root_transform: Transform,
    pub(crate) sheet_width: f32,
    sheet_flip: Option<String>,
    device_scope: DeviceScope,
    rect_color: Option<rgb::Color>,
    // Last row translation inside the still-open rectangle graphics state.
    form_y: Option<i16>,
    rects: Vec<RectOp>,
    margin_offsets: Vec<usize>,
    counter_cuts: Vec<usize>,
    band: Option<Box<TextBand>>,
    steps: Option<Box<StepCache>>,
    grid: Option<Box<PrintGrid>>,
    pub(crate) print_inline_origin: f32,
    prefix_len: usize,
    pub(crate) clip_rows: bool,
    // A non-streamed page may first need its fractional print clip
    // halfway through an open device-space group.
    clipped_body: bool,
    stitched_rows: bool,
    // Column seams recur in every row of a page.
    joins: Vec<(smallvec::SmallVec<[i16; 12]>, u32)>,
    stitched_color: Option<rgb::Color>,
    pub(crate) frame_origin: Option<(f32,f32)>,
    pub(crate) page_text_origin: Option<(f32,f32)>,
    print_viewport: Option<Box<str>>,
    viewport_extent: (f32,f32),
    pub(crate) shader_bounds: Option<[f32; 4]>,
    inner_clip: Vec<bool>,
    // A font fallback can split one shaped span into multiple PDF text
    // objects. Retain its original line matrix and exact 16.16 advances.
    previous_pen: Option<(PaintUnits, f32, f32, f32, i64)>,
    pub(crate) continue_pen: bool,
    pub(crate) synthetic_italic: bool,
    pub(crate) print_svg: bool,
    pub(crate) svg_glyph_basis: Option<[f32; 4]>,
    pub(crate) print_scale: Option<(f32, String)>,
    graphics_states: GraphicsStates,
    bbox: Option<Rect>,
    uses_mask: bool,
    // Calculating the bbox of text is expensive, so we should avoid doing it if not needed.
    // The only time we really need it is if we are currently inside of an XObject, where we
    // need to provide a bbox of all its contents. If we are on the main page stream, we only
    // need it if automatic size detection is enabled.
    bbox_important: bool,
    /// A temporary buffer that's reused across the builder.
    scratch: Vec<u8>,
    pub(crate) active_marked_content: bool,
    // Announced by the next operation, if it may share a graphics state.
    residue: Option<Residue>,
    scope: Option<Scope>,
    scope_fill: Option<Color>,
    /// Text state that the open scope has already established.
    scope_mode: Option<TextRenderingMode>,
    scope_font: Option<(smallvec::SmallVec<[u8; 8]>, u32)>,
    /// The next operation is a text object, and may extend the last one.
    logical_runs: usize,
    logical_start: Option<(f32, f32, f32)>,
    text_op: bool,
    in_text: bool,
    /// Page translation of the open rectangles, unless they use sheet units.
    rect_origin: Option<(f32, f32)>,
}

/// What a paint operation leaves behind in its graphics state. It always sets
/// its own fill color and text state, so only a stroke depends on defaults.
#[derive(Clone, Copy, PartialEq)]
enum Residue {
    Fill,
    Stroke(u32, u32, LineCap, LineJoin),
}

impl Residue {
    fn fill(paint: &Paint) -> Option<Self> {
        matches!(paint.0, InnerPaint::Color(_)).then_some(Self::Fill)
    }

    fn stroke(s: &Stroke) -> Option<Self> {
        (s.dash.is_none() && matches!(s.paint.0, InnerPaint::Color(_)))
            .then_some(Self::Stroke(s.width.to_bits(), s.miter_limit.to_bits(), s.line_cap, s.line_join))
    }
}

/// The last `q` ... `Q` of the content stream.
struct Scope {
    /// The operators that set it up, starting with `q`.
    setup: std::ops::Range<usize>,
    /// Positions before and after its `Q`.
    close: usize,
    end: usize,
    pen: Option<Residue>,
    /// Coordinate system, if the setup holds nothing else.
    units: Option<PaintUnits>,
}

/// Stores either a device-specific color space,
/// or the name of a different colorspace (e.g. ICCBased) stored in
/// the current resource dictionary
enum ContentColorSpace {
    Device,
    Named(String),
}

impl ContentBuilder {
    pub(crate) fn new(root_transform: Transform, bbox_important: bool) -> Self {
        Self::new_page(root_transform, bbox_important, None)
    }

    pub(crate) fn new_page(
        root_transform: Transform,
        bbox_important: bool,
        storage: Option<Vec<u8>>,
    ) -> Self {
        Self {
            page_text: None,
            cell_face: None,
            rd_builder: ResourceDictionaryBuilder::new(),
            validation_errors: HashSet::new(),
            content: storage.map_or_else(Content::new, Content::with_storage),
            root_transform,
            sheet_width: 0.,
            sheet_flip: match root_transform.to_pdf_transform() {
                [1., 0., 0., -1., 0., h] if cfg!(feature = "chrome-print") && h > 0. =>
                    Some(format!("1 0 0 -1 0 {}", print_edge(h))),
                _ => None,
            },
            print_svg: false,
            svg_glyph_basis: None,
            print_scale: None,
            grid: None,
            device_scope: DeviceScope::Closed,
            rect_color: None,
            form_y: None,
            rects: Vec::new(),
            margin_offsets: Vec::new(),
            counter_cuts: Vec::new(),
            band: None,
            steps: None,
            print_inline_origin: 0.,
            frame_origin: None,
            page_text_origin: None,
            prefix_len: 0,
            clip_rows: false,
            clipped_body: false,
            stitched_rows: false,
            joins: Vec::new(),
            stitched_color: None,
            print_viewport: None,
            viewport_extent: (0.,0.),
            shader_bounds: None,
            inner_clip: Vec::new(),
            previous_pen: None,
            continue_pen: false,
            synthetic_italic: false,
            uses_mask: false,
            bbox_important,
            graphics_states: GraphicsStates::new(),
            bbox: None,
            scratch: Vec::new(),
            active_marked_content: false,
            residue: None,
            scope: None,
            scope_fill: None,
            scope_mode: None,
            scope_font: None,
            logical_runs: 0,
            logical_start: None,
            text_op: false,
            in_text: false,
            rect_origin: None,
        }
    }

    // Keep the same device-space transform for consecutive opaque RGB
    // rectangles. Preserve each separate fill and its original paint order.
    pub(crate) fn try_device_rect(&mut self, rect: Rect, fill: &Fill, sc: &mut SerializeContext) -> bool {
        let InnerPaint::Color(Color::Regular(crate::color::RegularColor::Rgb(rgb))) = &fill.paint.0
            else { return false };
        fill.opacity == NormalizedF32::ONE && fill.rule == FillRule::NonZero
            && self.try_opaque_rect(rect, rgb, sc)
    }

    /// A row that follows a page break can lie between two pixels of the sheet.
    /// Its edges are still whole pixels of the page area, like the text in it.
    /// Leave other edges alone: exact ones that nearly line up make Quartz see
    /// a table where Chrome has none, and copy its text in another order.
    fn page_edges(&self, edges: [f32; 4]) -> Option<([f32; 4], (f32, f32))> {
        let origin = self.page_text_origin.filter(|_| self.grid.is_none())?;
        let mut local = [0.; 4];
        for (i, v) in edges.into_iter().enumerate() {
            let shift = if i % 2 == 0 { origin.0 } else { origin.1 };
            let css = (v / 0.75 - shift).round();
            if css.abs() > 65536. || (css + shift) * 0.75 != v {
                return None;
            }
            local[i] = css;
        }
        Some((local, origin))
    }

    pub(crate) fn try_opaque_rect(&mut self, rect: Rect, rgb: &rgb::Color, sc: &mut SerializeContext) -> bool {
        if self.frame_origin.is_some() || self.cur_transform() != Transform::from_scale(0.99999994, 0.99999994)
            || self.print_viewport.is_some() || self.print_inline_origin != 0.
            || self.stitched_origin().is_some()
            || !self.graphics_states.cur().ext_g_state().empty()
            || sc.no_device_cs()
        {
            return false;
        }

        let edges = [rect.left(), rect.top(), rect.right(), rect.bottom()];
        let mut integral = edges.map(|v| (v / 0.75).trunc());
        if rect.width() <= 0. || rect.height() <= 0. {
            return false;
        }
        let mut origin = None;
        let sheet = integral.into_iter().zip(edges).all(|(i, v)| i * 0.75 == v && i == v / 0.75);
        // Keep sheet-aligned rectangles in shared row forms. A page-local
        // translation would prevent reuse and disable compact row text.
        if !sheet || (!self.stitched_rows && sc.row_forms.is_none()) {
            if let Some((local, shift)) = self.page_edges(edges) {
                (integral, origin) = (local, Some(shift));
            } else if !sheet {
                return false;
            }
        }
        if self.rect_color.is_some() && self.rect_origin != origin {
            self.end_rects();
        }
        // A fill may pass earlier text only if it clears the current
        // strip horizontally AND all preceding strips vertically. Start
        // a new strip only below all ink. Recheck every later rectangle,
        // since a border can extend above the row's first background.
        if self.band.as_ref().is_some_and(|b| {
            rect.left() <= b.right || rect.top() <= b.prior_bottom
        }) {
            let batches = self.rect_color.is_some() && sc.row_forms.is_some();
            let join = batches && self.band.as_ref().is_some_and(|b| {
                b.runs > 0 && b.runs <= 120 && rect.top() > b.bottom
            });
            if batches {
                if self.stitched_offset().is_some() {
                    self.flush_rects();
                } else {
                    self.share_rects(sc);
                }
            }
            if join {
                // An emitted form may share the scale with the next one.
                // Inline fills require their own unmodified device scope.
                if self.rect_origin.is_some() {
                    // The next strip continues in the same coordinates.
                } else if (self.form_y.is_none() && self.stitched_color.is_none()) || edges.iter().any(|v| v.abs() > 16384.) {
                    self.flush_rects();
                    self.content.restore_state();
                    self.rect_color = None;
                    self.form_y = None;
                    self.stitched_color = None;
                }
                let band = self.band.as_mut().unwrap();
                band.prior_bottom = band.bottom;
                band.right = f32::NEG_INFINITY;
                band.line = None;
            } else {
                self.end_rects();
            }
        }
        // Whole CSS pixels can extend past the fractional page area.
        // Apply Blink's physical clip before the stitched translation.
        // Wait for the first crossing, leaving in-bounds pages unchanged.
        let clip = if !self.clip_rows && !self.clipped_body && origin.is_some() {
            self.shader_bounds.filter(|b| rect.right() > b[0] + b[2])
        } else {
            None
        };
        if clip.is_some() {
            self.end_rects();
        }
        if self.rect_color.is_none() {
            if !self.device_space(PaintUnits::Device) { return false; }
            if let Some(bounds) = clip {
                self.clip_to_print_area(bounds);
                self.clipped_body = true;
            }
            self.content.save_state();
            // Also for rectangles that wait in the queue: a later one must
            // not mistake the origin of an earlier scope for this one.
            self.rect_origin = origin;
        }
        // Explicit media boxes do not consume a union of paint bounds.
        // Automatic page sizing and sub-surfaces still need it.
        if self.bbox_important {
            self.expand_bbox(rect);
        }
        // Delay only complete, device-space, opaque bands. Any irregular
        // path flushes them in order, without changing the original scale.
        if origin.is_none() && sc.row_forms.is_some() && (self.band.is_some() || self.page_text_origin.is_some())
            && (self.rect_color.is_none() || !self.rects.is_empty() || self.form_y.is_some() || self.stitched_color.is_some())
        {
            if self.rects.len() < 32 && edges.iter().all(|v| v.abs() <= 16384.) {
                let [[x0, x1], [y0, y1], [u0, u1], [v0, v1]] =
                    integral.map(|v| (v as i16).to_le_bytes());
                self.rects.push([rgb.0, rgb.1, rgb.2, x0, x1, y0, y1, u0, u1, v0, v1]);
                self.rect_color = Some(*rgb);
                return true;
            }
            self.flush_rects();
        }
        if self.stitched_color.take().is_some() {
            self.content.restore_state();
            self.content.save_state();
            self.rect_color = None;
        }
        if self.rect_color.is_none() {
            if let Some((x, y)) = origin {
                self.content.transform([3.125, 0., 0., 3.125, x * 3.125, y * 3.125]);
            } else {
                self.content.op("cm").operand(Decimal("3.125 0 0 3.125 0 0"));
            }
        }
        if self.rect_color != Some(*rgb) {
            if let Some(band) = &mut self.band {
                band.palette.set(&mut self.content, *rgb);
            } else {
                let [r, g, b] = print_rgb(rgb.to_pdf_color());
                self.content.set_fill_rgb(r, g, b);
            }
            self.rect_color = Some(*rgb);
        }
        let [x, y, right, bottom] = integral;
        if x.abs().max(y.abs()).max(right.abs()).max(bottom.abs()) <= 8_388_608. {
            self.content.fill_int_rect(x as i32, y as i32, (right - x) as i32, (bottom - y) as i32);
        } else {
            self.content.rect(x, y, right - x, bottom - y).fill_nonzero();
        }
        true
    }

    fn stitched_offset(&self) -> Option<(i32, i32)> {
        let (x, y) = self.page_text_origin?;
        (self.stitched_rows && x.fract() == 0. && y.fract() == 0. && x.abs().max(y.abs()) < 8_000_000.)
            .then_some((x as i32, y as i32))
    }

    // Preserve the original page transform and integer stitched coordinates.
    // Moving even an integral row into a Form translation can change the last
    // scanline after a reader composes the page and device transforms.
    fn flush_stitched(&mut self, ox: i32, oy: i32) {
        if self.stitched_color.is_none() {
            self.content
                .op("cm")
                .operand(Decimal("3.125 0 0 3.125"))
                .operand(GlyphNumber(ox as f32 * 3.125))
                .operand(GlyphNumber(oy as f32 * 3.125));
        }
        let mut palette = Palette::default();
        let palette = self.band.as_mut().map_or(&mut palette, |b| &mut b.palette);
        let items = &mut self.rects;
        // Cells alternate background and top rule. Join equal, touching
        // columns only when the intervening paint cannot overlap.
        debug_assert!(items.len() <= 32);
        let mut next = [u8::MAX; 32];
        let mut groups = [(0u8, 0u8); 32];
        let mut n = 0usize;
        for (i, op) in items.iter().enumerate() {
            let joined = (n.saturating_sub(2)..n).rev().find(|&j| {
                let last = &items[groups[j].1 as usize];
                last[7..9] == op[3..5]
                    && last[..3] == op[..3]
                    && last[5..7] == op[5..7]
                    && last[9..] == op[9..]
                    && (j + 1 == n
                        || rect_edges(&items[groups[j + 1].1 as usize])[2] <= rect_edges(op)[0])
            });
            if let Some(j) = joined {
                next[groups[j].1 as usize] = i as u8;
                groups[j].1 = i as u8;
            } else {
                groups[n] = (i as u8, i as u8);
                n += 1;
            }
        }
        for &(head, tail) in &groups[..n] {
            let op = &items[head as usize];
            let color = rgb::Color::new(op[0], op[1], op[2]);
            if self.stitched_color != Some(color) {
                palette.set(&mut self.content, color);
                self.stitched_color = Some(color);
            }
            let [x, y, _, v] = rect_edges(op);
            let mut edges = [x; 33];
            let mut cells = 0;
            let mut i = head;
            loop {
                cells += 1;
                edges[cells] = rect_edges(&items[i as usize])[2];
                if i == tail { break }
                i = next[i as usize];
            }
            let edges = &edges[..=cells];
            // The same columns recur in every row of a page.
            let cuts = if cells == 1 { 1 } else {
                match self.joins.iter().find(|j| j.0.as_slice() == edges) {
                    Some(known) => known.1,
                    None => {
                        if self.joins.len() >= 8 {
                            self.joins.remove(0);
                        }
                        let cuts = join_columns(self.sheet_width, ox, edges);
                        self.joins.push((edges.into(), cuts));
                        cuts
                    }
                }
            };
            let (y, v) = (i32::from(y), i32::from(v));
            let mut start = i32::from(x);
            for (i, &end) in edges[1..].iter().enumerate() {
                if cuts >> i & 1 != 0 {
                    let end = i32::from(end);
                    self.content.fill_int_rect(start - ox, y - oy, end - start, v - y);
                    start = end;
                }
            }
        }
        items.clear();
    }

    fn flush_rects(&mut self) {
        if !self.rects.is_empty() {
            if let Some((x, y)) = self.stitched_offset() {
                self.flush_stitched(x, y);
                return;
            }
            if self.form_y.take().is_some() {
                self.content.restore_state();
                self.content.save_state();
            }
            self.content.op("cm").operand(Decimal("3.125 0 0 3.125 0 0"));
            if let Some(band) = &mut self.band {
                paint_rects(&self.rects, &mut self.content, &mut band.palette);
            } else {
                paint_rects(&self.rects, &mut self.content, &mut Palette::default());
            }
            self.rects.clear();
        }
    }

    fn share_rects(&mut self, sc: &mut SerializeContext) {
        if self.rects.len() < 6 || self.active_marked_content || self.bbox_important {
            return;
        }
        let Some(band) = self.band.as_mut() else { return };
        let mut scratch = [[0u8; 11]; 32];
        let ops = &mut scratch[..self.rects.len()];
        let top = self.rects.iter().map(|op| rect_edges(op)[1]).min().unwrap();
        let sheet = self.root_transform.to_pdf_transform()[5];
        let top = if can_translate_row(sheet, top, &self.rects) { top } else { 0 };
        for (out, op) in ops.iter_mut().zip(&self.rects) {
            *out = *op;
            let [_, y, _, v] = rect_edges(op);
            out[5..7].copy_from_slice(&(y - top).to_le_bytes());
            out[9..11].copy_from_slice(&(v - top).to_le_bytes());
        }
        if let Some((dict, form)) = sc.row_form(ops, |content| {
            paint_rects(ops, content, &mut band.palette);
        }) {
            // A relative translation is legal only if it lands on the
            // same binary32 page transform as a fresh absolute placement.
            // On a miss restore the original graphics state first.
            let prior = self.form_y.replace(top);
            let delta = prior.and_then(|prev| {
                let step = f32::from(top) - f32::from(prev);
                let scale = 0.23999999_f32;
                let from = sheet - (f32::from(prev) * 3.125) * scale;
                let to = sheet - (f32::from(top) * 3.125) * scale;
                (from - step * (3.125 * scale) == to).then_some(step)
            });
            if let Some(step) = delta {
                if step != 0. {
                    self.content.op("cm").operand(Decimal("1 0 0 1 0")).operand(GlyphNumber(step));
                }
            } else {
                if prior.is_some() {
                    self.content.restore_state();
                    self.content.save_state();
                }
                self.content.op("cm").operand(Decimal("3.125 0 0 3.125 0"))
                    .operand(GlyphNumber(top as f32 * 3.125));
            }
            self.rects.clear();
            self.rd_builder.register_row(dict, form);
            self.content.x_object(Name(&resource::row_name(form.index)));
        }
    }

    fn end_rects(&mut self) {
        if self.rect_color.take().is_some() {
            self.flush_rects();
            self.form_y = None;
            self.stitched_color = None;
            self.content.restore_state();
            if let Some(band) = self.band.as_mut().filter(|b| b.runs != 0) {
                band.content.end_text();
                let (start, close) = (self.content.position(), band.content.position());
                band.content.restore_state();
                self.content.append_and_clear(&mut band.content);
                // A rise or a tracking would leak into the text that follows.
                if band.setup != 0 && !band.local_rows && band.baseline == 0. && band.spacing == 0. {
                    let (x, y) = band.translation;
                    self.scope = Some(Scope {
                        setup: start..start + band.setup, close: start + close,
                        end: self.content.position(), pen: None,
                        units: Some(PaintUnits::Translated(x, y)),
                    });
                    self.scope_fill = band.fill.map(Into::into);
                    self.scope_mode = None;
                    self.scope_font = None;
                }
                band.setup = 0;
                band.pending_joins.clear();
                band.heading = None;
                band.runs = 0;
                band.line = None;
                band.spacing = 0.;
                band.right = f32::NEG_INFINITY;
                band.bottom = f32::NEG_INFINITY;
                band.prior_bottom = f32::NEG_INFINITY;
                band.fill = None;
                band.font = None;
            }
        }
    }

    fn clip_to_print_area(&mut self, bounds: [f32; 4]) {
        let mut clip = self.content.op("re");
        for pt in bounds {
            clip.operand(GlyphNumber(pt / 0.75 * 3.125));
        }
        drop(clip);
        self.content.clip_even_odd();
        self.content.end_path();
    }

    // Hoist only a common prefix of the print operations. Do not multiply
    // matrices together: the order and rounding of the individual cm
    // operators affect text and the clipped page edge in PDF readers.
    fn device_space(&mut self, units: PaintUnits) -> bool {
        let open = self.device_scope != DeviceScope::Closed;
        if units == PaintUnits::Points || self.sheet_flip.is_none()
            || self.active_marked_content || self.inner_clip.last() == Some(&true)
            || self.content.state_nesting_depth() != usize::from(open)
        {
            self.end_device_space();
            return false;
        }
        let scope = match units {
            PaintUnits::Css | PaintUnits::Device if self.print_viewport.is_some() => DeviceScope::Css,
            PaintUnits::Stitched if self.print_viewport.is_some() => DeviceScope::Stitched,
            _ => DeviceScope::Device,
        };
        if self.device_scope == scope {
            return true;
        }
        if open {
            self.end_device_space();
        }
        self.content.save_state();
        if let Some(viewport) = self.print_viewport.as_deref() {
            self.content.op("n").operand(Decimal(viewport));
            match scope {
                DeviceScope::Stitched => {
                    let grid = self.grid.as_ref().unwrap();
                    self.content.op("cm").operand(Decimal(grid.matrix.rsplit_once('\n').unwrap().1));
                }
                DeviceScope::Css => {
                    self.content.op("cm").operand(Decimal("3.125 0 0 3.125 0 0"));
                }
                _ => {}
            }
        } else {
            self.emit_root();
            self.content.op("cm").operand(Decimal("0.23999999 0 0 0.23999999 0 0"));
            // Row geometry can extend past the fractional page area when
            // the CSS layout viewport is ceiled. Clip in device coordinates
            // before applying the stitched transform, just like print paint.
            if let Some(bounds) = self.shader_bounds.filter(|_| self.clip_rows) {
                self.clip_to_print_area(bounds);
                // The device transform and clip have no resource operands.
                // Split only after the complete path-ending operator.
                if self.prefix_len == 0 && self.margin_offsets.is_empty()
                    && self.content.position() <= 256
                {
                    self.prefix_len = self.content.position();
                }
            }
        }
        self.device_scope = scope;
        true
    }

    #[inline]
    fn end_device_space(&mut self) {
        self.end_rects();
        if self.device_scope != DeviceScope::Closed {
            self.content.restore_state();
            self.device_scope = DeviceScope::Closed;
            self.clipped_body = false;
        }
    }

    // Angle brackets delimit hexadecimal strings in PDF, so the two
    // operators can share one write without a separator on either side
    // of the CID. Keep the exact Td operand and the line matrix updates.
    #[inline]
    fn show_horizontal_cid(&mut self, advance: f32, cid: u16) {
        const HEX: &[u8; 16] = b"0123456789ABCDEF";
        let [a, b] = cid.to_be_bytes();
        let mut op = *b"0 Td<0000>Tj";
        op[5] = HEX[(a >> 4) as usize];
        op[6] = HEX[(a & 15) as usize];
        op[7] = HEX[(b >> 4) as usize];
        op[8] = HEX[(b & 15) as usize];
        self.content.op(std::str::from_utf8(&op).unwrap()).operand(GlyphNumber(advance));
    }

    #[inline]
    fn show_glyph_bytes(&mut self) {
        // The common CID case is one big-endian two-byte id. Serialize it
        // directly, avoiding PDF string balancing and octal escapes.
        #[cfg(feature = "compact-streams")]
        if let [a,b] = self.scratch.as_slice() {
            self.content.op("Tj").operand(HexPair([*a,*b]));
            return;
        }
        self.content.op("Tj").operand(BinaryStr(&self.scratch));
    }

    fn emit_root(&mut self) {
        if let Some(flip) = self.sheet_flip.as_deref() {
            self.content.op("cm").operand(Decimal(flip));
        } else {
            self.content.transform(self.root_transform.to_pdf_transform());
        }
    }

    pub(crate) fn set_print_origin(&mut self, origin: Option<(f32, f32)>, rows: bool, stitched: bool) {
        let clip = rows && origin.is_some() && self.shader_bounds.is_some();
        if self.clip_rows != clip || ((self.stitched_rows || self.clipped_body) && origin != self.page_text_origin) {
            self.end_device_space();
            self.clip_rows = clip;
        }
        self.stitched_rows = clip && stitched;
        self.page_text_origin = origin;
    }

    pub(crate) fn set_print_viewport(&mut self, width: f32, height: f32, rtl:bool) {
        self.end_device_space();
        self.print_inline_origin = if rtl {width - width.round()} else {0.};
        let device_width=width*3.125;
        let device_width=if rtl {device_width} else {device_width.floor()};
        let [1.,0.,0.,-1.,0.,sheet] = self.root_transform.to_pdf_transform() else { return };
        // An RTL page may extend past the left MediaBox edge. Clip it in
        // print device coordinates, before applying the stitched offset.
        // Flattening this clip to points changes Quartz compositing at the
        // edge of a page embedded in a form. An inverse cm also perturbs text.
        let mut clip = Content::new();
        clip.op("cm").operand(Decimal("0.23999999 0 0 -0.23999999 0"))
            .operand(Decimal(&print_edge(sheet)));
        clip.op("re").operand(GlyphNumber(self.print_inline_origin * 3.125))
            .operand(0).operand(GlyphNumber(device_width)).operand(GlyphNumber(height * 3.125));
        clip.clip_even_odd();
        if !rtl { self.viewport_extent=(device_width*0.23999999,height*3.125*0.23999999); }
        self.print_viewport = Some(std::str::from_utf8(&clip.finish()).unwrap().trim_end().into());
    }

    pub(crate) fn set_print_grid(&mut self, start: f32, local_y: f32, scale: f64, offset: f64) {
        // The page transform stack is constant for stitched operations.
        // Serialize it once with the same writer, preserving the order
        // and decimal representation of all three cm operations.
        self.end_device_space();
        let shift = if offset == 0. { 0. } else { -offset };
        let mut prefix = Content::with_capacity(96);
        if self.root_transform != Transform::identity() {
            if let Some(flip) = self.sheet_flip.as_deref() {
                prefix.op("cm").operand(Decimal(flip));
            } else {
                prefix.transform(self.root_transform.to_pdf_transform());
            }
        }
        prefix.op("cm").operand(Decimal("0.23999999 0 0 0.23999999 0 0"));
        let prefix = prefix.finish();
        let matrix = if let Some(clip) = &self.print_viewport {
            format!("{clip} n\n{scale} 0 0 {scale} 0 {shift}")
        } else {
            format!("{}\n{scale} 0 0 {scale} 0 {shift}", std::str::from_utf8(&prefix).unwrap())
        };
        let inner_matrix=format!("{}\n{scale} 0 0 {scale} 0 {shift}",std::str::from_utf8(&prefix).unwrap());
        self.grid = Some(Box::new(PrintGrid { start, local_y, matrix, inner_matrix, scroll: None, translated: None }));
    }

    pub(crate) fn translated_origin(&mut self, origin: Option<(f32, f32)>) -> Option<(f32, f32)> {
        let grid = self.grid.as_mut()?;
        std::mem::replace(&mut grid.translated, origin)
    }

    pub(crate) fn scroll_origin(&mut self, origin: Option<(f32, f32)>) -> Option<(f32, f32)> {
        let grid = self.grid.as_mut()?;
        std::mem::replace(&mut grid.scroll, origin)
    }

    // Reconstruct only translations on the CSS layout grid. Rotations,
    // arbitrary author transforms and offsets off that grid stay local.
    fn stitched_origin(&self) -> Option<(f32, f32)> {
        let grid = self.grid.as_ref()?;
        let scale = self.print_scale.as_ref().map_or(0.99999994, |p| p.0);
        let [a, 0., 0., d, x, y] = self.cur_transform().to_pdf_transform() else {
            return None;
        };
        if a != scale || d != scale { return None; }
        if x == 0. && y == grid.local_y {
            return (grid.start != 0. || self.print_scale.is_some()).then_some((0., grid.start));
        }
        let unit = a * 0.75;
        let recover = |value: f32| {
            // A percentage translation can bisect a LayoutUnit (e.g.
            // centering a box with an odd fixed-point height).
            let precision = if grid.translated.is_some() { 128. } else { 64. };
            let css = (value / unit * precision).round() / precision;
            let roundoff = 4. * f32::EPSILON * value.abs().max(1.);
            ((css * unit - value).abs() <= roundoff && roundoff < unit / 128.).then_some(css)
        };
        Some((recover(x)?, grid.start + recover(y - grid.local_y)?))
    }

    // Keep the run in stitched CSS coordinates and rotate about its
    // alphabetic baseline. Only recover exact print-grid quarter turns.
    fn sideways_text(&self, font: &Font, size: f32, x: f32, y: f32) -> Option<(PaintUnits, f32, f32)> {
        use skrifa::raw::TableProvider;
        let grid = self.grid.as_ref()?;
        let [0., s, t, 0., tx, ty] = self.cur_transform().to_pdf_transform() else { return None };
        if s != 0.99999994 || t != -s || (size / 0.75).fract() != 0.
            || crate::text::print_outlines(font) { return None; }
        let recover = |v: f32| {
            let step = s * 0.75;
            let css = (v / step * 64.).round() / 64.;
            let err = 4. * f32::EPSILON * v.abs().max(1.);
            ((css * step - v).abs() <= err && err < step / 128.).then_some(css)
        };
        let a = recover(tx)? - y / 0.75;
        let top = recover(ty - grid.local_y)?;
        let hhea = font.font_ref().hhea().ok()?;
        let em = (size / 0.75) / font.units_per_em();
        let u = a + (hhea.descender().to_i16() as f32 * em).round();
        let v = grid.start + top + (hhea.ascender().to_i16() as f32 * em).round();
        if (u + x / 0.75 - u) * 0.75 != x { return None; }
        Some((PaintUnits::Sideways((a + v) * 3.125, (top - u) * 3.125), u + x / 0.75, v))
    }

    pub(crate) fn marker_origin(&self) -> Option<(f32, f32)> {
        if self.bbox_important { return None; }
        self.stitched_origin().or_else(|| self.grid.as_ref().filter(|g| g.start == 0.
            && self.cur_transform() == Transform::from_scale(0.99999994, 0.99999994)).map(|_| (0.,0.)))
    }

    pub(crate) fn draw_print_marker(&mut self, path: &Path, fill: &Fill, sc: &mut SerializeContext) {
        self.draw_css_fill(path, fill, PaintUnits::Stitched, sc);
    }

    pub(crate) fn local_paint_basis(&self) -> Option<((f32,f32), (f32,f32))> {
        // Native page margins move the CSS paint origin for paths as well
        // as text. Keep the translation in the device matrix so conic
        // control points are subdivided in the original coordinate space.
        if let Some(origin) = self.page_text_origin {
            if !self.bbox_important && self.grid.is_none()
                && self.cur_transform() == Transform::from_scale(0.99999994, 0.99999994)
            {
                return Some((origin, origin));
            }
        }
        let grid = self.grid.as_ref()?;
        let (left, top) = grid.translated?;
        let (dx, dy) = self.stitched_origin()?;
        (self.print_scale.is_none() && grid.scroll.is_none() && !self.bbox_important)
            .then_some(((left, top), (left + dx, top + (dy - grid.start))))
    }

    pub(crate) fn draw_clipped_edge(
        &mut self,
        outer: &Path,
        side: &Path,
        rect: [f32; 4],
        color: rgb::Color,
        sc: &mut SerializeContext,
    ) -> bool {
        let Some((_, (x, y))) = self.local_paint_basis() else { return false };
        if sc.no_device_cs() || !self.graphics_states.cur().ext_g_state().empty() {
            return false;
        }
        self.end_rects();
        if !self.device_space(PaintUnits::Device) {
            return false;
        }
        self.content.save_state();
        for path in [outer, side] {
            Self::css_curve(&mut self.content, path);
            self.content.clip_nonzero();
            self.content.end_path();
        }
        self.content.transform([3.125, 0., 0., 3.125, x * 3.125, y * 3.125]);
        let [r, g, b] = print_rgb(color.to_pdf_color());
        self.content.set_fill_rgb(r, g, b);
        self.content.rect(rect[0], rect[1], rect[2], rect[3]);
        self.content.fill_nonzero();
        self.content.restore_state();
        true
    }

    pub(crate) fn draw_local_fill(&mut self, path: &Path, fill: &Fill, sc: &mut SerializeContext) {
        let (_, (x,y)) = self.local_paint_basis().expect("translated CSS fill");
        self.draw_css_fill(path, fill, PaintUnits::Translated(x,y), sc);
    }

    pub(crate) fn draw_print_outline(&mut self, path: &Path, stroke: &Stroke, sc: &mut SerializeContext) {
        let units = self.local_paint_basis().map_or(PaintUnits::Stitched,
            |(_, (x,y))| PaintUnits::Translated(x,y));
        self.residue = Residue::stroke(stroke);
        self.apply_op_in_units(units, |sb,_| sb.set_stroke_opacity(stroke.opacity),
            |sb,sc| {
                let pen = Stroke { width: stroke.width / 0.75, ..stroke.clone() };
                sb.content_set_stroke_properties(Rect::from_tsp(path.bounds()), &pen, sc);
                Self::css_curve(&mut sb.content, path);
                sb.content.stroke();
            }, sc);
    }

    /// Fill a list bullet around a point of the local CSS space. A document
    /// with many of them holds the outline once and places it by its center.
    pub(crate) fn draw_local_disc(
        &mut self, center: (f32, f32), radius: f32, fill: &Fill,
        outline: impl Fn((f32, f32)) -> Option<crate::geom::Path>, sc: &mut SerializeContext,
    ) {
        // A few of them compress better inline than an object would weigh.
        const INLINE: u32 = 3;
        // Deep in a long document the outline shows the rounding of its
        // coordinates. Chrome's does too, so keep it.
        const FAR: f32 = 16_384.;
        let slot = match sc.discs.iter().position(|disc| disc.0 == radius.to_bits()) {
            Some(slot) => slot,
            None => {
                sc.discs.push((radius.to_bits(), 0, None));
                sc.discs.len() - 1
            }
        };
        sc.discs[slot].1 += 1;
        if sc.discs[slot].1 <= INLINE || center.0.abs().max(center.1.abs()) > FAR {
            if let Some(path) = outline(center) {
                self.draw_local_fill(&path.0, fill, sc);
            }
            return;
        }
        // Print operands are exact for nonnegative coordinates only.
        let middle = radius.ceil();
        if sc.discs[slot].2.is_none() {
            let Some(path) = outline((middle, middle)) else { return };
            let mut content = Content::new();
            Self::css_curve(&mut content, &path.0);
            content.fill_nonzero();
            let content = content.finish();
            sc.register_limits(content.limits());
            let stream = Stream::new(
                content.into_vec(),
                Rect::from_tsp(path.0.bounds()),
                Vec::new(),
                ResourceDictionaryBuilder::new().finish(),
                false,
            );
            sc.discs[slot].2 = Some(sc.register_resourceable(XObject::new(stream, false, false, None)));
        }
        let Some(form) = sc.discs[slot].2.clone() else { return };
        let Some(bounds) = Rect::from_ltrb(
            center.0 - radius, center.1 - radius, center.0 + radius, center.1 + radius,
        ) else { return };
        let (_, (x,y)) = self.local_paint_basis().expect("translated CSS fill");
        self.residue = Residue::fill(&fill.paint);
        self.apply_op_in_units(PaintUnits::Translated(x,y), |sb, _| sb.set_fill_opacity(fill.opacity),
            |sb, sc| {
                sb.content_set_fill_properties(bounds, fill, sc);
                let name = sb.rd_builder.register_resource(form);
                sb.content.save_state();
                sb.content.op("cm").operand(Decimal("1 0 0 1"))
                    .operand(GlyphNumber(center.0 - middle)).operand(GlyphNumber(center.1 - middle));
                sb.content.x_object(name.to_pdf_name());
                sb.content.restore_state();
            }, sc);
    }

    fn draw_css_fill(&mut self, path: &Path, fill: &Fill, units: PaintUnits, sc: &mut SerializeContext) {
        // The marker is a solid fill with no pattern or bounding box dependency.
        debug_assert!(matches!(fill.paint.0, InnerPaint::Color(_)));
        self.residue = Residue::fill(&fill.paint);
        self.apply_op_in_units(units, |sb, _| sb.set_fill_opacity(fill.opacity),
            |sb, sc| {
                sb.content_set_fill_properties(Rect::from_tsp(path.bounds()), fill, sc);
                Self::css_curve(&mut sb.content, path);
                match fill.rule {
                    FillRule::NonZero => sb.content.fill_nonzero(),
                    FillRule::EvenOdd => sb.content.fill_even_odd(),
                };
            }, sc);
    }

    fn css_curve(content: &mut Content, path: &Path) {
        // A shortest round-trip f32 decimal still changes a double
        // precision consumer's cubic. Use the print operand precision.
        fn operand(v: f32) -> String {
            if v == 0. { return String::from("0"); }
            let exponent = ((v.to_bits() >> 23) as i32 - 126) as f64;
            let digits = 8 - (exponent * std::f64::consts::LOG10_2).floor() as i32;
            let mut power = 10_f64.powi(digits);
            if (v.abs() as f64 * power).round() >= 10. * (1 << 24) as f64 { power *= 0.1; }
            ((v as f64 * power).round() / power).to_string()
        }
        for segment in path.segments() {
            match segment {
                PathSegment::MoveTo(p) => { content.move_to(p.x, p.y); }
                PathSegment::CubicTo(a,b,c) => {
                    let mut op = content.op("c");
                    for v in [a.x,a.y,b.x,b.y,c.x,c.y] {
                        // Common nonnegative CSS curve operands use the
                        // same print decimal precision as the glyph writer.
                        // Avoid a temporary String and f64 -> shortest roundtrip.
                        if (1.0 / 65536.0..=16_777_216.).contains(&v) || v == 0. {
                            op.operand(GlyphNumber(v));
                        } else {
                            op.operand(Decimal(&operand(v)));
                        }
                    }
                }
                PathSegment::Close => { content.close_path(); }
                PathSegment::LineTo(p) => { content.line_to(p.x,p.y); }
                _ => unreachable!("CSS fills use lines and cubic arcs"),
            }
        }
    }

    pub(crate) fn content_save_state(&mut self) {
        self.content.save_state();

        if self.content.state_nesting_depth() > 28 {
            self.validation_errors
                .insert(ValidationError::TooHighQNestingLevel);
        }
    }

    pub(crate) fn mark_margin_boundary(&mut self) {
        if self.bbox_important || self.active_marked_content || self.margin_offsets.len() >= 16 {
            return;
        }
        if self.print_viewport.is_some() {
            self.end_device_space();
        } else {
            self.end_rects();
        }
        let pos = self.content.position();
        if self.margin_offsets.last() != Some(&pos) {
            self.margin_offsets.push(pos);
            self.counter_cuts.clear();
        }
    }

    pub(crate) fn finish(mut self, sc: &mut SerializeContext) -> Stream {
        self.end_device_space();
        let buf = self.content.finish();
        sc.register_limits(buf.limits());

        let mut stream = Stream::new(
            buf.into_vec(),
            self.bbox
                .unwrap_or(Rect::from_xywh(0.0, 0.0, 1.0, 1.0).unwrap()),
            self.validation_errors.into_iter().collect(),
            self.rd_builder.finish(),
            self.uses_mask,
        );
        stream.page_text = self.page_text;
        stream.prefix_len = self.prefix_len;
        stream.margin_offsets = self.margin_offsets;
        stream.counter_cuts = self.counter_cuts;
        stream
    }

    fn start_marked_content_prelude(&mut self) {
        self.end_device_space();
        if self.active_marked_content {
            panic!("can't start marked content twice");
        }

        self.active_marked_content = true;
    }

    #[track_caller]
    pub(crate) fn start_marked_content(&mut self, name: Name) {
        self.start_marked_content_prelude();
        self.content.begin_marked_content(name);
    }

    #[track_caller]
    pub(crate) fn start_marked_content_with_properties(
        &mut self,
        sc: &mut SerializeContext,
        mcid: Option<i32>,
        tag: ContentTag,
    ) {
        self.start_marked_content_prelude();

        let mut mc = self
            .content
            .begin_marked_content_with_properties(tag.name());
        let mut properties = mc.properties();

        if let Some(mcid) = mcid {
            properties.pairs([(Name(b"MCID"), mcid)]);
        }

        tag.write_properties(sc, properties);
    }

    pub(crate) fn start_logical_line(&mut self, text: &str, runs: usize) {
        debug_assert!(runs > 0 && self.logical_runs == 0);
        self.end_device_space();
        self.content.begin_actual_text(text);
        self.logical_runs = runs;
        self.logical_start = None;
    }

    pub(crate) fn end_logical_line(&mut self) {
        if self.logical_runs != 0 {
            self.content.end_marked_content();
            self.logical_runs = 0;
        }
    }

    pub(crate) fn end_marked_content(&mut self) {
        if !self.active_marked_content {
            panic!("can't end marked content when none has been started");
        }

        self.content.end_marked_content();
        self.active_marked_content = false;
    }

    pub(crate) fn concat_transform(&mut self, transform: &Transform) {
        self.graphics_states.transform(*transform);
    }

    pub(crate) fn cur_transform_with_root_transform(&self) -> Transform {
        self.root_transform.pre_concat(self.cur_transform())
    }

    pub(crate) fn cur_transform(&self) -> Transform {
        self.graphics_states.cur().transform()
    }

    pub(crate) fn save_graphics_state(&mut self) {
        self.graphics_states.save_state();
    }

    pub(crate) fn restore_graphics_state(&mut self) {
        self.graphics_states.restore_state();
    }

    pub(crate) fn set_blend_mode(&mut self, blend_mode: pdf_writer::types::BlendMode) {
        if blend_mode != pdf_writer::types::BlendMode::Normal {
            let state = ExtGState::new().blend_mode(blend_mode);
            self.graphics_states.combine(&state);
        }
    }

    pub(crate) fn expand_bbox(&mut self, new_bbox: Rect) {
        let new_bbox = self.graphics_states.transform_bbox(new_bbox);
        if let Some(bbox) = &mut self.bbox {
            bbox.expand(&new_bbox);
        } else {
            self.bbox = Some(new_bbox);
        }
    }

    pub(crate) fn draw_gradient_rect(
        &mut self,
        path: &Path,
        fill: &Fill,
        sc: &mut SerializeContext,
    ) -> bool {
        let Some([x, y, w, h]) = self.shader_bounds else {
            return false;
        };
        let t = self.cur_transform();
        if self.grid.is_some()
            || self.print_scale.is_some()
            || (t != Transform::identity() && t != Transform::from_scale(0.99999994, 0.99999994))
        {
            return false;
        }
        let b = path.bounds();
        let (u, v) = ((b.left() - x) / 0.75, (b.top() - y) / 0.75);
        if u < 0.
            || v < 0.
            || u + b.width() / 0.75 > (w / 0.75).ceil()
            || v + b.height() / 0.75 > (h / 0.75).ceil()
        {
            return false;
        }
        self.apply_op_in_units(
            PaintUnits::Translated(x / 0.75, y / 0.75),
            |sb, _| {
                sb.expand_bbox(Rect::from_tsp(b));
            },
            |sb, sc| {
                if b.right() > x + w || b.bottom() > y + h {
                    sb.content.rect(0., 0., w / 0.75, h / 0.75);
                    sb.content.clip_even_odd();
                    sb.content.end_path();
                }
                sb.content_set_fill_properties(Rect::from_tsp(b), fill, sc);
                sb.content.rect(u, v, b.width() / 0.75, b.height() / 0.75);
                sb.content.fill_nonzero();
            },
            sc,
        );
        true
    }

    pub(crate) fn draw_path(
        &mut self,
        path: &Path,
        mut fill: Option<&Fill>,
        stroke: Option<&Stroke>,
        sc: &mut SerializeContext,
    ) {
        if fill.is_none() && stroke.is_none() {
            return;
        }

        // Zero-size geometry, don't draw.
        if path.bounds().width() == 0.0 && path.bounds().height() == 0.0 {
            return;
        }

        // See issue 199.
        let is_line = path.verbs().len() == 2
            && path.verbs()[0] == PathVerb::Move
            && path.verbs()[1] == PathVerb::Line;
        let dont_fill = path.bounds().width() == 0.0 || path.bounds().height() == 0.0 || is_line;

        if dont_fill {
            match stroke.is_some() {
                // Some PDF viewers have bugs where they slightly fill zero-sized lines, so
                // don't draw them in the first place.
                false => return,
                // Don't fill, but we still want to draw the stroke, so don't return.
                true => {
                    fill = None;
                }
            }
        }

        let bbox_important = self.bbox_important;
        let calculate_bbox = |is_solid: bool| bbox_important || !is_solid;

        let stroke_bbox = |stroke: &Stroke| {
            if calculate_bbox(matches!(&stroke.paint.0, InnerPaint::Color(_))) {
                calculate_stroke_bbox(stroke, path).unwrap_or(Rect::from_tsp(path.bounds()))
            } else {
                Rect::from_tsp(path.bounds())
            }
        };

        let fill_prep = |sb: &mut ContentBuilder, fill: &Fill| {
            let has_pattern = matches!(fill.paint.0, InnerPaint::Pattern(_));
            let fill_opacity = fill.opacity;
            sb.expand_bbox(Rect::from_tsp(path.bounds()));

            // PDF viewers don't show patterns with fill/stroke opacities consistently.
            // Because of this, the opacity is accounted for in the pattern itself.
            if !has_pattern {
                sb.set_fill_opacity(fill_opacity);
            }
        };

        let stroke_prep = |sb: &mut ContentBuilder, stroke: &Stroke, stroke_bbox: Rect| {
            let is_pattern = matches!(stroke.paint.0, InnerPaint::Pattern(_));
            let stroke_opacity = stroke.opacity;
            sb.expand_bbox(stroke_bbox);

            // See comment in `set_fill_properties`
            if !is_pattern {
                sb.set_stroke_opacity(stroke_opacity);
            }
        };

        let fill_op = |sb: &mut ContentBuilder, sc: &mut SerializeContext, fill: &Fill| {
            let fill_rule = fill.rule;
            sb.content_set_fill_properties(Rect::from_tsp(path.bounds()), fill, sc);
            sb.content_draw_path(path.segments());

            match fill_rule {
                FillRule::NonZero => sb.content.fill_nonzero(),
                FillRule::EvenOdd => sb.content.fill_even_odd(),
            };
        };

        let stroke_op = |sb: &mut ContentBuilder,
                         sc: &mut SerializeContext,
                         stroke: &Stroke,
                         stroke_bbox: Rect| {
            sb.content_set_stroke_properties(stroke_bbox, stroke, sc);
            sb.content_draw_path(path.segments());
            sb.content.stroke();
        };

        let fill_stroke_op = |sb: &mut ContentBuilder,
                              sc: &mut SerializeContext,
                              fill: &Fill,
                              stroke: &Stroke,
                              stroke_bbox: Rect| {
            let fill_rule = fill.rule;
            sb.content_set_fill_properties(Rect::from_tsp(path.bounds()), fill, sc);
            sb.content_set_stroke_properties(stroke_bbox, stroke, sc);
            sb.content_draw_path(path.segments());

            match fill_rule {
                FillRule::NonZero => sb.content.fill_nonzero_and_stroke(),
                FillRule::EvenOdd => sb.content.fill_even_odd_and_stroke(),
            };
        };

        // Frame edges include both rectangles and sloped corners. Preserve
        // the original winding, and revert to points if the conversion
        // cannot round-trip even one vertex. Bboxes stay in local points.
        let frame = self.frame_origin.filter(|_| self.cur_transform() == Transform::identity()
            || self.cur_transform() == Transform::from_scale(0.99999994, 0.99999994));
        if (self.grid.is_some() || frame.is_some())
            && fill.is_some() != stroke.is_some()
            && fill.is_none_or(|f| matches!(f.paint.0, InnerPaint::Color(_)))
            && stroke.is_none_or(|s| s.dash.is_none() && matches!(s.paint.0, InnerPaint::Color(_)))
            && matches!(path.verbs(), [PathVerb::Move, PathVerb::Line, PathVerb::Line,
                                      PathVerb::Line, PathVerb::Close])
        {
            // RTL collapsed rules are snapped in the integer viewport.
            // Factor its fractional inline translation out before serialization.
            let rtl = self.print_inline_origin;
            let stitched = frame.map(|(x,y)| (-x,-y)).or_else(|| self.stitched_origin()).or_else(|| {
                // A square single-pixel frame on the first sheet has a
                // half-pixel centreline. Keep its pen and path in CSS units.
                let [a,b,c,d]=path.points() else {return None};
                let ink_rule = fill.is_some() && stroke.is_none() && !self.inner_clip.is_empty()
                    && self.print_inline_origin==0. && (c.y-a.y)==0.75 && (a.y/0.75).fract()==0.;
                ((ink_rule || stroke.is_some_and(|s| s.width==0.75)) && self.print_scale.is_none()
                    && self.cur_transform()==Transform::from_scale(0.99999994,0.99999994)
                    && self.grid.as_ref().is_some_and(|g| g.start==0. && g.translated.is_none() && g.scroll.is_none())
                    && a.x==d.x && a.y==b.y && b.x==c.x && c.y==d.y
                    && (ink_rule || [a.x,a.y,c.x,c.y].iter().all(|v| (v/0.75).fract().abs()==0.5)))
                    .then_some((0.,0.))
            });
            let origin = stitched.or_else(|| {
                (rtl != 0. && self.cur_transform() == Transform::from_scale(0.99999994,0.99999994))
                    .then_some((0.,0.))
            });
            if let Some((dx,dy)) = origin {
                let [a,b,c,d] = path.points() else { unreachable!() };
                let points = [a,b,c,d];
                let anchored = rtl != 0. && fill.is_some() && self.print_scale.is_none()
                    && self.grid.as_ref().is_some_and(|g|g.translated.is_none() && g.scroll.is_none())
                    && points.iter().all(|p| (p.x / 0.75 + dx - rtl).fract() == 0.
                        && (p.y / 0.75 + dy).fract() == 0.);
                if (anchored || stitched.is_some()) && points.iter().all(|p| (p.x / 0.75 + dx - dx) * 0.75 == p.x
                    && (p.y / 0.75 + dy - dy) * 0.75 == p.y)
                {
                    // The local basis applies to frames and crop marks as
                    // well as text. Do not fold a fractional translation
                    // into each rectangle coordinate before PDF playback.
                    let (units, dx, dy) = if let Some((left, top)) = frame {
                        (PaintUnits::Translated(left, top), dx, dy)
                    } else { self.grid.as_ref().and_then(|grid| {
                        let (left, top) = grid.translated?;
                        (self.print_scale.is_none() && grid.scroll.is_none()
                            && points.iter().all(|p| (p.x / 0.75 - left + left) * 0.75 == p.x
                                && (p.y / 0.75 - top + top) * 0.75 == p.y))
                            .then_some((PaintUnits::Translated(left + dx, top + (dy - grid.start)), -left, -top))
                    }).unwrap_or((PaintUnits::Stitched, dx, dy)) };
                    let (units,dx) = if anchored {
                        (PaintUnits::Translated(rtl,-self.grid.as_ref().unwrap().start),dx-rtl)
                    } else { (units,dx) };
                    let draw = |content: &mut Content| {
                        let (x,y) = (a.x / 0.75 + dx, a.y / 0.75 + dy);
                        if a.x == d.x && a.y == b.y && b.x == c.x && c.y == d.y
                            && c.x > a.x && c.y > a.y
                        {
                            content.rect(x, y, (c.x - a.x) / 0.75, (c.y - a.y) / 0.75);
                        } else {
                            content.move_to(x,y);
                            for p in [b,c,d] {
                                content.line_to(p.x / 0.75 + dx, p.y / 0.75 + dy);
                            }
                            content.close_path();
                        }
                    };
                    let bounds = Rect::from_tsp(path.bounds());
                    self.residue = match (fill, stroke) {
                        (Some(fill), _) => Residue::fill(&fill.paint),
                        (_, Some(stroke)) => Residue::stroke(stroke),
                        _ => None,
                    };
                    self.apply_op_in_units(units,
                        |sb, _| {
                            if let Some(f) = fill { fill_prep(sb, f); }
                            if let Some(s) = stroke { stroke_prep(sb, s, stroke_bbox(s)); }
                        },
                        |sb, sc| {
                            if let Some(f) = fill {
                                sb.content_set_fill_properties(bounds, f, sc);
                                draw(&mut sb.content);
                                match f.rule {
                                    FillRule::NonZero => sb.content.fill_nonzero(),
                                    FillRule::EvenOdd => sb.content.fill_even_odd(),
                                };
                            } else if let Some(s) = stroke {
                                let pen = Stroke { width: s.width / 0.75, ..s.clone() };
                                sb.content_set_stroke_properties(bounds, &pen, sc);
                                draw(&mut sb.content);
                                sb.content.stroke();
                            }
                        }, sc);
                    return;
                }
            }
        }

        match (fill, stroke) {
            (Some(fill), None) => {
                // The CSS-to-device CTM and a single re preserve integer
                // edges through both float and double precision rasterizers.
                // Only use the original positive winding and exact CSS operands.
                if matches!(fill.paint.0, InnerPaint::Color(_))
                    && self.cur_transform() == Transform::from_scale(0.99999994, 0.99999994)
                    && matches!(path.verbs(), [PathVerb::Move, PathVerb::Line, PathVerb::Line,
                        PathVerb::Line, PathVerb::Close])
                {
                    let [a,b,c,d] = path.points() else { unreachable!() };
                    // A bottom border can start at the lower right corner.
                    // Rotating this closed rectangle by two vertices preserves
                    // winding and lets the device path apply the fractional
                    // print clip. Leave inset paths and mitered corners alone.
                    let (a, b, c, d) = if self.page_text_origin.is_some()
                        && a.x > c.x && a.y > c.y
                        && self.shader_bounds.is_some_and(|bounds| a.x > bounds[0] + bounds[2])
                    {
                        (c, d, a, b)
                    } else {
                        (a, b, c, d)
                    };
                    if self.page_text_origin.is_some() && a.x == d.x && a.y == b.y && b.x == c.x
                        && c.y == d.y && c.x > a.x && c.y > a.y
                    {
                        if Rect::from_ltrb(a.x, a.y, c.x, c.y)
                            .is_some_and(|rect| self.try_device_rect(rect, fill, sc))
                        {
                            return;
                        }
                        let sheet = [a.x, a.y, c.x, c.y].iter().all(|n| (*n / 0.75).fract() == 0.);
                        if let Some((v, (left, top))) = self.page_edges([a.x, a.y, c.x, c.y])
                            .filter(|_| !sheet && self.stitched_origin().is_none() && !self.bbox_important)
                        {
                            self.residue = Some(Residue::Fill);
                            self.apply_op_in_units(PaintUnits::Translated(left, top),
                                |sb, _| fill_prep(sb, fill),
                                |sb, sc| {
                                    sb.content_set_fill_properties(Rect::from_tsp(path.bounds()), fill, sc);
                                    let mut re = sb.content.op("re");
                                    for v in [v[0], v[1], v[2] - v[0], v[3] - v[1]] {
                                        re.operand(GlyphNumber(v));
                                    }
                                    drop(re);
                                    match fill.rule {
                                        FillRule::NonZero => sb.content.fill_nonzero(),
                                        FillRule::EvenOdd => sb.content.fill_even_odd(),
                                    };
                                }, sc);
                            return;
                        }
                    }
                    if a.x == d.x && a.y == b.y && b.x == c.x && c.y == d.y
                        && c.x > a.x && c.y > a.y
                        && [a.x,a.y,c.x,c.y].iter().all(|n| (*n / 0.75).fract() == 0.
                            && (*n / 0.75) * 0.75 == *n)
                    {
                        let (x,y) = (a.x / 0.75, a.y / 0.75);
                        self.residue = Some(Residue::Fill);
                        self.apply_op_in_units(PaintUnits::Device,
                            |sb, _| fill_prep(sb, fill),
                            |sb, sc| {
                                sb.content_set_fill_properties(Rect::from_tsp(path.bounds()), fill, sc);
                                sb.content.rect(x, y, c.x / 0.75 - x, c.y / 0.75 - y);
                                match fill.rule {
                                    FillRule::NonZero => sb.content.fill_nonzero(),
                                    FillRule::EvenOdd => sb.content.fill_even_odd(),
                                };
                            }, sc);
                        return;
                    }
                }
                self.residue = Residue::fill(&fill.paint);
                self.apply_isolated_op(
                    |sb, _| {
                        fill_prep(sb, fill);
                    },
                    |sb, sc| {
                        fill_op(sb, sc, fill);
                    },
                    sc,
                );
            }
            (None, Some(stroke)) => {
                let stroke_bbox = stroke_bbox(stroke);

                self.residue = Residue::stroke(stroke);
                self.apply_isolated_op(
                    |sb, _| {
                        stroke_prep(sb, stroke, stroke_bbox);
                    },
                    |sb, sc| {
                        stroke_op(sb, sc, stroke, stroke_bbox);
                    },
                    sc,
                );
            }
            (Some(fill), Some(stroke)) => {
                let stroke_bbox = stroke_bbox(stroke);

                self.apply_isolated_op(
                    |sb, _| {
                        fill_prep(sb, fill);
                        stroke_prep(sb, stroke, stroke_bbox);
                    },
                    |sb, sc| {
                        fill_stroke_op(sb, sc, fill, stroke, stroke_bbox);
                    },
                    sc,
                );
            }
            (None, None) => unreachable!(),
        }
    }

    pub(crate) fn push_clip_path(&mut self, path: &Path, clip_rule: &FillRule) {
        self.end_device_space();
        self.content_save_state();
        let root = self.root_transform.to_pdf_transform();
        // Never subtract a fractional clip edge from the full sheet height
        // in f32. Keep the page flip separate, as for the content it clips.
        // Curved masks keep their own path precision and winding.
        let separate = matches!(path.verbs(), [PathVerb::Move, PathVerb::Line, PathVerb::Line, PathVerb::Line, PathVerb::Close])
            && self.cur_transform() == Transform::from_scale(0.99999994, 0.99999994)
            && matches!(root, [1.0, 0.0, 0.0, -1.0, 0.0, _]);
        let transform = if separate {
            self.emit_root();
            self.cur_transform()
        } else {
            self.cur_transform_with_root_transform()
        };
        let transformed=path.clone().transform(transform.to_tsp()).unwrap();
        // Do not intersect an already tighter author clip a second time.
        // A redundant page clip changes edge coverage in PDFium.
        let bounds=transformed.bounds();
        let (w,h)=self.viewport_extent;
        let top=if separate {0.} else {root[5]-h};
        self.inner_clip.push(bounds.left()>=0. && bounds.right()<=w
            // The MediaBox already limits the page at its top edge.
            && (separate || bounds.top()>=top) && (!separate || bounds.bottom()<=top+h));
        self.content_draw_path(transformed.segments());

        match clip_rule {
            FillRule::NonZero => self.content.clip_nonzero(),
            FillRule::EvenOdd => self.content.clip_even_odd(),
        };

        self.content.end_path();
        if separate { self.emit_root(); }
    }

    pub(crate) fn push_ink_clip(&mut self, path: &Path) {
        self.end_device_space();
        let flip = self.root_transform.to_pdf_transform();
        if self.grid.is_some() && self.print_scale.is_none()
            && path.verbs().chunks(5).all(|v| matches!(v, [PathVerb::Move, PathVerb::Line,
                PathVerb::Line, PathVerb::Line, PathVerb::Close]))
            && self.cur_transform() == Transform::from_scale(0.99999994, 0.99999994)
            && matches!(flip, [1., 0., 0., -1., 0., _]) {
            // Decoration cuts have already been formed in local points.
            // Keep the sheet flip separate and avoid another scale roundtrip.
            self.inner_clip.push(false);
            self.content_save_state();
            self.emit_root();
            // Emit the outside and the exclusion contours from the
            // top-right corner in the device clip winding order.
            // An exclusion meeting the physical page edge is a notch
            // in the outer contour. Clipping two overlapping contours
            // independently changes antialiasing beside the descender.
            // The decoration builder sorts and merges cuts left to right.
            let contours = match path.points() {
                [a, b, c, d, lo, hi, base, _, rest @ ..]
                    if a.x < 0. && lo.x <= 0. && hi.x > 0. && hi.x < b.x
                        && lo.y > a.y && base.y < d.y =>
                {
                    self.content.move_to(b.x, b.y);
                    self.content.line_to(0., a.y);
                    self.content.line_to(0., lo.y);
                    self.content.line_to(hi.x, hi.y);
                    self.content.line_to(base.x, base.y);
                    self.content.line_to(0., base.y);
                    self.content.line_to(0., d.y);
                    self.content.line_to(c.x, c.y);
                    self.content.line_to(b.x, b.y);
                    self.content.close_path();
                    rest
                }
                points => points,
            };
            for rect in contours.chunks_exact(4) {
                let [a,b,c,d] = rect else { unreachable!() };
                self.content.move_to(b.x,b.y);
                for p in [a,d,c,b] { self.content.line_to(p.x,p.y); }
                self.content.close_path();
            }
            self.content.clip_even_odd();
            self.content.end_path();
            self.emit_root();
        } else {
            self.push_clip_path(path, &FillRule::EvenOdd);
        }
    }

    pub(crate) fn push_mask_clip(&mut self, path: &Path) {
        self.end_device_space();
        // The page flip is its own inverse. Emit it separately so small
        // local edges retain their precision, as for the fills they clip.
        let flip = self.root_transform;
        if let ([1.0, 0.0, 0.0, -1.0, 0.0, _], Some(local)) =
            (flip.to_pdf_transform(), path.clone().transform(self.cur_transform().to_tsp())) {
            self.inner_clip.push(false);
            self.content_save_state();
            self.emit_root();
            self.content_draw_path(local.segments());
            self.content.clip_even_odd();
            self.content.end_path();
            self.emit_root();
        } else {
            self.push_clip_path(path, &FillRule::EvenOdd);
        }
    }

    pub(crate) fn pop_clip_path(&mut self) {
        self.inner_clip.pop();
        self.content.restore_state();
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn draw_glyphs(
        &mut self,
        start: Point,
        sc: &mut SerializeContext,
        fill: Option<&Fill>,
        stroke: Option<&Stroke>,
        context_color: rgb::Color,
        glyphs: &[impl Glyph],
        font: Font,
        text: &str,
        font_size: f32,
    ) {
        if fill.is_none() && stroke.is_none() {
            return;
        }

        let (x, y) = (start.x, start.y);
        self.graphics_states.save_state();

        // Calculating the glyphs bbox is very expensive but not always necessary, so omit
        // if not needed.
        let bbox_important = self.bbox_important;
        let calculate_bbox = |is_solid: bool| bbox_important || !is_solid;

        let fill_action = |sb: &mut ContentBuilder, sc: &mut SerializeContext, fill: &Fill| {
            let bbox = if calculate_bbox(matches!(&fill.paint.0, InnerPaint::Color(_))) {
                let bbox = get_glyphs_bbox(glyphs, x, y, font_size, font.clone());
                sb.expand_bbox(bbox);
                bbox
            } else {
                Rect::from_xywh(0.0, 0.0, 1.0, 1.0).unwrap()
            };

            sb.content_set_fill_properties(bbox, fill, sc)
        };

        let stroke_action =
            |sb: &mut ContentBuilder, sc: &mut SerializeContext, stroke: &Stroke| {
                let bbox = if calculate_bbox(matches!(&stroke.paint.0, InnerPaint::Color(_))) {
                    // TODO: Bbox should also account for stroke.
                    let bbox = get_glyphs_bbox(glyphs, x, y, font_size, font.clone());
                    sb.expand_bbox(bbox);
                    bbox
                } else {
                    Rect::from_xywh(0.0, 0.0, 1.0, 1.0).unwrap()
                };

                sb.content_set_stroke_properties(bbox, stroke, sc);
            };

        let set_fill_opacity = |sb: &mut ContentBuilder, fill: &Fill| {
            // PDF viewers don't show patterns with fill/stroke opacities consistently.
            // Because of this, the opacity is accounted for in the pattern itself.
            if !matches!(&fill.paint.0, &InnerPaint::Pattern(_)) {
                sb.set_fill_opacity(fill.opacity);
            }
        };

        let set_stroke_opacity = |sb: &mut ContentBuilder, stroke: &Stroke| {
            // PDF viewers don't show patterns with fill/stroke opacities consistently.
            // Because of this, the opacity is accounted for in the pattern itself.
            if !matches!(&stroke.paint.0, &InnerPaint::Pattern(_)) {
                // PDF viewers don't show patterns with fill/stroke opacities consistently.
                // Because of this, the opacity is accounted for in the pattern itself.
                sb.set_stroke_opacity(stroke.opacity);

                // See the comment in `stroke-action` for why we also set the fill opacity.
                sb.set_fill_opacity(stroke.opacity);
            }
        };

        match (fill, stroke) {
            (Some(f), Some(s)) => {
                set_fill_opacity(self, f);
                set_stroke_opacity(self, s);

                self.fill_stroke_glyph_run(
                    x,
                    y,
                    sc,
                    TextRenderingMode::FillStroke,
                    false, None,
                    |sb, sc| {
                        fill_action(sb, sc, f);
                        stroke_action(sb, sc, s);
                    },
                    glyphs,
                    font.clone(),
                    context_color,
                    text,
                    font_size,
                );
            }
            (Some(f), None) => {
                set_fill_opacity(self, f);

                self.fill_stroke_glyph_run(
                    x,
                    y,
                    sc,
                    TextRenderingMode::Fill,
                    matches!(f.paint.0, InnerPaint::Color(_)),
                    match &f.paint.0 {
                        InnerPaint::Color(Color::Regular(crate::color::RegularColor::Rgb(c)))
                            if f.opacity == NormalizedF32::ONE => Some(*c),
                        _ => None,
                    },
                    |sb, sc| {
                        fill_action(sb, sc, f);
                    },
                    glyphs,
                    font.clone(),
                    context_color,
                    text,
                    font_size,
                );
            }
            (None, Some(s)) => {
                set_stroke_opacity(self, s);

                self.fill_stroke_glyph_run(
                    x,
                    y,
                    sc,
                    TextRenderingMode::Stroke,
                    false, None,
                    |sb, sc| {
                        stroke_action(sb, sc, s);
                    },
                    glyphs,
                    font.clone(),
                    context_color,
                    text,
                    font_size,
                );
            }
            (None, None) => unreachable!(),
        }

        self.graphics_states.restore_state();
    }

    /// Encode a successive sequence of glyphs that share the same properties and
    /// can be encoded with one text showing operator.
    #[allow(clippy::too_many_arguments)]
    #[inline(always)]
    fn encode_consecutive_glyph_run(
        &mut self,
        pen: &mut Option<PrintPen>,
        units: PaintUnits,
        sc: &mut SerializeContext,
        cur_x: &mut f32,
        cur_y: f32,
        font_identifier: FontIdentifier,
        pdf_font: &dyn PdfFont,
        size: f32,
        context_color: rgb::Color,
        glyphs: &[impl Glyph],
        text: &str,
        cids: &[u16],
    ) {
        let font_name = self
            .rd_builder
            .register_resource(sc.register_font_identifier(font_identifier));
        // The CSS style bridge stores hundredths. Recover a lost ULP
        // from the point conversion only for CSS-space text.
        let size = if matches!(units, PaintUnits::Css | PaintUnits::Stitched | PaintUnits::Translated(..) | PaintUnits::Device) {
            print_size(size)
        } else { size };
        let name = font_name.to_pdf_name();
        if self.scope_font.as_ref().is_some_and(|(n, s)| n.as_slice() == name.0 && *s == size.to_bits()) {
            // Still selected in this scope.
        } else if size.fract() != 0.0 && (matches!(units, PaintUnits::Stitched | PaintUnits::Translated(..) | PaintUnits::Device) || self.css_text(&pdf_font.font())) {
            self.content.op("Tf").operand(font_name.to_pdf_name()).operand(GlyphNumber(size));
        } else {
            self.content.set_font(font_name.to_pdf_name(), size);
        }
        self.scope_font = Some((name.0.into(), size.to_bits()));
        if pen.as_ref().is_some_and(|p|p.previous.is_some()) {
            // Td below is relative to the preceding glyph's line matrix.
        } else if self.synthetic_italic {
            // Blink uses a quarter-em shear. PDF text space flips the y axis.
            self.content.op("Tm").operand(1).operand(0).operand(0.25f32).operand(-1)
                .operand(GlyphNumber(*cur_x)).operand(GlyphNumber(cur_y));
        } else if units != PaintUnits::Stitched && self.print_scale.is_some() && (*cur_x / 0.75).fract() != 0.0 {
            // Round the original CSS operand before converting to points.
            // The product is a decimal, so avoid another f32 round trip.
            let px = (*cur_x / 0.75).abs();
            let exponent = ((px.to_bits() >> 23) as i32 - 126) as f64;
            let digits = 8 - (exponent * std::f64::consts::LOG10_2).floor() as i32;
            let mut power = 10_f64.powi(digits);
            if (px as f64 * power).round() >= 10.0 * (1 << 24) as f64 { power *= 0.1; }
            let x = ((*cur_x / 0.75) as f64 * power).round() * 0.75 / power;
            let decimal = format!("{x:.10}");
            self.content.op("Tm").operand(1).operand(0).operand(0).operand(-1)
                .operand(Decimal(&decimal)).operand(cur_y);
        } else if pen.is_some() && cfg!(feature = "chrome-print") {
            // Quartz accumulates the decimal operands in higher precision.
            // Preserve the print spelling of each run start and relative step.
            self.content.op("Tm").operand(1).operand(0).operand(0).operand(-1)
                .operand(GlyphNumber(*cur_x)).operand(GlyphNumber(cur_y));
        } else {
            self.content.set_text_matrix(
                Transform::from_row(1.0, 0.0, 0.0, -1.0, *cur_x, cur_y).to_pdf_transform(),
            );
        }

        let last_resort = pdf_font.font().postscript_name() == Some("LastResort");
        for glyph in glyphs {
            if glyph.glyph_id() == GlyphId::new(0) || last_resort {
                sc.register_validation_error(ValidationError::ContainsNotDefGlyph(
                    pdf_font.font(),
                    glyph.location(),
                    text[glyph.text_range()].to_string(),
                ));
            }
        }

        if let Some(state) = pen {
            if (state.cid || state.fractional_cid) && !pdf_font.cid_widths().is_empty() {
                // The text line matrix survives a change in marked content.
                // Only move it when nominal widths no longer reach the next
                // shaped position, including a mark above/below the baseline.
                // Keep the 16.16 shaping pen independent of PDF /W rounding.
                let mut spaces = smallvec::SmallVec::<[usize; 4]>::new();
                let flush = |content: &mut Content, bytes: &[u8], spaces: &mut smallvec::SmallVec<[usize; 4]>| {
                    // ReversedChars disallows interior spaces in a string.
                    // Keep the show operation atomic while splitting its strings.
                    if spaces.first().is_some_and(|&end| end < bytes.len()) {
                        let mut show = content.show_positioned();
                        let mut items = show.items();
                        let mut start = 0;
                        for &end in spaces.iter() {
                            items.item(BinaryStr(&bytes[start..end]));
                            start = end;
                        }
                        if start < bytes.len() { items.item(BinaryStr(&bytes[start..])); }
                    } else {
                        content.op("Tj").operand(BinaryStr(bytes));
                    }
                    spaces.clear();
                };
                let face = pdf_font.font();
                let scale = size / face.units_per_em();
                let mut automatic = 0_f32;
                let mut previous_isolated = false;
                let mut last = None;
                self.scratch.clear();
                for (index, g) in glyphs.iter().enumerate() {
                    let id = cids.get(index).copied().map(crate::text::PDFGlyph::Cid)
                    .unwrap_or_else(|| pdf_font.get_gid(ColoredGlyph::new(g.glyph_id(), context_color), &text[g.text_range()]).unwrap());
                    let crate::text::PDFGlyph::Cid(cid) = id else { unreachable!() };
                    let range = g.text_range();
                    let isolated = face.encoded_scalar(g.glyph_id()).is_some_and(|cp| {
                        let mut chars = text[range.clone()].chars();
                        chars.next().map(|c| c as u32) != Some(cp) || chars.next().is_some()
                    });
                    let origin = state.fixed as f32 / 65536. + g.x_offset(size);
                    let reposition = if state.fractional_cid {
                        state.previous.is_none_or(|(start,y)| origin-start!=automatic || y!=cur_y)
                    } else {state.next_origin != Some((origin,cur_y))};
                    if !self.scratch.is_empty() && (reposition || ((previous_isolated || isolated) && last != Some(range.clone()))) {
                        flush(&mut self.content, &self.scratch, &mut spaces);
                        self.scratch.clear();
                    }
                    if reposition {
                        let (x,y) = state.previous.unwrap_or((0.,cur_y));
                        if x != origin || y != cur_y || state.previous.is_some() {
                            self.content.op("Td").operand(GlyphNumber(origin - x)).operand(GlyphNumber(y - cur_y));
                        }
                        state.previous = Some((origin,cur_y));
                        automatic = 0.;
                    }
                    if state.fractional_cid { automatic += pdf_font.cid_widths()[cid as usize] * scale; }
                    else { state.next_origin = Some((origin + pdf_font.cid_widths()[cid as usize] * scale,cur_y)); }
                    let advance = g.x_advance(size);
                    // Non-binary ems need separate quantization of the
                    // nominal font callback and the pair positioning delta.
                    state.fixed += if state.fractional_cid {
                        let base = pdf_font.cid_widths()[cid as usize];
                        let delta = g.x_advance(1.) * face.units_per_em() - base;
                        if base.fract()==0. && (delta-delta.round()).abs()<0.001 && advance>0. {
                            (base * scale * 65536.).trunc() as i64 + (delta.round() * scale * 65536.).round() as i64
                        } else {
                            (advance*65536.).trunc() as i64
                        }
                    } else {(advance*65536.).round() as i64};
                    *cur_x += advance;
                    previous_isolated = isolated;
                    id.encode_into(&mut self.scratch);
                    if self.scratch.len() > 2 && text.get(range.clone()) == Some(" ") {
                        spaces.push(self.scratch.len());
                    }
                    last = Some(range);
                }
                if !self.scratch.is_empty() { flush(&mut self.content, &self.scratch, &mut spaces); }
                return;
            }
            // Keep a single text-show operator only while PDF's default
            // advance agrees exactly with the next visual position.
            let widths = pdf_font.outline_widths();
            let group = pdf_font.units_per_em() == 1000. && !widths.is_empty();
            // Subset creation can send the first occurrence through this
            // path. Apply the same pair rounding used for subsequent rows.
            let row_face = (self.clip_rows && !group && !state.fixed_advances
                && glyphs.len() > 1 && pdf_font.units_per_em() == PDF_UNITS_PER_EM
                && !pdf_font.cid_widths().is_empty()
                && (size.fract() == 0. || glyphs[1..].iter().any(|g| g.x_advance(1.) != glyphs[0].x_advance(1.)))
                && glyphs.iter().all(|g| g.x_offset(1.) == 0. && g.y_offset(1.) == 0.
                    && text.get(g.text_range()).is_some_and(|v| v.chars().count() == 1)))
                .then(|| pdf_font.font());
            // Only validated single-font runs with no marked spans reach
            // this branch. The first move must start at the established Tm.
            if !group && cids.len() >= 2 && cids.len() <= 64 && cids.len() == glyphs.len()
                && !state.fixed_advances && state.fixed == 0 && state.previous.is_none()
                && glyphs[0].x_offset(size) == 0.
            {
                let mut moves = [0.; 64];
                let (fixed, prev, _) = horizontal_steps(
                    glyphs, &mut moves, size, pdf_font.units_per_em(), Some(cur_x), row_face.as_ref(),
                );
                state.fixed = fixed;
                state.previous = Some((prev, cur_y));
                let counter = !self.margin_offsets.is_empty() && self.counter_cuts.is_empty()
                    && cids.len() <= 6
                    && glyphs.iter().all(|g| matches!(text.as_bytes().get(g.text_range()), Some([b'0'..=b'9'])));
                self.content.op("Tj").operand(HorizontalRun {
                    encoding: RunEncoding::Identity,
                    counter_cuts: counter.then_some(&mut self.counter_cuts),
                    steps: self.steps.get_or_insert_with(|| Box::new([EncodedStep::default(); 64])),
                    moves: &moves[..cids.len()],
                    cids,
                });
                return;
            }
            self.scratch.clear();
            let mut automatic = 0.;
            for (index, g) in glyphs.iter().enumerate() {
                // GPOS placement is rounded independently of the nominal advance.
                let offset = (g.x_offset(size)*65536.).round() as i64;
                // The paint origin is the float32 pen plus the separately
                // converted GPOS placement. Do not round their fixed sum.
                let origin = (state.fixed as f32 + offset as f32) / 65536.;
                let id = cids.get(index).copied().map(crate::text::PDFGlyph::Cid)
                    .unwrap_or_else(|| pdf_font.get_gid(ColoredGlyph::new(g.glyph_id(), context_color), &text[g.text_range()]).unwrap());
                let keep = (group || row_face.is_some()) && !self.scratch.is_empty()
                    && state.previous.is_some_and(|(prev,y)| y == cur_y && origin - prev == automatic);
                // Subset and ActualText boundaries flush a Tj without
                // changing the accumulated advance or text line matrix.
                if keep {
                    use skrifa::MetadataProvider;
                    let prior = index - 1;
                    let before = &glyphs[prior];
                    let subset = |id: GlyphId| id.to_u32().saturating_sub(1) / 255;
                    let face = pdf_font.font();
                    let map = face.font_ref().charmap();
                    let mapped = |id: GlyphId, r: std::ops::Range<usize>| {
                        let mut chars = text.get(r).unwrap_or("").chars();
                        chars.next().and_then(|c| map.map(c)) == Some(skrifa::GlyphId::new(id.to_u32())) && chars.next().is_none()
                    };
                    if subset(before.glyph_id()) != subset(g.glyph_id())
                        || (before.text_range() != g.text_range()
                            && (!mapped(before.glyph_id(), before.text_range())
                                || !mapped(g.glyph_id(), g.text_range()))) {
                        self.show_glyph_bytes();
                        self.scratch.clear();
                    }
                }

                let mut emitted = false;
                if !keep {
                    if !self.scratch.is_empty() {
                        self.show_glyph_bytes();
                        self.scratch.clear();
                    }
                    if let Some((previous, y)) = state.previous {
                        match id {
                            crate::text::PDFGlyph::Cid(cid)
                                if cfg!(feature = "compact-streams") && !group && row_face.is_none() && y == cur_y =>
                            {
                                self.show_horizontal_cid(origin - previous, cid);
                                emitted = true;
                            }
                            crate::text::PDFGlyph::Cid(cid) if y == cur_y && !group && row_face.is_none() => {
                                self.content.op("Tj").operand(CidStep {
                                    advance: origin - previous, cid,
                                    steps: self.steps.get_or_insert_with(|| Box::new([EncodedStep::default(); 64])),
                                });
                                emitted = true;
                            }
                            _ => {
                                self.content.op("Td").operand(GlyphNumber(origin - previous))
                                    .operand(GlyphNumber(y - cur_y));
                            }
                        }
                    } else if origin != 0. {
                        self.content.op("Td").operand(GlyphNumber(origin)).operand(0);
                    }
                    state.previous = Some((origin,cur_y));
                    automatic = 0.;
                }
                if let (true, crate::text::PDFGlyph::Type3(index)) = (group, id) {
                    automatic += (size / 1000.) * widths[index as usize];
                } else if let (Some(_), crate::text::PDFGlyph::Cid(cid)) = (&row_face, id) {
                    automatic += pdf_font.cid_widths()[cid as usize] * (size / PDF_UNITS_PER_EM);
                }
                state.fixed += if state.fixed_advances {
                    (g.x_advance(size) * 65536.).round() as i64
                } else {
                    row_step(g, size, pdf_font.units_per_em(), row_face.as_ref())
                        .unwrap_or_else(|| print_step(g, size, pdf_font.units_per_em()))
                };
                if !emitted {
                    id.encode_into(&mut self.scratch);
                }
                *cur_x += g.x_advance(size);
            }
            if !self.scratch.is_empty() { self.show_glyph_bytes(); }
            return;
        }

        // Keep the authored pen separate from the default CID width. PDFium
        // quantizes /W, so a kerned start must be a real text position.
        if cfg!(feature = "chrome-print") && !pdf_font.cid_widths().is_empty()
            && matches!(units, PaintUnits::Device | PaintUnits::Stitched | PaintUnits::Translated(..))
            && glyphs.len() > 1 && glyphs.iter().all(|g| g.x_offset(1.) == 0.) {
            let em = pdf_font.font().units_per_em();
            let widths = pdf_font.cid_widths();
            let px = if (size * 100.).round() == size * 100. { size }
                else if ((size * 100.).round() / 100. - size).abs() <= size * f32::EPSILON {
                    (size * 100.).round() / 100.
                } else { size };
            self.scratch.clear();
            let mut pen = 0i64;
            let mut previous = 0.;
            let mut reset = false;
            let mut natural = 0.;
            for (index, g) in glyphs.iter().enumerate() {
                let id = cids.get(index).copied().map(crate::text::PDFGlyph::Cid)
                    .unwrap_or_else(|| pdf_font.get_gid(ColoredGlyph::new(g.glyph_id(), context_color), &text[g.text_range()]).unwrap());
                if reset {
                    self.show_glyph_bytes();
                    self.scratch.clear();
                    let now = pen as f32 / 65536.;
                    self.content.op("Td").operand(now - previous).operand(0);
                    previous = now;
                }
                id.encode_into(&mut self.scratch);
                let width = match id {
                    crate::text::PDFGlyph::Cid(cid) => widths[cid as usize] / em,
                    _ => unreachable!(),
                };
                // Font callbacks truncate the nominal width to 16.16.
                // GPOS then rounds its adjustment separately. Reconstruct
                // only integral design-unit pairs, never spacing or marks.
                let base = width * em;
                let kern = g.x_advance(1.) * em - base;
                let advance = if kern.abs() > 0.5 && (kern - kern.round()).abs() < 0.001
                    && base.fract() == 0. && g.x_advance(1.) > 0.
                {
                    let factor = px * 65536. / em;
                    ((base * factor).trunc() + (kern.round() * factor).round()) / 65536.
                } else {
                    (g.x_advance(px) * 65536.).trunc() / 65536.
                };
                // Normalizing through em units can move an unchanged advance
                // by one float ULP. Compare before truncating to 16.16.
                // A fractional size can still have an exact 16.16 step
                // for every design unit. Preserve contiguous default CIDs.
                reset = (px * 65536. / em).fract() != 0. ||
                    ((g.x_advance(1.) - width) * pdf_font.units_per_em()).abs() > 0.001;
                pen += (advance * 65536.) as i64;
                // An integral design-unit scale is sufficient, but not
                // necessary. Skia accumulates actual scaled glyph widths.
                if self.clip_rows && em == PDF_UNITS_PER_EM {
                    let crate::text::PDFGlyph::Cid(cid) = id else { unreachable!() };
                    natural += widths[cid as usize] * (px / em);
                    reset = pen as f32 / 65536. - previous != natural;
                    if reset { natural = 0.; }
                }
                *cur_x += g.x_advance(size);
            }
            self.show_glyph_bytes();
            return;
        }

        // If it's just a single glyph and without an x_offset, there is no need for individual
        // positioning, so we can use `Tj` instead of `TJ`. The reason we're doing this is because
        // Acrobat's copy-paste is a bit buggy if `/ActualText` is used at the end of a line, but
        // only if `TJ` is used. With `Tj`, it's fine.
        if let [glyph] = glyphs {
            if approx_eq!(f32, glyph.x_offset(1.0), 0.0, epsilon = 0.001) {
                self.encode_single_glyph(cur_x, pdf_font, size, context_color, glyph, text);
                return;
            }
        }

        self.encode_glyphs_with_individual_positioning(
            cur_x,
            pdf_font,
            size,
            context_color,
            glyphs,
            text,
        );
    }

    fn encode_single_glyph(
        &mut self,
        cur_x: &mut f32,
        pdf_font: &dyn PdfFont,
        size: f32,
        context_color: rgb::Color,
        glyph: &impl Glyph,
        text: &str,
    ) {
        let pdf_glyph = pdf_font
            .get_gid(ColoredGlyph::new(glyph.glyph_id(), context_color), &text[glyph.text_range()])
            .unwrap();
        self.scratch.clear();
        let encoded = &mut self.scratch;
        pdf_glyph.encode_into(encoded);
        self.content.op("Tj").operand(BinaryStr(encoded));
        *cur_x += glyph.x_advance(size);
    }

    fn encode_glyphs_with_individual_positioning(
        &mut self,
        cur_x: &mut f32,
        pdf_font: &dyn PdfFont,
        size: f32,
        context_color: rgb::Color,
        glyphs: &[impl Glyph],
        text: &str,
    ) {
        self.scratch.clear();
        let encoded = &mut self.scratch;

        let mut adjustment = 0.0;
        let mut origin = *cur_x;
        // Both em sizes and the font are invariant within a PDF glyph group.
        // Keep the division and scaling order identical to the single-glyph path.
        let font = pdf_font.font();
        let em = font.units_per_em();
        let pdf_em = pdf_font.units_per_em();
        let widths = pdf_font.cid_widths();
        let mut previous_space = false;
        let mut positioned = self.content.show_positioned();
        let mut items = positioned.items();

        for glyph in glyphs {
            let pdf_glyph = pdf_font
                .get_gid(ColoredGlyph::new(glyph.glyph_id(), context_color), &text[glyph.text_range()])
                .unwrap();

            let scale = |val| val * pdf_em;

            let x_advance = scale(glyph.x_advance(1.0));
            // CID registration already measured the unscaled advance for
            // this instance. Zero also represents absent metrics, so use
            // the original lookup for zero widths and non-CID glyphs.
            let width = match pdf_glyph {
                crate::text::PDFGlyph::Cid(cid) => widths.get(cid as usize).copied().filter(|w| *w != 0.),
                _ => None,
            };
            let font_advance = width.or_else(|| font.advance_width(glyph.glyph_id()))
                .map(|n| scale(n / em));
            let x_offset = scale(glyph.x_offset(1.0));

            adjustment += x_offset;

            // Make sure we don't write miniscule adjustments
            if !approx_eq!(f32, adjustment, 0.0, epsilon = 0.001) {
                if !encoded.is_empty() {
                    items.item(BinaryStr(encoded));
                    encoded.clear();
                }

                // Adjustment is always in 1000 units, even for Type3 fonts.
                // A kerned space ends a segment. Anchor the next segment
                // at its shaped position independently of a reader's CID
                // width precision. Td uses the previous line matrix.
                if x_offset == 0. && *cur_x > origin
                    && (previous_space || text.as_bytes().get(glyph.text_range().start) == Some(&b' '))
                {
                    items.finish();
                    positioned.finish();
                    self.content.op("Td").operand(*cur_x - origin).operand(0);
                    origin = *cur_x;
                    positioned = self.content.show_positioned();
                    items = positioned.items();
                } else {
                    items.adjust(-(adjustment / pdf_em * PDF_UNITS_PER_EM));
                }
                adjustment = 0.0;
            }

            pdf_glyph.encode_into(encoded);

            if let Some(font_advance) = font_advance {
                adjustment += x_advance - font_advance;
            }

            previous_space = text.as_bytes().get(glyph.text_range().start) == Some(&b' ');
            adjustment -= x_offset;
            // cur_x/cur_y and glyph metrics are in user space units.
            *cur_x += glyph.x_advance(size);
        }

        if !encoded.is_empty() {
            items.item(BinaryStr(encoded));
        }

        items.finish();
        positioned.finish();
    }

    // The ordinary page writer already folds adjacent text scopes in
    // apply_op_in_units. For an unchanged translated scope, do the same
    // join before building another graphics state. Only use an existing
    // one-to-one Unicode mapping. The page worker can also emit one
    // explicit kerning step. More complex runs retain the general writer.
    #[allow(clippy::too_many_arguments)]
    fn append_table_cell(
        &mut self,
        sc: &mut SerializeContext,
        font: &Font,
        size: f32,
        color: rgb::Color,
        origin: (f32, f32),
        x: f32,
        y: f32,
        glyphs: &[impl Glyph],
        text: &str,
    ) -> bool {
        let Some(last) = self.scope.as_ref() else { return false };
        let em = font.units_per_em();
        if !binary_em(font) || !(2..=64).contains(&glyphs.len()) || glyphs.len() != text.len()
            || (size * 65536. / em).fract() != 0. || print_size(size) != size
            || self.device_scope != DeviceScope::Device
            || last.units != Some(PaintUnits::Translated(origin.0, origin.1))
            || last.end != self.content.position() || self.margin_offsets.last() == Some(&last.end)
            || self.scope_mode != Some(TextRenderingMode::Fill) || self.scope_fill != Some(color.into())
            || self.content.state_nesting_depth() != 1 || self.inner_clip.last() == Some(&true)
            || !self.graphics_states.cur().ext_g_state().empty() || self.active_marked_content
            || self.synthetic_italic || self.print_scale.is_some() || self.bbox_important
            || self.print_inline_origin != 0. || self.print_viewport.is_some()
            || self.sheet_flip.is_none() || sc.no_device_cs() || crate::text::print_outlines(font)
            || font.postscript_name() == Some("LastResort")
            || !self.content.as_bytes()[..last.close].ends_with(b"\nET\n")
        {
            return false;
        }
        let Some((selected, selected_size)) = self.scope_font.as_ref() else { return false };
        if *selected_size != size.to_bits() {
            return false;
        }
        let binding = self.cell_face.as_deref().filter(|b| b.font == *font);
        let registered;
        let container = if let Some(b) = binding {
            if b.name != *selected {
                return false;
            }
            &b.subset
        } else {
            registered = sc.register_font_container(font.clone());
            &registered
        };
        let fonts = container.borrow();
        let cid = fonts.cid_font();
        let Some(table) = cid.ascii_entries() else { return false };
        let widths = cid.widths();
        let mut bytes = [0; 128];
        let mut split = 0;
        for (i, (g, b)) in glyphs.iter().zip(text.bytes()).enumerate() {
            let Some(entry) = table.get(b as usize) else { return false };
            let pair = entry.get();
            let id = pair as u16;
            if id == 0 || pair >> 16 == 0 || pair >> 16 != g.glyph_id().to_u32()
                || g.text_range() != (i..i + 1) || g.x_offset(1.) != 0. || g.y_offset(1.) != 0.
            {
                return false;
            }
            if widths[id as usize] != g.x_advance(1.) * em {
                if split != 0 || self.page_text.is_none() {
                    return false;
                }
                split = i + 1;
            }
            bytes[2 * i..2 * i + 2].copy_from_slice(&id.to_be_bytes());
        }
        if binding.is_none() {
            let name = self.rd_builder.register_resource(sc.register_font_identifier(cid.identifier()));
            if selected.as_slice() != name.to_pdf_name().0 {
                return false;
            }
            if self.page_text.is_some() && self.cell_face.is_none() {
                let subset = container.clone();
                drop(fonts);
                self.cell_face = Some(Box::new(CellFace {
                    font: font.clone(), subset, name: selected.clone(),
                }));
            }
        }
        // Inserting immediately before ET leaves the balanced parent
        // scope intact. Further cells can share the same insertion point.
        self.previous_pen = None;
        let last = self.scope.as_mut().unwrap();
        if let Some(batch) = self.page_text.as_mut().filter(|_| self.margin_offsets.is_empty()) {
            let step = if split != 0 && split < glyphs.len() {
                // Match encode_consecutive_glyph_run's signed 16.16 pen. Only
                // integral design widths at an exact scale enter this path.
                if size.fract() != 0. || size > 64. || size <= 0. {
                    return false;
                }
                let mut pen = 0i64;
                for g in &glyphs[..split] {
                    let width = g.x_advance(1.) * em;
                    if width.fract() != 0. || width < 0. || width > 65535. {
                        return false;
                    }
                    pen += (g.x_advance(size) * 65536.).trunc() as i64;
                }
                pen as f32 / 65536.
            } else {
                split = 0;
                0.
            };
            if batch.push(last.close - 3, x, y, &bytes[..glyphs.len() * 2], split, step) {
                return true;
            }
        }
        if split != 0 {
            return false;
        }
        self.content.save_state();
        self.content.truncate(last.close - 3);
        self.content.set_text_matrix([1., 0., 0., -1., x, y]);
        self.content.op("Tj").operand(BinaryStr(&bytes[..glyphs.len() * 2]));
        self.content.end_text();
        last.close = self.content.position();
        self.content.restore_state();
        last.end = self.content.position();
        true
    }

    // Narrow the transform selection in fill_stroke_glyph_run to the
    // untranslated device branch with a page-local text origin.
    pub(crate) fn try_table_text(
        &mut self,
        sc: &mut SerializeContext,
        start: Point,
        font: &Font,
        size: f32,
        glyphs: &[impl Glyph],
        text: &str,
        color: rgb::Color,
        layout: Option<&positioned::Layout>,
    ) -> bool {
        let Some((left, top)) = self.page_text_origin else {
            return false;
        };
        if !cfg!(feature = "chrome-print")
            || self.continue_pen
            || self.cur_transform() != Transform::from_scale(0.99999994, 0.99999994)
            || self.stitched_origin().is_some()
            || self.grid.as_ref().is_some_and(|g| g.scroll.is_some())
            || (size / 0.75) * 0.75 != size
            || (start.x / 0.75) * 0.75 != start.x
            || (start.y / 0.75) * 0.75 != start.y
        {
            return false;
        }
        let x = start.x / 0.75 - left;
        let y = start.y / 0.75 - top;
        let size = size / 0.75;
        if (x + left) * 0.75 != start.x
            || (y + top) * 0.75 != start.y
            || !binary_em(font) && !layout.map_or_else(
                || glyphs.iter().any(|g| (g.x_advance(size) * 65536.).fract() != 0.),
                |p| p.fractional,
            )
        {
            return false;
        }
        if self.rect_color.is_none() {
            return self.append_table_cell(sc, font, size, color, (left, top), x, y, glyphs, text);
        }
        self.try_band_text(sc, font, size, color, (left, top), x, y, glyphs, text, layout)
    }

    // Use the same pen, font, subset and text matrix as the ordinary
    // writer. Deferred text must never change shaping or font registration.
    #[allow(clippy::too_many_arguments)]
    fn try_band_text(
        &mut self, sc: &mut SerializeContext, font: &Font, size: f32, color: rgb::Color,
        translation: (f32, f32), x: f32, y: f32, glyphs: &[impl Glyph], text: &str,
        layout: Option<&positioned::Layout>,
    ) -> bool {
        if self.bbox_important || self.synthetic_italic || self.print_scale.is_some()
            || self.print_viewport.is_some() || self.print_inline_origin != 0.
            || !self.graphics_states.cur().ext_g_state().empty() || self.active_marked_content
            || self.content.state_nesting_depth() != 2 || sc.no_device_cs()
            || !(if binary_em(font) { 1 } else { 2 }..=64).contains(&glyphs.len()) || glyphs[0].x_offset(1.) != 0.
            || !size.is_finite() || size <= 0. || !font.variation_coordinates().is_empty()
            || (!binary_em(font) && font.units_per_em() != 1000. && 1000. % font.units_per_em() != 0.)
            || font.postscript_name() == Some("LastResort")
            || self.band.as_ref().is_some_and(|b| {
                let limit = if sc.row_forms.is_some() { 128 } else { 32 };
                b.runs >= limit || (b.runs > 0 && b.translation != translation)
            })
        {
            return false;
        }
        let initial_size = size;
        let size = print_size(size);
        let band = self.band.get_or_insert_with(|| Box::new(TextBand::new()));
        // A changed baseline may use a relative cm only when the
        // incremental and absolute page translations agree in binary32.
        if band.local_rows && band.runs != 0 && band.baseline != y {
            let next = if band.right == f32::NEG_INFINITY && y.fract() == 0. && y.abs() < 8_388_608. {
                y
            } else if y.fract() != 0. || y.abs() >= 8_388_608. {
                0.
            } else {
                band.baseline
            };
            let top = self.root_transform.to_pdf_transform()[5] - (translation.1 * 3.125) * 0.23999999;
            let from = top - band.baseline * 0.75;
            if from - (next - band.baseline) * 0.75 != top - next * 0.75 {
                return false;
            }
        }
        let slot = match band.faces.iter().position(|f| f.font == *font) {
            Some(slot) => slot,
            None => {
                if crate::text::print_outlines(font) {
                    return false;
                }
                let face = BandFace {
                    volume: 0,
                    proofs: AdvanceProofs::default(),
                    correction: EncodedStep::default(),
                    font: font.clone(),
                    subset: sc.register_font_container(font.clone()),
                    select: None,
                };
                if band.faces.len() < 4 {
                    band.faces.push(face);
                    band.faces.len() - 1
                } else {
                    // Preserve the active selection even on a failed lookup.
                    // Cache capacity must never decide which runs may batch.
                    let spare = if matches!(band.font, Some((3, _, _))) {
                        2
                    } else {
                        3
                    };
                    band.faces[spare] = face;
                    spare
                }
            }
        };
        let face = &mut band.faces[slot];
        let n = glyphs.len();
        let mut codes = [0; 64];
        let mut scratch = [0.; 64];
        let binary = binary_em(font);
        // Register new glyphs in source order, exactly as the ordinary writer
        // would. A run that needs ActualText goes there afterwards.
        let known = binary && (known_cids(&face.subset.borrow(), glyphs, text, &mut codes[..n])
            || glyphs.windows(2).all(|w| w[0].text_range().end <= w[1].text_range().start)
                && !use_text_spanner(glyphs, text, color, &mut face.subset.borrow_mut())
                && known_cids(&face.subset.borrow(), glyphs, text, &mut codes[..n]));
        let fonts = face.subset.borrow();
        let cid = fonts.cid_font();
        let mut jumps = Jumps::new();
        let mut ink = None;
        let (ids, fixed, last, distance, advance, moves): (&[u16], _, _, _, _, &[f32]) = if binary {
            if !known {
                return false;
            }
            let Some(run) = nominal_run(
                glyphs, &codes[..n], font, cid.widths(), size, x, text, &mut jumps,
            ) else { return false };
            // Large faces declare boxes wide enough to reach the next column.
            // The glyphs in this subset give a closer bound on the ink.
            ink = cid.ink().map(|(right, below)| {
                let scale = size / font.units_per_em();
                (run.reach + right * scale, below.max(0.) * scale)
            });
            (&codes[..n], 0, run.last, run.last, None, &[])
        } else {
            let Some(run) = positioned::place(
                &fonts, glyphs, text, layout, &mut codes[..n], &mut scratch[..n],
                size, x, font.units_per_em(), &mut face.proofs, sc.row_forms.as_ref().map(|_| font),
                (band.runs != 0).then_some(band.spacing),
            ) else { return false };
            let positioned::Run { ids, fixed, last, distance, placement } = run;
            let (advance, moves) = match placement {
                positioned::Placement::Tracked(value) => (Some(value), &[][..]),
                positioned::Placement::Explicit(offsets) => (None, offsets),
            };
            (ids, fixed, last, distance, advance, moves)
        };
        let spacing = advance.map(|a| a.spacing);
        // An absent face bound falls back to an em square for layout.
        // It cannot establish that two paint operations are disjoint.
        let bounds = font.bbox();
        if bounds.left() == 0. && bounds.top() == 0.
            && bounds.width() == font.units_per_em() && bounds.height() == font.units_per_em()
        {
            return false;
        }
        // Use the full face's ink bound, including overhanging glyphs.
        // Leave an extra two CSS pixels for edge antialiasing and rounding.
        let (reach, below) = ink.unwrap_or((
            last + bounds.right().max(0.) * size / font.units_per_em(),
            (-bounds.top()).max(0.) * size / font.units_per_em(),
        ));
        let right = (translation.0 + x + reach + 2.) * 0.75;
        // Accumulating 64 relative moves should consume less than a pixel
        // of the guard band even in readers using single-precision matrices.
        let extent = x.abs() + translation.0.abs() + distance;
        if !right.is_finite() || extent * 64. * f32::EPSILON >= 1. {
            return false;
        }
        // The ordinary writer only keeps a pen for explicit positions.
        self.previous_pen = (!binary)
            .then_some((PaintUnits::Translated(translation.0, translation.1), x, y, initial_size, fixed));
        // The font box is Y-up. Its minimum Y bounds descenders.
        // Keep two CSS pixels of clearance. Disable vertical deferral
        // where cancellation in large stitched offsets could consume it.
        let bottom = if sc.row_forms.is_some() && y.abs() + translation.1.abs() < 524288. {
            (translation.1 + y + below + 2.) * 0.75
        } else {
            f32::INFINITY
        };
        // Keep the local form ink within PDFium's small-text range so
        // neighboring cells still extract as a line. Reconstruct Td only
        // on the exact horizontal grid and under the current font subset.
        if let Some(pen) = band.line.filter(|pen| {
            advance.is_none() && !binary && self.stitched_rows && n >= 5 && cid.can_encode_short()
                && band.strips.lines >= 4 && band.fill == Some(color) && band.baseline == y
                && (0.0..1024.).contains(&x) && (x * 64.).fract() == 0.
                && translation.0.fract() == 0. && translation.0.abs() < 1024.
                && size * bounds.height() / font.units_per_em() * 0.1875 < 4.5
                && pen.y == 0. && pen.delta(x, 0., distance, moves, 255.).is_some()
                // delta bounds the relative displacement before adjustment.
                && LinePen::adjustment(pen.base) == 0 && LinePen::adjustment(x) == 0
                && LinePen::adjustment(x - pen.base) == 0
                // Leave two form units for rasterizer edge coverage. The
                // text may have large overhangs even for a short string.
                && (extent + bounds.left().abs().max(bounds.right().abs()) * size
                    / font.units_per_em()) * 0.1875 <= 510.
                && bounds.top().abs().max(bounds.bottom().abs()) * size
                    / font.units_per_em() * 0.1875 <= 510.
        }) {
            let reference = cid.compact_face(sc).get_ref();
            if let Some(cached) = Phrase::form(
                sc, font, ids, moves, size, translation.0, x, pen.base, reference,
            ).filter(|_| band.local_rows) {
                self.rd_builder.register_row(cached.dictionary, cached.form);
                band.content.append_balanced(&cached.call);
                band.line = None;
                band.bottom = band.bottom.max(bottom);
                band.right = band.right.max(right);
                band.runs += 1;
                return true;
            }
        }
        let content = &mut band.content;
        let mut replay = false;
        if !band.checked_heading && band.runs != 0 && band.right == f32::NEG_INFINITY {
            band.checked_heading = true;
            if let Some(offsets) = band.heading.take().filter(|_| {
                let height = self.root_transform.to_pdf_transform()[5];
                let local = (translation.1 + band.baseline) * 0.75;
                self.stitched_rows && band.runs > 1 && band.baseline != 0. && band.baseline != y
                    && (band.fill != Some(color) || band.font.is_some_and(|f| (f.0, f.1) != (slot, size)))
                    && (0.0..=2048.).contains(&self.sheet_width)
                    && (0.0..=2048.).contains(&height) && (0.0..=height).contains(&local)
            }) {
                if let Some((dict, form)) = replay_heading(
                    sc, content, offsets, self.rd_builder.fonts.references(), translation, band.baseline,
                ) {
                    self.rd_builder.register_row(dict, form);
                    band.pending_joins.clear();
                    band.spacing = 0.;
                    band.line = None;
                    band.fill = None;
                    band.font = None;
                    band.baseline = 0.;
                    replay = true;
                }
            }
        }
        let mut start = 0;
        if band.runs == 0 || replay {
            band.local_rows = band.checked_heading && self.stitched_rows
                && translation.1.abs() < 4_000_000.
                && sc.row_forms.as_ref().is_some_and(|f| f.has_cell_forms);
            band.translation = translation;
            content.save_state();
            content.transform([3.125, 0., 0., 3.125, translation.0 * 3.125, translation.1 * 3.125]);
            start = content.position();
            band.setup = if band.runs == 0 { start } else { 0 };
            content.begin_text();
            // The page starts in fill mode, and other paints are scoped
            // by q/Q. Keep the ordinary path byte-stable on short pages.
            if sc.row_forms.is_none() {
                content.set_text_rendering_mode(TextRenderingMode::Fill);
            }
        }
        if band.fill != Some(color) {
            band.palette.select(content, color, sc.row_forms.is_some());
            band.fill = Some(color);
        }
        // A stitched table already established repetition before paint.
        // Select the compact resource on its first run so both proportional
        // and tracked cells can replay the same encoding on every page.
        // For ordinary pages retain the existing volume gate.
        let short = if sc.row_forms.as_ref().is_some_and(|rows| rows.stitched) {
            cid.can_encode_short()
        } else {
            sc.has_row_templates() && spacing.is_some() && cid.use_short_codes(&mut face.volume, n)
        };
        let key = (slot, size, short);
        if band.font != Some(key) {
            if let Some((_, _, select)) = face
                .select
                .as_ref()
                .filter(|(old, c, _)| *old == size && *c == short)
            {
                content.append_balanced(select);
            } else {
                let selected = if short {
                    cid.compact_face(sc)
                } else {
                    sc.register_font_identifier(cid.identifier())
                };
                let name = self.rd_builder.register_resource(selected);
                let mut select = Content::with_capacity(32);
                select.op("Tf").operand(name.to_pdf_name()).operand(GlyphNumber(size));
                content.append_balanced(&select);
                face.select = Some((size, short, select));
            }
            band.font = Some(key);
        }
        // A shared integer baseline makes each subsequent Tm independent
        // of the row number. The text matrix flips Y, hence the negative
        // rise. Fractional baselines end the optimization. The surrounding
        // q/Q contains the rise even in readers that persist it across BT.
        let original_y = y;
        if band.right == f32::NEG_INFINITY {
            let previous = if band.runs == 0 { 0. } else { band.baseline };
            band.baseline = if sc.row_forms.is_some() && y.fract() == 0. && y.abs() < 8_388_608. {
                y
            } else {
                0.
            };
            if band.baseline != previous {
                let rise = content.position();
                TextBand::move_baseline(content, band.local_rows, previous, band.baseline);
                if band.runs == 0 && !band.checked_heading {
                    band.heading = Some((start, rise, content.position()));
                }
            }
        } else if band.baseline != 0. && band.baseline != y {
            // Only single-baseline strips can be replayed as one heading.
            band.heading = None;
            // A different integral baseline is an exact local Y offset.
            // Each origin has magnitude below 2^23, so their difference
            // is exact too. Re-anchor instead of accumulating moves.
            if y.fract() != 0. || y.abs() >= 8_388_608. {
                TextBand::move_baseline(content, band.local_rows, band.baseline, 0.);
                band.baseline = 0.;
            }
            band.line = None;
        }
        let y = y - band.baseline;
        let aligned = sc.row_forms.is_some() && x.abs() <= 1024. && (x * 64.).fract() == 0.
            && y.abs() <= 8_388_608. && y.fract() == 0.;
        let delta = band.line.filter(|_| aligned).and_then(|pen| {
            // A nominal string has no moves of its own. Only its start
            // has to compose, and that lies on the 1/64 px grid.
            pen.delta(x, y, distance, moves, if binary { 1024. } else { 255. }).map(|d| (pen.base, d))
        });
        let (base, (offset, extra, vertical)) = delta.unwrap_or((x, (x, 0, y)));
        // Explicit per-glyph Td changes the line matrix. Re-anchor the
        // next run in that case, even if this run began with a safe Td.
        // Nominal strings advance in text space and leave the line pen alone.
        band.line = (aligned && (spacing.is_some() || binary && jumps.iter().all(|j| matches!(j.1, Jump::Adjust(_)))))
            .then_some(LinePen { base, x, y });
        // The same printed origins recur down a table. Reuse the complete
        // operator only after deriving the live line state and decimal
        // correction. The key distinguishes absolute from relative moves.
        // A table column repeats a placement program, even when every
        // cell has different text. Cache the entire state transition,
        // including a possible reset to zero spacing. A missing Tc is
        // distinct from an explicit zero. Keep font and paint selection
        // on the normal path and never cache glyphs or source strings.
        let next_spacing = spacing.unwrap_or(0.);
        let change = (band.spacing != next_spacing).then_some(next_spacing);
        band.spacing = next_spacing;
        let mut write_position = |dst: &mut Content| {
            let mut matrix = dst.op(if delta.is_some() { "Td" } else { "Tm" });
            if delta.is_none() {
                matrix.operand(Decimal("1 0 0 -1"));
            }
            if delta.is_some() && (extra != 0 || LinePen::adjustment(offset) != 0) {
                matrix.operand(MicroUnits((offset as f64 * 1_000_000.) as i32 + extra));
            } else if offset.fract() == 0. {
                matrix.operand(GlyphNumber(offset));
            } else {
                let index = (offset.to_bits().wrapping_mul(0x9e3779b9) >> 26) as usize;
                matrix.operand(Correction(offset, &mut band.origins[index]));
            }
            matrix.operand(GlyphNumber(vertical));
            drop(matrix);
            if let Some(tc) = change {
                if tc == 0. {
                    dst.op("Tc").operand(0);
                } else {
                    dst.op("Tc").operand(Correction(tc, &mut face.correction));
                }
            }
        };
        if let Some(forms) = sc.row_forms.as_deref_mut().filter(|_| aligned && vertical == 0.) {
            let key = (offset.to_bits(), extra, delta.is_some(), change.map(f32::to_bits));
            let h = ((offset * 64.) as i32 as u32).wrapping_mul(0x9e3779b9);
            let slot = &mut forms.matrices[(h >> 27) as usize];
            let (saved, op) = slot.get_or_insert_with(|| {
                let mut op = Content::with_capacity(32);
                write_position(&mut op);
                op.compact_numeric_ops();
                (key, op)
            });
            if *saved == key {
                content.append_balanced(op);
            } else {
                write_position(content);
            }
        } else {
            write_position(content);
        }
        if aligned && !binary && band.strips.lines < 4 {
            let previous = band.strips.base;
            band.strips
                .observe(self.sheet_width, x, original_y, fixed as f32 / 65536., size);
            if previous != band.strips.base && band.strips.lines == 0 {
                band.pending_joins.clear();
            } else if band.strips.lines >= 4 && !band.pending_joins.is_empty() {
                content.join_literal_shows(&band.pending_joins);
                band.pending_joins.clear();
            }
        }
        if binary {
            show_nominal(content, ids, &jumps, short);
        } else if let Some(advance) = advance {
            if let Some(forms) = sc.row_forms.as_deref_mut() {
                let mask = if aligned
                    && (band.strips.lines >= 4 || short)
                    && (forms.stitched || advance.spacing.abs() <= 1. / 65536.)
                    && (0.0..1024.0).contains(&x)
                    && translation.0.fract() == 0.
                    && translation.0.abs() < 1024.
                    && font.units_per_em() == 1000.
                    && self.sheet_width > 0.
                {
                    let key = CellKey {
                        sheet: self.sheet_width,
                        x,
                        shift: translation.0,
                        size,
                        advance,
                    };
                    // Hash snapped layout units. Float exponent bits tend
                    // to cluster columns on the right side of the sheet.
                    let start = ((x * 64.) as u32).wrapping_mul(0x9e3779b9) >> 28;
                    let mut joins = 0;
                    for probe in 0..4 {
                        let index = (start as usize + probe) % forms.placements.len();
                        let slot = &mut forms.placements[index];
                        let seq = slot.get_or_insert_with(|| {
                            CellPlan::compile(key, font, n.next_power_of_two())
                        });
                        if seq.key == key && seq.font == *font {
                            joins = seq.mask(ids, glyphs, forms.stitched);
                            break;
                        }
                    }
                    joins
                } else {
                    0
                };
                let mask = mask | 1u64 << (n - 1);
                content.before_string();
                if short {
                    if band.strips.lines < 4 {
                        // Emit separate shows until the density check succeeds.
                        // Each unjoined code occupies five bytes: (x)Tj.
                        let mut joins = mask & !(1u64 << (n - 1));
                        while joins != 0 && band.pending_joins.len() < 128 {
                            let offset = content.position() + 5 * joins.trailing_zeros() as usize + 2;
                            band.pending_joins.push(offset);
                            joins &= joins - 1;
                        }
                        content.show_delimited(ShortCodes(ids, 1u64 << (n - 1)));
                    } else {
                        content.show_delimited(ShortCodes(ids, mask));
                    }
                } else {
                    content.show_delimited(EncodedSequence(ids, mask));
                }
            } else {
                content.op("Tj").operand(SpacedRun(ids));
            }
        } else {
            HorizontalRun {
                encoding: if short { RunEncoding::Compact } else { RunEncoding::Identity },
                counter_cuts: None,
                steps: self.steps.get_or_insert_with(|| Box::new([EncodedStep::default(); 64])),
                moves, cids: ids,
            }.show(content, sc.row_forms.as_deref_mut(), font, cid.widths(),
                aligned.then_some(RunOrigin { x, relative: x - base, size }));
        }
        band.bottom = band.bottom.max(bottom);
        band.right = band.right.max(right);
        band.runs += 1;
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn fill_stroke_glyph_run(
        &mut self,
        x: f32,
        ys: f32,
        sc: &mut SerializeContext,
        fill_render_mode: TextRenderingMode,
        solid_fill: bool,
        opaque: Option<rgb::Color>,
        action: impl FnOnce(&mut ContentBuilder, &mut SerializeContext),
        glyphs: &[impl Glyph],
        font: Font,
        context_color: rgb::Color,
        text: &str,
        font_size: f32,
    ) {
        if glyphs.is_empty() {
            return;
        }

        // Keep the original CSS units for variable outlines. A separately
        // rounded page transform and em correction can change coverage.
        // Whole CSS sizes with exactly representable run origins can use
        // native CSS text operands without re-rounding a glyph origin.
        let point_x = x;
        let stitched = self.stitched_origin();
        // Synthetic outlines still use static font advances. As with
        // variable Type 3 faces, PDF readers must see the explicit pen.
        let outline = crate::text::print_outlines(&font);
        // Type 3 widths outside the 1000-em convention are interpreted
        // differently by readers. Keep the existing synthetic TJ path there.
        let positioned = outline && crate::text::positioned_outline(&font)
            && (stitched.is_some() || self.css_text(&font));
        let device_units = !positioned
            && self.cur_transform() == Transform::from_scale(0.99999994, 0.99999994)
            && (font_size / 0.75) * 0.75 == font_size
            && (x / 0.75) * 0.75 == x && (ys / 0.75) * 0.75 == ys
            && !outline;
        let origin = stitched.filter(|&(dx,dy)| {
            solid_fill
                && (font_size / 0.75) * 0.75 == font_size
                && (x / 0.75 + dx - dx) * 0.75 == x
                && (ys / 0.75 + dy - dy) * 0.75 == ys
                && (positioned || !outline)
        });
        let scroll = self.grid.as_ref().and_then(|g| g.scroll).filter(|_| {
            device_units && solid_fill && self.print_scale.is_none()
        });
        // A translated paint subtree has a local text matrix. Flattening
        // its origin into a stitched Tm changes PDFium's f32 composition.
        let translated = origin.and_then(|(dx, dy)| {
            let grid = self.grid.as_ref()?;
            let (left, top) = grid.translated?;
            let (u, v) = (x / 0.75 - left, ys / 0.75 - top);
            (self.print_scale.is_none() && grid.scroll.is_none()
                && (u + left) * 0.75 == x && (v + top) * 0.75 == ys)
                .then_some((left + dx, top + (dy - grid.start), u, v))
        }).or_else(|| {
            let (left,top)=self.page_text_origin?;
            let (u,v)=(x/0.75-left,ys/0.75-top);
            (device_units && solid_fill && (u+left)*0.75==x && (v+top)*0.75==ys)
                .then_some((left,top,u,v))
        });
        let sideways = if origin.is_none() && solid_fill && !positioned && self.print_scale.is_none() {
            self.sideways_text(&font, font_size, x, ys)
        } else { None };
        let units = if let Some((u, v)) = scroll { PaintUnits::Scroll(u, v) }
            else if let Some((units, _, _)) = sideways { units }
            else if let Some((tx, ty, _, _)) = translated { PaintUnits::Translated(tx, ty) }
            else if origin.is_some() { PaintUnits::Stitched }
            else if device_units { PaintUnits::Device }
            else if positioned && self.css_text(&font) { PaintUnits::Css }
            else { PaintUnits::Points };
        let (x, ys, font_size) = if let Some((u,v)) = scroll {
            (x / 0.75 - u, ys / 0.75 - v, font_size / 0.75)
        } else if let Some((_, _, u, v)) = translated {
            (u, v, font_size / 0.75)
        } else if let Some((dx,dy)) = origin {
            (x / 0.75 + dx, ys / 0.75 + dy, font_size / 0.75)
        } else if let Some((_, u, v)) = sideways {
            (u, v, font_size / 0.75)
        } else if matches!(units, PaintUnits::Css | PaintUnits::Device) {
            (x / 0.75, ys / 0.75, font_size / 0.75)
        } else {
            (x, ys, font_size)
        };
        // Recover a CSS span origin after an f32 alignment sum and
        // point conversion only within their rounding error. Keep the
        // 16.16 glyph pen and genuine fractional glyph positions intact.
        let x = if positioned && self.print_scale.is_none()
            && matches!(units, PaintUnits::Stitched | PaintUnits::Css | PaintUnits::Translated(..)) {
            let grid = (x * 64.).round() / 64.;
            // Offset addition, run alignment and the point round-trip each
            // introduce error, even for a nominally integral grid position.
            let tolerance = (3. * x.abs() * f32::EPSILON).min(1. / 4096.);
            if (grid - x).abs() <= tolerance { grid } else { x }
        } else { x };
        // Preserve the original viewport transform for text. Glyphs
        // remain relative to that matrix through all Tm and Td operations.
        let (units, x) = if self.print_inline_origin != 0.
            && matches!(units, PaintUnits::Css | PaintUnits::Device | PaintUnits::Stitched) {
            let offset = self.print_inline_origin;
            let top = if units == PaintUnits::Stitched { -self.grid.as_ref().unwrap().start } else { 0. };
            (PaintUnits::Translated(offset, top), x - offset)
        } else { (units, x) };
        let previous = self.previous_pen.take();
        if self.logical_runs != 0 && self.logical_start.is_none() {
            self.logical_start = Some((point_x, x, ys));
        }
        let resume = std::mem::take(&mut self.continue_pen);
        let inherited = previous.filter(|&(prior, start, baseline, size, fixed)| {
            let end = start + fixed as f32 / 65536.;
            // Css outlines and Device CIDs serialize the same two matrices.
            let same_space = units == prior || (matches!(units, PaintUnits::Css | PaintUnits::Device)
                && matches!(prior, PaintUnits::Css | PaintUnits::Device));
            resume && same_space && baseline == ys && size == font_size
                && (x - end).abs() <= 4. * f32::EPSILON * x.abs().max(end.abs())
        });
        let explicit_cid = cfg!(feature = "chrome-print") && !positioned
            && matches!(units, PaintUnits::Device | PaintUnits::Stitched | PaintUnits::Translated(..))
            && !(font.units_per_em() as u32).is_power_of_two()
            && glyphs.iter().any(|g| (g.x_advance(font_size)*65536.).fract() != 0.);
        if self.rect_color.is_some() && inherited.is_none() && self.logical_runs == 0
            && (explicit_cid || (cfg!(feature = "chrome-print") && !outline && binary_em(&font)))
        {
            if let (Some(color), PaintUnits::Translated(tx, ty)) = (opaque, units) {
                if self.try_band_text(sc, &font, font_size, color, (tx, ty), x, ys, glyphs, text, None) {
                    return;
                }
            }
        }
        self.residue = (solid_fill && fill_render_mode == TextRenderingMode::Fill).then_some(Residue::Fill);
        let closing_line = self.logical_runs == 1;
        self.text_op = true;
        self.apply_op_in_units(
            units,
            |_, _| {},
            |sb, sc| {
                let mut cur_x = x;
                let mut cur_y = ys;
                // Marked-content spans may divide a single shaped run. Keep
                // the pen across them, scoped to this one text object.
                // A non-binary em can require explicit steps even at an
                // integer size. Preserve run positioning across RTL spans.
                let mut pen = (inherited.is_some() || explicit_cid || (positioned && matches!(units, PaintUnits::Css | PaintUnits::Stitched | PaintUnits::Translated(..))))
                    .then(|| PrintPen {
                        // Existing integral-PDF-width fonts keep explicit Td
                        // positions. Fractional /W entries need Skia grouping
                        // to avoid viewer-dependent rounding between CIDs.
                        fractional_cid: explicit_cid && 1000. % font.units_per_em() != 0.,
                        fixed_advances: positioned && crate::text::variable_outline(&font),
                        ..PrintPen::default()
                    });

                if let Some((_, start, _, _, fixed)) = inherited {
                    cur_x = start;
                    // The next font receives its span offset as a float.
                    // Keep signed 16.16 inside each span, round once when
                    // crossing the shaping-to-paint boundary.
                    if let Some(p) = &mut pen {
                        p.fixed = (fixed as f32) as i64;
                    }
                }
                let span_start = cur_x;
                // When the glyph ranges are monotonically decreasing, the glyphs are in reverse
                // order and we should write `/ReversedChars` marked content.
                let reversed = glyphs.len() > 1
                    && glyphs
                        .windows(2)
                        .all(|w| w[0].text_range().start >= w[1].text_range().end);

                action(sb, sc);
                if !std::mem::take(&mut sb.in_text) {
                    sb.content.begin_text();
                }

                let font_container = sc.register_font_container(font.clone());
                if positioned {
                    font_container.borrow_mut().set_print_size(font_size);
                }
                // A known CID run needs neither a second subset insertion
                // nor a glyph grouper. New glyphs and ambiguous mappings must
                // still visit the spanner in source order.
                // Retain validated IDs through emission. Bound stack use and
                // avoid an allocation even for a long run.
                // A full line of prose holds about a hundred glyphs.
                let mut cids = [0u16; 192];
                let known = if glyphs.len() <= cids.len() && !positioned && !reversed && !glyphs.is_empty() {
                    let fonts = font_container.borrow();
                    known_cids(&fonts, glyphs, text, &mut cids[..glyphs.len()])
                } else { false };
                let do_text_span = !known && (reversed || use_text_spanner(
                    glyphs, text, context_color, &mut font_container.borrow_mut(),
                ));

                if do_text_span && cfg!(feature = "chrome-print") && !positioned && pen.is_none()
                    // A local translation does not interrupt a CID pen.
                    && (matches!(units, PaintUnits::Stitched | PaintUnits::Device)
                        || (matches!(units, PaintUnits::Translated(..))
                            && translated.is_some()))
                    && (font_size * 65536. / font.units_per_em()).fract() == 0. {
                    pen = Some(PrintPen { cid: true, ..PrintPen::default() });
                }
                if known {
                    let fonts = font_container.borrow();
                    let cid = fonts.cid_font();
                    sb.select_mode(fill_render_mode);
                    sb.encode_consecutive_glyph_run(
                        &mut pen, units, sc, &mut cur_x, cur_y, cid.identifier(), cid,
                        font_size, context_color, glyphs, text, &cids[..glyphs.len()],
                    );
                } else if do_text_span {
                    // Separate into distinct glyph runs that either are encoded using actual text, or are
                    // not.
                    let source = if cfg!(feature = "chrome-print") && sb.logical_runs == 0 {
                        descending_cluster_text(glyphs, text)
                    } else {
                        None
                    };
                    // Several glyphs can represent one source character even
                    // without explicit combining marks (e.g. a detached dot).
                    // Per-cluster replacement strings split those words in
                    // readers and create nested spans inside the tagged MCID.
                    // Keep the original logical UTF-8 range once for the run.
                    if let Some(source) = source {
                        sb.content.begin_actual_text(source);
                    }
                    // A strictly descending, contiguous run has one cluster per
                    // glyph. Reuse registered CID mappings when the spanner and
                    // grouper would emit one uninterrupted baseline. Keep the
                    // original split at interior spaces for a non-CID pen.
                    let cid_pen = pen.as_ref().is_some_and(|p| p.cid);
                    let direct = reversed && source.is_some() && glyphs.len() <= cids.len() && {
                        let fonts = font_container.borrow();
                        let font = fonts.cid_font();
                        glyphs.iter().enumerate().all(|(i, g)| {
                            if g.y_offset(1.) != 0. || g.y_advance(1.) != 0.
                                || g.glyph_id().to_u32() > u16::MAX as u32
                            {
                                return false;
                            }
                            let cluster = &text[g.text_range()];
                            if !cid_pen && i > 0 && i + 1 != glyphs.len() && cluster == " " {
                                return false;
                            }
                            let Some(id) = font.get_cid(g.glyph_id()) else { return false };
                            cids[i] = id;
                            id != 0 && font.get_codepoints(id) == Some(cluster)
                        })
                    };
                    if direct {
                        let fonts = font_container.borrow();
                        let cid = fonts.cid_font();
                        sb.select_mode(fill_render_mode);
                        sb.encode_consecutive_glyph_run(
                            &mut pen, units, sc, &mut cur_x, cur_y, cid.identifier(), cid,
                            font_size, context_color, glyphs, text,
                            if cid_pen { &cids[..glyphs.len()] } else { &[] },
                        );
                    } else {
                        let spanned = GlyphSpanner::new(
                            glyphs,
                            text,
                            // For CID runs the writer splits strings inside a TJ
                            // array, preserving the pen through reversed spaces.
                            reversed && !pen.as_ref().is_some_and(|p| p.cid),
                            source.is_some() || sb.logical_runs != 0,
                            sc.serialize_settings()
                                .validator()
                                .requires_codepoint_mappings(),
                            context_color,
                            font_container.clone(),
                        );

                        for fragment in spanned {
                            let fragment = if source.is_some() || sb.logical_runs != 0 { GlyphSpan::Unspanned(fragment.glyphs()) } else { fragment };
                            sb.fill_stroke_glyph_span(
                                &mut pen,
                                units,
                                &mut cur_x,
                                &mut cur_y,
                                fragment,
                                sc,
                                fill_render_mode,
                                font_container.clone(),
                                context_color,
                                text,
                                font_size,
                                reversed && source.is_none(),
                            )
                        }
                    }
                    if source.is_some() { sb.content.end_marked_content(); }
                } else {
                    let glyph_span = GlyphSpan::Unspanned(glyphs);

                    sb.fill_stroke_glyph_span(
                        &mut pen,
                        units,
                        &mut cur_x,
                        &mut cur_y,
                        glyph_span,
                        sc,
                        fill_render_mode,
                        font_container.clone(),
                        context_color,
                        text,
                        font_size,
                        reversed,
                    )
                }

                if let Some(p) = pen.filter(|p| !p.cid) {
                    sb.previous_pen = Some((units, span_start, ys, font_size, p.fixed));
                }
                sb.content.end_text();
                if sb.logical_runs != 0 {
                    sb.logical_runs -= 1;
                    if sb.logical_runs == 0 {
                        if let Some((first, x0, y0)) = sb.logical_start.take() {
                            sb.finish_logical_extent(first, x0, y0, point_x, x, ys, units, glyphs, font_size);
                        }
                        sb.content.end_marked_content();
                    }
                }
            },
            sc,
        );
        // A closing transform belongs to this run's private q/Q.
        if closing_line {
            self.scope = None;
        }
    }

    // Poppler stores the first and last user-space coordinates and applies
    // the graphics state at EMC to both. If the two runs used different
    // origins, map the first endpoint into the final frame while keeping
    // the right edge fixed. This runs after ET, before Q. No glyph or
    // subsequent operation is painted through this selection transform.
    #[allow(clippy::too_many_arguments)]
    fn finish_logical_extent(&mut self, first: f32, x0: f32, y0: f32,
        point_x: f32, x: f32, y: f32, units: PaintUnits, glyphs: &[impl Glyph], size: f32)
    {
        let scale = match units {
            PaintUnits::Points => 1.,
            PaintUnits::Css | PaintUnits::Device | PaintUnits::Stitched
                | PaintUnits::Scroll(..) | PaintUnits::Translated(..) => 0.75,
            _ => return,
        };
        let left = x + (first - point_x) / scale;
        if y0 == y && (left - x0).abs() <= 4. * f32::EPSILON * x.abs() {
            return;
        }
        let right = x + glyphs.iter().map(|g| g.x_advance(size)).sum::<f32>();
        let sx = (right - left) / (right - x0);
        if sx.is_finite() && sx > 0. && (y-y0).is_finite() {
            self.content.transform([sx, 0., 0., 1., left - sx * x0, y - y0]);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn fill_stroke_glyph_span(
        &mut self,
        pen: &mut Option<PrintPen>,
        units: PaintUnits,
        cur_x: &mut f32,
        cur_y: &mut f32,
        fragment: GlyphSpan<'_, impl Glyph>,
        sc: &mut SerializeContext,
        fill_render_mode: TextRenderingMode,
        font_container: Rc<RefCell<FontContainer>>,
        context_color: rgb::Color,
        text: &str,
        font_size: f32,
        reversed: bool,
    ) {
        let reversed = reversed && self.logical_runs == 0;
        if let Some(text) = fragment.actual_text() {
            let mut actual_text = self
                .content
                .begin_marked_content_with_properties(Name(b"Span"));
            actual_text.properties().actual_text(TextStr(text));
        }

        if reversed {
            self.content.begin_marked_content(Name(b"ReversedChars"));
        }

        // Segment into glyph runs that can be encoded in one go using a PDF
        // text showing operator (i.e. no y shift, same Type3 font, etc.)
        let segmented = GlyphGrouper::new(font_container.clone(), context_color, fragment.glyphs());

        for glyph_group in segmented {
            self.fill_stroke_glyph_group(
                pen,
                units,
                cur_x,
                cur_y,
                glyph_group,
                sc,
                fill_render_mode,
                font_container.clone(),
                context_color,
                text,
                font_size,
            )
        }

        if reversed {
            self.content.end_marked_content();
        }

        if fragment.actual_text().is_some() {
            self.content.end_marked_content();
        }
    }

    /// The text state outlives a text object, but not its graphics state.
    fn select_mode(&mut self, mode: TextRenderingMode) {
        if self.scope_mode != Some(mode) {
            self.content.set_text_rendering_mode(mode);
            self.scope_mode = Some(mode);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn fill_stroke_glyph_group(
        &mut self,
        pen: &mut Option<PrintPen>,
        units: PaintUnits,
        cur_x: &mut f32,
        cur_y: &mut f32,
        glyph_group: GlyphGroup<'_, impl Glyph>,
        sc: &mut SerializeContext,
        fill_render_mode: TextRenderingMode,
        font_container: Rc<RefCell<FontContainer>>,
        context_color: rgb::Color,
        text: &str,
        font_size: f32,
    ) {
        let borrowed = font_container.borrow();
        let pdf_font = borrowed
            .get_from_identifier(glyph_group.font_identifier.clone())
            .unwrap();

        self.select_mode(if fill_render_mode == TextRenderingMode::Fill || pdf_font.force_fill() {
            TextRenderingMode::Fill
        } else if fill_render_mode == TextRenderingMode::FillStroke {
            TextRenderingMode::FillStroke
        } else {
            TextRenderingMode::Stroke
        });

        self.encode_consecutive_glyph_run(
            pen,
            units,
            sc,
            cur_x,
            *cur_y - glyph_group.y_offset * font_size,
            glyph_group.font_identifier,
            pdf_font,
            font_size,
            context_color,
            glyph_group.glyphs,
            text,
            &[],
        );

        *cur_y -= glyph_group.y_advance * font_size;
    }

    pub(crate) fn draw_xobject(
        &mut self,
        sc: &mut SerializeContext,
        x_object: XObject,
        state: &ExtGState,
    ) {
        let bbox = x_object.bbox();
        self.apply_isolated_op(
            |sb, _| {
                sb.graphics_states.combine(state);
                sb.expand_bbox(bbox);
            },
            move |sb, sc| {
                let x_object_name = sb
                    .rd_builder
                    .register_resource(sc.register_resourceable(x_object));
                sb.content.x_object(x_object_name.to_pdf_name());
            },
            sc,
        );
    }

    #[allow(dead_code)]
    pub(crate) fn draw_xobject_by_reference(
        &mut self,
        sc: &mut SerializeContext,
        bbox: Rect,
        x_object: Ref,
    ) {
        // TODO: Consider bbox of XObject somehow?
        self.apply_isolated_op(
            |sb, _| {
                sb.expand_bbox(bbox);
            },
            move |sb, _| {
                let x_object_name = sb
                    .rd_builder
                    .register_resource(resource::XObject::new(x_object));
                sb.content.x_object(x_object_name.to_pdf_name());
            },
            sc,
        );
    }

    pub(crate) fn draw_masked_fill(&mut self, sc: &mut SerializeContext, mask: Mask,
                                   path: &Path, fill: &Fill) {
        self.save_graphics_state();
        self.graphics_states.combine(&ExtGState::new().mask(mask, sc));
        self.uses_mask = true;
        self.draw_path(path, Some(fill), None, sc);
        self.restore_graphics_state();
    }

    pub(crate) fn draw_masked(&mut self, sc: &mut SerializeContext, mask: Mask, stream: Stream) {
        let state = ExtGState::new().mask(mask, sc);
        self.uses_mask = true;
        let x_object = XObject::new(stream, false, true, None);
        self.draw_xobject(sc, x_object, &state);
    }

    pub(crate) fn draw_opacified(
        &mut self,
        sc: &mut SerializeContext,
        opacity: NormalizedF32,
        stream: Stream,
    ) {
        let state = ExtGState::new()
            .stroking_alpha(opacity)
            .non_stroking_alpha(opacity);
        let x_object = XObject::new(stream, true, false, None);
        self.draw_xobject(sc, x_object, &state);
    }

    pub(crate) fn draw_isolated(&mut self, sc: &mut SerializeContext, stream: Stream) {
        let state = ExtGState::new();
        let x_object = XObject::new(stream, true, false, None);
        self.draw_xobject(sc, x_object, &state);
    }

    #[cfg(feature = "raster-images")]
    pub(crate) fn draw_image(&mut self, image: Image, size: Size, sc: &mut SerializeContext) {
        self.draw_image_ref(image.size(), size, sc, |sc| sc.register_image(image));
    }

    #[cfg(feature = "raster-images")]
    pub(crate) fn draw_image_ref(
        &mut self,
        dims: (u32, u32),
        size: Size,
        sc: &mut SerializeContext,
        register: impl FnOnce(&mut SerializeContext) -> Ref,
    ) {
        // Replaced elements snapped to CSS pixels use device coordinates.
        // Premultiplying into points loses a float step at sampling boundaries.
        let units = self.stitched_origin().or_else(|| {
            (self.grid.is_some() && self.cur_transform() == Transform::from_scale(0.99999994, 0.99999994))
                .then_some((0.,0.))
        }).and_then(|(x,y)| {
            let y = y - self.grid.as_ref()?.start;
            let (w,h) = (size.width()/0.75,size.height()/0.75);
            // The print matrix scales a source pixel, then the image unit square.
            let (iw,ih)=dims;
            let scale=|v:f32,n:u32| (v / n as f32 * 3.125) * n as f32;
            // A snapped image may sit under a fractional CSS translation.
            // stitched_origin has already validated the 1/64px round trip.
            let translated = self.grid.as_ref()?.translated.is_some();
            (self.print_scale.is_none() && w.fract() == 0. && h.fract() == 0.
                && (translated || (x.fract() == 0. && y.fract() == 0.)))
                .then_some(PaintUnits::ImageDevice([scale(w,iw),0.,0.,-scale(h,ih),x*3.125,(y+h)*3.125]))
        }).unwrap_or(PaintUnits::Points);
        self.apply_op_in_units(units,
            |sb, _| {
                // Scale the image from 1x1 to the actual dimensions.
                let transform =
                    Transform::from_row(size.width(), 0.0, 0.0, -size.height(), 0.0, size.height());
                sb.concat_transform(&transform);
                sb.expand_bbox(Rect::from_xywh(0.0, 0.0, 1.0, 1.0).unwrap());
            },
            move |sb, sc| {
                let image_name = sb
                    .rd_builder
                    .register_resource(resource::XObject::new(register(sc)));

                sb.content.x_object(image_name.to_pdf_name());
            },
            sc,
        );
    }

    pub(crate) fn draw_shading(&mut self, shading: &ShadingFunction, sc: &mut SerializeContext) {
        self.apply_isolated_op(
            |_, _| {},
            move |sb, sc| {
                let sh = sb
                    .rd_builder
                    .register_resource(sc.register_resourceable(shading.clone()));
                sb.content.shading(sh.to_pdf_name());
            },
            sc,
        )
    }

    fn set_fill_opacity(&mut self, alpha: NormalizedF32) {
        if alpha.get() != 1.0 {
            let state = ExtGState::new().non_stroking_alpha(alpha);
            self.graphics_states.combine(&state);
        }
    }

    fn set_stroke_opacity(&mut self, alpha: NormalizedF32) {
        if alpha.get() != 1.0 {
            let state = ExtGState::new().stroking_alpha(alpha);
            self.graphics_states.combine(&state);
        }
    }

    fn css_text(&self, font: &Font) -> bool {
        const SCALE: f32 = (0.23999999_f64 * 3.125 / 0.75) as f32;
        self.cur_transform() == Transform::from_scale(SCALE, SCALE)
            && crate::text::print_outlines(font)
    }

    fn apply_isolated_op(
        &mut self,
        prep: impl FnOnce(&mut Self, &mut SerializeContext),
        op: impl FnOnce(&mut Self, &mut SerializeContext),
        sc: &mut SerializeContext,
    ) {
        self.apply_op_in_units(PaintUnits::Points, prep, op, sc)
    }

    fn apply_op_in_units(
        &mut self,
        units: PaintUnits,
        prep: impl FnOnce(&mut Self, &mut SerializeContext),
        op: impl FnOnce(&mut Self, &mut SerializeContext),
        sc: &mut SerializeContext,
    ) {
        let residue = self.residue.take();
        let text = std::mem::take(&mut self.text_op);
        self.end_rects();
        let shared = self.device_space(units);
        let start = self.content.position();
        self.save_graphics_state();
        self.content_save_state();

        prep(self, sc);

        // The usual case: more of the same page area. Nothing but the
        // coordinate system was set up, so there is nothing to compare.
        let plain = shared && self.graphics_states.cur().ext_g_state().empty();
        let mut pen = residue.filter(|r| matches!(r, Residue::Stroke(..)));
        if let Some(last) = self.scope.take_if(|last| {
            plain && residue.is_some() && last.end == start && last.units == Some(units)
                && matches!(units, PaintUnits::Translated(..) | PaintUnits::Device)
                && self.margin_offsets.last() != Some(&start)
                && (pen.is_none() || last.pen.is_none() || last.pen == pen)
        }) {
            self.content.truncate(last.close);
            if text && self.content.as_bytes().ends_with(b"\nET\n") {
                self.content.truncate(last.close - 3);
                self.in_text = true;
            }
            op(self, sc);
            debug_assert!(!self.in_text);
            let close = self.content.position();
            self.content.restore_state();
            self.restore_graphics_state();
            self.scope = Some(Scope {
                setup: last.setup, close, end: self.content.position(),
                pen: pen.or(last.pen), units: last.units,
            });
            return;
        }

        // Preserve subpixel placement when a small page-local translation
        // would otherwise be subtracted from a much larger page height in f32.
        let has_matrix = matches!(self.device_scope, DeviceScope::Css | DeviceScope::Stitched);
        if !has_matrix && units == PaintUnits::Stitched {
            let grid = self.grid.as_ref().unwrap();
            let matrix = if shared {
                // The last cm retains the exact fractional stitched offset.
                grid.matrix.rsplit_once('\n').unwrap().1
            } else if self.inner_clip.last() == Some(&true) {
                &grid.inner_matrix
            } else {
                &grid.matrix
            };
            self.content.op("cm").operand(Decimal(matrix));
        } else if !has_matrix && units != PaintUnits::Points {
            if let Some(clip) = self.print_viewport.as_ref().filter(|_| !shared && self.inner_clip.last() != Some(&true)) {
                self.content.op("n").operand(Decimal(clip));
            } else if !shared {
                if self.root_transform != Transform::identity() { self.emit_root(); }
                self.content.op("cm").operand(Decimal("0.23999999 0 0 0.23999999 0 0"));
            }
            match units {
                PaintUnits::ImageDevice(matrix) => { self.content.transform(matrix); }
                PaintUnits::Scroll(u,v) | PaintUnits::Translated(u,v) => {
                    if self.print_inline_origin!=0. && u==self.print_inline_origin {
                        self.content.op("cm").operand(Decimal("3.125 0 0 3.125"))
                            .operand(GlyphNumber(u*3.125)).operand(GlyphNumber(v*3.125));
                    } else {
                        self.content.transform([3.125,0.,0.,3.125,u*3.125,v*3.125]);
                    }
                }
                PaintUnits::Sideways(tx,ty) => { self.content.transform([0.,3.125,-3.125,0.,tx,ty]); }
                PaintUnits::Device | PaintUnits::Css => { self.content.op("cm").operand(Decimal("3.125 0 0 3.125 0 0")); }
                _ => unreachable!(),
            }
        }
        if units == PaintUnits::Points && self.root_transform != Transform::identity() {
            self.emit_root();
        }
        if units != PaintUnits::Points {
            // Already emitted in device space.
        } else if self.cur_transform() == Transform::from_scale(0.99999994, 0.99999994) {
            // Split the existing decimal paint scale at the CSS to
            // device boundary. In real arithmetic 0.99999994 / (300/96)
            // is 0.3199999808. In f32, 0.32 * 3.125 is exactly 1.0.
            self.content.op("cm").operand(Decimal("0.3199999808")).operand(0).operand(0)
                .operand(Decimal("0.3199999808")).operand(0).operand(0);
            self.content.op("cm").operand(Decimal("3.125 0 0 3.125 0 0"));
        } else if self.print_svg {
            // Skia records SVG coordinates in device space. Keep both
            // transforms so readers compose them at their own precision.
            let [a,b,c,d,x,y] = self.cur_transform().to_pdf_transform();
            self.content.op("cm").operand(Decimal("0.23999999 0 0 0.23999999 0 0"));
            let mut device = [a,b,c,d,x,y].map(|v| v / 0.75 * 3.125);
            if let Some(basis) = self.svg_glyph_basis {
                device[..4].copy_from_slice(&basis);
            }
            self.content.transform(device);
        } else if self.cur_transform() != Transform::identity() {
            let matrix = self.cur_transform().to_pdf_transform();
            match (&self.print_scale, matrix) {
                (Some((scale, decimal)), [a, 0.0, 0.0, d, x, y]) if a == *scale && d == *scale => {
                    // Only unrotated content at the sheet's original print scale.
                    self.content.op("cm").operand(Decimal(decimal)).operand(0).operand(0)
                        .operand(Decimal(decimal)).operand(x).operand(y);
                }
                _ => { self.content.transform(matrix); }
            }
        }

        let state = self.graphics_states.cur().ext_g_state();

        if !state.empty() {
            let ext = self
                .rd_builder
                .register_resource::<resource::ExtGState>(sc.register_resourceable(state.clone()));
            self.content.set_parameters(ext.to_pdf_name());
        }

        // Continue the previous graphics state if it was set up by the very
        // same operators, and nothing it left behind can be seen here.
        let mut setup = start..self.content.position();
        let open = self.scope.take().filter(|last| {
            residue.is_some()
                && last.end == start
                && self.margin_offsets.last() != Some(&start)
                && (pen.is_none() || last.pen.is_none() || last.pen == pen)
                && self.content.as_bytes()[last.setup.clone()] == self.content.as_bytes()[setup.clone()]
        });
        if let Some(last) = open {
            self.content.truncate(last.close);
            setup = last.setup;
            pen = pen.or(last.pen);
        } else {
            self.scope_fill = None;
            self.scope_mode = None;
            self.scope_font = None;
        }

        op(self, sc);

        let close = self.content.position();
        self.content.restore_state();
        self.restore_graphics_state();
        self.scope = residue.map(|_| Scope {
            setup, close, end: self.content.position(), pen, units: plain.then_some(units),
        });
    }

    fn content_set_fill_stroke_properties(
        &mut self,
        bounds: Rect,
        paint: &Paint,
        opacity: NormalizedF32,
        sc: &mut SerializeContext,
        mut set_pattern_fn: impl FnMut(&mut Content, String),
        mut set_solid_fn: impl FnMut(&mut Content, ContentColorSpace, &Color),
    ) {
        let pattern_transform = |transform: Transform| -> Transform {
            transform.post_concat(self.cur_transform_with_root_transform())
        };

        let mut write_gradient =
            |gradient_props: GradientProperties,
             sc: &mut SerializeContext,
             transform: Transform,
             content_builder: &mut ContentBuilder| {
                if let Some((color, opacity)) = gradient_props.single_stop_color() {
                    // Write gradients with one stop as a solid color fill.
                    content_builder.set_fill_opacity(opacity);
                    let cs = color.color_space(sc);
                    let color_space_resource = Self::cs_to_content_cs(content_builder, sc, cs);
                    set_solid_fn(&mut content_builder.content, color_space_resource, color);
                } else {
                    let shading_mask =
                        Mask::new_from_shading(gradient_props.clone(), transform, bounds, sc);

                    let shading_pattern = ShadingPattern::new(
                        gradient_props,
                        if cfg!(feature = "chrome-print") && content_builder.sheet_flip.is_some()
                            && content_builder.cur_transform() == Transform::from_scale(0.99999994, 0.99999994)
                        {
                            content_builder.root_transform.pre_concat(transform)
                        } else {
                            content_builder.cur_transform_with_root_transform().pre_concat(transform)
                        },
                        sc.cell,
                    );
                    let color_space = content_builder
                        .rd_builder
                        .register_resource::<resource::Pattern>(
                            sc.register_resourceable(shading_pattern),
                        );

                    if let Some(shading_mask) = shading_mask {
                        let state = ExtGState::new().mask(shading_mask, sc);
                        content_builder.uses_mask = true;

                        let ext = content_builder
                            .rd_builder
                            .register_resource::<resource::ExtGState>(
                                sc.register_resourceable(state),
                            );
                        content_builder.content.set_parameters(ext.to_pdf_name());
                    }

                    set_pattern_fn(&mut content_builder.content, color_space);
                }
            };

        match &paint.0 {
            InnerPaint::Color(c) => {
                let cs = c.color_space(sc);
                let color_space_resource = Self::cs_to_content_cs(self, sc, cs);
                set_solid_fn(&mut self.content, color_space_resource, c);
            }
            InnerPaint::LinearGradient(lg) => {
                let (mut gradient_props, mut transform) = lg.clone().gradient_properties(bounds);
                // A repeating linear function lives in unit-gradient space.
                // Inverse-map the outward-rounded PDF paint bounds into that
                // space, rather than unioning boxes in two coordinate systems.
                if cfg!(feature = "chrome-print") {
                    if let GradientProperties::PostScriptGradient(g) = &mut gradient_props {
                        let dx = lg.x2 - lg.x1;
                        let dy = lg.y2 - lg.y1;
                        let unit = lg.transform.pre_concat(Transform::from_row(
                            dx, dy, -dy, dx, lg.x1, lg.y1,
                        ));
                        let page = self.cur_transform_with_root_transform();
                        let domain = bounds.transform(page).and_then(|r| {
                            let clip = Rect::from_ltrb(r.left().floor(), r.top().floor(),
                                r.right().ceil(), r.bottom().ceil())?;
                            clip.transform(page.pre_concat(unit).invert()?)
                        });
                        if let Some(domain) = domain {
                            g.min = 0.;
                            g.max = 1.;
                            g.domain = domain;
                            transform = unit;
                        }
                    }
                }
                write_gradient(gradient_props, sc, transform, self);
            }
            InnerPaint::RadialGradient(rg) => {
                let (gradient_props, transform) = rg.clone().gradient_properties(bounds);
                write_gradient(gradient_props, sc, transform, self);
            }
            InnerPaint::SweepGradient(sg) => {
                let (gradient_props, transform) = sg.clone().gradient_properties(bounds);
                write_gradient(gradient_props, sc, transform, self);
            }
            InnerPaint::Pattern(pat) => {
                let mut pat = Arc::unwrap_or_clone(pat.clone());
                pat.transform = pattern_transform(pat.transform);

                let tiling_pattern = TilingPattern::new(
                    pat.stream,
                    pat.transform,
                    opacity,
                    pat.width,
                    pat.height,
                    sc,
                );

                let color_space = self.rd_builder.register_resource::<resource::Pattern>(
                    sc.register_resourceable(tiling_pattern),
                );
                set_pattern_fn(&mut self.content, color_space);
            }
        }
    }

    fn cs_to_content_cs(
        content_builder: &mut ContentBuilder,
        sc: &mut SerializeContext,
        cs: ColorSpace,
    ) -> ContentColorSpace {
        match sc.register_colorspace(cs) {
            MaybeDeviceColorSpace::ColorSpace(s) => {
                ContentColorSpace::Named(content_builder.rd_builder.register_resource(s))
            }
            MaybeDeviceColorSpace::DeviceGray => ContentColorSpace::Device,
            MaybeDeviceColorSpace::DeviceRgb => ContentColorSpace::Device,
            MaybeDeviceColorSpace::DeviceCMYK => ContentColorSpace::Device,
        }
    }

    fn content_set_fill_properties(
        &mut self,
        bounds: Rect,
        fill: &Fill,
        serializer_context: &mut SerializeContext,
    ) {
        fn set_pattern_fn(content: &mut Content, color_space: String) {
            content.set_fill_color_space(pdf_writer::types::ColorSpaceOperand::Pattern);
            content.set_fill_pattern(None, color_space.to_pdf_name());
        }

        fn set_solid_fn(content: &mut Content, color_space: ContentColorSpace, color: &Color) {
            match color_space {
                ContentColorSpace::Device => match color {
                    Color::Regular(crate::color::RegularColor::Rgb(r)) => {
                        let [red, green, blue] = print_rgb(r.to_pdf_color());
                        content.set_fill_rgb(red, green, blue);
                    }
                    Color::InterpolatedRgb(rgb) => {
                        let [r,g,b] = print_rgb(rgb.map(|v| v.get()));
                        content.set_fill_rgb(r,g,b);
                    }
                    Color::Regular(crate::color::RegularColor::Luma(l)) => {
                        content.set_fill_gray(l.to_pdf_color());
                    }
                    Color::Regular(crate::color::RegularColor::Cmyk(c)) => {
                        let comps = c.to_pdf_color();
                        content.set_fill_cmyk(comps[0], comps[1], comps[2], comps[3]);
                    }
                    Color::Special(_) => {
                        panic!("Device color space cannot be used with special colors")
                    }
                },
                ContentColorSpace::Named(n) => {
                    content.set_fill_color_space(n.to_pdf_name());
                    content.set_fill_color(color.to_pdf_color());
                }
            }
        }

        let color = match &fill.paint.0 {
            InnerPaint::Color(color) => Some(color.clone()),
            _ => None,
        };
        if color.is_some() && self.scope_fill == color {
            return;
        }
        self.content_set_fill_stroke_properties(
            bounds,
            &fill.paint,
            fill.opacity,
            serializer_context,
            set_pattern_fn,
            set_solid_fn,
        );
        self.scope_fill = color;
    }

    fn content_set_stroke_properties(
        &mut self,
        bounds: Rect,
        stroke: &Stroke,
        serializer_context: &mut SerializeContext,
    ) {
        fn set_pattern_fn(content: &mut Content, color_space: String) {
            content.set_stroke_color_space(pdf_writer::types::ColorSpaceOperand::Pattern);
            content.set_stroke_pattern(None, color_space.to_pdf_name());
        }

        fn set_solid_fn(content: &mut Content, color_space: ContentColorSpace, color: &Color) {
            match color_space {
                ContentColorSpace::Device => match color {
                    Color::Regular(crate::color::RegularColor::Rgb(r)) => {
                        let [red, green, blue] = print_rgb(r.to_pdf_color());
                        content.set_stroke_rgb(red, green, blue);
                    }
                    Color::InterpolatedRgb(rgb) => {
                        let [r,g,b] = print_rgb(rgb.map(|v| v.get()));
                        content.set_stroke_rgb(r,g,b);
                    }
                    Color::Regular(crate::color::RegularColor::Luma(l)) => {
                        content.set_stroke_gray(l.to_pdf_color());
                    }
                    Color::Regular(crate::color::RegularColor::Cmyk(c)) => {
                        let comps = c.to_pdf_color();
                        content.set_stroke_cmyk(comps[0], comps[1], comps[2], comps[3]);
                    }
                    Color::Special(_) => {
                        panic!("Device color space cannot be used with special colors")
                    }
                },
                ContentColorSpace::Named(n) => {
                    content.set_stroke_color_space(n.to_pdf_name());
                    content.set_stroke_color(color.to_pdf_color());
                }
            }
        }

        self.content_set_fill_stroke_properties(
            bounds,
            &stroke.paint,
            stroke.opacity,
            serializer_context,
            set_pattern_fn,
            set_solid_fn,
        );

        // Only write if they don't correspond to the default values as defined in the
        // PDF specification.
        if stroke.width != 1.0 {
            self.content.set_line_width(stroke.width);
        }

        if stroke.miter_limit != 10.0 {
            self.content.set_miter_limit(stroke.miter_limit);
        }

        if stroke.line_cap != LineCap::Butt {
            self.content.set_line_cap(stroke.line_cap.to_pdf_line_cap());
        }

        if stroke.line_join != LineJoin::Miter {
            self.content
                .set_line_join(stroke.line_join.to_pdf_line_join());
        }

        if let Some(stroke_dash) = &stroke.dash {
            self.content
                .set_dash_pattern(stroke_dash.array.iter().copied(), stroke_dash.offset);
        }
    }

    fn content_draw_path(&mut self, path_data: impl Iterator<Item = PathSegment>) {
        append_path(&mut self.content, path_data);
    }
}

pub(crate) fn append_path(content: &mut pdf_writer::Content, path_data: impl Iterator<Item = PathSegment>) {
    emit_path::<false>(content, path_data)
}

// Glyph outlines have their own precision boundary. In a double precision
// reader the shortest f32 spelling can move the edge of a cubic even though
// the number still round-trips through f32. Avoid a String per operand.
pub(crate) struct GlyphNumber(pub(crate) f32);
impl GlyphNumber {
    // Share decimal rounding with the automatic-advance proof.
    #[inline]
    fn magnitude(self) -> Option<(f64, f64, i32)> {
        let value = self.0;
        let exp = ((value.to_bits() >> 23) & 255) as i32 - 126;
        let mut places = 8 - (exp as f64 * std::f64::consts::LOG10_2).floor() as i32;
        if !(0..=15).contains(&places) {
            return None;
        }
        let mut scale = 10_u64.pow(places as u32) as f64;
        let mut scaled = value.abs() as f64 * scale;
        if scaled.round() >= (10 * (1 << 24)) as f64 && places > 0 {
            scale *= 0.1;
            scaled = value.abs() as f64 * scale;
            places -= 1;
        }
        Some((scaled.round(), scale, places))
    }
}

impl pdf_writer::Primitive for GlyphNumber {
    fn write(self, buf: &mut pdf_writer::Buf) {
        let value = self.0;
        if value.abs() <= 16_777_216. && value == value.trunc() {
            return pdf_writer::Primitive::write(value as i32, buf);
        }
        let Some((digits, _, places)) = self.magnitude() else {
            buf.extend(crate::content::decimal_f32(value).bytes());
            return;
        };
        let mut n = digits as u64;
        let mut bytes = [0u8; 24];
        let mut at = bytes.len();
        let mut end = at;
        for j in 0..places {
            at -= 1;
            bytes[at] = b'0' + (n % 10) as u8;
            if bytes[at] == b'0' && end == at+1 { end -= 1; }
            n /= 10;
            if j+1 == places && end != at {
                at -= 1;
                bytes[at] = b'.';
            }
        }
        loop {
            at -= 1;
            bytes[at] = b'0' + (n % 10) as u8;
            n /= 10;
            if n == 0 { break; }
        }
        if value < 0. { at -= 1; bytes[at] = b'-'; }
        buf.extend(bytes[at..end].iter().copied());
    }
}

pub(crate) fn emit_path<const GLYPH: bool>(content: &mut Content, path_data: impl Iterator<Item = PathSegment>) {
    let cubic = |content: &mut Content, x1, y1, x2, y2, x3, y3| {
        if GLYPH {
            let mut op = content.op("c");
            for v in [x1,y1,x2,y2,x3,y3] { op.operand(GlyphNumber(v)); }
        } else {
            content.cubic_to(x1,y1,x2,y2,x3,y3);
        }
    };
    // Taken from resvg
    // SkConvertQuadToCubic performs a subtraction and a float32
    // interpolation from each endpoint, with no fused multiply-add.
    let calc = |n1:f32,n2:f32| if GLYPH {
        n1 + (n2-n1)*(2.0_f32/3.0)
    } else { (n1+n2*2.0)/3.0 };

    let mut p_prev = None;

    for operation in path_data {
        match operation {
            PathSegment::MoveTo(p) => {
                if GLYPH {
                    content.op("m").operand(GlyphNumber(p.x)).operand(GlyphNumber(p.y));
                } else { content.move_to(p.x,p.y); }
                p_prev = Some(p);
            }
            PathSegment::LineTo(p) => {
                if GLYPH {
                    content.op("l").operand(GlyphNumber(p.x)).operand(GlyphNumber(p.y));
                } else { content.line_to(p.x,p.y); }
                p_prev = Some(p);
            }
            PathSegment::QuadTo(p1, p2) => {
                // Since PDF doesn't support quad curves, we need to convert them into
                // cubic.
                let prev = p_prev.unwrap();
                cubic(content,
                    calc(prev.x, p1.x),
                    calc(prev.y, p1.y),
                    calc(p2.x, p1.x),
                    calc(p2.y, p1.y),
                    p2.x,
                    p2.y,
                );
                p_prev = Some(p2);
            }
            PathSegment::CubicTo(p1, p2, p3) => {
                cubic(content, p1.x, p1.y, p2.x, p2.y, p3.x, p3.y);
                p_prev = Some(p3);
            }
            PathSegment::Close => {
                content.close_path();
            }
        };
    }
}

// Note that this isn't a 100% accurate calculation, it can overestimate (and in a few cases
// even underestimate), but it should be good enough for the majority of the cases.
// TODO: Improve this so that `zalgo_text` test case shows up fully in the reference image.
fn get_glyphs_bbox(glyphs: &[impl Glyph], x: f32, y: f32, size: f32, font: Font) -> Rect {
    let font_bbox = font.bbox();
    let (mut bl, mut bt, mut br, mut bb) = font_bbox
        .transform(Transform::from_scale(
            size / font.units_per_em(),
            -size / font.units_per_em(),
        ))
        .and_then(|b| b.transform(Transform::from_translate(x, y)))
        .map(|b| (b.left(), b.top(), b.right(), b.bottom()))
        .unwrap_or((x, y, x + 1.0, y + 1.0));

    let mut x = x;
    let mut y = y;

    for glyph in glyphs {
        let xo = glyph.x_offset(size);
        let xa = glyph.x_advance(size);
        let yo = glyph.y_offset(size);
        let ya = glyph.y_advance(size);

        x += xa;
        y -= ya;

        bl = bl.min(x + xo);
        br = br.max(x + xo);
        bt = bt.min(y - yo);
        bb = bb.max(y - yo);
    }

    Rect::from_ltrb(bl, bt, br, bb).unwrap()
}

// Absolute positions into the unexpanded stream. No worker may assign
// subset IDs, touch the renderer or mutate the page resource dictionary.
#[derive(Debug, Default, Clone, PartialEq, Eq, Hash)]
pub(crate) struct PageText {
    runs: Vec<PlacedRun>,
    bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct PlacedRun {
    at: u32,
    x: u32,
    y: u32,
    step: u32,
    len: u8,
    split: u8,
}

impl PageText {
    pub(crate) fn is_empty(&self) -> bool {
        self.runs.is_empty()
    }

    pub(crate) fn max_extra(&self) -> usize {
        // Three bounded decimal operands and two strings per run.
        self.runs.len() * 96 + self.bytes.len() * 2
    }

    fn push(&mut self, at: usize, x: f32, y: f32, codes: &[u8], split: usize, step: f32) -> bool {
        if self.runs.len() >= 256 || self.bytes.len() + codes.len() > 8192
            || at > u32::MAX as usize
            || [x, y, step].iter().any(|v| *v != 0. && !(0.0000011..1e10).contains(&v.abs()))
        {
            return false;
        }
        if self.runs.is_empty() {
            self.runs.reserve(192);
            self.bytes.reserve(4096);
        }
        self.runs.push(PlacedRun {
            at: at as u32, x: x.to_bits(), y: y.to_bits(),
            step: step.to_bits(), split: (split * 2) as u8, len: codes.len() as u8,
        });
        self.bytes.extend_from_slice(codes);
        true
    }

    pub(crate) fn emit(&self, body: &[u8], start: usize) -> Vec<u8> {
        use pdf_writer::Primitive;
        let mut out = Content::with_capacity(body.len() + self.runs.len() * 32 + self.bytes.len()).finish();
        let mut cursor = 0;
        let mut bytes = self.bytes.as_slice();
        for run in &self.runs {
            let at = run.at as usize - start;
            out.extend(&body[cursor..at]);
            cursor = at;
            out.extend(b"1 0 0 -1 ");
            f32::from_bits(run.x).write(&mut out);
            out.extend(b" ");
            f32::from_bits(run.y).write(&mut out);
            out.extend(b" Tm\n");
            let (ids, rest) = bytes.split_at(run.len as usize);
            bytes = rest;
            let show = |ids: &[u8], buf: &mut pdf_writer::Buf| {
                #[cfg(feature = "compact-streams")]
                if let [a,b] = ids {
                    HexPair([*a,*b]).write(buf);
                    buf.extend(b" Tj\n");
                    return;
                }
                BinaryStr(ids).write(buf);
                buf.extend(b" Tj\n");
            };
            if run.split > 0 {
                let (first, second) = ids.split_at(run.split as usize);
                show(first, &mut out);
                f32::from_bits(run.step).write(&mut out);
                out.extend(b" 0 Td\n");
                show(second, &mut out);
            } else {
                show(ids, &mut out);
            }
        }
        out.extend(&body[cursor..]);
        out.into_vec()
    }
}
