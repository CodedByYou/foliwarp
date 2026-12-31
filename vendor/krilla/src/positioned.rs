//! Page-independent text for replaying a shaped table cell.
//!
//! A position is measured once, before choosing PDF codes. Neither a CID nor
//! an absolute page coordinate is valid across all replays of a cell.

use super::{Font, FontContainer, Glyph, horizontal_steps, print_size};
use crate::text::GlyphId;

/// A shaped glyph and its source cluster within a short cell.
struct CellGlyph {
    advance: f32,
    dx: f32,
    dy: f32,
    id: u16,
    start: u8,
    end: u8,
}

impl Glyph for CellGlyph {
    fn glyph_id(&self) -> GlyphId {
        GlyphId::new(self.id.into())
    }
    fn text_range(&self) -> std::ops::Range<usize> {
        self.start as usize..self.end as usize
    }
    fn x_advance(&self, size: f32) -> f32 {
        self.advance * size
    }
    fn x_offset(&self, size: f32) -> f32 {
        self.dx * size
    }
    fn y_offset(&self, size: f32) -> f32 {
        self.dy * size
    }
    fn y_advance(&self, _: f32) -> f32 {
        0.
    }
    fn location(&self) -> Option<crate::surface::Location> {
        None
    }
}

/// A short, already-shaped cell. Positions are immutable, even when a
/// fixed-width digit is replaced. PDF resources are bound at paint time.
pub struct PositionedText {
    glyphs: Box<[CellGlyph]>,
    digits: u64,
    pub(crate) font: Font,
    pub(crate) size: f32,
    pub(crate) layout: Option<Layout>,
}

pub(crate) struct Layout {
    pub(super) uniform: bool,
    pub(super) ascii: bool,
    pub(super) fractional: bool,
    pub(super) explicit: Option<Explicit>,
}

pub(super) struct Explicit {
    pub(super) fixed: i64,
    pub(super) right: f32,
    pub(super) distance: f32,
    pub(super) moves: Box<[f32]>,
}

impl PositionedText {
    /// Compile normalized, horizontal glyphs with short UTF-8 clusters.
    /// Callers retain ordinary shaping for all other runs.
    pub fn new(font: Font, size: f32, source: &[impl Glyph], text: &str) -> Option<Self> {
        if !(1..=64).contains(&source.len()) || text.len() > 64 || !size.is_finite() || size <= 0. {
            return None;
        }
        let mut digits = 0;
        let mut cells = Vec::with_capacity(source.len());
        for (i, g) in source.iter().enumerate() {
            let r = g.text_range();
            let cluster = text.get(r.clone())?;
            if g.location().is_some() || g.y_advance(1.) != 0. || cluster.is_empty() {
                return None;
            }
            if cluster.len() == 1 && cluster.as_bytes()[0].is_ascii_digit() {
                digits |= 1 << i;
            }
            cells.push(CellGlyph {
                id: g.glyph_id().to_u32().try_into().ok()?,
                advance: g.x_advance(1.),
                dx: g.x_offset(1.),
                dy: g.y_offset(1.),
                start: r.start as u8,
                end: r.end as u8,
            });
        }
        let layout = Layout::new(&cells, size, &font, text);
        Some(Self {
            glyphs: cells.into_boxed_slice(),
            font,
            digits,
            size,
            layout,
        })
    }

    /// Rebind the digit slots from observed shaper output. After a miss
    /// the caller must use the ordinary run or rebind all slots again.
    #[inline]
    pub fn bind_digits(&mut self, text: &str, seen: &[Option<(u32, f32)>; 10]) -> bool {
        let mut bits = self.digits;
        while bits != 0 {
            let cell = &mut self.glyphs[bits.trailing_zeros() as usize];
            bits &= bits - 1;
            let Some(&ch) = text.as_bytes().get(cell.start as usize) else {
                return false;
            };
            let Some(&Some((id, advance))) = seen.get(ch.wrapping_sub(b'0') as usize) else {
                return false;
            };
            if cell.advance != advance || id > u16::MAX as u32 {
                return false;
            }
            cell.id = id as u16;
        }
        true
    }

    /// Keep the figures at these byte positions of the source text.
    pub fn hold_digits(&mut self, positions: u64) {
        for (i, cell) in self.glyphs.iter().enumerate() {
            if positions >> cell.start & 1 != 0 {
                self.digits &= !(1 << i);
            }
        }
    }

    pub(crate) fn glyphs(&self) -> &[impl Glyph] {
        &self.glyphs
    }
}

impl Layout {
    fn new(glyphs: &[CellGlyph], size: f32, font: &Font, text: &str) -> Option<Self> {
        let px = size / 0.75;
        if px * 0.75 != size || glyphs.len() < 2 || 1000. % font.units_per_em() != 0. {
            return None;
        }
        let ascii = glyphs.len() == text.len()
            && glyphs
                .iter()
                .enumerate()
                .all(|(i, g)| g.start as usize == i && g.end as usize == i + 1 && g.dy == 0.);
        let fractional = glyphs
            .iter()
            .any(|g| (g.x_advance(px) * 65536.).fract() != 0.);
        let size = print_size(px);
        let uniform = glyphs[1..]
            .iter()
            .all(|g| g.advance == glyphs[0].advance && g.x_offset(size) == 0.);
        let explicit = (!uniform && fractional).then(|| {
            let mut moves = vec![0.; glyphs.len()].into_boxed_slice();
            let (fixed, _, right) =
                horizontal_steps(glyphs, &mut moves, size, super::PDF_UNITS_PER_EM, None, ascii.then_some(font));
            let distance = moves.iter().map(|v| v.abs()).sum();
            Explicit {
                fixed,
                right,
                distance,
                moves,
            }
        });
        Some(Self {
            uniform,
            ascii,
            fractional,
            explicit,
        })
    }
}

/// Subset-local glyph IDs and exact relative positions for a single paint.
/// A tracked run is legal only after checking the live widths, origin and
/// line state. The explicit form keeps separate GPOS and print advances.
pub(super) struct Run<'a> {
    pub(super) ids: &'a [u16],
    pub(super) fixed: i64,
    pub(super) last: f32,
    pub(super) distance: f32,
    pub(super) placement: Placement<'a>,
}

pub(super) enum Placement<'a> {
    Tracked(super::TextAdvance),
    Explicit(&'a [f32]),
}

// Bind against the current subset even for a repeated cell. Substitution
// can change the PDF width without changing the shaped advance.
#[inline]
fn bind(
    fonts: &FontContainer,
    glyphs: &[impl Glyph],
    text: &str,
    ids: &mut [u16],
    size: f32,
    layout: Option<&Layout>,
) -> Option<bool> {
    let cid = fonts.cid_font();
    let widths = cid.widths();
    if let Some(plan) = layout.filter(|p| p.ascii && text.len() == ids.len()) {
        if let Some(table) = cid.ascii_entries() {
            let covered = glyphs.iter().zip(text.bytes()).zip(ids.iter_mut()).all(
                |((g, b), dst)| {
                    let Some(entry) = table.get(b as usize) else {
                        return false;
                    };
                    let pair = entry.get();
                    if pair == 0 || pair >> 16 != g.glyph_id().to_u32() {
                        return false;
                    }
                    *dst = pair as u16;
                    true
                },
            );
            if covered {
                // A live subset proof saves a dependent width read for each
                // CID. Mixed subsets still allow equal-width runs of digits.
                return Some(plan.uniform && (cid.uniform_widths() || {
                    let first = widths[ids[0] as usize];
                    ids[1..].iter().all(|&id| widths[id as usize] == first)
                }));
            }
        }
    }
    if !super::known_cids(fonts, glyphs, text, ids) {
        return None;
    }
    let first = glyphs[0].x_advance(1.);
    let width = widths[ids[0] as usize];
    Some(glyphs[1..].iter().zip(&ids[1..]).all(|(g, &id)| {
        g.x_advance(1.) == first && g.x_offset(size) == 0. && widths[id as usize] == width
    }))
}

#[inline]
#[allow(clippy::too_many_arguments)]
pub(super) fn place<'a>(
    fonts: &FontContainer,
    glyphs: &[impl Glyph],
    text: &str,
    layout: Option<&'a Layout>,
    ids: &'a mut [u16],
    scratch: &'a mut [f32],
    size: f32,
    x: f32,
    em: f32,
    proofs: &mut super::AdvanceProofs,
    row_face: Option<&Font>,
    current: Option<f32>,
) -> Option<Run<'a>> {
    let cid = fonts.cid_font();
    let uniform = bind(fonts, glyphs, text, ids, size, layout)?;
    let n = ids.len();
    if uniform {
        if let Some((advance, fixed, last)) =
            super::uniform_run(glyphs, ids, cid.widths(), em, size, x, proofs)
        {
            // A pair may continue a verified setting but never starts one.
            if (row_face.is_some() || (n >= 3 && advance.spacing.abs() <= 1. / 65536.))
                && (n >= 4 || current == Some(advance.spacing))
            {
                return Some(Run {
                    ids,
                    fixed,
                    last,
                    distance: last,
                    placement: Placement::Tracked(advance),
                });
            }
        }
    }
    // The row writer rounds nominal advances and kerning separately.
    // Ordinary pages round their sum. A sequence compiled before the
    // page chose its writer can only replay under the same rounding rule.
    let step_face = row_face.filter(|_| !uniform && text.is_ascii() && text.len() == n);
    let (fixed, last, distance, moves) = if let Some(explicit) =
        layout.filter(|p| p.ascii == step_face.is_some()).and_then(|p| p.explicit.as_ref())
    {
        (
            explicit.fixed,
            explicit.right,
            explicit.distance,
            &*explicit.moves,
        )
    } else {
        let (fixed, _, last) = horizontal_steps(
            glyphs, scratch, size, cid.units_per_em(), None,
            step_face,
        );
        (
            fixed,
            last,
            scratch.iter().map(|v| v.abs()).sum::<f32>(),
            &*scratch,
        )
    };
    if !distance.is_finite() {
        return None;
    }
    Some(Run {
        ids,
        fixed,
        last,
        distance,
        placement: Placement::Explicit(moves),
    })
}
