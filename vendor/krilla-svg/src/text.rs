use krilla::color::rgb;
use krilla::geom::Point;
use krilla::num::NormalizedF32;
use krilla::paint::{Fill, Stroke};
use krilla::surface::Surface;
use krilla::text::{Font, GlyphId, KrillaGlyph};
use usvg::tiny_skia_path::Transform;
use usvg::PaintOrder;

use crate::util::{convert_fill, convert_stroke, UsvgTransformExt};
use crate::{path, ProcessContext};

/// Render a text into a surface.
pub(crate) fn render(
    text: &usvg::Text,
    surface: &mut Surface,
    process_context: &mut ProcessContext,
) {
    for span in text.layouted() {
        if !span.visible {
            continue;
        }

        if let Some(overline) = &span.overline {
            path::render(overline, surface, process_context);
        }

        if let Some(underline) = &span.underline {
            path::render(underline, surface, process_context);
        }

        // Keep a horizontal label in one PDF text object. Skia lets the
        // embedded font advance the pen until shaping requires a new origin.
        // Preserve individual transforms for marks, paths and complex paints.
        let glyphs = &span.positioned_glyphs;
        let mut remaining = glyphs.as_slice();
        if glyphs.len() > 1
            && process_context.svg_settings.embed_text
            && span.stroke.is_none()
            && span
                .fill
                .as_ref()
                .is_some_and(|f| matches!(f.paint(), usvg::Paint::Color(_)))
        {
            let first = &glyphs[0];
            let t = first.transform();
            let size = span.font_size.get();
            if let Some(font) = process_context.fonts.get(&first.font).cloned() {
                let factor = size / font.units_per_em();
                let mut x = t.tx;
                if t.sx == factor
                    && t.sy == factor
                    && t.kx == 0.
                    && t.ky == 0.
                    && glyphs.iter().all(|g| {
                        let u = g.transform();
                        let ok = g.font == first.font
                            && u.ty == t.ty
                            && u.tx >= x
                            && u.sx == t.sx
                            && u.sy == t.sy
                            && u.kx == 0.
                            && u.ky == 0.
                            && !g.text.is_empty();
                        x = u.tx;
                        ok
                    })
                {
                    let mut run = Vec::with_capacity(glyphs.len());
                    let mut text = String::new();
                    for (i, g) in glyphs.iter().enumerate() {
                        let start = text.len();
                        text.push_str(&g.text);
                        let advance = glyphs
                            .get(i + 1)
                            .map_or(0., |n| (n.transform().tx - g.transform().tx) / size);
                        run.push(KrillaGlyph::new(
                            GlyphId::new(g.id.0 as u32),
                            advance,
                            0.,
                            0.,
                            0.,
                            start..text.len(),
                            None,
                        ));
                    }
                    let fill = span.fill.as_ref().map(|f| {
                        convert_fill(
                            f,
                            surface.stream_builder(),
                            process_context,
                            Transform::identity(),
                        )
                    });
                    surface.set_fill(fill);
                    surface.set_stroke(None);
                    surface.draw_glyphs(Point::from_xy(t.tx, t.ty), &run, font, &text, size, false);
                    remaining = &[];
                }
            }
        }

        for glyph in remaining {
            // Ignore glyph if font can't be fetched.
            let Some(font) = process_context.fonts.get(&glyph.font).cloned() else {
                continue;
            };

            let upem = font.units_per_em();

            // The text transform contains the scale transform `font_size / upem`, we need to invert that
            // so we only get the raw transform to account for the glyph position, and the font size
            // is being taken care of by krilla.
            let transform = glyph.transform().pre_concat(Transform::from_scale(
                upem / span.font_size.get(),
                upem / span.font_size.get(),
            ));

            let Some(inverted) = transform.invert() else {
                continue;
            };

            // We need to apply the inverse transform to fill/stroke because we don't
            // want the paint to be affected by the transform applied to the glyph. See docs
            // of `convert_paint`.
            let fill = span
                .fill
                .as_ref()
                .map(|f| convert_fill(f, surface.stream_builder(), process_context, inverted));

            let stroke = span
                .stroke
                .as_ref()
                .map(|s| convert_stroke(s, surface.stream_builder(), process_context, inverted));

            let draw_op = |s: &mut Surface,
                           fill: Option<Fill>,
                           stroke: Option<Stroke>,
                           font: Font,
                           embed_text: bool| {
                s.set_fill(fill);
                s.set_stroke(stroke);

                s.draw_glyphs(
                    Point::from_xy(0.0, 0.0),
                    &[KrillaGlyph::new(
                        GlyphId::new(glyph.id.0 as u32),
                        // Don't care about those, since we render only one glyph.
                        0.0,
                        0.0,
                        0.0,
                        0.0,
                        0..glyph.text.len(),
                        None,
                    )],
                    font,
                    &glyph.text,
                    span.font_size.get(),
                    !embed_text,
                );
            };

            surface.push_svg_glyph(&transform.to_krilla());

            if fill.is_none() && stroke.is_none() {
                // Emulate invisible glyph by drawing it with an opacity of zero.
                draw_op(
                    surface,
                    Some(Fill {
                        paint: rgb::Color::new(0, 0, 0).into(),
                        opacity: NormalizedF32::ZERO,
                        rule: Default::default(),
                    }),
                    None,
                    font,
                    process_context.svg_settings.embed_text,
                )
            } else if matches!(span.paint_order, PaintOrder::FillAndStroke)
                || fill.is_none()
                || stroke.is_none()
            {
                draw_op(
                    surface,
                    fill,
                    stroke,
                    font.clone(),
                    process_context.svg_settings.embed_text,
                );
            } else {
                // Paint order stroke and fill, and we have BOTH, a fill and
                // stroke.

                // We always draw the text outlined in this case, so that
                // text won't be embedded twice.
                draw_op(surface, None, stroke, font.clone(), false);

                draw_op(
                    surface,
                    fill,
                    None,
                    font.clone(),
                    process_context.svg_settings.embed_text,
                );
            }

            surface.pop_svg_glyph();
        }

        if let Some(line_through) = &span.line_through {
            path::render(line_through, surface, process_context);
        }
    }
}
