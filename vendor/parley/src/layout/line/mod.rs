// Copyright 2021 the Parley Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

use crate::InlineBox;

use super::{BreakReason, Brush, Glyph, LayoutItemKind, Line, Range, Run, Style};

pub(crate) mod greedy;

impl<'a, B: Brush> Line<'a, B> {
    /// Returns the metrics for the line.
    pub fn metrics(&self) -> &LineMetrics {
        &self.data.metrics
    }

    pub fn break_reason(&self) -> BreakReason {
        self.data.break_reason
    }

    /// Returns the range of text for the line.
    pub fn text_range(&self) -> Range<usize> {
        self.data.text_range.clone()
    }

    /// Returns the number of items in the line.
    pub fn len(&self) -> usize {
        self.data.item_range.len()
    }

    /// Returns `true` if the line is empty.
    pub fn is_empty(&self) -> bool {
        self.data.item_range.is_empty()
    }

    /// Returns the line item at the specified index.
    pub(crate) fn item(&self, index: usize) -> Option<LineItem<'a, B>> {
        let original_index = index;
        let index = self.data.item_range.start + index;
        if index >= self.data.item_range.end {
            return None;
        }
        let item = self.layout.data.line_items.get(index)?;

        Some(match item.kind {
            LayoutItemKind::TextRun => LineItem::Run(Run {
                layout: self.layout,
                line_index: self.index,
                index: original_index as u32,
                data: self.layout.data.runs.get(item.index)?,
                line_data: Some(item),
            }),
            LayoutItemKind::InlineBox => {
                LineItem::InlineBox(self.layout.data.inline_boxes.get(item.index)?)
            }
        })
    }

    /// Returns an iterator over the runs for the line.
    pub fn runs(&self) -> impl Iterator<Item = Run<'a, B>> + 'a + Clone {
        self.items_nonpositioned().filter_map(|item| item.run())
    }

    /// Returns an iterator over the non-glyph runs and inline boxes for the line.
    pub(crate) fn items_nonpositioned(&self) -> impl Iterator<Item = LineItem<'a, B>> + Clone {
        let copy = self.clone();
        let line_items = &copy.layout.data.line_items[self.data.item_range.clone()];
        line_items
            .iter()
            .enumerate()
            .map(move |(item_index, line_data)| match line_data.kind {
                LayoutItemKind::TextRun => LineItem::Run(Run {
                    layout: copy.layout,
                    line_index: copy.index,
                    index: item_index as u32,
                    data: &copy.layout.data.runs[line_data.index],
                    line_data: Some(line_data),
                }),
                LayoutItemKind::InlineBox => {
                    LineItem::InlineBox(&copy.layout.data.inline_boxes[line_data.index])
                }
            })
    }

    /// Returns an iterator over the glyph runs for the line.
    pub fn items(&self) -> impl Iterator<Item = PositionedLayoutItem<'a, B>> + 'a + Clone {
        GlyphRunIter {
            line: self.clone(),
            item_index: 0,
            glyph_start: 0,
            offset: 0.,
        }
    }
}

/// Metrics information for a line.
#[derive(Copy, Clone, Default, Debug, PartialEq)]
pub struct LineMetrics {
    /// Typographic ascent.
    pub ascent: f32,
    /// Typographic descent.
    pub descent: f32,
    /// Typographic leading.
    pub leading: f32,
    /// The absolute line height (in layout units).
    pub line_height: f32,
    /// Offset to the baseline.
    pub baseline: f32,
    /// Offset for alignment.
    pub offset: f32,
    /// Full advance of the line, including trailing whitespace.
    pub advance: f32,
    /// Advance restored when shaping the last word without its wrapping space.
    pub hanging_delta: f32,
    /// Advance of trailing whitespace.
    pub trailing_whitespace: f32,
    /// Minimum coordinate in the direction orthogonal to line
    /// direction.
    ///
    /// For horizontal text, this would be the top of the line.
    pub min_coord: f32,
    /// Maximum coordinate in the direction orthogonal to line
    /// direction.
    ///
    /// For horizontal text, this would be the bottom of the line.
    pub max_coord: f32,
}

impl LineMetrics {
    /// Returns the size of the line
    pub fn size(&self) -> f32 {
        self.line_height
    }
}

/// A line item and its corresponding data (a run or inline box). Unlike a
/// [`PositionedLayoutItem`], runs are not guaranteed to be split by style.
pub(crate) enum LineItem<'a, B: Brush> {
    Run(Run<'a, B>),
    InlineBox(&'a InlineBox),
}

impl<'a, B: Brush> LineItem<'a, B> {
    pub(crate) fn run(self) -> Option<Run<'a, B>> {
        match self {
            LineItem::Run(run) => Some(run),
            _ => None,
        }
    }
}

/// The computed result of an item (glyph run or inline box) within a layout
#[derive(Clone)]
pub enum PositionedLayoutItem<'a, B: Brush> {
    GlyphRun(GlyphRun<'a, B>),
    InlineBox(PositionedInlineBox),
}

/// The computed position of an inline box within a layout
#[derive(Debug, Clone)]
pub struct PositionedInlineBox {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub id: u64,
    /// Resolved internal baseline; None retains the bottom-edge fallback.
    pub baseline: Option<f32>,
}

/// Sequence of fully positioned glyphs with the same style.
#[derive(Clone)]
pub struct GlyphRun<'a, B: Brush> {
    run: Run<'a, B>,
    style: &'a Style<B>,
    glyph_start: usize,
    glyph_count: usize,
    offset: f32,
    baseline: f32,
    advance: f32,
}

impl<'a, B: Brush> GlyphRun<'a, B> {
    /// Returns the underlying run.
    pub fn run(&self) -> &Run<'a, B> {
        &self.run
    }

    /// Returns the associated style.
    pub fn style(&self) -> &Style<B> {
        self.style
    }

    /// Returns the offset to the baseline.
    pub fn baseline(&self) -> f32 {
        self.baseline
    }

    /// Returns the offset to the first glyph along the baseline.
    pub fn offset(&self) -> f32 {
        self.offset
    }

    /// Returns the total advance of the run.
    pub fn advance(&self) -> f32 {
        self.advance
    }

    /// Window within the run's visual glyphs, including style splits.
    pub fn glyph_range(&self) -> core::ops::Range<usize> {
        self.glyph_start..self.glyph_start + self.glyph_count
    }

    /// Returns an iterator over the glyphs in the run.
    pub fn glyphs(&'a self) -> impl Iterator<Item = Glyph> + 'a + Clone {
        self.run
            .visual_clusters()
            .flat_map(|cluster| cluster.glyphs())
            .skip(self.glyph_start)
            .take(self.glyph_count)
    }

    /// Returns an iterator over the fully positioned glyphs in the run.
    pub fn positioned_glyphs(&'a self) -> impl Iterator<Item = Glyph> + 'a + Clone {
        let mut offset = self.offset;
        let baseline = self.baseline;
        self.glyphs().map(move |mut g| {
            g.x += offset;
            g.y += baseline;
            offset += g.advance;
            g
        })
    }
}

/// Style, advance and number of the glyphs from `start` on, in visual order,
/// that share a style, and whether they are the last of the run.
fn style_window<B: Brush>(run: &Run<'_, B>, start: usize) -> Option<(usize, f32, usize, bool)> {
    let data = &run.layout.data;
    let mut skip = start;
    let mut window: Option<(u16, f32, usize)> = None;
    let mut add = |style: u16, advance: f32| {
        if skip > 0 {
            skip -= 1;
            return true;
        }
        match &mut window {
            None => window = Some((style, advance, 1)),
            Some((first, total, count)) if *first == style => {
                *total += advance;
                *count += 1;
            }
            _ => return false,
        }
        true
    };
    let mut visit = |c: &crate::layout::data::ClusterData| {
        if c.glyph_len == 0xFF {
            return add(c.style_index, c.advance);
        }
        let at = run.data.glyph_start + c.glyph_offset as usize;
        data.glyphs[at..at + c.glyph_len as usize].iter().all(|g| add(g.style_index, g.advance))
    };
    let clusters = &data.clusters[run.cluster_range()];
    let exhausted = if run.is_rtl() {
        clusters.iter().rev().all(&mut visit)
    } else {
        clusters.iter().all(&mut visit)
    };
    window.map(|(style, advance, count)| (usize::from(style), advance, count, exhausted))
}

#[derive(Clone)]
struct GlyphRunIter<'a, B: Brush> {
    line: Line<'a, B>,
    item_index: usize,
    glyph_start: usize,
    offset: f32,
}

impl<'a, B: Brush> Iterator for GlyphRunIter<'a, B> {
    type Item = PositionedLayoutItem<'a, B>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let item = self.line.item(self.item_index)?;
            match item {
                LineItem::InlineBox(inline_box) => {
                    // Empty inline spacing contributes to cluster advance,
                    // not glyph advance. Charge it only on the same line.
                    if self.item_index > 0 {
                        if let Some(LineItem::Run(prev)) = self.line.item(self.item_index - 1) {
                            if let Some(c) = prev.len().checked_sub(1).and_then(|i| prev.get(i)) {
                                if c.data.flags & crate::layout::data::ClusterData::EDGE_BEFORE_BOX != 0 {
                                    self.offset += c.advance() - c.glyphs().map(|g| g.advance).sum::<f32>();
                                }
                            }
                        }
                    }
                    let x = self.offset + self.line.data.metrics.offset;
                    let box_index = self.line.layout.data.line_items[
                        self.line.data.item_range.start + self.item_index
                    ].index;
                    let baseline = self.line.layout.data.inline_box_baselines
                        .get(box_index).copied().flatten();

                    self.item_index += 1;
                    self.glyph_start = 0;
                    self.offset += inline_box.width;
                    return Some(PositionedLayoutItem::InlineBox(PositionedInlineBox {
                        x,
                        y: self.line.data.metrics.baseline - baseline.unwrap_or(inline_box.height),
                        width: inline_box.width,
                        height: inline_box.height,
                        id: inline_box.id,
                        baseline,
                    }));
                }
                LineItem::Run(run) => {
                    if let Some((style_index, advance, glyph_count, exhausted)) = style_window(&run, self.glyph_start) {
                        let style = run.layout.styles().get(style_index)?;
                        let glyph_start = self.glyph_start;
                        // Avoid rescanning a completed run to discover it
                        // has no further style ranges on the next call.
                        if exhausted {
                            self.item_index += 1;
                            self.glyph_start = 0;
                        } else {
                            self.glyph_start += glyph_count;
                        }
                        let offset = self.offset;
                        self.offset += advance;
                        return Some(PositionedLayoutItem::GlyphRun(GlyphRun {
                            run,
                            style,
                            glyph_start,
                            glyph_count,
                            offset: offset + self.line.data.metrics.offset,
                            baseline: self.line.data.metrics.baseline,
                            advance,
                        }));
                    }
                    self.item_index += 1;
                    self.glyph_start = 0;
                }
            }
        }
    }
}
