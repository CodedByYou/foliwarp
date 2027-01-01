//! Drawing onto a surface.
//!
//! This module contains most core part of krilla: The [`Surface`] struct. A surface
//! represents a drawing area on which you can define the contents of your page. This includes
//! operations such as applying linear transformations, showing text or images and drawing paths.

use std::num::NonZeroU64;

pub use crate::content::PositionedText;
use crate::color::rgb;
use crate::content::ContentBuilder;
use crate::geom::Path;
#[cfg(any(feature = "raster-images", feature = "pdf"))]
use crate::geom::Size;
use crate::geom::{Point, Transform};
use crate::graphic::Graphic;
use crate::graphics::blend::BlendMode;
use crate::graphics::graphics_state::ExtGState;
#[cfg(feature = "raster-images")]
use crate::graphics::image::Image;
use crate::graphics::mask::Mask;
use crate::graphics::paint::{Fill, FillRule, Stroke};
use crate::graphics::shading_function::ShadingFunction;
use crate::interchange::tagging::{ContentTag, Identifier, PageTagIdentifier};
use crate::num::NormalizedF32;
use crate::paint::{InnerPaint, Paint};
#[cfg(feature = "pdf")]
use crate::pdf::PdfDocument;
use crate::serialize::SerializeContext;
use crate::stream::{Stream, StreamBuilder};
use crate::tagging::SpanTag;
use crate::text::Font;
use crate::text::{draw_glyph, Glyph};
#[cfg(feature = "simple-text")]
use crate::text::{shape::naive_shape, TextDirection};

/// Can be used to associate render operations with a unique identifier.
/// This is useful if you want to backtrack a validation error to a specific
/// identifier chosen by you.
pub type Location = NonZeroU64;

/// A surface.
///
/// Represents a drawing area for defining graphical content. The origin of the
/// coordinate axis is in the top-left corner.
///
/// You cannot directly create an instance of a [`Surface`] yourself.
/// Instead, there are two ways of getting access to a surface, which you can then use to draw on:
///
/// - The first way, and also the most common one you will use, is by creating a new document,
///   adding a page to it and then invoking the [`Page::surface`] method. The surface returned as part of
///   that represents the drawing area of the page.
/// - The second way is by calling the [`Surface::stream_builder`] method on the surface, to create a sub-drawing
///   context. See the documentation of the [`stream`] module for more information.
///
/// The surface uses a `push` and `pop` based mechanism for applying certain actions. For example,
/// there is a [`Surface::push_transform`] method which allows you to concatenate a new transform to the
/// current transform matrix. There is also a [`Surface::push_clip_path`] method, which allows you to
/// intersect the current drawing area with a clip path. Once you call such a `push` method,
/// the action that it invokes will be in place until you call the `pop` method, which will then
/// revert the last `push` operation. This allows you to, for example, define a clipping path area
/// or a mask to use only for certain objects.
///
/// It is important that, for each `push` method you invoke, there must be a corresponding `pop`
/// invocation that reverts it. If, at the end of the using the surface, the number of pushes/pops is
/// uneven, the program will panic.
///
/// [`stream`]: crate::stream
/// [`Page::surface`]: crate::page::Page::surface
pub struct Surface<'a> {
    pub(crate) sc: &'a mut SerializeContext,
    fill: Option<Fill>,
    stroke: Option<Stroke>,
    bd: Builders,
    push_instructions: Vec<PushInstruction>,
    page_identifier: Option<PageTagIdentifier>,
    finish_fn: Box<dyn FnMut(Stream, i32) + 'a>,
}

impl<'a> Surface<'a> {
    pub(crate) fn new(
        sc: &'a mut SerializeContext,
        root_builder: ContentBuilder,
        page_identifier: Option<PageTagIdentifier>,
        finish_fn: Box<dyn FnMut(Stream, i32) + 'a>,
    ) -> Surface<'a> {
        Self {
            sc,
            bd: Builders::new(root_builder),
            page_identifier,
            fill: None,
            stroke: None,
            push_instructions: vec![],
            finish_fn,
        }
    }

    /// Paint an opaque, untagged left-to-right run under a simple
    /// page translation. A miss leaves the ordinary writer in charge.
    pub fn try_table_text(
        &mut self,
        start: Point,
        font: &Font,
        size: f32,
        glyphs: &[impl Glyph],
        text: &str,
        color: rgb::Color,
    ) -> bool {
        self.stroke.is_none()
            && self
                .bd
                .get_mut()
                .try_table_text(self.sc, start, font, size, glyphs, text, color, None)
    }

    /// Replay a positioned cell at a fresh origin with its current source
    /// text. Unsupported page transforms use the ordinary glyph renderer.
    pub fn draw_positioned_text(
        &mut self,
        start: Point,
        cell: &PositionedText,
        text: &str,
        color: rgb::Color,
    ) {
        if self.stroke.is_none() && self.bd.get_mut().try_table_text(
            self.sc, start, &cell.font, cell.size, cell.glyphs(), text, color, cell.layout.as_ref(),
        ) {
            return;
        }
        self.set_fill(Some(crate::paint::Fill { paint: color.into(), ..Default::default() }));
        self.draw_glyphs(start, cell.glyphs(), cell.font.clone(), text, cell.size, false);
    }

    /// Return a `StreamBuilder` to allow drawing on a sub-context.
    pub fn stream_builder(&mut self) -> StreamBuilder<'_> {
        StreamBuilder::new(self.sc)
    }

    /// Return a `StreamBuilder` for the cell of a pattern at `place`.
    ///
    /// PDFium keeps every gradient where it first drew it, so cells at
    /// different places must not share the gradients inside them.
    pub fn cell_builder(&mut self, place: Transform) -> StreamBuilder<'_> {
        let place = self.bd.get().cur_transform_with_root_transform().pre_concat(place);
        StreamBuilder::new(self.sc).in_cell(place)
    }

    /// Set the fill that should be used for the next drawing operation.
    ///
    /// You can set it to `None` if you want to disable filling (though
    /// if there is no active stroke, than krilla will choose to fill
    /// with black by default).
    pub fn set_fill(&mut self, fill: Option<Fill>) {
        self.fill = fill;
    }

    /// Get the currently active fill.
    pub fn get_fill(&mut self) -> Option<&Fill> {
        self.fill.as_ref()
    }

    /// Set the stroke that should be used for drawing operations.
    ///
    /// You can set it to `None` if you want to disable stroking.
    pub fn set_stroke(&mut self, stroke: Option<Stroke>) {
        self.stroke = stroke;
    }

    /// Get the currently active stroke.
    pub fn get_stroke(&mut self) -> Option<&Stroke> {
        self.stroke.as_ref()
    }

    /// Fill a rectangle with a solid device color, without changing the active paint.
    pub fn fill_opaque_rect(&mut self, rect: crate::geom::Rect, color: rgb::Color) {
        if self.bd.get_mut().try_opaque_rect(rect, &color, self.sc) {
            return;
        }
        let old_stroke = self.stroke.take();
        let old_fill = self.fill.replace(Fill { paint: color.into(), ..Default::default() });
        self.draw_rect(rect);
        self.stroke = old_stroke;
        self.fill = old_fill;
    }

    /// Draw a rectangle with the current paint. Equivalent to pushing
    /// the rectangle into a fresh path and calling `draw_path`.
    pub fn draw_rect(&mut self, rect: crate::geom::Rect) {
        if self.stroke.is_none() {
            if let Some(fill) = &self.fill {
                if self.bd.get_mut().try_device_rect(rect, fill, self.sc) {
                    return;
                }
            }
        }
        let mut path = crate::geom::PathBuilder::new();
        path.push_rect(rect);
        if let Some(path) = path.finish() {
            self.draw_path(&path);
        }
    }

    /// Draw a path using the currently active fill and/or stroke.
    pub fn draw_path(&mut self, path: &Path) {
        if self.fill.is_some() || self.stroke.is_some() {
            if self.has_complex_fill_or_stroke() {
                self.bd
                    .get_mut()
                    .draw_path(&path.0, self.fill.as_ref(), None, self.sc);
                self.bd
                    .get_mut()
                    .draw_path(&path.0, None, self.stroke.as_ref(), self.sc);
            } else {
                self.bd.get_mut().draw_path(
                    &path.0,
                    self.fill.as_ref(),
                    self.stroke.as_ref(),
                    self.sc,
                );
            }
        } else {
            // Draw with black by default.
            self.bd
                .get_mut()
                .draw_path(&path.0, Some(&Fill::default()), None, self.sc);
        }
    }

    /// Start a new tagged content section.
    ///
    /// # Panics
    /// Panics if a tagged section has already been started.
    pub fn start_tagged(&mut self, tag: ContentTag) -> Identifier {
        if let Some(id) = &mut self.page_identifier {
            match tag {
                // An artifact is actually not really part of tagged PDF and doesn't have
                // a marked content identifier, so we need to return a dummy one here. It's just
                // the API of krilla that conflates artifacts with tagged content,
                // for the sake of simplicity. But the user of the library does not need to know
                // about this.
                ContentTag::Artifact(at) => {
                    if at.requires_properties() {
                        self.bd
                            .get_mut()
                            .start_marked_content_with_properties(self.sc, None, tag);
                    } else {
                        self.bd.get_mut().start_marked_content(tag.name());
                    }

                    Identifier::dummy()
                }
                ContentTag::Span(_) | ContentTag::Other => {
                    self.bd.get_mut().start_marked_content_with_properties(
                        self.sc,
                        Some(id.mcid),
                        tag,
                    );
                    id.bump().into()
                }
            }
        } else {
            Identifier::dummy()
        }
    }

    /// A temporary hacky method to support alt text in Typst. Will be removed in the future.
    #[doc(hidden)]
    pub fn start_alt_text(&mut self, text: &str) {
        let tag = ContentTag::Span(SpanTag {
            lang: None,
            alt_text: Some(text),
            expanded: None,
            actual_text: None,
        });

        self.bd
            .get_mut()
            .start_marked_content_with_properties(self.sc, None, tag);
    }

    /// A temporary hacky method to support alt text in Typst. Will be removed in the future.
    #[doc(hidden)]
    pub fn end_alt_text(&mut self) {
        self.bd.get_mut().end_marked_content();
    }

    /// End the current tagged section.
    ///
    /// # Panics
    /// Panics if no tagged section has been started.
    pub fn end_tagged(&mut self) {
        if self.page_identifier.is_some() {
            self.bd.get_mut().end_marked_content();
        }
    }

    fn outline_glyphs(
        &mut self,
        glyphs: &[impl Glyph],
        context_color: rgb::Color,
        start: Point,
        font: Font,
        font_size: f32,
    ) {
        let (mut cur_x, y) = (start.x, start.y);

        for glyph in glyphs {
            let mut base_transform = tiny_skia_path::Transform::from_translate(
                cur_x + glyph.x_offset(font_size),
                y - glyph.y_offset(font_size),
            );
            base_transform = base_transform.pre_concat(tiny_skia_path::Transform::from_scale(
                font_size / font.units_per_em(),
                -font_size / font.units_per_em(),
            ));
            draw_glyph(
                font.clone(),
                context_color,
                glyph.glyph_id(),
                Transform::from_tsp(base_transform),
                self,
            );

            cur_x += glyph.x_advance(font_size);
        }
    }

    /// Draw a sequence of glyphs using the currently active fill and/or stroke.
    ///
    /// This is a very low-level method, which gives you full control over how to place
    /// the glyphs that make up the text. This means that you must have your own text processing
    /// logic for dealing with bidirectional text, font fallback, text layouting, etc.
    pub fn draw_glyphs(
        &mut self,
        start: Point,
        glyphs: &[impl Glyph],
        font: Font,
        text: &str,
        font_size: f32,
        outlined: bool,
    ) {
        let context_color = self.context_color();
        if outlined {
            self.outline_glyphs(glyphs, context_color, start, font, font_size);
        } else {
            match (self.fill.as_ref(), self.stroke.as_ref()) {
                (Some(f), Some(s)) => {
                    if self.has_complex_fill_or_stroke() {
                        // We need to draw fill and stroke separately. In order to avoid embedding
                        // text twice, we fill the text as normal text and then stroke it as a path.
                        self.bd.get_mut().draw_glyphs(
                            start,
                            self.sc,
                            Some(f),
                            None,
                            context_color,
                            glyphs,
                            font.clone(),
                            text,
                            font_size,
                        );

                        self.outline_glyphs(glyphs, context_color, start, font, font_size);
                    } else {
                        self.bd.get_mut().draw_glyphs(
                            start,
                            self.sc,
                            Some(f),
                            Some(s),
                            context_color,
                            glyphs,
                            font,
                            text,
                            font_size,
                        );
                    }
                }
                (None, Some(s)) => {
                    self.bd.get_mut().draw_glyphs(
                        start,
                        self.sc,
                        None,
                        Some(s),
                        context_color,
                        glyphs,
                        font,
                        text,
                        font_size,
                    );
                }
                (Some(f), None) => {
                    self.bd.get_mut().draw_glyphs(
                        start,
                        self.sc,
                        Some(f),
                        None,
                        context_color,
                        glyphs,
                        font,
                        text,
                        font_size,
                    );
                }
                (None, None) => {
                    // Draw with black by default.
                    self.bd.get_mut().draw_glyphs(
                        start,
                        self.sc,
                        Some(&Fill::default()),
                        None,
                        context_color,
                        glyphs,
                        font,
                        text,
                        font_size,
                    );
                }
            }
        }
    }

    /// Draw some text using the currently active fill and/or stroke.
    ///
    /// This is a high-level method which allows you to just provide some text, which will
    /// then be rendered into a single line. However, this approach has restrictions:
    ///
    /// - It will not perform BIDI resolution and only supports a single script, meaning that you
    ///   must ensure that your text does not contain multiple scripts.
    /// - It will only use the single font you provided to draw the text, no font fallback will
    ///   be performed.
    ///
    /// If you need more advanced control over how your text looks,
    /// you can use the `fill_glyphs` method.
    #[cfg(feature = "simple-text")]
    pub fn draw_text(
        &mut self,
        start: Point,
        font: Font,
        font_size: f32,
        text: &str,
        outlined: bool,
        direction: TextDirection,
    ) {
        let glyphs = naive_shape(text, font.clone(), direction);

        self.draw_glyphs(start, &glyphs, font, text, font_size, outlined);
    }

    /// Set the location that should be assumed for subsequent operations.
    pub fn set_location(&mut self, location: Location) {
        self.sc.set_location(location);
    }

    /// Reset the location that should be assumed for subsequent operations.
    pub fn reset_location(&mut self) {
        self.sc.reset_location();
    }

    /// Retain the pre-point rotation for Skia's device-space text matrix.
    pub fn push_svg_glyph(&mut self, transform: &Transform) {
        if self.bd.get().print_svg && (transform.kx() != 0. || transform.ky() != 0.) {
            let parent = self.cur_transform();
            if parent.kx() == 0. && parent.ky() == 0. {
                let x = parent.sx() / 0.75 * 3.125;
                let y = parent.sy() / 0.75 * 3.125;
                self.bd.get_mut().svg_glyph_basis = Some([
                    x * transform.sx(), y * transform.ky(), x * transform.kx(), y * transform.sy(),
                ]);
            }
        }
        self.push_transform(transform);
    }

    /// End a single SVG glyph's transform.
    pub fn pop_svg_glyph(&mut self) {
        self.pop();
        self.bd.get_mut().svg_glyph_basis = None;
    }

    /// End the viewport started by push_svg_origin.
    pub fn pop_svg_origin(&mut self) {
        self.pop();
        self.bd.get_mut().print_svg = false;
    }

    /// Start a vector viewport after resolving the native print transform.
    pub fn push_svg_origin(&mut self, x: f32, y: f32) {
        let tx = self.bd.get_mut().cur_transform();
        let k = (3.125_f64 * 0.23999999 / 0.75) as f32;
        if cfg!(feature = "chrome-print") && tx == Transform::from_scale(k, k) {
            self.bd.get_mut().print_svg = true;
            self.push_transform(&Transform::from_row(1./k, 0., 0., 1./k, x/k, y/k));
        } else {
            self.push_transform(&Transform::from_translate(x, y));
        }
    }

    /// Preserve the product of the two serialized device scales for this page.
    pub fn set_print_scale(&mut self, paint: f32, exact: f64) {
        self.bd.get_mut().print_scale = Some((paint, format!("{exact:.15}")));
    }

    /// Preserve the source order of a line split by bidirectional shaping.
    pub fn start_logical_line(&mut self, text: &str, runs: usize) {
        self.bd.get_mut().start_logical_line(text, runs);
    }

    /// Finish the replacement even if a font could not be drawn.
    pub fn end_logical_line(&mut self) {
        self.bd.get_mut().end_logical_line();
    }

    /// The next shaped span is contiguous with the previous one but uses a different face.
    pub fn continue_print_span(&mut self) {
        self.bd.get_mut().continue_pen = true;
    }

    /// Set the synthetic slope for subsequent text, without shearing the baseline.
    pub fn set_synthetic_italic(&mut self, enabled: bool) {
        self.bd.get_mut().synthetic_italic = enabled;
    }

    /// Fractional offset between the page and its rounded viewport.
    pub fn set_print_inline_origin(&mut self, x: f32) {
        self.bd.get_mut().print_inline_origin = x;
    }

    /// Record a safe split between independently painted page margin boxes.
    pub fn mark_margin_boundary(&mut self) {
        if self.sc.row_forms.is_some() {
            self.bd.get_mut().mark_margin_boundary();
        }
    }

    /// Keep streamed print rectangles in the same coordinate space as text.
    pub fn preserve_row_origin(&mut self) {
        if let Some(rows) = self.sc.row_forms.as_mut() {
            rows.stitched = true;
        }
    }

    /// Scope solid root paths to the sheet origin independently of text.
    pub fn set_frame_origin(&mut self, origin: Option<(f32, f32)>) {
        self.bd.get_mut().frame_origin = origin;
    }

    /// Preserve the print area's stitched origin for untransformed body text.
    pub fn set_page_text_origin(&mut self, origin:Option<(f32,f32)>) {
        let rows = self.sc.row_forms.as_deref();
        self.bd.get_mut().set_print_origin(origin, rows.is_some(), rows.is_some_and(|r| r.stitched));
    }

    /// Set the unsnapped bounds of the print viewport in CSS pixels.
    pub fn set_print_viewport(&mut self, width: f32, height: f32, rtl:bool) {
        self.bd.get_mut().set_print_viewport(width, height, rtl);
    }

    /// Retain the device scale and positive page displacement before flattening.
    pub fn set_print_grid(&mut self, start: f32, local_y: f32, scale: f64, offset: f64) {
        self.bd.get_mut().set_print_grid(start, local_y, scale, offset);
    }

    /// Swap the untransformed CSS origin of a translated subtree.
    pub fn translated_origin(&mut self, origin: Option<(f32, f32)>) -> Option<(f32, f32)> {
        self.bd.get_mut().translated_origin(origin)
    }

    /// Replace the page-local origin of a scrollable paint subtree.
    pub fn scroll_origin(&mut self, origin: Option<(f32, f32)>) -> Option<(f32, f32)> {
        self.bd.get_mut().scroll_origin(origin)
    }

    /// Draw a solid rounded outline using the matching print fill basis.
    pub fn draw_print_outline(&mut self, path: &Path) {
        if let Some(stroke) = &self.stroke {
            self.bd.get_mut().draw_print_outline(&path.0, stroke, self.sc);
        }
    }

    /// Local CSS origin for a solid fill inside a translated paint layer.
    pub fn local_fill_origin(&self) -> Option<(f32,f32)> {
        self.bd.get().local_paint_basis().map(|b| b.0)
    }

    /// Does the active print transform include the physical content clip?
    pub fn has_page_clip(&self) -> bool {
        self.bd.get().clip_rows
    }

    /// Fill a local CSS rectangle through two device-space border clips.
    pub fn draw_clipped_edge(
        &mut self,
        outer: &Path,
        side: &Path,
        rect: [f32; 4],
        color: crate::color::rgb::Color,
    ) -> bool {
        self.bd.get_mut().draw_clipped_edge(&outer.0, &side.0, rect, color, self.sc)
    }

    /// Emit a solid fill whose path was constructed at local_fill_origin.
    pub fn draw_local_fill(&mut self, path: &Path) {
        if let Some(fill) = &self.fill {
            self.bd.get_mut().draw_local_fill(&path.0, fill, self.sc);
        }
    }

    /// Fill a list bullet in the units of local_fill_origin. `outline` builds
    /// it around the given center.
    pub fn draw_local_disc(
        &mut self, center: (f32, f32), radius: f32, outline: impl Fn((f32, f32)) -> Option<Path>,
    ) {
        if let Some(fill) = &self.fill {
            self.bd.get_mut().draw_local_disc(center, radius, fill, outline, self.sc);
        }
    }

    /// Translation for constructing a list marker in stitched CSS units.
    pub fn marker_origin(&self) -> Option<(f32,f32)> {
        self.bd.get().marker_origin()
    }

    /// Emit a solid list marker that was constructed in stitched CSS space.
    pub fn draw_print_marker(&mut self, path: &Path) {
        if let Some(fill) = &self.fill {
            self.bd.get_mut().draw_print_marker(&path.0, fill, self.sc);
        }
    }

    /// Return the current transformation matrix.
    pub fn ctm(&self) -> Transform {
        self.bd.get().cur_transform()
    }

    /// Concatenate a new transform to the current transformation matrix.
    pub fn push_transform(&mut self, transform: &Transform) {
        self.push_instructions.push(PushInstruction::Transform);
        self.bd.get_mut().save_graphics_state();
        self.bd.get_mut().concat_transform(transform);
    }

    /// Push a new blend mode.
    pub fn push_blend_mode(&mut self, blend_mode: BlendMode) {
        self.push_instructions.push(PushInstruction::BlendMode);
        self.bd.get_mut().save_graphics_state();
        self.bd.get_mut().set_blend_mode(blend_mode.to_pdf());
    }

    /// Push a new clip path.
    pub fn push_clip_path(&mut self, path: &Path, clip_rule: &FillRule) {
        self.push_instructions.push(PushInstruction::ClipPath);
        self.bd.get_mut().push_clip_path(&path.0, clip_rule);
    }

    /// Clip a decoration against a glyph exclusion path in point space.
    pub fn push_ink_clip(&mut self, path: &Path) {
        self.push_instructions.push(PushInstruction::ClipPath);
        self.bd.get_mut().push_ink_clip(&path.0);
    }

    /// Clip a mask without folding its local edges into the page height.
    pub fn push_mask_clip(&mut self, path: &Path) {
        self.push_instructions.push(PushInstruction::ClipPath);
        self.bd.get_mut().push_mask_clip(&path.0);
    }

    /// Apply a mask to one fill without an intermediate transparency group.
    pub fn draw_masked_fill(&mut self, mask: Mask, path: &Path, fill: &Fill) {
        self.bd.get_mut().draw_masked_fill(self.sc, mask, &path.0, fill);
    }

    /// Push a new mask.
    pub fn push_mask(&mut self, mask: Mask) {
        self.push_instructions
            .push(PushInstruction::Mask(Box::new(mask)));
        self.bd
            .sub_builders
            .push(ContentBuilder::new(Transform::identity(), true));
    }

    #[cfg(feature = "pdf")]
    /// Embed a single PDF page with the given dimensions.
    pub fn draw_pdf_page(&mut self, pdf: &PdfDocument, size: Size, page_idx: usize) {
        use crate::geom::Rect;

        let obj_ref = self.sc.embed_pdf_page_as_xobject(pdf, page_idx);
        // If the user provided an invalid page index, we will detect this later on anyway, so
        // just use dummy dimensions here.
        let (page_width, page_height) = pdf
            .pages()
            .get(page_idx)
            .map(|p| p.render_dimensions())
            .unwrap_or((1.0, 1.0));
        let transform =
            Transform::from_scale(size.width() / page_width, size.height() / page_height);
        // We applied a transform to invert the y-axis initially, but since the embedded PDF also uses
        // a y-up coordinate system, we need to "invert" this.
        self.push_transform(&transform);
        self.push_transform(&Transform::from_row(1.0, 0.0, 0.0, -1.0, 0.0, page_height));

        self.bd.get_mut().draw_xobject_by_reference(
            self.sc,
            Rect::from_xywh(0.0, 0.0, page_width, page_height).unwrap(),
            obj_ref,
        );

        self.pop();
        self.pop();
    }

    /// Push a new opacity, meaning that each subsequent graphics object will be
    /// rendered with a base opacity.
    ///
    /// This stacks, meaning that if you do `push_opacity(0.5)` twice, the resulting
    /// base opacity will be 0.25.
    pub fn push_opacity(&mut self, opacity: NormalizedF32) {
        self.push_instructions
            .push(PushInstruction::Opacity(opacity));

        if opacity != NormalizedF32::ONE {
            self.bd
                .sub_builders
                .push(ContentBuilder::new(Transform::identity(), true));
        }
    }

    /// Push a new isolated layer.
    pub fn push_isolated(&mut self) {
        self.push_instructions.push(PushInstruction::Isolated);
        self.bd
            .sub_builders
            .push(ContentBuilder::new(Transform::identity(), true));
    }

    /// Pop the last `push` instruction.
    ///
    /// # Panics
    /// Panics if the there wasn't a corresponding `push` to the `pop`.
    pub fn pop(&mut self) {
        match self.push_instructions.pop().unwrap() {
            PushInstruction::Transform => self.bd.get_mut().restore_graphics_state(),
            PushInstruction::Opacity(o) => {
                if o != NormalizedF32::ONE {
                    let stream = self.bd.sub_builders.pop().unwrap().finish(self.sc);
                    self.bd.get_mut().draw_opacified(self.sc, o, stream);
                }
            }
            PushInstruction::ClipPath => self.bd.get_mut().pop_clip_path(),
            PushInstruction::BlendMode => self.bd.get_mut().restore_graphics_state(),
            PushInstruction::Mask(mask) => {
                let stream = self.bd.sub_builders.pop().unwrap().finish(self.sc);
                self.bd.get_mut().draw_masked(self.sc, *mask, stream)
            }
            PushInstruction::Isolated => {
                let stream = self.bd.sub_builders.pop().unwrap().finish(self.sc);
                self.bd.get_mut().draw_isolated(self.sc, stream);
            }
        }
    }

    #[cfg(feature = "raster-images")]
    /// Draw a new bitmap image.
    pub fn draw_image(&mut self, image: Image, size: Size) {
        self.bd.get_mut().draw_image(image, size, self.sc);
    }

    #[cfg(feature = "raster-images")]
    /// Paint the visible rows of a gradient. The caller clips to the band.
    pub fn draw_gradient_band(&mut self, band: crate::graphics::image::GradientBand, size: Size) {
        self.bd
            .get_mut()
            .draw_image_ref(band.size(), size, self.sc, |sc| sc.register_band(band));
    }

    /// Draw a new graphic.
    ///
    /// Drawing the same graphic multiple times is very cheap in terms of
    /// file size.
    pub fn draw_graphic(&mut self, graphic: Graphic) {
        self.bd
            .get_mut()
            .draw_xobject(self.sc, graphic.x_object, &ExtGState::new())
    }

    pub(crate) fn draw_shading(&mut self, shading: &ShadingFunction) {
        self.bd.get_mut().draw_shading(shading, self.sc);
    }

    /// A convenience method for `std::mem::drop`.
    ///
    /// # Panics
    /// Panics if the push/pop difference is not 0.
    pub fn finish(self) {}

    pub(crate) fn draw_opacified_stream(&mut self, opacity: NormalizedF32, stream: Stream) {
        self.bd.get_mut().draw_opacified(self.sc, opacity, stream)
    }

    /// Fill a rectangular CSS background in the page's original print units.
    pub fn draw_gradient_rect(&mut self, path: &Path) {
        if let Some(fill) = &self.fill {
            if self.stroke.is_none() && self.bd.get_mut().draw_gradient_rect(&path.0, fill, self.sc)
            {
                return;
            }
        }
        self.draw_path(path);
    }

    /// Bounds of the print content area for Skia shader fallback, in points.
    pub fn set_shader_bounds(&mut self, bounds: [f32; 4]) {
        self.bd.get_mut().shader_bounds = Some(bounds);
    }

    /// The page content area before local transforms.
    pub fn shader_bounds(&self) -> Option<[f32; 4]> {
        self.bd.get().shader_bounds
    }

    /// Local coordinates to PDF user space, including the page's vertical flip.
    pub fn pdf_transform(&self) -> Transform {
        self.bd.get().cur_transform_with_root_transform()
    }

    /// Return the current transformation matrix of the surface.
    pub fn cur_transform(&self) -> Transform {
        self.bd.get().cur_transform()
    }

    fn context_color(&self) -> rgb::Color {
        self.fill
            .as_ref()
            .and_then(|f| f.paint.as_rgb())
            .or_else(|| self.stroke.as_ref().and_then(|s| s.paint.as_rgb()))
            .unwrap_or_default()
    }

    fn has_complex_fill_or_stroke(&self) -> bool {
        // Things can go wrong and yield inconsistent results in different PDF viewers
        // for some fill/stroke combinations. So in some cases, we need to fill and stroke
        // separately.
        // 1) We have an opacity on the stroke, because they render inconsistently across different
        // viewers.
        // 2) We have a linear gradient with opacities in at least one stop, because then we need
        // to invoke a soft mask, in which case the fill/stroke would both be affected by this.

        let check_paint = |paint: &Paint| match &paint.0 {
            InnerPaint::Color(_) => false,
            InnerPaint::LinearGradient(l) => {
                l.stops.iter().any(|s| s.opacity != NormalizedF32::ONE)
            }
            InnerPaint::RadialGradient(r) => {
                r.stops.iter().any(|s| s.opacity != NormalizedF32::ONE)
            }
            InnerPaint::SweepGradient(r) => r.stops.iter().any(|s| s.opacity != NormalizedF32::ONE),
            InnerPaint::Pattern(_) => false,
        };

        let complex_stroke = self
            .stroke
            .as_ref()
            .is_some_and(|s| s.opacity != NormalizedF32::ONE || check_paint(&s.paint));

        let complex_fill = self.fill.as_ref().is_some_and(|f| check_paint(&f.paint));

        complex_fill || complex_stroke
    }
}

impl Drop for Surface<'_> {
    fn drop(&mut self) {
        let root_builder = std::mem::replace(
            &mut self.bd.root_builder,
            ContentBuilder::new(Transform::identity(), false),
        );
        let num_mcids = match self.page_identifier {
            Some(pi) => pi.mcid,
            None => 0,
        };

        assert!(self.bd.sub_builders.is_empty());
        assert!(self.push_instructions.is_empty());
        assert!(!root_builder.active_marked_content);

        (self.finish_fn)(root_builder.finish(self.sc), num_mcids)
    }
}

/// Holds the different content streams we are currently building. In the usual case,
/// this only contains the current page stream as the root builder, but the sub builders
/// will be used if we are for example creating a mask/pattern, or an XObject.
struct Builders {
    pub(crate) root_builder: ContentBuilder,
    pub(crate) sub_builders: Vec<ContentBuilder>,
}

impl Builders {
    fn new(root_builder: ContentBuilder) -> Self {
        Self {
            root_builder,
            sub_builders: vec![],
        }
    }

    fn get_mut(&mut self) -> &mut ContentBuilder {
        self.sub_builders
            .last_mut()
            .unwrap_or(&mut self.root_builder)
    }

    fn get(&self) -> &ContentBuilder {
        self.sub_builders.last().unwrap_or(&self.root_builder)
    }
}

pub(crate) enum PushInstruction {
    Transform,
    Opacity(NormalizedF32),
    ClipPath,
    BlendMode,
    Mask(Box<Mask>),
    Isolated,
}
