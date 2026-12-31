// Copyright 2021 the Parley Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

use crate::inline_box::InlineBox;
use crate::layout::{ContentWidths, Glyph, LineMetrics, RunMetrics, Style};
use crate::style::Brush;
use crate::util::nearly_zero;
use crate::{FontData, OverflowWrap};
use core::ops::Range;

use swash::text::cluster::{Boundary, Whitespace};

use alloc::vec::Vec;

#[cfg(feature = "libm")]
#[allow(unused_imports)]
use core_maths::CoreFloat;

#[derive(Copy, Clone, Debug, PartialEq)]
pub(crate) struct ClusterData {
    pub(crate) info: ClusterInfo,
    /// Cluster flags (see impl methods for details).
    pub(crate) flags: u16,
    /// Style index for this cluster.
    pub(crate) style_index: u16,
    /// Number of glyphs in this cluster (0xFF = single glyph stored inline)
    pub(crate) glyph_len: u8,
    /// Number of text bytes in this cluster
    pub(crate) text_len: u8,
    /// If `glyph_len == 0xFF`, then `glyph_offset` is a glyph identifier,
    /// otherwise, it's an offset into the glyph array with the base
    /// taken from the owning run.
    pub(crate) glyph_offset: u32,
    /// Offset into the text for this cluster
    pub(crate) text_offset: u16,
    /// Advance width for this cluster
    pub(crate) advance: f32,
}

impl ClusterData {
    pub(crate) const LIGATURE_START: u16 = 1;
    pub(crate) const LIGATURE_COMPONENT: u16 = 2;
    pub(crate) const DIVERGENT_STYLES: u16 = 4;
    // The ink advance is stored on the glyph, and the cluster advance
    // also includes an empty decoration before the next atomic item.
    pub(crate) const EDGE_BEFORE_BOX: u16 = 8;

    pub(crate) fn is_ligature_start(self) -> bool {
        self.flags & Self::LIGATURE_START != 0
    }

    pub(crate) fn is_ligature_component(self) -> bool {
        self.flags & Self::LIGATURE_COMPONENT != 0
    }

    pub(crate) fn has_divergent_styles(self) -> bool {
        self.flags & Self::DIVERGENT_STYLES != 0
    }

    pub(crate) fn text_range(self, run: &RunData) -> Range<usize> {
        let start = run.text_range.start + self.text_offset as usize;
        start..start + self.text_len as usize
    }
}

#[derive(Copy, Clone, Debug, PartialEq)]
pub(crate) struct ClusterInfo {
    boundary: Boundary,
    source_char: char,
}

impl ClusterInfo {
    pub(crate) fn new(boundary: Boundary, source_char: char) -> Self {
        Self {
            boundary,
            source_char,
        }
    }

    // Returns the boundary type of the cluster.
    pub(crate) fn boundary(&self) -> Boundary {
        self.boundary
    }

    // Returns the whitespace type of the cluster.
    pub(crate) fn whitespace(&self) -> Whitespace {
        to_whitespace(self.source_char)
    }

    /// Returns if the cluster is a line boundary.
    pub(crate) fn is_boundary(&self) -> bool {
        self.boundary != Boundary::None
    }

    /// Returns if the cluster is an emoji.
    pub(crate) fn is_emoji(&self) -> bool {
        // TODO: Defer to ICU4X properties (see: https://docs.rs/icu/latest/icu/properties/props/struct.Emoji.html).
        matches!(self.source_char as u32, 0x1F600..=0x1F64F | 0x1F300..=0x1F5FF | 0x1F680..=0x1F6FF | 0x2600..=0x26FF | 0x2700..=0x27BF)
    }

    /// Returns if the cluster is any whitespace.
    pub(crate) fn is_whitespace(&self) -> bool {
        self.source_char.is_whitespace()
    }

    pub(crate) fn source_char(&self) -> char {
        self.source_char
    }
}

fn to_whitespace(c: char) -> Whitespace {
    match c {
        ' ' => Whitespace::Space,
        '\t' => Whitespace::Tab,
        '\n' => Whitespace::Newline,
        '\r' => Whitespace::Newline,
        '\u{00A0}' => Whitespace::NoBreakSpace,
        _ => Whitespace::None,
    }
}

/// `HarfRust`-based run data
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RunData {
    /// Index of the font for the run.
    pub(crate) font_index: usize,
    /// Font size.
    pub(crate) font_size: f32,
    /// Synthesis for rendering (contains variation settings)
    pub(crate) synthesis: fontique::Synthesis,
    /// Range of normalized coordinates in the layout data.
    pub(crate) coords_range: Range<usize>,
    /// Range of the source text.
    pub(crate) text_range: Range<usize>,
    /// Bidi level for the run.
    pub(crate) bidi_level: u8,
    /// Range of clusters.
    pub(crate) cluster_range: Range<usize>,
    /// Base for glyph indices.
    pub(crate) glyph_start: usize,
    /// Metrics for the run.
    pub(crate) metrics: RunMetrics,
    /// Additional word spacing.
    pub(crate) word_spacing: f32,
    /// Additional letter spacing.
    pub(crate) letter_spacing: f32,
    cursive: bool,
    /// Total advance of the run.
    pub(crate) advance: f32,
}

#[derive(Copy, Clone, Default, PartialEq, Debug)]
pub enum BreakReason {
    #[default]
    None,
    Regular,
    Explicit,
    Emergency,
}

#[derive(Clone, Default, Debug, PartialEq)]
pub(crate) struct LineData {
    /// Range of the source text.
    pub(crate) text_range: Range<usize>,
    /// Range of line items.
    pub(crate) item_range: Range<usize>,
    /// Metrics for the line.
    pub(crate) metrics: LineMetrics,
    /// The cause of the line break.
    pub(crate) break_reason: BreakReason,
    /// Maximum advance for the line.
    pub(crate) max_advance: f32,
    /// Number of justified clusters on the line.
    pub(crate) num_spaces: usize,
}

impl LineData {
    pub(crate) fn size(&self) -> f32 {
        self.metrics.ascent + self.metrics.descent + self.metrics.leading
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct LineItemData {
    /// Whether the item is a run or an inline box
    pub(crate) kind: LayoutItemKind,
    /// The index of the run or inline box in the runs or `inline_boxes` vec
    pub(crate) index: usize,
    /// Bidi level for the item (used for reordering)
    pub(crate) bidi_level: u8,
    /// Advance (size in direction of text flow) for the run.
    pub(crate) advance: f32,

    // Fields that only apply to text runs (Ignored for boxes)
    // TODO: factor this out?
    /// True if the run is composed entirely of whitespace.
    pub(crate) is_whitespace: bool,
    /// True if the run ends in whitespace.
    pub(crate) has_trailing_whitespace: bool,
    /// Range of the source text.
    pub(crate) text_range: Range<usize>,
    /// Range of clusters.
    pub(crate) cluster_range: Range<usize>,
}

impl LineItemData {
    pub(crate) fn is_text_run(&self) -> bool {
        self.kind == LayoutItemKind::TextRun
    }

    pub(crate) fn compute_line_height<B: Brush>(&self, layout: &LayoutData<B>) -> f32 {
        match self.kind {
            LayoutItemKind::TextRun => {
                let mut line_height = 0_f32;
                let run = &layout.runs[self.index];
                // All clusters of a single-style paragraph have the same
                // line height within this run. Avoid rescanning the run for
                // every wrapped line.
                if let [style] = layout.styles.as_slice() {
                    if !run.cluster_range.is_empty() {
                        return style.line_height.resolve(run).max(0.);
                    }
                }
                let glyph_start = run.glyph_start;
                for cluster in &layout.clusters[run.cluster_range.clone()] {
                    if cluster.glyph_len != 0xFF && cluster.has_divergent_styles() {
                        let start = glyph_start + cluster.glyph_offset as usize;
                        let end = start + cluster.glyph_len as usize;
                        for glyph in &layout.glyphs[start..end] {
                            line_height = line_height
                                .max(layout.styles[glyph.style_index()].line_height.resolve(run));
                        }
                    } else {
                        line_height = line_height.max(
                            layout.styles[cluster.style_index as usize]
                                .line_height
                                .resolve(run),
                        );
                    }
                }
                line_height
            }
            LayoutItemKind::InlineBox => {
                // TODO: account for vertical alignment (e.g. baseline alignment)
                layout.inline_boxes[self.index].height
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LayoutItemKind {
    TextRun,
    InlineBox,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct LayoutItem {
    /// Whether the item is a run or an inline box
    pub(crate) kind: LayoutItemKind,
    /// The index of the run or inline box in the runs or `inline_boxes` vec
    pub(crate) index: usize,
    /// Bidi level for the item (used for reordering)
    pub(crate) bidi_level: u8,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct LayoutData<B: Brush> {
    pub(crate) scale: f32,
    pub(crate) css_line_formation: bool,
    pub(crate) terminal_placeholder: bool,
    pub(crate) quantize: bool,
    pub(crate) has_bidi: bool,
    pub(crate) base_level: u8,
    pub(crate) text_len: usize,
    pub(crate) width: f32,
    pub(crate) full_width: f32,
    pub(crate) height: f32,
    pub(crate) fonts: Vec<FontData>,
    pub(crate) coords: Vec<i16>,

    // Input (/ output of style resolution)
    pub(crate) styles: Vec<Style<B>>,
    pub(crate) rtl_edges: Vec<(usize, usize, f32, f32)>,
    pub(crate) inline_boxes: Vec<InlineBox>,
    pub(crate) shifted_spans: bool,
    pub(crate) baseline_strut: Option<(f32, f32)>,
    pub(crate) inline_box_baselines: Vec<Option<f32>>,

    // Output of shaping
    pub(crate) runs: Vec<RunData>,
    pub(crate) items: Vec<LayoutItem>,
    pub(crate) clusters: Vec<ClusterData>,
    pub(crate) glyphs: Vec<Glyph>,

    // Output of line breaking
    pub(crate) lines: Vec<LineData>,
    pub(crate) line_items: Vec<LineItemData>,

    // Output of alignment
    /// Whether the layout is aligned with [`crate::Alignment::Justify`].
    pub(crate) is_aligned_justified: bool,
    /// The width the layout was aligned to.
    pub(crate) alignment_width: f32,
}

impl<B: Brush> Default for LayoutData<B> {
    fn default() -> Self {
        Self {
            scale: 1.,
            css_line_formation: false,
            terminal_placeholder: false,
            quantize: true,
            has_bidi: false,
            base_level: 0,
            text_len: 0,
            width: 0.,
            full_width: 0.,
            height: 0.,
            fonts: Vec::new(),
            coords: Vec::new(),
            styles: Vec::new(),
            rtl_edges: Vec::new(),
            inline_boxes: Vec::new(),
            shifted_spans: false,
            baseline_strut: None,
            inline_box_baselines: Vec::new(),
            runs: Vec::new(),
            items: Vec::new(),
            clusters: Vec::new(),
            glyphs: Vec::new(),
            lines: Vec::new(),
            line_items: Vec::new(),
            is_aligned_justified: false,
            alignment_width: 0.0,
        }
    }
}

impl<B: Brush> LayoutData<B> {
    pub(crate) fn clear(&mut self) {
        self.scale = 1.;
        self.css_line_formation = false;
        self.quantize = true;
        self.has_bidi = false;
        self.base_level = 0;
        self.text_len = 0;
        self.width = 0.;
        self.full_width = 0.;
        self.height = 0.;
        self.fonts.clear();
        self.coords.clear();
        self.styles.clear();
        self.rtl_edges.clear();
        self.inline_boxes.clear();
        self.terminal_placeholder = false;
        self.shifted_spans = false;
        self.baseline_strut = None;
        self.inline_box_baselines.clear();
        self.runs.clear();
        self.items.clear();
        self.clusters.clear();
        self.glyphs.clear();
        self.lines.clear();
        self.line_items.clear();
    }

    /// Push an inline box to the list of items
    pub(crate) fn push_inline_box(&mut self, index: usize) {
        // A leading atomic inline belongs to the paragraph embedding,
        // even when no text run has been pushed yet.
        let bidi_level = self.runs.last().map_or(self.base_level, |r| r.bidi_level);

        self.items.push(LayoutItem {
            kind: LayoutItemKind::InlineBox,
            index,
            bidi_level,
        });
    }
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn push_run(
        &mut self,
        cache: &mut StaticMetrics,
        font: FontData,
        font_size: f32,
        synthesis: fontique::Synthesis,
        mac_web_ascent: bool,
        shaped: Shaped<'_>,
        bidi_level: u8,
        word_spacing: f32,
        letter_spacing: f32,
        cursive: bool,
        source_text: &str,
        char_infos: &[(swash::text::cluster::CharInfo, u16)], // From text analysis
        text_range: Range<usize>,                             // The text range this run covers
        coords: &[harfrust::NormalizedCoord],
    ) -> bool {
        let coords_start = self.coords.len();
        self.coords.extend(coords.iter().map(|c| c.to_bits()));
        let coords_end = self.coords.len();

        let font_index = self
            .fonts
            .iter()
            .position(|f| *f == font)
            .unwrap_or_else(|| {
                let index = self.fonts.len();
                self.fonts.push(font);
                index
            });

        // Same scope and face identity as the shaper cache. The cache
        // stores only values, never references to the font or glyph data.
        use skrifa::raw::TableProvider;
        let font = &self.fonts[font_index];
        let face = || skrifa::FontRef::from_index(font.data.as_ref(), font.index).unwrap();
        let measure = || {
            let font_ref = face();
            let metrics = skrifa::metrics::Metrics::new(&font_ref, skrifa::prelude::Size::new(font_size), coords);
            let fractional = font_ref.table_data(skrifa::Tag::new(b"Fadv")).is_some();
            let variable_print = font_ref.table_data(skrifa::Tag::new(b"Fsrc"))
                .is_some_and(|t| t.as_bytes().get(..2).is_some_and(|id| id != [0,0]));
            let units_per_em = metrics.units_per_em as f32;

            let metrics = {
                let (underline_offset, underline_size) = if let Some(underline) = metrics.underline {
                    (underline.offset, underline.thickness)
                } else {
                    // Default values from Harfbuzz: https://github.com/harfbuzz/harfbuzz/blob/00492ec7df0038f41f78d43d477c183e4e4c506e/src/hb-ot-metrics.cc#L334
                    let default = units_per_em / 18.0;
                    (default, default)
                };
                let (strikethrough_offset, strikethrough_size) =
                    if let Some(strikeout) = metrics.strikeout {
                        (strikeout.offset, strikeout.thickness)
                    } else {
                        // Default values from HarfBuzz: https://github.com/harfbuzz/harfbuzz/blob/00492ec7df0038f41f78d43d477c183e4e4c506e/src/hb-ot-metrics.cc#L334-L347
                        (metrics.ascent / 2.0, units_per_em / 18.0)
                    };

                RunMetrics {
                    // Blink FontMetrics::AscentDescentWithHacks on macOS.
                    ascent: super::print_ascent(&metrics, mac_web_ascent),
                    descent: -metrics.descent,
                    leading: metrics.leading,
                    underline_offset,
                    underline_size,
                    strikethrough_offset,
                    strikethrough_size,
                }
            };
            (metrics, units_per_em, fractional, variable_print)
        };
        let (metrics, units_per_em, fractional, variable_print) = if coords.is_empty() {
            *cache.entry((font.data.id(), font.index, font_size.to_bits(), mac_web_ascent), measure)
        } else {
            measure()
        };
        let fractional = fractional.then(|| face().table_data(skrifa::Tag::new(b"Fadv")).map(|t| t.as_bytes())).flatten();
        let advances = variable_print.then(|| face().hmtx().ok()).flatten();

        let cluster_range = self.clusters.len()..self.clusters.len();

        let mut run = RunData {
            font_index,
            font_size,
            synthesis,
            coords_range: coords_start..coords_end,
            text_range,
            bidi_level,
            cluster_range,
            glyph_start: self.glyphs.len(),
            metrics,
            word_spacing,
            letter_spacing,
            cursive,
            advance: 0.,
        };

        // `HarfRust` returns glyphs in visual order, so we need to process them as such while
        // maintaining logical ordering of clusters.

        let cluster_range_start = self.clusters.len();
        // Reserve before either path writes clusters. The plain path
        // appends directly, so reserving afterwards would request room
        // for the same run a second time in every short table cell.
        self.clusters.reserve(char_infos.len());
        let (glyph_infos, glyph_positions) = match shaped {
            Shaped::Glyphs(infos, positions) => (infos, positions),
            // Prepared faces keep advances the pair table does not know.
            Shaped::Plain(face, infos, positions) if advances.is_some() || fractional.is_some() => {
                if !face.place(source_text.as_bytes(), infos, positions) {
                    return false;
                }
                (infos.as_slice(), positions.as_slice())
            }
            Shaped::Plain(face, ..) => {
                let Some(advance) = face.lay(
                    source_text.as_bytes(), char_infos, font_size / units_per_em,
                    &mut self.clusters, &mut self.glyphs,
                ) else { return false };
                run.advance = advance;
                (&[][..], &[][..])
            }
        };
        let is_rtl = bidi_level & 1 == 1;
        if glyph_infos.is_empty() {
            // Nothing was shaped, or the clusters are in place already.
        } else if !is_rtl {
            run.advance = process_clusters(
                Direction::Ltr,
                &mut self.clusters,
                &mut self.glyphs,
                (font_size, units_per_em),
                advances.as_ref(),
                fractional,
                glyph_infos,
                glyph_positions,
                char_infos,
                source_text.char_indices(),
            );
        } else {
            run.advance = process_clusters(
                Direction::Rtl,
                &mut self.clusters,
                &mut self.glyphs,
                (font_size, units_per_em),
                advances.as_ref(),
                fractional,
                glyph_infos,
                glyph_positions,
                char_infos,
                source_text.char_indices().rev(),
            );
            // Reverse clusters into logical order for RTL
            let clusters_len = self.clusters.len();
            self.clusters[cluster_range_start..clusters_len].reverse();
        }

        run.cluster_range = cluster_range_start..self.clusters.len();
        if !run.cluster_range.is_empty() {
            self.runs.push(run);
            self.items.push(LayoutItem {
                kind: LayoutItemKind::TextRun,
                index: self.runs.len() - 1,
                bidi_level,
            });
        }
        true
    }

    pub(crate) fn finish(&mut self) {
        for run in &self.runs {
            let word = run.word_spacing;
            let letter = run.letter_spacing;
            if nearly_zero(word) && nearly_zero(letter) {
                continue;
            }
            let clusters = &mut self.clusters[run.cluster_range.clone()];
            for cluster in clusters {
                // Connected scripts keep joins intact. Word separators
                // still receive letter spacing (CSS Text §8.2.1).
                let mut spacing = if run.cursive && !cluster.info.whitespace().is_space_or_nbsp() {
                    0.
                } else { letter };
                if !nearly_zero(word) && cluster.info.whitespace().is_space_or_nbsp() {
                    spacing += word;
                }
                if !nearly_zero(spacing) {
                    cluster.advance += spacing;
                    if cluster.glyph_len != 0xFF {
                        let start = run.glyph_start + cluster.glyph_offset as usize;
                        let end = start + cluster.glyph_len as usize;
                        let glyphs = &mut self.glyphs[start..end];
                        if let Some(last) = glyphs.last_mut() {
                            last.advance += spacing;
                        }
                    }
                }
            }
        }
    }

    // TODO: this method does not handle mixed direction text at all.
    pub(crate) fn calculate_content_widths(&self) -> ContentWidths {
        self.measure_content_widths(|_, width| width)
    }

    pub(crate) fn measure_content_widths(&self, segment: impl Fn(f32, f32) -> f32) -> ContentWidths {
        // NBSP is an advancing character in a CSS intrinsic contribution.
        // Removing it collapses an anonymous flex item to zero width.
        let whitespace_advance = |cluster: Option<&ClusterData>| -> f32 {
            cluster
                .filter(|cluster| matches!(cluster.info.whitespace(), Whitespace::Space)
                    || (!self.css_line_formation && cluster.info.whitespace() == Whitespace::NoBreakSpace))
                .map_or(0.0, |cluster| cluster.advance)
        };

        let mut min_width = 0.0_f32;
        let mut max_width = 0.0_f32;

        // Keep the full advance across long unbroken runs. Rounding the
        // accumulated position to f32 per cluster can move a table track
        // by a layout unit even when all individual advances are exact.
        let mut running_max_width = 0.0_f64;
        let mut prev_cluster: Option<&ClusterData> = None;
        for item in &self.items {
            match item.kind {
                LayoutItemKind::TextRun => {
                    let run = &self.runs[item.index];
                    let mut running_min_width = 0.0;
                    let clusters = &self.clusters[run.cluster_range.clone()];
                    for cluster in clusters {
                        let boundary = cluster.info.boundary();
                        let style = &self.styles[cluster.style_index as usize];
                        if matches!(boundary, Boundary::Line | Boundary::Mandatory)
                            || style.overflow_wrap == OverflowWrap::Anywhere
                        {
                            let trailing_whitespace = whitespace_advance(prev_cluster);
                            min_width = min_width.max(segment(
                                (running_max_width - f64::from(running_min_width)) as f32,
                                running_min_width - trailing_whitespace,
                            ));
                            running_min_width = 0.0;
                            if boundary == Boundary::Mandatory {
                                running_max_width = 0.0;
                            }
                        }
                        running_min_width += cluster.advance;
                        running_max_width += f64::from(cluster.advance);
                        // The stored cluster sequence is logical for both directions.
                        prev_cluster = Some(cluster);
                    }
                    let trailing_whitespace = whitespace_advance(prev_cluster);
                    min_width = min_width.max(segment(
                                (running_max_width - f64::from(running_min_width)) as f32,
                                running_min_width - trailing_whitespace,
                            ));
                }
                LayoutItemKind::InlineBox => {
                    let ibox = &self.inline_boxes[item.index];
                    min_width = min_width.max(ibox.width);
                    running_max_width += f64::from(ibox.width);
                    prev_cluster = None;
                }
            }
            let trailing_whitespace = whitespace_advance(prev_cluster);
            max_width = max_width.max((running_max_width - f64::from(trailing_whitespace)) as f32);
        }

        ContentWidths {
            min: min_width,
            max: max_width,
        }
    }
}

/// Processes shaped glyphs from `HarfRust` and converts them into `ClusterData` and `Glyph`.
///
/// # Parameters
///
/// ## Output Parameters (mutated by this function):
/// * `clusters` - Vector where new `ClusterData` entries will be pushed.
/// * `glyphs` - Vector where new `Glyph` entries will be pushed. Note: single-glyph clusters
///   with zero offsets may be inlined directly into `ClusterData`.
///
/// ## Input Parameters:
/// * `direction` - Direction of the text.
/// * Font size and em size are separate until each advance is scaled.
/// * `glyph_infos` - `HarfRust` glyph information in visual order.
/// * `glyph_positions` - `HarfRust` glyph positioning data in visual order.
/// * `char_infos` - Character information from text analysis, indexed by cluster ID.
/// * `char_indices_iter` - Iterator over (`byte_offset`, `char`) pairs from the source text.
///   Should be in logical order (forward for LTR, reverse for RTL).
fn process_clusters<I: Iterator<Item = (usize, char)>>(
    direction: Direction,
    clusters: &mut Vec<ClusterData>,
    glyphs: &mut Vec<Glyph>,
    (font_size, units_per_em): (f32, f32),
    advances: Option<&skrifa::raw::tables::hmtx::Hmtx<'_>>,
    fractional: Option<&[u8]>,
    glyph_infos: &[harfrust::GlyphInfo],
    glyph_positions: &[harfrust::GlyphPosition],
    char_infos: &[(swash::text::cluster::CharInfo, u16)],
    char_indices_iter: I,
) -> f32 {
    let mut char_indices_iter = char_indices_iter.peekable();
    let mut cluster_start_char = char_indices_iter.next().unwrap();
    let mut total_glyphs: u32 = 0;
    let mut cluster_glyph_offset: u32 = 0;
    let start_cluster_id = glyph_infos.first().unwrap().cluster;
    let mut cluster_id = start_cluster_id;
    let mut char_info = &char_infos[cluster_id as usize];
    let mut run_advance = 0.0;
    let mut cluster_advance = 0.0;
    // If the current cluster might be a single-glyph, zero-offset cluster, we defer
    // pushing the first glyph to `glyphs` because it might be inlined into `ClusterData`.
    let mut pending_inline_glyph: Option<Glyph> = None;

    // The mental model for understanding this function is best grasped by first reading
    // the HarfBuzz docs on [clusters](https://harfbuzz.github.io/working-with-harfbuzz-clusters.html).
    //
    // `num_components` is the number of characters in the current cluster. Since source text's characters
    // were inserted into `HarfRust`'s buffer using their logical indices as the cluster ID, `HarfRust` will
    // assign the first character's cluster ID (in logical order) to the merged cluster because the minimum
    // ID is selected for [merging](https://github.com/harfbuzz/harfrust/blob/a38025fb336230b492366740c86021bb406bcd0d/src/hb/buffer.rs#L920-L924).
    //
    //  So, the number of components in a given cluster is dependent on `direction`.
    //   - In LTR, `num_components` is the difference between the next cluster and the current cluster.
    //   - In RTL, `num_components` is the difference between the last cluster and the current cluster.
    // This is because we must compare the current cluster to its next larger ID (in other words, the next
    // logical index, which is visually downstream in LTR and visually upstream in RTL).
    //
    // For example, consider the LTR text for "afi" where "fi" form a ligature.
    //   Initial cluster values: 0, 1, 2 (logical + visual order)
    //   `HarfRust` assignation: 0, 1, 1
    //   Cluster count:          2
    //   `num_components`:       (1 - 0 =) 1, (3 - 1 =) 2
    //
    // Now consider the RTL text for "حداً".
    //   Initial cluster values:  0, 1, 2, 3 (logical, or in-memory, order)
    //   Reversed cluster values: 3, 2, 1, 0 (visual order - the return order of `HarfRust` for RTL)
    //   `HarfRust` assignation:  3, 2, 0, 0
    //   Cluster count:           3
    //   `num_components`:        (4 - 3 =) 1, (3 - 2 =) 1, (2 - 0 =) 2
    let num_components =
        |next_cluster: u32, current_cluster: u32, last_cluster: u32| match direction {
            Direction::Ltr => next_cluster - current_cluster,
            Direction::Rtl => last_cluster - current_cluster,
        };
    let mut last_cluster_id: u32 = match direction {
        Direction::Ltr => 0,
        Direction::Rtl => char_infos.len() as u32,
    };

    // Prepared RTL pairs are indexed in visual order. Equal placement
    // and advance corrections belong to the second visible glyph. Carry
    // the residual to that glyph without shifting the preceding pen.
    let mut placement=0.;
    for (pos, (glyph_info, glyph_pos)) in glyph_infos.iter().zip(glyph_positions.iter()).enumerate() {
        let adjustment=core::mem::take(&mut placement);
        // Flush previous cluster if we've reached a new cluster
        if cluster_id != glyph_info.cluster {
            run_advance += cluster_advance;
            let num_components = num_components(glyph_info.cluster, cluster_id, last_cluster_id);
            cluster_advance /= num_components as f32;
            let is_newline = to_whitespace(cluster_start_char.1) == Whitespace::Newline;
            let cluster_type = if num_components > 1 {
                debug_assert!(!is_newline);
                ClusterType::LigatureStart
            } else if is_newline {
                ClusterType::Newline
            } else {
                ClusterType::Regular
            };

            let inline_glyph_id = if matches!(cluster_type, ClusterType::Regular) {
                pending_inline_glyph.take().map(|g| g.id)
            } else {
                // This isn't a regular cluster, so we don't inline the glyph and push
                // it to `glyphs`.
                if let Some(pending) = pending_inline_glyph.take() {
                    glyphs.push(pending);
                    total_glyphs += 1;
                }
                None
            };

            push_cluster(
                clusters,
                char_info,
                cluster_start_char,
                cluster_glyph_offset,
                cluster_advance,
                total_glyphs,
                cluster_type,
                inline_glyph_id,
            );
            cluster_glyph_offset = total_glyphs;

            if num_components > 1 {
                // Skip characters until we reach the current cluster
                for i in 1..num_components {
                    cluster_start_char = char_indices_iter.next().unwrap();
                    if to_whitespace(cluster_start_char.1) == Whitespace::Space {
                        break;
                    }
                    let char_info_ = match direction {
                        Direction::Ltr => &char_infos[(cluster_id + i) as usize],
                        Direction::Rtl => &char_infos[(cluster_id + num_components - i) as usize],
                    };
                    push_cluster(
                        clusters,
                        char_info_,
                        cluster_start_char,
                        cluster_glyph_offset,
                        cluster_advance,
                        total_glyphs,
                        ClusterType::LigatureComponent,
                        None,
                    );
                }
            }
            cluster_start_char = char_indices_iter.next().unwrap();

            cluster_advance = 0.0;
            last_cluster_id = cluster_id;
            cluster_id = glyph_info.cluster;
            char_info = &char_infos[cluster_id as usize];
            pending_inline_glyph = None;
        }

        let scale_factor = font_size / units_per_em;
        let glyph = Glyph {
            id: glyph_info.glyph_id,
            style_index: char_info.1,
            x: if adjustment!=0. {
                let scale=(font_size*65536.).trunc();
                ((glyph_pos.x_offset as f32 * scale / units_per_em).round()+adjustment)/65536.
            } else { (glyph_pos.x_offset as f32) * scale_factor },
            y: (glyph_pos.y_offset as f32) * scale_factor,
            advance: {
                // Retain the variable face's fractional advance alongside
                // the integer hmtx width. Preserve zero-width marks.
                let mut width = glyph_pos.x_advance as f32;
                let mut pair = 0.;
                let mut variation = 0.;
                if let Some(bytes) = fractional.filter(|_| width != 0.0) {
                    let index = glyph_info.glyph_id as usize * 8;
                    if let Some(d) = bytes.get(index..index+8) {
                        width += i16::from_be_bytes([d[0], d[1]]) as f32 / 16384.0;
                        let count = u16::from_be_bytes([d[2], d[3]]) as usize;
                        if count > 0 && pos + 1 < glyph_infos.len() {
                            let next = glyph_infos[pos + 1].glyph_id;
                            let start = u32::from_be_bytes([d[4], d[5], d[6], d[7]]) as usize;
                            // Extended prepared pairs retain the integral
                            // component of the variation separately.
                            let stride = if start & 0x8000_0000 != 0 { 6 } else { 4 };
                            let start = start & 0x7fff_ffff;
                            if let Some(pairs) = bytes.get(start..start.saturating_add(stride * count)) {
                                let mut lo = 0;
                                let mut hi = count;
                                while lo < hi {
                                    let mid = (lo + hi) / 2;
                                    let r = &pairs[mid*stride..];
                                    let id = u16::from_be_bytes([r[0], r[1]]) as u32;
                                    if id == next {
                                        pair = i16::from_be_bytes([r[2], r[3]]) as f32 / 16384.0;
                                        if stride == 6 {
                                            variation = i16::from_be_bytes([r[4],r[5]]) as f32;
                                        }
                                        break;
                                    } else if id < next {
                                        lo = mid + 1;
                                    } else {
                                        hi = mid;
                                    }
                                }
                            }
                        }
                    }
                }
                // The nominal advance is truncated by the font callback.
                // Positioning is then applied in signed, rounded 16.16 units.
                // Folding pair positioning into the initial conversion can
                // lose a unit on every occurrence of a kerned pair.
                if let Some(base) = advances.filter(|_| width != 0.).and_then(|m|
                    m.advance(skrifa::GlyphId::new(glyph_info.glyph_id))) {
                    let adjust = glyph_pos.x_advance as f32 - base as f32;
                    // Multiplying a pre-rounded CSS/em ratio can push a
                    // nominal advance over the next fixed-point boundary.
                    let native = ((width - adjust) as f64 * (font_size as f64 / units_per_em as f64)) as f32;
                    let scale = (font_size * 65536.).trunc();
                    let base_kern = ((adjust - variation) * scale / units_per_em).round();
                    let delta = ((variation + pair) * scale / units_per_em).round();
                    let local=if delta!=0. && matches!(direction,Direction::Rtl)
                        && variation==0. && glyph_positions.get(pos+1).is_some_and(|next|
                            next.x_offset!=0 && advances.and_then(|m| m.advance(skrifa::GlyphId::new(glyph_infos[pos+1].glyph_id)))
                                .is_some_and(|nominal|next.x_advance-nominal as i32==next.x_offset))
                    {
                        placement=delta;
                        0.
                    } else {delta};
                    ((native * 65536.).trunc() + base_kern + local + adjustment) / 65536.
                } else { (width + pair) * scale_factor }
            },
        };
        cluster_advance += glyph.advance;
        // Push any pending glyph. If it was a zero-offset, single glyph cluster, it would
        // have been pushed in the first `if` block.
        if let Some(pending) = pending_inline_glyph.take() {
            glyphs.push(pending);
            total_glyphs += 1;
        }
        if total_glyphs == cluster_glyph_offset && glyph.x == 0.0 && glyph.y == 0.0 {
            // Defer this potential zero-offset, single glyph cluster
            pending_inline_glyph = Some(glyph);
        } else {
            glyphs.push(glyph);
            total_glyphs += 1;
        }
    }

    // Push the last cluster
    {
        // See comment above `num_components` for why we use `char_infos.len()` for LTR and 0 for RTL.
        let next_cluster_id = match direction {
            Direction::Ltr => char_infos.len() as u32,
            Direction::Rtl => 0,
        };
        let num_components = num_components(next_cluster_id, cluster_id, last_cluster_id);
        if num_components > 1 {
            // This is a ligature - create ligature start + ligature components

            if let Some(pending) = pending_inline_glyph.take() {
                glyphs.push(pending);
                total_glyphs += 1;
            }
            let ligature_advance = cluster_advance / num_components as f32;
            push_cluster(
                clusters,
                char_info,
                cluster_start_char,
                cluster_glyph_offset,
                ligature_advance,
                total_glyphs,
                ClusterType::LigatureStart,
                None,
            );

            cluster_glyph_offset = total_glyphs;

            // Create ligature component clusters for the remaining characters
            let mut i = 1;
            for char in char_indices_iter {
                if to_whitespace(char.1) == Whitespace::Space {
                    break;
                }
                let component_char_info = match direction {
                    Direction::Ltr => &char_infos[(cluster_id + i) as usize],
                    Direction::Rtl => &char_infos[(cluster_id + num_components - i) as usize],
                };
                push_cluster(
                    clusters,
                    component_char_info,
                    char,
                    cluster_glyph_offset,
                    ligature_advance,
                    total_glyphs,
                    ClusterType::LigatureComponent,
                    None,
                );
                i += 1;
            }
        } else {
            let is_newline = to_whitespace(cluster_start_char.1) == Whitespace::Newline;
            let cluster_type = if is_newline {
                ClusterType::Newline
            } else {
                ClusterType::Regular
            };
            let mut inline_glyph_id = None;
            match cluster_type {
                ClusterType::Regular => {
                    if total_glyphs == cluster_glyph_offset {
                        if let Some(pending) = pending_inline_glyph.take() {
                            inline_glyph_id = Some(pending.id);
                        }
                    }
                }
                _ => {
                    if let Some(pending) = pending_inline_glyph.take() {
                        glyphs.push(pending);
                        total_glyphs += 1;
                    }
                }
            }
            push_cluster(
                clusters,
                char_info,
                cluster_start_char,
                cluster_glyph_offset,
                cluster_advance,
                total_glyphs,
                cluster_type,
                inline_glyph_id,
            );
        }
    }

    run_advance
}

#[derive(PartialEq)]
enum Direction {
    Ltr,
    Rtl,
}

enum ClusterType {
    LigatureStart,
    LigatureComponent,
    Regular,
    Newline,
}

impl From<&ClusterType> for u16 {
    fn from(cluster_type: &ClusterType) -> Self {
        match cluster_type {
            ClusterType::LigatureStart => ClusterData::LIGATURE_START,
            ClusterType::LigatureComponent => ClusterData::LIGATURE_COMPONENT,
            ClusterType::Regular | ClusterType::Newline => 0, // No special flags
        }
    }
}

fn push_cluster(
    clusters: &mut Vec<ClusterData>,
    char_info: &(swash::text::cluster::CharInfo, u16),
    cluster_start_char: (usize, char),
    glyph_offset: u32,
    advance: f32,
    total_glyphs: u32,
    cluster_type: ClusterType,
    inline_glyph_id: Option<u32>,
) {
    let glyph_len = (total_glyphs - glyph_offset) as u8;

    let (final_glyph_len, final_glyph_offset, final_advance) = match cluster_type {
        ClusterType::LigatureComponent => {
            // Ligature components have no glyphs, only advance.
            debug_assert_eq!(glyph_len, 0);
            (0_u8, 0_u32, advance)
        }
        ClusterType::Newline => {
            // Newline clusters are stripped of their glyph contribution.
            debug_assert_eq!(glyph_len, 1);
            (0_u8, 0_u32, 0.0)
        }
        _ if inline_glyph_id.is_some() => {
            // Inline glyphs are stored inline within `ClusterData`
            debug_assert_eq!(glyph_len, 0);
            (0xFF_u8, inline_glyph_id.unwrap(), advance)
        }
        ClusterType::Regular | ClusterType::LigatureStart => {
            // Regular and ligature start clusters maintain their glyphs and advance.
            debug_assert_ne!(glyph_len, 0);
            (glyph_len, glyph_offset, advance)
        }
    };

    clusters.push(ClusterData {
        info: ClusterInfo::new(char_info.0.boundary(), cluster_start_char.1),
        flags: (&cluster_type).into(),
        style_index: char_info.1,
        glyph_len: final_glyph_len,
        text_len: cluster_start_char.1.len_utf8() as u8,
        glyph_offset: final_glyph_offset,
        text_offset: cluster_start_char.0 as u16,
        advance: final_advance,
    });
}

/// Where the glyphs of a run come from.
pub(crate) enum Shaped<'a> {
    Glyphs(&'a [harfrust::GlyphInfo], &'a [harfrust::GlyphPosition]),
    /// Printable ASCII in a face that places it pair by pair, with storage
    /// for the glyphs in case they are needed. The run is refused if it holds
    /// a pair the face has not met.
    Plain(
        &'a crate::shape::plain::Face,
        &'a mut Vec<harfrust::GlyphInfo>,
        &'a mut Vec<harfrust::GlyphPosition>,
    ),
}

pub(crate) type StaticMetrics = crate::lru_cache::LruCache<
    (u64, u32, u32, bool),
    (RunMetrics, f32, bool, bool),
>;

#[cfg(test)]
mod tests {
    use super::*;

    /// Clusters laid straight from the pair table equal the ones built from
    /// the glyphs of the same text.
    #[test]
    fn plain_clusters_match_shaped_ones() {
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 20) as usize % n
        };
        let face = crate::shape::plain::Face::sample(&mut next);
        let (mut infos, mut positions) = (vec![], vec![]);
        let (mut laid, mut refused) = (0, 0);
        for _ in 0..20_000 {
            let text: alloc::string::String = (0..1 + next(12)).map(|_| (b' ' + next(95) as u8) as char).collect();
            let chars: Vec<_> = swash::text::analyze(text.chars()).enumerate()
                .map(|(i, (p, b))| (swash::text::cluster::CharInfo::new(p, b), (i / 5) as u16)).collect();
            let size = [0., 9.33, 12., 14., 48.5][next(5)];
            // An earlier run shares the storage.
            let old = Glyph { id: 1, style_index: 0, x: 1., y: 1., advance: 1. };
            let (mut clusters, mut glyphs) = (vec![], vec![old]);
            let got = face.lay(text.as_bytes(), &chars, size / 2048., &mut clusters, &mut glyphs);
            if !face.place(text.as_bytes(), &mut infos, &mut positions) {
                assert!(got.is_none() && clusters.is_empty() && glyphs.len() == 1);
                refused += 1;
                continue;
            }
            let (mut want, mut want_glyphs) = (vec![], vec![]);
            let advance = process_clusters(Direction::Ltr, &mut want, &mut want_glyphs, (size, 2048.), None, None,
                &infos, &positions, &chars, text.char_indices());
            assert_eq!(got.map(f32::to_bits), Some(advance.to_bits()), "{text:?}");
            assert_eq!(alloc::format!("{clusters:?}"), alloc::format!("{want:?}"));
            assert_eq!(alloc::format!("{:?}", &glyphs[1..]), alloc::format!("{want_glyphs:?}"));
            laid += 1;
        }
        assert!(laid > 5_000 && refused > 1_000);
    }
}
