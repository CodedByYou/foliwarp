// Copyright 2021 the Parley Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Context for layout.

use super::FontContext;
use super::context::LayoutContext;
use super::style::{Brush, StyleProperty, TextStyle, WhiteSpaceCollapse};

use super::layout::Layout;

use alloc::string::String;
use core::ops::RangeBounds;

use crate::inline_box::InlineBox;
use crate::resolve::tree::ItemKind;

/// Builder for constructing a text layout with ranged attributes.
#[must_use]
pub struct RangedBuilder<'a, B: Brush> {
    pub(crate) scale: f32,
    pub(crate) quantize: bool,
    pub(crate) lcx: &'a mut LayoutContext<B>,
    pub(crate) fcx: &'a mut FontContext,
}

impl<B: Brush> RangedBuilder<'_, B> {
    pub fn push_default<'a>(&mut self, property: impl Into<StyleProperty<'a, B>>) {
        let resolved = self
            .lcx
            .rcx
            .resolve_property(self.fcx, &property.into(), self.scale);
        self.lcx.ranged_style_builder.push_default(resolved);
    }

    pub fn push<'a>(
        &mut self,
        property: impl Into<StyleProperty<'a, B>>,
        range: impl RangeBounds<usize>,
    ) {
        let resolved = self
            .lcx
            .rcx
            .resolve_property(self.fcx, &property.into(), self.scale);
        self.lcx.ranged_style_builder.push(resolved, range);
    }

    pub fn push_inline_box(&mut self, inline_box: InlineBox) {
        self.lcx.inline_boxes.push(inline_box);
    }

    pub fn build_into(self, layout: &mut Layout<B>, text: impl AsRef<str>) {
        // Apply RangedStyleBuilder styles to LayoutContext
        self.lcx.ranged_style_builder.finish(&mut self.lcx.styles);

        // Call generic layout builder method
        build_into_layout(
            layout,
            self.scale,
            self.quantize,
            text.as_ref(),
            self.lcx,
            self.fcx,
        );
    }

    pub fn build(self, text: impl AsRef<str>) -> Layout<B> {
        let mut layout = Layout::default();
        self.build_into(&mut layout, text);
        layout
    }
}

/// Builder for constructing a text layout with a tree of attributes.
#[must_use]
pub struct TreeBuilder<'a, B: Brush> {
    pub(crate) scale: f32,
    pub(crate) quantize: bool,
    pub(crate) lcx: &'a mut LayoutContext<B>,
    pub(crate) fcx: &'a mut FontContext,
}

impl<B: Brush> TreeBuilder<'_, B> {
    /// Set the paragraph direction; None retains first-strong detection.
    pub fn set_base_direction(&mut self, rtl: Option<bool>) {
        self.lcx.bidi_base_level = rtl.map(u8::from);
    }

    pub fn push_style_span(&mut self, style: TextStyle<'_, B>) {
        let resolved = self
            .lcx
            .rcx
            .resolve_entire_style_set(self.fcx, &style, self.scale);
        self.lcx.tree_style_builder.push_style_span(resolved);
    }

    pub fn push_style_modification_span<'s, 'iter>(
        &mut self,
        properties: impl IntoIterator<Item = &'iter StyleProperty<'s, B>>,
    ) where
        's: 'iter,
        B: 'iter,
    {
        self.lcx.tree_style_builder.push_style_modification_span(
            properties
                .into_iter()
                .map(|p| self.lcx.rcx.resolve_property(self.fcx, p, self.scale)),
        );
    }

    pub fn pop_style_span(&mut self) {
        self.lcx.tree_style_builder.pop_style_span();
    }

    pub fn push_text(&mut self, text: &str) {
        self.lcx.tree_style_builder.push_text(text);
    }

    /// An empty inline does not start a new text context. Keep the
    /// following collapsed separator when the preceding text needs it.
    pub fn resume_after_empty_inline(&mut self) {
        self.lcx.tree_style_builder.set_is_span_first(false);
    }

    /// Byte boundary of the last closed span, after white-space collapse.
    pub fn committed_len(&self) -> usize {
        self.lcx.tree_style_builder.current_text_len()
    }

    pub fn push_inline_box(&mut self, mut inline_box: InlineBox) {
        self.lcx.tree_style_builder.push_uncommitted_text(false);
        self.lcx.tree_style_builder.set_is_span_first(false);
        self.lcx
            .tree_style_builder
            .set_last_item_kind(ItemKind::InlineBox);
        // TODO: arrange type better here to factor out the index
        inline_box.index = self.lcx.tree_style_builder.current_text_len();
        self.lcx.inline_boxes.push(inline_box);
    }

    pub fn set_white_space_mode(&mut self, white_space_collapse: WhiteSpaceCollapse) {
        self.lcx
            .tree_style_builder
            .set_white_space_mode(white_space_collapse);
    }

    #[inline]
    pub fn build_into(self, layout: &mut Layout<B>) -> String {
        // Apply TreeStyleBuilder styles to LayoutContext
        let text = self.lcx.tree_style_builder.finish(&mut self.lcx.styles);

        // Call generic layout builder method
        build_into_layout(layout, self.scale, self.quantize, &text, self.lcx, self.fcx);

        text
    }

    #[inline]
    pub fn build(self) -> (Layout<B>, String) {
        let mut layout = Layout::default();
        let text = self.build_into(&mut layout);
        (layout, text)
    }
}

fn build_into_layout<B: Brush>(
    layout: &mut Layout<B>,
    scale: f32,
    quantize: bool,
    text: &str,
    lcx: &mut LayoutContext<B>,
    fcx: &mut FontContext,
) {
    lcx.analyze_text(text);

    layout.data.clear();
    layout.data.scale = scale;
    layout.data.quantize = quantize;
    layout.data.has_bidi = !lcx.bidi.levels().is_empty();
    layout.data.base_level = lcx.bidi.base_level();
    layout.data.text_len = text.len();

    // Analysis leaves every character on the first style.
    if lcx.styles.len() > 1 {
        let mut char_index = 0;
        for (i, style) in lcx.styles.iter().enumerate() {
            let count = text[style.range.clone()].chars().count();
            for info in &mut lcx.info[char_index..char_index + count] {
                info.1 = i as u16;
            }
            char_index += count;
        }
    }

    // A single style often produces a single font, run and item. Vec's
    // geometric growth otherwise starts each of these large records at
    // four slots. This is a capacity hint only. Bidi and fallback can
    // still emit any number of runs and reused layouts keep their space.
    if lcx.styles.len() == 1 {
        layout.data.styles.reserve_exact(1);
        if !text.is_empty() && lcx.inline_boxes.is_empty() {
            layout.data.fonts.reserve_exact(1);
            layout.data.runs.reserve_exact(1);
            layout.data.items.reserve_exact(1);
        }
    }

    // Copy the visual styles into the layout
    layout
        .data
        .styles
        .extend(lcx.styles.iter().map(|s| s.style.as_layout_style()));

    // Sort the inline boxes as subsequent code assumes that they are in text index order.
    // Note: It's important that this is a stable sort to allow users to control the order of contiguous inline boxes
    lcx.inline_boxes.sort_by_key(|b| b.index);

    {
        let query = fcx.collection.query(&mut fcx.source_cache);
        super::shape::shape_text(
            &lcx.rcx,
            query,
            &lcx.styles,
            &lcx.inline_boxes,
            &lcx.info,
            lcx.bidi.levels(),
            &mut lcx.scx,
            text,
            layout,
        );
    }

    // Move inline boxes into the layout
    layout.data.inline_boxes.clear();
    core::mem::swap(&mut layout.data.inline_boxes, &mut lcx.inline_boxes);

    layout.data.finish();
}

/// Resolved input for one immutable single-style print cell. The style's
/// family, feature and variation handles belong to its own resolve context.
/// Bidi analysis, font matching, shaping and wrapping still run per value.
pub struct PlainStyle<B: Brush> {
    digits: Option<Option<alloc::boxed::Box<crate::digits::Digits>>>,
    resolve: crate::resolve::ResolveContext,
    styles: alloc::vec::Vec<crate::resolve::RangedStyle<B>>,
    direction: Option<u8>,
    scale: f32,
}

impl<B: Brush> LayoutContext<B> {
    /// Take the resolved state immediately after building an unadorned leaf.
    pub fn take_plain_style(&mut self, layout: &Layout<B>) -> Option<PlainStyle<B>> {
        let [style] = self.styles.as_slice() else { return None };
        if style.range != (0..layout.data.text_len) || !layout.data.quantize
            || layout.data.baseline_strut.is_some() || layout.data.shifted_spans
            || !layout.data.inline_boxes.is_empty() || layout.data.fonts.len() != 1
            || layout.data.base_level != 0 || !layout.data.rtl_edges.is_empty() {
            return None;
        }
        Some(PlainStyle {
            digits: None,
            resolve: core::mem::take(&mut self.rcx),
            styles: core::mem::take(&mut self.styles),
            direction: self.bidi_base_level,
            scale: layout.data.scale,
        })
    }

    /// Reuse the existing layout vectors only if no cached line owns them.
    pub fn build_plain(&mut self, prepared: &mut PlainStyle<B>, fonts: &mut FontContext,
                       text: &str, out: &mut Layout<B>) {
        if matches!(out.data, crate::layout::Storage::Shared(..)) {
            *out = Layout::default();
        }
        self.info.clear();
        self.bidi.clear();
        self.bidi_base_level = prepared.direction;
        self.inline_boxes.clear();
        prepared.styles[0].range = 0..text.len();
        core::mem::swap(&mut self.rcx, &mut prepared.resolve);
        core::mem::swap(&mut self.styles, &mut prepared.styles);
        build_into_layout(out, prepared.scale, true, text, self, fonts);
        core::mem::swap(&mut self.styles, &mut prepared.styles);
        core::mem::swap(&mut self.rcx, &mut prepared.resolve);
        out.use_css_line_formation();
    }
}

impl<B: Brush> PlainStyle<B> {
    /// Only for the same immutable cell slot, alignment and available width.
    pub fn reuse_digits(&mut self, old: &str, new: &str, layout: &mut Layout<B>) -> bool {
        if old.len() != new.len() || old == new || !new.as_bytes().iter().any(u8::is_ascii_digit) {
            return false;
        }
        self.digits.get_or_insert_with(|| {
            if self.resolve.features(self.styles[0].style.font_features).is_some_and(|f| !f.is_empty()) {
                return None;
            }
            crate::digits::Digits::new(layout.data.fonts.first()?).map(alloc::boxed::Box::new)
        }).as_mut().is_some_and(|digits| digits.replay(old, new, layout))
    }
}
