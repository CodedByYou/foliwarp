//! Exchange digits in a finished layout when nothing else can move.
use super::{Layout, data::ClusterData};
use crate::style::Brush;

/// `glyph_len` of a cluster whose only glyph is stored in place.
const INLINE_GLYPH: u8 = 0xFF;

impl<B: Brush> Layout<B> {
    /// Whether `next`, a freshly shaped and still unbroken layout, has the
    /// geometry of this finished one. Only glyph identifiers and the digits
    /// they stand for may differ. Line breaking and alignment read nothing
    /// else, so they would repeat their earlier result.
    pub fn differs_only_in_digits(&self, next: &Self) -> bool {
        let (a, b) = (&*self.data, &*next.data);
        a.scale == b.scale
            && a.quantize == b.quantize
            && a.has_bidi == b.has_bidi
            && a.base_level == b.base_level
            && a.text_len == b.text_len
            && a.inline_boxes.is_empty()
            && b.inline_boxes.is_empty()
            && a.fonts == b.fonts
            && a.coords == b.coords
            && a.styles == b.styles
            && a.runs == b.runs
            && a.items == b.items
            && a.clusters.len() == b.clusters.len()
            && a.glyphs.len() == b.glyphs.len()
            && a.clusters.iter().zip(&b.clusters).all(|(a, b)| same_cluster(a, b))
            && a.glyphs.iter().zip(&b.glyphs).all(|(a, b)| {
                a.style_index == b.style_index && a.x == b.x && a.y == b.y && a.advance == b.advance
            })
    }

    /// Take the glyphs of a layout accepted by [`Self::differs_only_in_digits`]
    /// and keep the lines and alignment.
    pub fn adopt_digits(&mut self, mut next: Self) {
        let next = &mut *next.data;
        let data = &mut *self.data;
        data.clusters = core::mem::take(&mut next.clusters);
        data.glyphs = core::mem::take(&mut next.glyphs);
    }
}

fn same_cluster(a: &ClusterData, b: &ClusterData) -> bool {
    a.flags == b.flags
        && a.style_index == b.style_index
        && a.glyph_len == b.glyph_len
        && a.text_len == b.text_len
        && a.text_offset == b.text_offset
        && a.advance == b.advance
        && (a.glyph_len == INLINE_GLYPH || a.glyph_offset == b.glyph_offset)
        && a.info.boundary() == b.info.boundary()
        && (a.info.source_char() == b.info.source_char()
            || a.info.source_char().is_ascii_digit() && b.info.source_char().is_ascii_digit())
}
