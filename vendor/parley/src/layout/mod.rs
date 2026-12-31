// Copyright 2021 the Parley Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Layout types.

mod alignment;
mod cluster;
mod line;
mod renumber;
mod run;

pub(crate) mod data;

pub mod cursor;
pub mod editor;

use self::alignment::align;

use super::style::Brush;
use crate::{FontData, InlineBox, OverflowWrap};
#[cfg(feature = "accesskit")]
use accesskit::{Node, NodeId, Role, TextDirection, TreeUpdate};
use alignment::unjustify;
#[cfg(feature = "accesskit")]
use alloc::vec::Vec;
use core::{cmp::Ordering, ops::Range};
use data::{ClusterData, LayoutData, LayoutItem, LayoutItemKind, LineData, LineItemData, RunData};
use fontique::Synthesis;
#[cfg(feature = "accesskit")]
use hashbrown::{HashMap, HashSet};
use swash::text::cluster::Boundary;

pub use alignment::AlignmentOptions;
pub use cluster::{Affinity, ClusterPath, ClusterSide};
pub use cursor::{Cursor, Selection};
pub use data::BreakReason;
pub(crate) use line::LineItem;
pub use line::greedy::BreakLines;
pub use line::{GlyphRun, LineMetrics, PositionedInlineBox, PositionedLayoutItem};
pub use run::RunMetrics;

/// Alignment of a layout.
#[derive(Copy, Clone, Default, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Alignment {
    /// This is [`Alignment::Left`] for LTR text and [`Alignment::Right`] for RTL text.
    #[default]
    Start,
    /// This is [`Alignment::Right`] for LTR text and [`Alignment::Left`] for RTL text.
    End,
    /// Align content to the left edge.
    ///
    /// For alignment that should be aware of text direction, use [`Alignment::Start`] or
    /// [`Alignment::End`] instead.
    Left,
    /// Align each line centered within the container.
    Center,
    /// Align content to the right edge.
    ///
    /// For alignment that should be aware of text direction, use [`Alignment::Start`] or
    /// [`Alignment::End`] instead.
    Right,
    /// Justify each line by spacing out content, except for the last line.
    Justify,
}

/// An immutable, unmodified line held by a repeated-cell cache.
/// Keep the large inline storage variant out of the hash table.
pub struct FrozenLine<B: Brush>(alloc::sync::Arc<LayoutData<B>>);

/// Text layout.
#[derive(Clone)]
pub struct Layout<B: Brush> {
    pub(crate) data: Storage<B>,
}

// A repeated plain run owns only its paint style. Font references, shaped
// clusters, and (for equal column widths) lines are immutable until edited.
// Mutating a clone must install its own brush before any style-dependent work.
#[derive(Clone)]
pub(crate) enum Storage<B: Brush> {
    Private(LayoutData<B>),
    Shared(alloc::sync::Arc<LayoutData<B>>, Option<alloc::boxed::Box<Style<B>>>),
}

impl<B: Brush> Default for Storage<B> {
    fn default() -> Self {
        Self::Private(Default::default())
    }
}

impl<B: Brush> core::ops::Deref for Storage<B> {
    type Target = LayoutData<B>;
    fn deref(&self) -> &Self::Target {
        match self {
            Self::Private(data) => data,
            Self::Shared(data, _) => data,
        }
    }
}

impl<B: Brush> core::ops::DerefMut for Storage<B> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        if let Self::Shared(data, paint) = self {
            // The construction cache is dropped before line breaking. Move
            // the glyph buffers out when this run has no other readers.
            let mut local = match alloc::sync::Arc::get_mut(data) {
                Some(owned) => core::mem::take(owned),
                None => (**data).clone(),
            };
            if let Some(style) = paint.take() {
                local.styles[0] = *style;
            }
            *self = Self::Private(local);
        }
        let Self::Private(local) = self else { unreachable!() };
        local
    }
}

impl<B: Brush> Layout<B> {
    /// Freeze only a cache entry. Normal shaping and line breaking require
    /// no atomic operations, even in a document with many unique strings.
    pub fn share_plain(&mut self) {
        if let Storage::Private(data) = &mut self.data {
            debug_assert_eq!(data.styles.len(), 1);
            self.data = Storage::Shared(alloc::sync::Arc::new(core::mem::take(data)), None);
        }
    }

    pub fn freeze_line(&mut self) -> Option<FrozenLine<B>> {
        self.share_plain();
        let Storage::Shared(data, None) = &self.data else { return None };
        Some(FrozenLine(data.clone()))
    }

    pub fn set_frozen_line(&mut self, line: &FrozenLine<B>) {
        self.data = Storage::Shared(line.0.clone(), None);
    }

    /// A key for the lifetime of a retained clone of this exact plain shape.
    pub fn shared_plain_key(&self) -> Option<usize> {
        let Storage::Shared(data, Some(_)) = &self.data else { return None };
        Some(alloc::sync::Arc::as_ptr(data) as usize)
    }

    pub fn replace_plain_line(&mut self, line: &Self) {
        let Storage::Shared(data, Some(_)) = &mut self.data else { unreachable!() };
        let Storage::Shared(line, _) = &line.data else { unreachable!() };
        data.clone_from(line);
    }
}

pub(crate) fn print_ascent(metrics: &skrifa::metrics::Metrics, mac_web_ascent: bool) -> f32 {
    metrics.ascent + if mac_web_ascent {
        ((metrics.ascent.round() - metrics.descent.round()) * 0.15).round()
    } else { 0. }
}

#[cfg(test)]
mod baseline_strut_regression {
    use crate::{FontContext, InlineBox, Layout, LayoutContext, TextStyle};

    fn image_line(strut: Option<(f32, f32)>, count: usize) -> Layout<()> {
        let mut fonts = FontContext::new();
        let mut context = LayoutContext::new();
        let style = TextStyle::default();
        let mut builder = context.tree_builder(&mut fonts, 1.0, true, &style);
        for id in 0..count {
            builder.push_inline_box(InlineBox { id: id as u64, index: 0, width: 40.0, height: 40.0 });
        }
        let mut layout = Layout::new();
        builder.build_into(&mut layout);
        if let Some((above, below)) = strut { layout.set_baseline_strut(above, below); }
        layout.break_all_lines(Some(40.0));
        layout
    }

    #[test]
    fn baseline_strut_preserves_below_image_space() {
        let layout = image_line(Some((11.0, 5.53125)), 1);
        assert!((layout.height() - 45.53125).abs() < 0.001);
        assert!((layout.lines().next().unwrap().metrics().baseline - 40.0).abs() < 0.001);
    }

    #[test]
    fn baseline_strut_accumulates_each_wrapped_line() {
        let layout = image_line(Some((11.0, 5.53125)), 2);
        assert_eq!(layout.len(), 2);
        assert!((layout.height() - 91.0625).abs() < 0.001);
    }

    #[test]
    fn absent_baseline_strut_preserves_original_box_height() {
        assert_eq!(image_line(None, 1).height(), 40.0);
    }
}

impl<B: Brush> Layout<B> {
    /// A single explicitly sized text style can select several physical faces.
    /// Rebind paint ownership on a private copy of a single-style run.
    pub fn set_plain_brush(&mut self, brush: B) {
        let [style] = self.styles() else { unreachable!() };
        debug_assert!(style.underline.is_none() && style.strikethrough.is_none());
        let paint = alloc::boxed::Box::new(Style { brush, ..style.clone() });
        match &mut self.data {
            Storage::Shared(_, slot) => *slot = Some(paint),
            Storage::Private(data) => data.styles[0] = *paint,
        }
    }

    /// A mixed direction line contributes a separate width for each
    /// directional item. Only use this measurement for an unwrapped line.
    pub fn directional_max_width(&self, width: f32) -> f32 {
        let d = &self.data;
        if d.runs.len() < 2 || !self.is_rtl() { return width; }
        let mut total = 0.;
        let mut advance = 0.;
        let mut level = d.runs[0].bidi_level;
        let mut whole = 0.;
        for r in &d.runs {
            if r.bidi_level != level {
                total += (advance * 64.0_f32).ceil() / 64.;
                advance = 0.;
                level = r.bidi_level;
            }
            for c in &d.clusters[r.cluster_range.clone()] {
                whole += c.advance;
                advance += c.advance;
            }
        }
        if whole == width { total + (advance * 64.).ceil() / 64. } else { width }
    }

    pub fn has_uniform_fallback(&self) -> bool {
        self.data.fonts.len() > 1 && self.data.styles.first().is_some_and(|first| {
            matches!(first.line_height, LayoutLineHeight::Absolute(_))
                && (self.data.styles.len() == 1 || (
                    self.data.styles.iter().all(|s| s.line_height == first.line_height)
                    && self.data.runs.iter().all(|r| r.font_size == self.data.runs[0].font_size)
                    && self.data.runs.iter().any(|r| r.synthesis.skew().is_some())
                ))
        })
    }

    /// CSS forced breaks close a line without requiring a trailing caret row.
    /// Preserve this policy on clones used for measurement and column layout.
    pub fn use_css_line_formation(&mut self) {
        self.data.css_line_formation = true;
    }

    /// Assign scaled, downward-positive shifts to inline styles before breaking lines.
    pub fn set_baseline_shifts(&mut self, mut shift: impl FnMut(&B) -> f32) {
        for style in &mut self.data.styles {
            style.baseline_shift = shift(&style.brush);
        }
        self.data.shifted_spans = true;
    }

    /// Set the minimum ascent and descent of the containing block.
    pub fn set_baseline_strut(&mut self, above: f32, below: f32) {
        self.data.baseline_strut = Some((above, below));
    }

    /// Baselines of atomic inline boxes, relative to their margin-box tops.
    pub fn set_inline_box_baselines(&mut self, baselines: alloc::vec::Vec<Option<f32>>) {
        self.data.inline_box_baselines = baselines;
    }

    /// Creates an empty layout.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the scale factor provided when creating the layout.
    pub fn scale(&self) -> f32 {
        self.data.scale
    }

    /// Returns the style collection for the layout.
    pub fn styles(&self) -> &[Style<B>] {
        match &self.data {
            Storage::Shared(_, Some(style)) => core::slice::from_ref(style),
            _ => &self.data.styles,
        }
    }

    /// Returns the width of the layout.
    pub fn width(&self) -> f32 {
        self.data.width
    }

    /// Returns the width of the layout, including the width of any trailing
    /// whitespace.
    pub fn full_width(&self) -> f32 {
        self.data.full_width
    }

    /// Calculates the lower and upper bounds on the width of the layout. These
    /// are recalculated every time this method is called.
    ///
    /// This method currently may not return the correct results for
    /// mixed-direction text.
    pub fn calculate_content_widths(&self) -> ContentWidths {
        self.data.calculate_content_widths()
    }

    /// Measure min-content segments in a single forward run using the
    /// caller's snapped cumulative positions. Other shapes keep the
    /// standard width calculation.
    pub fn content_widths_at_positions(&self, snap: impl Fn(f32) -> f32) -> ContentWidths {
        if self.data.items.len() == 1 && self.data.runs.len() == 1
            && self.data.runs[0].bidi_level % 2 == 0
        {
            self.data.measure_content_widths(|start, width| snap(start + width) - snap(start))
        } else {
            self.calculate_content_widths()
        }
    }

    /// Returns the height of the layout.
    pub fn height(&self) -> f32 {
        self.data.height
    }

    /// Returns the number of lines in the layout.
    pub fn len(&self) -> usize {
        self.data.lines.len()
    }

    /// Returns `true` if the layout is empty.
    pub fn is_empty(&self) -> bool {
        self.data.lines.is_empty()
    }

    /// Returns the line at the specified index.
    ///
    /// Returns `None` if the index is out of bounds, i.e. if it's
    /// not less than [`self.len()`](Self::len).
    pub fn get(&self, index: usize) -> Option<Line<'_, B>> {
        Some(Line {
            index: index as u32,
            layout: self,
            data: self.data.lines.get(index)?,
        })
    }

    /// Returns `true` if the dominant direction of the layout is right-to-left.
    pub fn is_rtl(&self) -> bool {
        self.data.base_level & 1 != 0
    }

    pub fn inline_boxes(&self) -> &[InlineBox] {
        &self.data.inline_boxes
    }

    /// Distinguish a trailing static position from an in-flow atomic box.
    pub fn set_terminal_placeholder(&mut self, enabled: bool) {
        self.data.terminal_placeholder = enabled;
    }

    pub fn inline_boxes_mut(&mut self) -> &mut [InlineBox] {
        &mut self.data.inline_boxes
    }

    /// Returns an iterator over the lines in the layout.
    pub fn lines(&self) -> impl Iterator<Item = Line<'_, B>> + '_ + Clone {
        self.data
            .lines
            .iter()
            .enumerate()
            .map(move |(index, data)| Line {
                index: index as u32,
                layout: self,
                data,
            })
    }

    /// In a right-to-left paragraph, a left-to-right span opens on the
    /// right of its first fragment and closes on the left of its last.
    pub fn rtl_fragment_edges(&self, range: Range<usize>) -> (f32, f32) {
        let mut edges = (0., 0.);
        for &(first, last, open, close) in &self.data.rtl_edges {
            if range.start == first { edges.0 = open; }
            if range.end == last { edges.1 = close; }
        }
        edges
    }

    /// Attach the inline padding of simple, unidirectional spans to
    /// their first and last ink clusters. No synthetic character enters
    /// the text buffer, and trailing collapsible spaces still hang.
    pub fn apply_inline_edges(&mut self, hang_end: bool, mut edges: impl FnMut(&B) -> (f32, f32, bool)) {
        let d = &mut *self.data;
        if d.runs.iter().any(|r| r.bidi_level % 2 != 0) { return; }
        let mut start = 0;
        while start < d.clusters.len() {
            let style = d.clusters[start].style_index;
            let mut end = start + 1;
            while end < d.clusters.len() && d.clusters[end].style_index == style { end += 1; }
            let (left, right, owns_space) = edges(&d.styles[style as usize].brush);
            if left > 0. || right > 0. {
                let mut last = end;
                while last > start && d.clusters[last-1].info.whitespace().is_space_or_nbsp() {
                    last -= 1;
                }
                if last > start {
                    // For line fit an intervening collapsible space can
                    // hang together with its close edge. A paragraph-final
                    // edge and intrinsic contributions belong to the ink.
                    let tail = if hang_end && owns_space && last < d.clusters.len()
                        && d.clusters[last].info.whitespace().is_space_or_nbsp()
                    { last } else { last-1 };
                    let (open, close) = if d.base_level & 1 == 1 {
                        let range = |i: usize| {
                            let run = &d.runs[d.runs.partition_point(|r| r.cluster_range.end <= i)];
                            d.clusters[i].text_range(run)
                        };
                        d.rtl_edges.push((range(start).start, range(tail).end, right, left));
                        (right, left)
                    } else { (left, right) };
                    for (i, spacing, shift) in [(start,open,open),(tail,close,0.)] {
                        if spacing <= 0. { continue; }
                        let run_idx = d.runs.partition_point(|r| r.cluster_range.end <= i);
                        let run = &mut d.runs[run_idx];
                        let c = &mut d.clusters[i];
                        if c.glyph_len == 0 { continue; }
                        if c.glyph_len == 0xff {
                            let id = c.glyph_offset;
                            c.glyph_offset = (d.glyphs.len() - run.glyph_start) as u32;
                            c.glyph_len = 1;
                            d.glyphs.push(Glyph {id, style_index: style, x: 0., y: 0., advance: c.advance});
                        }
                        let offset = run.glyph_start + c.glyph_offset as usize;
                        d.glyphs[offset].x += shift;
                        d.glyphs[offset + c.glyph_len as usize - 1].advance += spacing;
                        c.advance += spacing;
                        run.advance += spacing;
                    }
                }
            }
            start = end;
        }
    }

    /// Resolve contiguous generated text as separate CSS inline items.
    pub fn snap_generated_advances(&mut self, ends: &[usize], scale: f32) {
        let d = &mut *self.data;
        let [run] = d.runs.as_mut_slice() else {return;};
        if run.bidi_level != 0 || !d.inline_boxes.is_empty() || scale <= 0. {return;}
        // Preserve a paint boundary even if the preceding item's advance
        // needs no correction. A PDF reader may quantize its nominal widths.
        let separate = ends.len() > 1 && d.styles.len() == 1;
        if separate { d.styles.push(d.styles[0].clone()); }
        let mut style = 0;
        let mut ends = ends.iter().filter(|&&end| end > 0);
        let mut end = ends.next();
        let mut width = 0.;
        for c in &mut d.clusters[run.cluster_range.clone()] {
            if separate {
                c.style_index = style;
                if c.glyph_len != 0xff {
                    let base = run.glyph_start + c.glyph_offset as usize;
                    for g in &mut d.glyphs[base..base + c.glyph_len as usize] { g.style_index = style; }
                }
            }
            width += c.advance;
            if Some(&c.text_range(run).end) != end {continue;}
            let delta = (width * 64. / scale).ceil() * scale / 64. - width;
            if delta > 0. && c.glyph_len != 0 {
                if c.glyph_len != 0xff {
                    d.glyphs[run.glyph_start + c.glyph_offset as usize + c.glyph_len as usize - 1].advance += delta;
                }
                c.advance += delta;
                run.advance += delta;
            }
            style ^= 1;
            let old_end = end;
            end = ends.find(|&next| Some(next) != old_end);
            width = 0.;
        }
    }

    /// Charge an intervening empty inline to the preceding cluster.
    /// It owns no glyph and introduces no independent break opportunity.
    pub fn advance_before(&mut self, byte: usize, width: f32) {
        let d = &mut *self.data;
        if byte == 0 || width <= 0. || d.runs.iter().any(|r| r.bidi_level != 0) { return; }
        let i = d.runs.partition_point(|r| r.text_range.end < byte);
        let Some(run) = d.runs.get_mut(i) else { return };
        let clusters = &mut d.clusters[run.cluster_range.clone()];
        let j = clusters.partition_point(|c| c.text_range(run).end < byte);
        let Some(c) = clusters.get_mut(j) else { return };
        if c.text_range(run).end != byte || c.info.is_whitespace() || c.glyph_len == 0 { return; }
        if d.inline_boxes.iter().any(|b| b.index == byte) {
            if c.glyph_len == 0xff {
                let id = c.glyph_offset;
                c.glyph_offset = (d.glyphs.len() - run.glyph_start) as u32;
                c.glyph_len = 1;
                d.glyphs.push(Glyph { id, style_index: c.style_index, x: 0., y: 0., advance: c.advance });
            }
            c.flags |= data::ClusterData::EDGE_BEFORE_BOX;
        } else if c.glyph_len != 0xff {
            let end = run.glyph_start + c.glyph_offset as usize + c.glyph_len as usize;
            d.glyphs[end-1].advance += width;
        }
        c.advance += width;
        run.advance += width;
    }

    /// Commit a single line at its final width, or restore an untouched
    /// paragraph for the general breaker. No aligned lines may be replaced.
    pub fn try_break_single_line(&mut self, width: f32) -> bool {
        if !self.data.lines.is_empty() || !self.data.line_items.is_empty()
            || self.data.is_aligned_justified || !self.inline_boxes().is_empty()
        {
            return false;
        }
        let extents = (self.data.width, self.data.full_width, self.data.height);
        self.break_all_lines(Some(width));
        if self.len() == 1 {
            return true;
        }
        self.data.lines.clear();
        self.data.line_items.clear();
        (self.data.width, self.data.full_width, self.data.height) = extents;
        false
    }

    /// Return height and a requested baseline without replacing the final layout.
    /// Justification edits advances in place, so retain the isolated copy for it.
    pub fn measure_lines(&mut self, width: f32, last: bool) -> (f32, Option<f32>) {
        let measure = |layout: &mut Self| {
            layout.break_all_lines(Some(width));
            let line = if last { layout.lines().last() } else { layout.lines().next() };
            (layout.height(), line.map(|v| v.metrics().baseline))
        };
        if self.data.is_aligned_justified {
            return measure(&mut self.clone());
        }
        // Before the first committed layout there are no lines to protect.
        // Keep the breaker's vector capacity for the next measurement or
        // final pass, without retaining speculative positions or extents.
        if self.data.lines.is_empty() && self.data.line_items.is_empty() {
            let extents = (self.data.width, self.data.full_width, self.data.height);
            let measured = measure(self);
            self.data.lines.clear();
            self.data.line_items.clear();
            (self.data.width, self.data.full_width, self.data.height) = extents;
            return measured;
        }
        // The greedy breaker only writes these output fields. Preserve the
        // caller's existing lines while sharing immutable glyphs and clusters.
        let lines = core::mem::take(&mut self.data.lines);
        let items = core::mem::take(&mut self.data.line_items);
        let extents = (self.data.width, self.data.full_width, self.data.height);
        let measured = measure(self);
        self.data.lines = lines;
        self.data.line_items = items;
        (self.data.width, self.data.full_width, self.data.height) = extents;
        measured
    }

    /// Returns line breaker to compute lines for the layout.
    pub fn break_lines(&mut self) -> BreakLines<'_, B> {
        unjustify(&mut self.data);
        BreakLines::new(self)
    }

    /// Breaks all lines with the specified maximum advance.
    pub fn break_all_lines(&mut self, max_advance: Option<f32>) {
        self.break_lines()
            .break_remaining(max_advance.unwrap_or(f32::MAX));
    }

    /// Wrap an LTR paragraph alongside a rectangular exclusion. Determine
    /// the active line count from finished metrics (including leading),
    /// then restore full width for lines starting below the float.
    pub fn wrap_beside_float(&mut self, width: f32, inset: f32, bottom: f32, left: bool) {
        let narrow = width - inset;
        self.break_all_lines(Some(narrow));
        let count = self.data.lines.iter().take_while(|line| line.metrics.min_coord < bottom).count();
        if count < self.data.lines.len() {
            let mut breaker = self.break_lines();
            for _ in 0..count { breaker.break_next(narrow); }
            breaker.break_remaining(width);
        }
        if left {
            for line in self.data.lines.iter_mut().take(count) {
                line.metrics.offset += inset;
            }
        }
    }

    /// Apply the closing advance of empty inlines to the first hard line.
    pub fn align_terminal_insets(&mut self, width: f32) {
        if self.is_rtl() { return; }
        if let Some(line) = self.data.lines.iter_mut().find(|l|
            matches!(l.break_reason, BreakReason::None | BreakReason::Explicit)) {
            line.metrics.offset = (line.metrics.offset - width).max(0.);
        }
    }

    /// For a wrapped, aligned LTR line, a hanging space may have changed the
    /// preceding glyph advance. Recheck the terminal word with the same face.
    /// Only handle a change in the last advance. A glyph substitution or a
    /// changed prefix requires a full reshape and a new break decision.
    pub fn align_hanging_space(&mut self, text: &str, alignment: Alignment) {
        let weight = match alignment {
            Alignment::Center => 0.5,
            Alignment::End | Alignment::Right => 1.0,
            _ => return,
        };
        if self.is_rtl() || self.data.lines.len() < 2 || self.data.styles.len() != 1 {
            return;
        }
        let d = &mut *self.data;
        for line in &mut d.lines {
            if line.break_reason != BreakReason::Regular || line.metrics.trailing_whitespace <= 0.0 {
                continue;
            }
            let Some(item) = d.line_items[line.item_range.clone()].last() else { continue };
            if !item.is_text_run() || item.bidi_level != 0 { continue; }
            let run = &d.runs[item.index];
            let clusters = &d.clusters[item.cluster_range.clone()];
            let Some((space, tail)) = clusters.split_last() else { continue };
            if text.get(space.text_range(run)) != Some(" ") { continue; }
            let at = tail.iter().rposition(|c| c.info.whitespace().is_space_or_nbsp())
                .map_or(0, |i| i + 1);
            let word = &tail[at..];
            if word.is_empty() || word.iter().any(|c| c.glyph_len != 0xff) { continue; }
            let start = word[0].text_range(run).start;
            let end = space.text_range(run).start;
            let Some(pair) = text.get(start..end+1) else { continue };
            let font = &d.fonts[run.font_index];
            let Ok(face) = harfrust::FontRef::from_index(font.data.as_ref(),font.index) else { continue };
            let coords = d.coords[run.coords_range.clone()].iter().copied().map(harfrust::NormalizedCoord::from_bits);
            let instance = harfrust::ShaperInstance::from_coords(&face,coords);
            let data = harfrust::ShaperData::new(&face);
            let shaper = data.shaper(&face).instance(Some(&instance)).point_size(Some(run.font_size)).build();
            let shape = |s: &str| {
                let mut buf = harfrust::UnicodeBuffer::new();
                buf.push_str(s);
                buf.guess_segment_properties();
                shaper.shape(buf,&[])
            };
            let with = shape(pair);
            let last = word.len()-1;
            if with.len()!=word.len()+1 || !with.glyph_infos()[last+1].unsafe_to_break() { continue; }
            let without = shape(&pair[..end-start]);
            if without.len()!=word.len() { continue; }
            let scale = run.font_size / shaper.units_per_em() as f32;
            if !word.iter().enumerate().all(|(i,c)| {
                let left = &with.glyph_positions()[i];
                let right = &without.glyph_positions()[i];
                with.glyph_infos()[i].glyph_id == c.glyph_offset
                    && without.glyph_infos()[i].glyph_id == c.glyph_offset
                    && (left.x_advance as f32 * scale + run.letter_spacing - c.advance).abs() < 0.001
                    && left.x_offset == right.x_offset && left.y_offset == right.y_offset
                    && (i == last || left.x_advance == right.x_advance)
            }) { continue; }
            let delta = (without.glyph_positions()[last].x_advance - with.glyph_positions()[last].x_advance) as f32 * scale;
            let advance = line.metrics.advance - line.metrics.trailing_whitespace;
            if advance.max(advance+delta) <= d.alignment_width {
                line.metrics.hanging_delta = delta;
                line.metrics.offset -= weight * delta;
            }
        }
    }

    /// Apply alignment to the layout relative to the specified container width or full layout
    /// width.
    ///
    /// You must perform line breaking prior to aligning, through [`Layout::break_lines`] or
    /// [`Layout::break_all_lines`]. If `container_width` is not specified, the layout's
    /// [`Layout::width`] is used.
    pub fn align(
        &mut self,
        container_width: Option<f32>,
        alignment: Alignment,
        options: AlignmentOptions,
    ) {
        unjustify(&mut self.data);
        align(&mut self.data, container_width, alignment, options);
    }

    /// Returns the index and `Line` object for the line containing the
    /// given byte `index` in the source text.
    pub(crate) fn line_for_byte_index(&self, index: usize) -> Option<(usize, Line<'_, B>)> {
        let line_index = self
            .data
            .lines
            .binary_search_by(|line| {
                if index < line.text_range.start {
                    Ordering::Greater
                } else if index >= line.text_range.end {
                    Ordering::Less
                } else {
                    Ordering::Equal
                }
            })
            .ok()?;
        Some((line_index, self.get(line_index)?))
    }

    /// Returns the index and `Line` object for the line containing the
    /// given `offset`.
    ///
    /// The offset is specified in the direction orthogonal to line direction.
    /// For horizontal text, this is a vertical or y offset. If the offset is
    /// on a line boundary, it is considered to be contained by the later line.
    pub(crate) fn line_for_offset(&self, offset: f32) -> Option<(usize, Line<'_, B>)> {
        if offset < 0.0 {
            return Some((0, self.get(0)?));
        }
        let maybe_line_index = self.data.lines.binary_search_by(|line| {
            if offset < line.metrics.min_coord {
                Ordering::Greater
            } else if offset >= line.metrics.max_coord {
                Ordering::Less
            } else {
                Ordering::Equal
            }
        });
        let line_index = match maybe_line_index {
            Ok(index) => index,
            Err(index) => index.saturating_sub(1),
        };
        Some((line_index, self.get(line_index)?))
    }
}

impl<B: Brush> Default for Layout<B> {
    fn default() -> Self {
        Self {
            data: Default::default(),
        }
    }
}

/// Sequence of clusters with a single font and style.
#[derive(Copy, Clone)]
pub struct Run<'a, B: Brush> {
    layout: &'a Layout<B>,
    line_index: u32,
    index: u32,
    data: &'a RunData,
    line_data: Option<&'a LineItemData>,
}

/// Atomic unit of text.
#[derive(Copy, Clone)]
pub struct Cluster<'a, B: Brush> {
    path: ClusterPath,
    run: Run<'a, B>,
    data: &'a ClusterData,
}

/// Glyph with an offset and advance.
#[derive(Copy, Clone, Default, Debug, PartialEq)]
pub struct Glyph {
    pub id: u32,
    pub style_index: u16,
    pub x: f32,
    pub y: f32,
    pub advance: f32,
}

impl Glyph {
    /// Returns the index into the layout style collection.
    pub fn style_index(&self) -> usize {
        self.style_index as usize
    }
}

/// Line in a text layout.
#[derive(Copy, Clone)]
pub struct Line<'a, B: Brush> {
    layout: &'a Layout<B>,
    index: u32,
    data: &'a LineData,
}

#[derive(Copy, Clone, Debug, PartialEq)]
pub(crate) enum LayoutLineHeight {
    MetricsRelative(f32),
    Absolute(f32),
}

impl LayoutLineHeight {
    pub(crate) fn resolve(&self, run: &RunData) -> f32 {
        match self {
            Self::MetricsRelative(value) => {
                // The font's normal line box combines separately rounded
                // ascent, descent and line gap in CSS pixels.
                (run.metrics.ascent.round() + run.metrics.descent.round()
                    + run.metrics.leading.round()) * value
            }
            Self::Absolute(value) => *value,
        }
    }
}

#[allow(clippy::partial_pub_fields)]
/// Style properties.
#[derive(Clone, Debug, PartialEq)]
pub struct Style<B: Brush> {
    /// Brush for drawing glyphs.
    pub brush: B,
    /// Underline decoration.
    pub underline: Option<Decoration<B>>,
    /// Strikethrough decoration.
    pub strikethrough: Option<Decoration<B>>,
    /// Partially resolved line height, either in in layout units or dependent on metrics
    pub(crate) line_height: LayoutLineHeight,
    /// Distance below the containing line baseline in layout coordinates.
    pub baseline_shift: f32,
    /// Per-cluster overflow-wrap setting
    pub(crate) overflow_wrap: OverflowWrap,
}

/// Underline or strikethrough decoration.
#[derive(Clone, Debug, PartialEq)]
pub struct Decoration<B: Brush> {
    /// Brush used to draw the decoration.
    pub brush: B,
    /// Offset of the decoration from the baseline. If `None`, use the metrics
    /// of the containing run.
    pub offset: Option<f32>,
    /// Thickness of the decoration. If `None`, use the metrics of the
    /// containing run.
    pub size: Option<f32>,
}

#[cfg(feature = "accesskit")]
#[derive(Clone, Default)]
pub struct LayoutAccessibility {
    // The following two fields maintain a two-way mapping between runs
    // and AccessKit node IDs, where each run is identified by its line index
    // and run index within that line, or a run path for short. These maps
    // are maintained by `LayoutAccess::build_nodes`, which ensures that removed
    // runs are removed from the maps on the next accessibility pass.
    pub(crate) access_ids_by_run_path: HashMap<(usize, usize), NodeId>,
    pub(crate) run_paths_by_access_id: HashMap<NodeId, (usize, usize)>,
}

#[cfg(feature = "accesskit")]
impl LayoutAccessibility {
    #[allow(clippy::too_many_arguments)]
    pub fn build_nodes<B: Brush>(
        &mut self,
        text: &str,
        layout: &Layout<B>,
        update: &mut TreeUpdate,
        parent_node: &mut Node,
        mut next_node_id: impl FnMut() -> NodeId,
        x_offset: f64,
        y_offset: f64,
    ) {
        // Build a set of node IDs for the runs encountered in this pass.
        let mut ids = HashSet::<NodeId>::new();
        // Reuse scratch space for storing a sorted list of runs.
        let mut runs = Vec::new();

        for (line_index, line) in layout.lines().enumerate() {
            let metrics = line.metrics();
            // Defer adding each run node until we reach either the next run
            // or the end of the line. That way, we can set relations between
            // runs in a line and do anything special that might be required
            // for the last run in a line.
            let mut last_node: Option<(NodeId, Node)> = None;

            // Iterate over the runs from left to right, computing their offsets,
            // then sort them into text order.
            runs.clear();
            runs.reserve(line.len());
            {
                let mut run_offset = metrics.offset;
                for run in line.runs() {
                    let advance = run.advance();
                    runs.push((run, run_offset));
                    run_offset += advance;
                }
            }
            runs.sort_by_key(|(r, _)| r.text_range().start);

            for (run, run_offset) in runs.drain(..) {
                let run_path = (line_index, run.index());
                // If we encountered this same run path in the previous
                // accessibility pass, reuse the same AccessKit ID. Otherwise,
                // allocate a new one. This enables stable node IDs when merely
                // updating the content of existing runs.
                let id = self
                    .access_ids_by_run_path
                    .get(&run_path)
                    .copied()
                    .unwrap_or_else(|| {
                        let id = next_node_id();
                        self.access_ids_by_run_path.insert(run_path, id);
                        self.run_paths_by_access_id.insert(id, run_path);
                        id
                    });
                ids.insert(id);
                let mut node = Node::new(Role::TextRun);

                if let Some((last_id, mut last_node)) = last_node.take() {
                    last_node.set_next_on_line(id);
                    node.set_previous_on_line(last_id);
                    update.nodes.push((last_id, last_node));
                    parent_node.push_child(last_id);
                }

                node.set_bounds(accesskit::Rect {
                    x0: x_offset + run_offset as f64,
                    y0: y_offset + metrics.min_coord as f64,
                    x1: x_offset + (run_offset + run.advance()) as f64,
                    y1: y_offset + metrics.max_coord as f64,
                });
                node.set_text_direction(if run.is_rtl() {
                    TextDirection::RightToLeft
                } else {
                    TextDirection::LeftToRight
                });

                let run_text = &text[run.text_range()];
                node.set_value(run_text);

                let mut character_lengths = Vec::new();
                let mut cluster_offset = 0.0;
                let mut character_positions = Vec::new();
                let mut character_widths = Vec::new();
                let mut word_lengths = Vec::new();
                let mut last_word_start = 0;

                for cluster in run.clusters() {
                    let cluster_text = &text[cluster.text_range()];
                    if cluster.is_word_boundary()
                        && !cluster.is_space_or_nbsp()
                        && !character_lengths.is_empty()
                    {
                        word_lengths.push((character_lengths.len() - last_word_start) as _);
                        last_word_start = character_lengths.len();
                    }
                    character_lengths.push(cluster_text.len() as _);
                    character_positions.push(cluster_offset);
                    character_widths.push(cluster.advance());
                    cluster_offset += cluster.advance();
                }

                word_lengths.push((character_lengths.len() - last_word_start) as _);
                node.set_character_lengths(character_lengths);
                node.set_character_positions(character_positions);
                node.set_character_widths(character_widths);
                node.set_word_lengths(word_lengths);

                last_node = Some((id, node));
            }

            if let Some((id, node)) = last_node {
                update.nodes.push((id, node));
                parent_node.push_child(id);
            }
        }

        // Remove mappings for runs that no longer exist.
        let mut ids_to_remove = Vec::<NodeId>::new();
        let mut run_paths_to_remove = Vec::<(usize, usize)>::new();
        for (access_id, run_path) in self.run_paths_by_access_id.iter() {
            if !ids.contains(access_id) {
                ids_to_remove.push(*access_id);
                run_paths_to_remove.push(*run_path);
            }
        }
        for id in ids_to_remove {
            self.run_paths_by_access_id.remove(&id);
        }
        for run_path in run_paths_to_remove {
            self.access_ids_by_run_path.remove(&run_path);
        }
    }
}

/// Lower and upper bounds on layout width based on its contents.
#[derive(Copy, Clone, Debug)]
pub struct ContentWidths {
    /// The minimum content width. This is the width of the layout if _all_ soft line-breaking
    /// opportunities are taken.
    pub min: f32,
    /// The maximum content width. This is the width of the layout if _no_ soft line-breaking
    /// opportunities are taken.
    pub max: f32,
}
