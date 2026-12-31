//! Fonts of the document, prepared for drawing. Skia gets only outlines
//! from the PDF writer, so no system font engine takes part.
use super::{fail, reader::Reader};
use crate::error::Result;
use krilla::replay::{Face, Glyphs, PathSegment, Sheet};
use skia_safe::{Path, PathBuilder, Typeface, utils::CustomTypefaceBuilder};

pub(super) struct Strike<'a> {
    pub(super) widths: &'a [f32],
    pub(super) short: Option<u8>,
    pub(super) shapes: Shapes<'a>,
}

pub(super) enum Shapes<'a> {
    /// Numbered like the page instructions, not like the font file.
    Outlines(Typeface),
    /// Letters with their own colors, and the units of their drawings.
    Drawings(&'a [Sheet], f32),
}

impl<'a> Strike<'a> {
    pub(super) fn new(face: &'a Face) -> Result<Self> {
        let unit = 1. / face.em;
        let paths: Vec<Path> = match &face.glyphs {
            Glyphs::Outlines(list) => list.iter().map(|glyph| {
                let mut pen = PathBuilder::new();
                let at = |p: skia_safe::Point| (p.x * unit, -p.y * unit);
                for part in glyph.iter().flat_map(|g| g.segments()) {
                    match part {
                        PathSegment::MoveTo(a) => pen.move_to(at((a.x, a.y).into())),
                        PathSegment::LineTo(a) => pen.line_to(at((a.x, a.y).into())),
                        PathSegment::QuadTo(a, b) => pen.quad_to(at((a.x, a.y).into()), at((b.x, b.y).into())),
                        PathSegment::CubicTo(a, b, c) => {
                            pen.cubic_to(at((a.x, a.y).into()), at((b.x, b.y).into()), at((c.x, c.y).into()))
                        }
                        PathSegment::Close => pen.close(),
                    };
                }
                pen.detach()
            }).collect(),
            Glyphs::Programs(list) => {
                let Some(paths) = list.iter().map(|sheet| shape(sheet, unit)).collect::<Result<Option<_>>>()? else {
                    return Ok(Self { widths: &face.widths, short: face.short, shapes: Shapes::Drawings(list, face.em) });
                };
                paths
            }
        };
        let mut builder = CustomTypefaceBuilder::new();
        for (code, (path, &width)) in paths.iter().zip(&face.widths).enumerate() {
            builder.set_glyph(code as u16, width, path);
        }
        let typeface = builder.detach().ok_or_else(|| fail("font"))?;
        Ok(Self { widths: &face.widths, short: face.short, shapes: Shapes::Outlines(typeface) })
    }
}

/// The outline a glyph program fills, or `None` if it brings its own colors.
fn shape(sheet: &Sheet, unit: f32) -> Result<Option<Path>> {
    let mut reader = Reader::new(&sheet.content);
    let mut pen = PathBuilder::new();
    let at = |x: f32, y: f32| (x * unit, -y * unit);
    while let Some(op) = reader.next()? {
        match op {
            "d0" => return Ok(None),
            "d1" | "f" => {}
            "m" => { let [x, y] = reader.take()?; pen.move_to(at(x, y)); }
            "l" => { let [x, y] = reader.take()?; pen.line_to(at(x, y)); }
            "c" => { let [a, b, c, d, x, y] = reader.take()?; pen.cubic_to(at(a, b), at(c, d), at(x, y)); }
            "h" => { pen.close(); }
            _ => return Err(fail(format!("unsupported instruction {op} in a letter"))),
        }
    }
    Ok(Some(pen.detach()))
}
