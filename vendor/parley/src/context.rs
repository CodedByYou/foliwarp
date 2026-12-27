// Copyright 2021 the Parley Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Context for layout.

use alloc::{vec, vec::Vec};

use self::tree::TreeStyleBuilder;

use super::FontContext;
use super::bidi;
use super::builder::RangedBuilder;
use super::resolve::{RangedStyle, RangedStyleBuilder, ResolveContext, ResolvedStyle, tree};
use super::style::{Brush, TextStyle};

use swash::text::cluster::CharInfo;

use crate::builder::TreeBuilder;
use crate::inline_box::InlineBox;
use crate::shape::ShapeContext;

/// Shared scratch space used when constructing text layouts.
///
/// This type is designed to be a global resource with only one per-application (or per-thread).
pub struct LayoutContext<B: Brush = [u8; 4]> {
    pub(crate) bidi: bidi::BidiResolver,
    pub(crate) bidi_base_level: Option<u8>,
    pub(crate) rcx: ResolveContext,
    pub(crate) styles: Vec<RangedStyle<B>>,
    pub(crate) inline_boxes: Vec<InlineBox>,

    // Reusable style builders (to amortise allocations)
    pub(crate) ranged_style_builder: RangedStyleBuilder<B>,
    pub(crate) tree_style_builder: TreeStyleBuilder<B>,

    pub(crate) info: Vec<(CharInfo, u16)>,
    pub(crate) scx: ShapeContext,
}

impl<B: Brush> LayoutContext<B> {
    /// Measure a fixed-height strut without shaping a throwaway "x".
    /// Delegate fallback, variable metrics and nonstandard faces to the
    /// normal layout path. The primary face must cover the probe itself.
    pub fn primary_strut(
        &mut self,
        fcx: &mut FontContext,
        style: &TextStyle<'_, B>,
        height: f32,
    ) -> Option<(f32, f32)> {
        use skrifa::MetadataProvider;
        if !height.is_finite() || height <= 0. || style.font_size <= 0. {
            return None;
        }
        let stack = self.rcx.resolve_stack(fcx, &style.font_stack);
        let families = self.rcx.stack(stack)?;
        let mut query = fcx.collection.query(&mut fcx.source_cache);
        query.set_families(families.iter().copied());
        query.set_attributes(fontique::Attributes {
            width: style.font_width,
            weight: style.font_weight,
            style: style.font_style,
        });
        let web = query.web_fallback();
        let mut result = None;
        query.matches_with(|font| {
            let Ok(face) = skrifa::FontRef::from_index(font.blob.as_ref(), font.index) else { return fontique::QueryStatus::Stop };
            if face.axes().is_empty()
                && face.charmap().map('x').is_some_and(|id| id.to_u32() != 0)
            {
                let m = skrifa::metrics::Metrics::new(&face,
                    skrifa::prelude::Size::new(style.font_size),
                    skrifa::prelude::LocationRef::default());
                let ascent = crate::layout::print_ascent(&m, web && font.mac_web_ascent)
                    .max(0.).round();
                let descent = (-m.descent).max(0.).round();
                result = Some((ascent + ((height - (ascent + descent)) * 0.5).floor(), height));
            }
            fontique::QueryStatus::Stop
        });
        result
    }

    pub fn new() -> Self {
        Self {
            bidi: bidi::BidiResolver::new(),
            bidi_base_level: None,
            rcx: ResolveContext::default(),
            styles: vec![],
            inline_boxes: vec![],
            ranged_style_builder: RangedStyleBuilder::default(),
            tree_style_builder: TreeStyleBuilder::default(),
            info: vec![],
            scx: ShapeContext::default(),
        }
    }

    fn resolve_style_set(
        &mut self,
        font_ctx: &mut FontContext,
        scale: f32,
        raw_style: &TextStyle<'_, B>,
    ) -> ResolvedStyle<B> {
        self.rcx
            .resolve_entire_style_set(font_ctx, raw_style, scale)
    }

    /// Create a ranged style layout builder.
    ///
    /// Set `quantize` as `true` to have the layout coordinates aligned to pixel boundaries.
    /// That is the easiest way to avoid blurry text and to receive ready-to-paint layout metrics.
    ///
    /// For advanced rendering use cases you can set `quantize` as `false` and receive
    /// fractional coordinates. This ensures the most accurate results if you want to perform
    /// some post-processing on the coordinates before painting. To avoid blurry text you will
    /// still need to quantize the coordinates just before painting.
    ///
    /// Your should round at least the following:
    /// * Glyph run baseline
    /// * Inline box baseline
    ///   - `box.y = (box.y + box.height).round() - box.height`
    /// * Selection geometry's `y0` & `y1`
    /// * Cursor geometry's `y0` & `y1`
    ///
    /// Keep in mind that for the simple `f32::round` to be effective,
    /// you need to first ensure the coordinates are in physical pixel space.
    pub fn ranged_builder<'a>(
        &'a mut self,
        fcx: &'a mut FontContext,
        text: &'a str,
        scale: f32,
        quantize: bool,
    ) -> RangedBuilder<'a, B> {
        self.begin();

        let resolved_root_style = self.resolve_style_set(fcx, scale, &TextStyle::default());
        self.ranged_style_builder
            .begin(resolved_root_style, text.len());

        fcx.source_cache.prune(128, false);

        RangedBuilder {
            scale,
            quantize,
            lcx: self,
            fcx,
        }
    }

    /// Create a tree style layout builder.
    ///
    /// Set `quantize` as `true` to have the layout coordinates aligned to pixel boundaries.
    /// That is the easiest way to avoid blurry text and to receive ready-to-paint layout metrics.
    ///
    /// For advanced rendering use cases you can set `quantize` as `false` and receive
    /// fractional coordinates. This ensures the most accurate results if you want to perform
    /// some post-processing on the coordinates before painting. To avoid blurry text you will
    /// still need to quantize the coordinates just before painting.
    ///
    /// Your should round at least the following:
    /// * Glyph run baseline
    /// * Inline box baseline
    ///   - `box.y = (box.y + box.height).round() - box.height`
    /// * Selection geometry's `y0` & `y1`
    /// * Cursor geometry's `y0` & `y1`
    ///
    /// Keep in mind that for the simple `f32::round` to be effective,
    /// you need to first ensure the coordinates are in physical pixel space.
    pub fn tree_builder<'a>(
        &'a mut self,
        fcx: &'a mut FontContext,
        scale: f32,
        quantize: bool,
        root_style: &TextStyle<'_, B>,
    ) -> TreeBuilder<'a, B> {
        self.begin();

        let resolved_root_style = self.resolve_style_set(fcx, scale, root_style);
        self.tree_style_builder.begin(resolved_root_style);

        fcx.source_cache.prune(128, false);

        TreeBuilder {
            scale,
            quantize,
            lcx: self,
            fcx,
        }
    }

    pub(crate) fn analyze_text(&mut self, text: &str) {
        let text = if text.is_empty() { " " } else { text };
        let mut a = swash::text::analyze(text.chars());

        let mut word_break = Default::default();
        let mut style_idx = 0;

        let mut char_indices = text.char_indices();
        loop {
            let Some((char_idx, _)) = char_indices.next() else {
                break;
            };

            // Find the style for this character. If the text is empty, we may not have any styles. Otherwise,
            // self.styles should span the entire range of the text.
            while let Some(style) = self.styles.get(style_idx) {
                if style.range.end > char_idx {
                    word_break = style.style.word_break;
                    break;
                }
                style_idx += 1;
            }
            a.set_break_strength(word_break);

            let Some((properties, boundary)) = a.next() else {
                break;
            };

            // Permit a soft line wrap after hyphens inside ASCII numeric
            // sequences (e.g. dates). Do not split a unary minus.
            let bytes = text.as_bytes();
            let boundary = if char_idx >= 2 && bytes[char_idx - 2].is_ascii_digit()
                && bytes[char_idx - 1] == b'-' && bytes[char_idx].is_ascii_digit()
                && word_break == Default::default()
            {
                swash::text::cluster::Boundary::Line
            } else { boundary };
            self.info.push((CharInfo::new(properties, boundary), 0));
        }
        if a.needs_bidi_resolution() || self.bidi_base_level == Some(1) {
            self.bidi.resolve(
                text.chars()
                    .zip(self.info.iter().map(|info| info.0.bidi_class())),
                self.bidi_base_level,
            );
        }
    }

    fn begin(&mut self) {
        self.rcx.clear();
        self.styles.clear();
        self.inline_boxes.clear();
        self.info.clear();
        self.bidi.clear();
        self.bidi_base_level = None;
    }
}

impl<B: Brush> Default for LayoutContext<B> {
    fn default() -> Self {
        Self::new()
    }
}

impl<B: Brush> Clone for LayoutContext<B> {
    fn clone(&self) -> Self {
        // None of the internal state is visible so just return a new instance.
        Self::new()
    }
}
