//! Finished page instructions, for drawing pages without writing a PDF.
//!
//! A recording document keeps the operators of every page and form, and
//! the objects their names stand for, instead of turning both into PDF
//! syntax. An object without a [`Piece`] here cannot be drawn.
use std::collections::HashMap;

use pdf_writer::Ref;
pub use tiny_skia_path::{Path as Outline, PathSegment};

use crate::graphics::blend::BlendMode;
#[cfg(feature = "raster-images")]
use crate::graphics::image::Image;
use crate::resource::ResourceDictionary;

/// Uncompressed PDF drawing operators, and the names they use.
#[derive(Default)]
pub struct Sheet {
    /// The operators, as the PDF would hold them.
    pub content: Vec<u8>,
    names: [Vec<Ref>; 6],
}

const KINDS: [u8; 6] = *b"fxgspc";

impl Sheet {
    pub(crate) fn new(content: Vec<u8>, resources: &ResourceDictionary) -> Self {
        Self { content, names: resources.references() }
    }

    pub(crate) fn with_fonts(content: Vec<u8>, fonts: Vec<Ref>) -> Self {
        let mut sheet = Self { content, ..Self::default() };
        sheet.names[0] = fonts;
        sheet
    }
}

/// One page. Coordinates are PDF points, y up.
pub struct Page {
    /// Page width in points.
    pub width: f32,
    /// Page height in points.
    pub height: f32,
    /// What to draw.
    pub sheet: Sheet,
}

/// Refers from one object to another.
#[derive(Clone, Copy)]
pub struct Link(pub(crate) Ref);

/// An object that drawing operators name.
pub enum Piece {
    /// Letters of one font.
    Face(Face),
    /// A bitmap on the unit square.
    #[cfg(feature = "raster-images")]
    Image(Image),
    /// A drawing of its own.
    Form(Form),
    /// Opacity, blending and masking.
    State(State),
    /// Selects by its brightness, or else by its opacity.
    Mask(Link, bool),
    /// A gradient.
    Ramp(Ramp),
    /// A gradient as a color, placed by a matrix.
    Shade(Link, [f32; 6]),
    /// A drawing that repeats as a color.
    Tile(Tile),
    /// Gray or RGB, by the number of components.
    Space(u8),
}

/// Operators that a page shares or composes as one.
pub struct Form {
    /// What to draw.
    pub sheet: Sheet,
    /// Left, bottom, right and top of the visible area.
    pub bbox: [f32; 4],
    /// Composed on its own before it meets the page.
    pub group: bool,
    /// Its content cannot see what lies behind it.
    pub isolated: bool,
}

/// Changes to the graphics state. `None` keeps the current value.
pub struct State {
    /// Opacity of fills and pictures.
    pub fill: Option<f32>,
    /// Opacity of strokes.
    pub stroke: Option<f32>,
    /// How colors mix with the page.
    pub blend: Option<BlendMode>,
    /// The mask in effect.
    pub mask: Option<Link>,
}

/// The geometry of a gradient.
pub enum Line {
    /// Between two points, `[x1, y1, x2, y2]`.
    Axis([f32; 4]),
    /// Between two circles, `[x1, y1, r1, x2, y2, r2]`.
    Circles([f32; 6]),
    /// Around a point, `[x, y, from, to]` in degrees from the x axis to the y axis.
    Turn([f32; 4]),
}

/// A gradient.
pub struct Ramp {
    /// Its geometry.
    pub line: Line,
    /// `Some(true)` mirrors every other repetition. `None` extends both ends.
    pub repeat: Option<bool>,
    /// Offsets with their colors in RGB.
    pub stops: Vec<(f32, [f32; 3])>,
}

/// One cell of a repeating drawing.
pub struct Tile {
    /// What to draw.
    pub sheet: Sheet,
    /// Places the cell on the page or form that uses it.
    pub matrix: [f32; 6],
    /// Cell width, also the distance to the next one.
    pub width: f32,
    /// Cell height, also the distance to the next one.
    pub height: f32,
}

/// One font as the content addresses it. Everything is indexed by CID.
pub struct Face {
    /// Shapes of the letters.
    pub glyphs: Glyphs,
    /// Advance widths for a one unit font.
    pub widths: Vec<f32>,
    /// Units of the shapes to the em, y up.
    pub em: f32,
    /// Codes are one byte plus this offset, rather than two bytes.
    pub short: Option<u8>,
}

/// Where the shapes of a font come from.
pub enum Glyphs {
    /// Contours to fill, or nothing for a space.
    Outlines(Vec<Option<Outline>>),
    /// One drawing for each letter.
    Programs(Vec<Sheet>),
}

/// A laid out document that was never serialized.
pub struct Replay {
    /// Pages in document order.
    pub pages: Vec<Page>,
    /// Everything the pages use, each object once.
    pub pieces: Vec<Piece>,
    places: HashMap<Ref, usize>,
    rows: Vec<Ref>,
}

impl Replay {
    /// The object behind a name in `sheet`, as an index into `pieces`.
    pub fn find(&self, sheet: &Sheet, name: &[u8]) -> Option<usize> {
        let link = match name {
            // Row forms belong to the document, see `resource::row_name`.
            [b'R', high, low] => *self.rows.get(usize::from(high.checked_sub(b'A')? << 4 | low.checked_sub(b'A')?))?,
            [kind, number @ ..] => {
                let kind = KINDS.iter().position(|k| k == kind)?;
                *sheet.names[kind].get(std::str::from_utf8(number).ok()?.parse::<usize>().ok()?)?
            }
            [] => return None,
        };
        self.follow(Link(link))
    }

    /// The object behind a link, as an index into `pieces`.
    pub fn follow(&self, link: Link) -> Option<usize> {
        self.places.get(&link.0).copied()
    }
}

/// What a recording document has collected so far.
#[derive(Default)]
pub(crate) struct Recorded {
    pub(crate) pages: Vec<Page>,
    pub(crate) pieces: Vec<(Ref, Piece)>,
    pub(crate) rows: Vec<Ref>,
}

impl crate::Document {
    /// Hand over the finished pages instead of serializing them.
    /// Needs `SerializeSettings::record`.
    pub fn finish_replay(mut self) -> Replay {
        let sc = &mut self.serializer_context;
        sc.record_fonts();
        #[cfg(feature = "raster-images")]
        sc.flush_gradient_sheets();
        let recorded = sc.recorded.take().unwrap_or_default();
        let (places, pieces) = recorded.pieces.into_iter().enumerate()
            .map(|(i, (id, piece))| ((id, i), piece)).unzip();
        Replay { pages: recorded.pages, pieces, places, rows: recorded.rows }
    }
}
