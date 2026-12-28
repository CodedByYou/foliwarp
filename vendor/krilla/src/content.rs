//! A low-level abstraction over a single content stream.

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::Arc;

use float_cmp::approx_eq;
use pdf_writer::types::TextRenderingMode;
use pdf_writer::{Content, Finish, Name, Ref, Str, TextStr};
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

#[cfg(feature = "compact-streams")]
struct HexPair([u8; 2]);

#[cfg(feature = "compact-streams")]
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

struct PrintGrid {
    start: f32,
    local_y: f32,
    matrix: String,
    inner_matrix: String,
    scroll: Option<(f32, f32)>,
    translated: Option<(f32, f32)>,
}

pub(crate) struct ContentBuilder {
    rd_builder: ResourceDictionaryBuilder,
    content: Content,
    validation_errors: HashSet<ValidationError>,
    root_transform: Transform,
    sheet_flip: Option<String>,
    #[cfg(feature = "compact-streams")]
    device_scope: bool,
    grid: Option<Box<PrintGrid>>,
    pub(crate) print_inline_origin: f32,
    pub(crate) page_text_origin: Option<(f32,f32)>,
    print_viewport: Option<Box<str>>,
    viewport_extent: (f32,f32),
    inner_clip: Vec<bool>,
    // A font fallback can split one shaped span into multiple PDF text
    // objects. Retain its original line matrix and exact 16.16 advances.
    previous_pen: Option<(PaintUnits, f32, f32, f32, i64)>,
    pub(crate) continue_pen: bool,
    pub(crate) synthetic_italic: bool,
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
        Self {
            rd_builder: ResourceDictionaryBuilder::new(),
            validation_errors: HashSet::new(),
            content: Content::new(),
            root_transform,
            sheet_flip: match root_transform.to_pdf_transform() {
                [1., 0., 0., -1., 0., h] if cfg!(feature = "chrome-print") && h > 0. =>
                    Some(format!("1 0 0 -1 0 {}", print_edge(h))),
                _ => None,
            },
            print_scale: None,
            grid: None,
            #[cfg(feature = "compact-streams")]
            device_scope: false,
            print_inline_origin: 0.,
            page_text_origin: None,
            print_viewport: None,
            viewport_extent: (0.,0.),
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
        }
    }

    // Reuse the exact page flip and device scale across adjacent top-level
    // operations. Local transforms and paint parameters still get their own
    // q/Q pair. Never cross a clip, a marked-content span or a point-space op.
    #[cfg(feature = "compact-streams")]
    fn device_space(&mut self, units: PaintUnits) -> bool {
        if units == PaintUnits::Points || self.sheet_flip.is_none()
            || self.print_viewport.is_some() || self.active_marked_content
            || self.content.state_nesting_depth() != usize::from(self.device_scope)
        {
            self.end_device_space();
            return false;
        }
        if !self.device_scope {
            self.content.save_state();
            self.emit_root();
            self.content.op("cm").operand(Decimal("0.23999999 0 0 0.23999999 0 0"));
            self.device_scope = true;
        }
        true
    }

    #[inline]
    fn end_device_space(&mut self) {
        #[cfg(feature = "compact-streams")]
        if self.device_scope {
            self.content.restore_state();
            self.device_scope = false;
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
        self.content.show(Str(&self.scratch));
    }

    fn emit_root(&mut self) {
        if let Some(flip) = self.sheet_flip.as_deref() {
            self.content.op("cm").operand(Decimal(flip));
        } else {
            self.content.transform(self.root_transform.to_pdf_transform());
        }
    }

    pub(crate) fn set_print_viewport(&mut self, width: f32, height: f32, rtl:bool) {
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

    pub(crate) fn draw_local_fill(&mut self, path: &Path, fill: &Fill, sc: &mut SerializeContext) {
        let (_, (x,y)) = self.local_paint_basis().expect("translated CSS fill");
        self.draw_css_fill(path, fill, PaintUnits::Translated(x,y), sc);
    }

    pub(crate) fn draw_print_outline(&mut self, path: &Path, stroke: &Stroke, sc: &mut SerializeContext) {
        let units = self.local_paint_basis().map_or(PaintUnits::Stitched,
            |(_, (x,y))| PaintUnits::Translated(x,y));
        self.apply_op_in_units(units, |sb,_| sb.set_stroke_opacity(stroke.opacity),
            |sb,sc| {
                let pen = Stroke { width: stroke.width / 0.75, ..stroke.clone() };
                sb.content_set_stroke_properties(Rect::from_tsp(path.bounds()), &pen, sc);
                sb.css_curve(path);
                sb.content.stroke();
            }, sc);
    }

    fn draw_css_fill(&mut self, path: &Path, fill: &Fill, units: PaintUnits, sc: &mut SerializeContext) {
        // The marker is a solid fill with no pattern or bounding box dependency.
        debug_assert!(matches!(fill.paint.0, InnerPaint::Color(_)));
        self.apply_op_in_units(units, |sb, _| sb.set_fill_opacity(fill.opacity),
            |sb, sc| {
                sb.content_set_fill_properties(Rect::from_tsp(path.bounds()), fill, sc);
                sb.css_curve(path);
                match fill.rule {
                    FillRule::NonZero => sb.content.fill_nonzero(),
                    FillRule::EvenOdd => sb.content.fill_even_odd(),
                };
            }, sc);
    }

    fn css_curve(&mut self, path: &Path) {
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
                PathSegment::MoveTo(p) => { self.content.move_to(p.x, p.y); }
                PathSegment::CubicTo(a,b,c) => {
                    let mut op = self.content.op("c");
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
                PathSegment::Close => { self.content.close_path(); }
                PathSegment::LineTo(p) => { self.content.line_to(p.x,p.y); }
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

    pub(crate) fn finish(mut self, sc: &mut SerializeContext) -> Stream {
        self.end_device_space();
        let buf = self.content.finish();
        sc.register_limits(buf.limits());

        Stream::new(
            buf.into_vec(),
            self.bbox
                .unwrap_or(Rect::from_xywh(0.0, 0.0, 1.0, 1.0).unwrap()),
            self.validation_errors.into_iter().collect(),
            self.rd_builder.finish(),
            self.uses_mask,
        )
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

    fn cur_transform_with_root_transform(&self) -> Transform {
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
        if self.grid.is_some()
            && fill.is_some() != stroke.is_some()
            && fill.is_none_or(|f| matches!(f.paint.0, InnerPaint::Color(_)))
            && stroke.is_none_or(|s| s.dash.is_none() && matches!(s.paint.0, InnerPaint::Color(_)))
            && matches!(path.verbs(), [PathVerb::Move, PathVerb::Line, PathVerb::Line,
                                      PathVerb::Line, PathVerb::Close])
        {
            // RTL collapsed rules are snapped in the integer viewport.
            // Factor its fractional inline translation out before serialization.
            let rtl = self.print_inline_origin;
            let stitched = self.stitched_origin().or_else(|| {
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
                    let (units, dx, dy) = self.grid.as_ref().and_then(|grid| {
                        let (left, top) = grid.translated?;
                        (self.print_scale.is_none() && grid.scroll.is_none()
                            && points.iter().all(|p| (p.x / 0.75 - left + left) * 0.75 == p.x
                                && (p.y / 0.75 - top + top) * 0.75 == p.y))
                            .then_some((PaintUnits::Translated(left + dx, top + (dy - grid.start)), -left, -top))
                    }).unwrap_or((PaintUnits::Stitched, dx, dy));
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
                    if a.x == d.x && a.y == b.y && b.x == c.x && c.y == d.y
                        && c.x > a.x && c.y > a.y
                        && [a.x,a.y,c.x,c.y].iter().all(|n| (*n / 0.75).fract() == 0.
                            && (*n / 0.75) * 0.75 == *n)
                    {
                        let (x,y) = (a.x / 0.75, a.y / 0.75);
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
                    false,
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
                    false,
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
    ) {
        let font_name = self
            .rd_builder
            .register_resource(sc.register_font_identifier(font_identifier));
        // The CSS style bridge stores hundredths. Recover a lost ULP
        // from the point conversion only for CSS-space text.
        let hundredth = (size * 100.).round() / 100.;
        let size = if matches!(units, PaintUnits::Css | PaintUnits::Stitched | PaintUnits::Translated(..) | PaintUnits::Device)
                && (hundredth - size).abs() <= size * f32::EPSILON {
            hundredth
        } else { size };
        if size.fract() != 0.0 && (matches!(units, PaintUnits::Stitched | PaintUnits::Translated(..) | PaintUnits::Device) || self.css_text(&pdf_font.font())) {
            self.content.op("Tf").operand(font_name.to_pdf_name()).operand(GlyphNumber(size));
        } else {
            self.content.set_font(font_name.to_pdf_name(), size);
        }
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
                            items.show(Str(&bytes[start..end]));
                            start = end;
                        }
                        if start < bytes.len() { items.show(Str(&bytes[start..])); }
                    } else {
                        content.show(Str(bytes));
                    }
                    spaces.clear();
                };
                let face = pdf_font.font();
                let scale = size / face.units_per_em();
                let mut automatic = 0_f32;
                let mut previous_isolated = false;
                let mut last = None;
                self.scratch.clear();
                for g in glyphs {
                    let id = pdf_font.get_gid(ColoredGlyph::new(g.glyph_id(), context_color)).unwrap();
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
            self.scratch.clear();
            let mut automatic = 0.;
            for (index, g) in glyphs.iter().enumerate() {
                // GPOS placement is rounded independently of the nominal advance.
                let offset = (g.x_offset(size)*65536.).round() as i64;
                // The paint origin is the float32 pen plus the separately
                // converted GPOS placement. Do not round their fixed sum.
                let origin = (state.fixed as f32 + offset as f32) / 65536.;
                let id = pdf_font.get_gid(ColoredGlyph::new(g.glyph_id(), context_color)).unwrap();
                let keep = group && !self.scratch.is_empty()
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
                                if cfg!(feature = "compact-streams") && !group && y == cur_y =>
                            {
                                self.show_horizontal_cid(origin - previous, cid);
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
                }
                let step = g.x_advance(size)*65536.;
                state.fixed += if state.fixed_advances {
                    step.round() as i64
                } else {
                    // Recover integral design widths before scaling. Computing
                    // px/em first can cross a 16.16 truncation boundary.
                    let em = pdf_font.units_per_em();
                    let raw = g.x_advance(1.) * em;
                    if (raw - raw.round()).abs() < 0.001 {
                        let px = (raw.round() as f64 * size as f64 / em as f64) as f32;
                        (px * 65536.).trunc() as i64
                    } else {
                        step.trunc() as i64
                    }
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
            for g in glyphs {
                let id = pdf_font.get_gid(ColoredGlyph::new(g.glyph_id(), context_color)).unwrap();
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
                self.encode_single_glyph(cur_x, pdf_font, size, context_color, glyph);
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
    ) {
        let pdf_glyph = pdf_font
            .get_gid(ColoredGlyph::new(glyph.glyph_id(), context_color))
            .unwrap();
        self.scratch.clear();
        let encoded = &mut self.scratch;
        pdf_glyph.encode_into(encoded);
        self.content.show(Str(encoded));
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
                .get_gid(ColoredGlyph::new(glyph.glyph_id(), context_color))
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
                    items.show(Str(encoded));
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
            items.show(Str(encoded));
        }

        items.finish();
        positioned.finish();
    }

    #[allow(clippy::too_many_arguments)]
    fn fill_stroke_glyph_run(
        &mut self,
        x: f32,
        ys: f32,
        sc: &mut SerializeContext,
        fill_render_mode: TextRenderingMode,
        solid_fill: bool,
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
        let resume = std::mem::take(&mut self.continue_pen);
        let inherited = previous.filter(|&(prior, start, baseline, size, fixed)| {
            let end = start + fixed as f32 / 65536.;
            // Css outlines and Device CIDs serialize the same two matrices.
            let same_space = units == prior || (matches!(units, PaintUnits::Css | PaintUnits::Device)
                && matches!(prior, PaintUnits::Css | PaintUnits::Device));
            resume && same_space && baseline == ys && size == font_size
                && (x - end).abs() <= 4. * f32::EPSILON * x.abs().max(end.abs())
        });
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
                let explicit_cid = cfg!(feature = "chrome-print") && !positioned
                    && matches!(units, PaintUnits::Device | PaintUnits::Stitched | PaintUnits::Translated(..))
                    && !(font.units_per_em() as u32).is_power_of_two()
                    && glyphs.iter().any(|g| (g.x_advance(font_size)*65536.).fract() != 0.);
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
                sb.content.begin_text();

                let font_container = sc.register_font_container(font.clone());
                if positioned {
                    font_container.borrow_mut().set_print_size(font_size);
                }
                let do_text_span = reversed
                    || use_text_spanner(
                        glyphs,
                        text,
                        context_color,
                        &mut font_container.borrow_mut(),
                    );

                if do_text_span && cfg!(feature = "chrome-print") && !positioned && pen.is_none()
                    // A local translation does not interrupt a CID pen.
                    && (matches!(units, PaintUnits::Stitched | PaintUnits::Device)
                        || (matches!(units, PaintUnits::Translated(..))
                            && translated.is_some()))
                    && (font_size * 65536. / font.units_per_em()).fract() == 0. {
                    pen = Some(PrintPen { cid: true, ..PrintPen::default() });
                }
                if do_text_span {
                    // Separate into distinct glyph runs that either are encoded using actual text, or are
                    // not.
                    let spanned = GlyphSpanner::new(
                        glyphs,
                        text,
                        // For CID runs the writer splits strings inside a TJ
                        // array, preserving the pen through reversed spaces.
                        reversed && !pen.as_ref().is_some_and(|p| p.cid),
                        sc.serialize_settings()
                            .validator()
                            .requires_codepoint_mappings(),
                        context_color,
                        font_container.clone(),
                    );

                    for fragment in spanned {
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
                            reversed,
                        )
                    }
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
            },
            sc,
        )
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

        if fill_render_mode == TextRenderingMode::Fill || pdf_font.force_fill() {
            self.content
                .set_text_rendering_mode(TextRenderingMode::Fill);
        } else if fill_render_mode == TextRenderingMode::FillStroke {
            self.content
                .set_text_rendering_mode(TextRenderingMode::FillStroke);
        } else {
            self.content
                .set_text_rendering_mode(TextRenderingMode::Stroke);
        }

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
        // Replaced elements snapped to CSS pixels use device coordinates.
        // Premultiplying into points loses a float step at sampling boundaries.
        let units = self.stitched_origin().or_else(|| {
            (self.grid.is_some() && self.cur_transform() == Transform::from_scale(0.99999994, 0.99999994))
                .then_some((0.,0.))
        }).and_then(|(x,y)| {
            let y = y - self.grid.as_ref()?.start;
            let (w,h) = (size.width()/0.75,size.height()/0.75);
            // The print matrix scales a source pixel, then the image unit square.
            let (iw,ih)=image.size();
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
                    .register_resource(resource::XObject::new(sc.register_image(image)));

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
        #[cfg(feature = "compact-streams")]
        let shared = self.device_space(units);
        #[cfg(not(feature = "compact-streams"))]
        let shared = false;
        self.save_graphics_state();
        self.content_save_state();

        prep(self, sc);

        // Preserve subpixel placement when a small page-local translation
        // would otherwise be subtracted from a much larger page height in f32.
        if units == PaintUnits::Stitched {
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
        } else if units != PaintUnits::Points {
            if let Some(clip) = self.print_viewport.as_ref().filter(|_|self.inner_clip.last()!=Some(&true)) {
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

        op(self, sc);

        self.content.restore_state();
        self.restore_graphics_state();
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
                        content_builder
                            .cur_transform_with_root_transform()
                            .pre_concat(transform),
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
                let (gradient_props, transform) = lg.clone().gradient_properties(bounds);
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

        self.content_set_fill_stroke_properties(
            bounds,
            &fill.paint,
            fill.opacity,
            serializer_context,
            set_pattern_fn,
            set_solid_fn,
        );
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
struct GlyphNumber(f32);
impl pdf_writer::Primitive for GlyphNumber {
    fn write(self, buf: &mut pdf_writer::Buf) {
        let value = self.0;
        if value.abs() <= 16_777_216. && value == value.trunc() {
            return pdf_writer::Primitive::write(value as i32, buf);
        }
        let exp = ((value.to_bits() >> 23) & 255) as i32 - 126;
        let mut places = 8 - (exp as f64 * std::f64::consts::LOG10_2).floor() as i32;
        if !(0..=15).contains(&places) {
            buf.extend(crate::content::decimal_f32(value).bytes());
            return;
        }
        let mut scale = 10_u64.pow(places as u32) as f64;
        let mut scaled = value.abs() as f64 * scale;
        if scaled.round() >= (10 * (1 << 24)) as f64 && places > 0 {
            scale *= 0.1;
            scaled = value.abs() as f64 * scale;
            places -= 1;
        }
        let mut n = scaled.round() as u64;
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
