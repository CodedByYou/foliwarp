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
    /// Analysis of an ASCII letter that follows another.
    letters: Option<alloc::boxed::Box<[CharInfo; 128]>>,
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
        let families = self.rcx.stack(stack);
        let mut query = fcx.collection.query(&mut fcx.source_cache);
        query.set_families(families);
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
            letters: None,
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
        if text.is_ascii() {
            // No ASCII character asks for bidi resolution.
            self.analyze_ascii(text.as_bytes());
            if self.bidi_base_level == Some(1) {
                self.bidi.resolve(
                    text.chars().zip(self.info.iter().map(|info| info.0.bidi_class())),
                    self.bidi_base_level,
                );
            }
            return;
        }
        self.analyze_chars(text);
    }

    fn analyze_chars(&mut self, text: &str) {
        let mut a = swash::text::analyze(text.chars());
        // One entry per character. The byte length is an upper bound.
        self.info.reserve(text.len());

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

    /// The state of the analysis after a letter does not depend on what came
    /// before it, and a letter that follows one leaves it as it is without
    /// being a boundary. Only the remaining characters have to be analyzed.
    fn analyze_ascii(&mut self, text: &[u8]) {
        use swash::text::{Codepoint, WordBreakStrength};
        let letters = self.letters.get_or_insert_with(|| {
            alloc::boxed::Box::new(core::array::from_fn(|b| {
                CharInfo::new((b as u8 as char).properties(), swash::text::cluster::Boundary::None)
            }))
        });
        self.info.reserve(text.len());
        let at = core::cell::Cell::new(0);
        let mut a = swash::text::analyze(AsciiChars { text, shared: &at, own: None });
        let mut word_break = WordBreakStrength::default();
        let mut styles = self.styles.iter();
        let mut style_end = 0;
        let mut after_letter = false;
        for (i, &b) in text.iter().enumerate() {
            while i >= style_end {
                match styles.next() {
                    Some(style) if style.range.end > i => {
                        style_end = style.range.end;
                        word_break = style.style.word_break;
                    }
                    Some(_) => {}
                    None => style_end = usize::MAX,
                }
            }
            let letter = b.is_ascii_alphabetic();
            if letter && after_letter && word_break != WordBreakStrength::BreakAll {
                self.info.push((letters[usize::from(b)], 0));
                continue;
            }
            after_letter = letter;
            at.set(i);
            a.set_break_strength(word_break);
            let Some((properties, mut boundary)) = a.next() else { break };
            // Permit a soft line wrap after hyphens inside ASCII numeric
            // sequences (e.g. dates). Do not split a unary minus.
            if i >= 2 && b.is_ascii_digit() && text[i - 1] == b'-' && text[i - 2].is_ascii_digit()
                && word_break == WordBreakStrength::default()
            {
                boundary = swash::text::cluster::Boundary::Line;
            }
            self.info.push((CharInfo::new(properties, boundary), 0));
        }
    }

    /// Forget everything about the last text, and keep only the tables and
    /// plans of the fonts it used.
    pub fn trim(&mut self) {
        self.bidi = bidi::BidiResolver::new();
        self.bidi_base_level = None;
        self.rcx = ResolveContext::default();
        self.styles = vec![];
        self.inline_boxes = vec![];
        self.ranged_style_builder = RangedStyleBuilder::default();
        self.tree_style_builder = TreeStyleBuilder::default();
        self.info = vec![];
        self.scx.trim();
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

/// The characters from a position that the owner of the iterator can move.
/// A clone looks ahead by itself.
struct AsciiChars<'a> {
    text: &'a [u8],
    shared: &'a core::cell::Cell<usize>,
    own: Option<usize>,
}

impl Clone for AsciiChars<'_> {
    fn clone(&self) -> Self {
        Self { own: Some(self.own.unwrap_or_else(|| self.shared.get())), ..*self }
    }
}

impl Iterator for AsciiChars<'_> {
    type Item = char;

    #[inline]
    fn next(&mut self) -> Option<char> {
        let at = self.own.unwrap_or_else(|| self.shared.get());
        let b = *self.text.get(at)?;
        match &mut self.own {
            Some(own) => *own += 1,
            None => self.shared.set(at + 1),
        }
        Some(char::from(b))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use swash::text::WordBreakStrength::{BreakAll, KeepAll, Normal};

    /// Skipping letters must not change the analysis of any ASCII text.
    #[test]
    fn ascii_analysis_matches_the_general_one() {
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let mut next = |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 20) as usize % n
        };
        let mut cx = LayoutContext::<[u8; 4]>::new();
        for round in 0..60_000 {
            let len = 1 + next(24);
            let text: alloc::string::String = (0..len).map(|_| match next(if round % 2 == 0 { 8 } else { 14 }) {
                0..=5 => (b'a' + next(26) as u8) as char,
                6 => ' ',
                7 => b"'.,:;-/\"_#*"[next(11)] as char,
                8..=9 => (b'0' + next(10) as u8) as char,
                10 => (b'A' + next(26) as u8) as char,
                _ => next(128) as u8 as char,
            }).collect();
            cx.begin();
            let cut = next(len + 1);
            for range in [0..cut, cut..len] {
                let mut style = RangedStyle { style: ResolvedStyle::default(), range };
                style.style.word_break = [Normal, Normal, BreakAll, KeepAll][next(4)];
                if !style.range.is_empty() { cx.styles.push(style); }
            }
            cx.analyze_chars(&text);
            let want = core::mem::take(&mut cx.info);
            cx.analyze_ascii(text.as_bytes());
            assert_eq!(cx.info.len(), want.len());
            for (i, (a, b)) in cx.info.iter().zip(&want).enumerate() {
                assert!(a.0.boundary() == b.0.boundary() && a.0.properties() == b.0.properties() && a.1 == b.1,
                    "{text:?} at {i}: {:?} instead of {:?}", a.0.boundary(), b.0.boundary());
            }
        }
    }
}
