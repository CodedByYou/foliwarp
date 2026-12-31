// Copyright 2021 the Parley Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Text shaping implementation using `harfrust`for shaping
//! and `swash` for text analysis.

use core::mem;
use core::ops::RangeInclusive;

use alloc::borrow::Cow;
use alloc::vec::Vec;

use super::layout::{Layout, data::Shaped};
use super::resolve::{RangedStyle, ResolveContext, Resolved};
use super::style::{Brush, FontFeature, FontVariation};
use crate::inline_box::InlineBox;
use crate::lru_cache::LruCache;
use crate::util::nearly_eq;
use crate::{FontData, swash_convert};

use fontique::{self, Query, QueryFamily, QueryFont};
use swash::text::cluster::{CharCluster, CharInfo, Token};
use swash::text::{Language, Script};

mod cache;
pub(crate) mod plain;

pub(crate) struct ShapeContext {
    metrics: crate::layout::data::StaticMetrics,
    ascii_coverage: LruCache<cache::ShapeDataKey, u128>,
    plain_faces: LruCache<cache::PlainFaceKey, plain::Entry>,
    plain_infos: Vec<harfrust::GlyphInfo>,
    plain_positions: Vec<harfrust::GlyphPosition>,
    shape_data_cache: LruCache<cache::ShapeDataKey, harfrust::ShaperData>,
    shape_instance_cache: LruCache<cache::ShapeInstanceId, harfrust::ShaperInstance>,
    shape_plan_cache: LruCache<cache::ShapePlanId, harfrust::ShapePlan>,
    unicode_buffer: Option<harfrust::UnicodeBuffer>,
    features: Vec<harfrust::Feature>,
}

impl Default for ShapeContext {
    fn default() -> Self {
        const MAX_ENTRIES: usize = 16;
        Self {
            metrics: LruCache::new(MAX_ENTRIES),
            ascii_coverage: LruCache::new(MAX_ENTRIES),
            plain_faces: LruCache::new(MAX_ENTRIES),
            plain_infos: Vec::new(),
            plain_positions: Vec::new(),
            shape_data_cache: LruCache::new(MAX_ENTRIES),
            shape_instance_cache: LruCache::new(MAX_ENTRIES),
            shape_plan_cache: LruCache::new(MAX_ENTRIES),
            unicode_buffer: Some(harfrust::UnicodeBuffer::new()),
            features: Vec::new(),
        }
    }
}

impl ShapeContext {
    pub(crate) fn trim(&mut self) {
        self.unicode_buffer = Some(harfrust::UnicodeBuffer::new());
        self.features = Vec::new();
        self.plain_infos = Vec::new();
        self.plain_positions = Vec::new();
    }
}

struct Item {
    style_index: u16,
    size: f32,
    script: Script,
    level: u8,
    locale: Option<Language>,
    variations: Resolved<FontVariation>,
    features: Resolved<FontFeature>,
    word_spacing: f32,
    letter_spacing: f32,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn shape_text<'a, B: Brush>(
    rcx: &'a ResolveContext,
    mut fq: Query<'a>,
    styles: &'a [RangedStyle<B>],
    inline_boxes: &[InlineBox],
    infos: &[(CharInfo, u16)],
    levels: &[u8],
    scx: &mut ShapeContext,
    mut text: &str,
    layout: &mut Layout<B>,
) {
    // If we have both empty text and no inline boxes, shape with a fake space
    // to generate metrics that can be used to size a cursor.
    if text.is_empty() && inline_boxes.is_empty() {
        text = " ";
    }
    // Do nothing if there is no text or styles (there should always be a default style)
    if text.is_empty() || styles.is_empty() {
        // Process any remaining inline boxes whose index is greater than the length of the text
        for box_idx in 0..inline_boxes.len() {
            // Push the box to the list of items
            layout.data.push_inline_box(box_idx);
        }
        return;
    }

    // Printable ASCII in one style and one direction is a single Latin item.
    let plain = (styles.len() == 1 && inline_boxes.is_empty() && levels.is_empty())
        .then(|| printable_ascii(text)).flatten();
    if let Some(used) = plain {
        let style = &styles[0].style;
        let item = Item {
            style_index: 0,
            size: style.font_size,
            level: 0,
            script: Script::Latin,
            locale: style.locale,
            variations: style.font_variations,
            features: style.font_features,
            word_spacing: style.word_spacing,
            letter_spacing: style.letter_spacing,
        };
        let range = 0..text.len();
        shape_item(&mut fq, rcx, styles, &item, scx, text, &range, &range, infos, Some(used), layout);
        return;
    }

    // Setup mutable state for iteration
    let mut style = &styles[0].style;
    let mut item = Item {
        style_index: 0,
        size: style.font_size,
        level: levels.first().copied().unwrap_or(0),
        script: infos
            .iter()
            .map(|x| x.0.script())
            .find(|&script| real_script(script))
            .unwrap_or(Script::Latin),
        locale: style.locale,
        variations: style.font_variations,
        features: style.font_features,
        word_spacing: style.word_spacing,
        letter_spacing: style.letter_spacing,
    };
    let mut char_range = 0..0;
    let mut text_range = 0..0;

    let mut inline_box_iter = inline_boxes.iter().enumerate();
    let mut current_box = inline_box_iter.next();

    // Iterate over characters in the text
    for ((char_index, (byte_index, ch)), (info, style_index)) in
        text.char_indices().enumerate().zip(infos)
    {
        let mut break_run = false;
        let mut script = info.script();
        if !real_script(script) {
            script = item.script;
        }
        let level = levels.get(char_index).copied().unwrap_or(0);
        if item.style_index != *style_index {
            item.style_index = *style_index;
            style = &styles[*style_index as usize].style;
            if !nearly_eq(style.font_size, item.size)
                || style.locale != item.locale
                || style.font_variations != item.variations
                || style.font_features != item.features
                || !nearly_eq(style.letter_spacing, item.letter_spacing)
                || !nearly_eq(style.word_spacing, item.word_spacing)
            {
                break_run = true;
            }
        }

        if level != item.level || script != item.script {
            break_run = true;
        }

        // Check if there is an inline box at this index
        // Note:
        //   - We loop because there may be multiple boxes at this index
        //   - We do this *before* processing the text run because we need to know whether we should
        //     break the run due to the presence of an inline box.
        let mut deferred_boxes: Option<RangeInclusive<usize>> = None;
        while let Some((box_idx, inline_box)) = current_box {
            if inline_box.index == byte_index {
                break_run = true;
                if let Some(boxes) = &mut deferred_boxes {
                    deferred_boxes = Some((*boxes.start())..=box_idx);
                } else {
                    deferred_boxes = Some(box_idx..=box_idx);
                };
                // Update the current box to the next box
                current_box = inline_box_iter.next();
            } else {
                break;
            }
        }

        if break_run && !text_range.is_empty() {
            shape_item(
                &mut fq,
                rcx,
                styles,
                &item,
                scx,
                text,
                &text_range,
                &char_range,
                infos,
                None,
                layout,
            );
            item.size = style.font_size;
            item.level = level;
            item.script = script;
            item.locale = style.locale;
            item.variations = style.font_variations;
            item.features = style.font_features;
            text_range.start = text_range.end;
            char_range.start = char_range.end;
        }

        if let Some(deferred_boxes) = deferred_boxes {
            for box_idx in deferred_boxes {
                layout.data.push_inline_box(box_idx);
            }
        }

        text_range.end += ch.len_utf8();
        char_range.end += 1;
    }

    if !text_range.is_empty() {
        shape_item(
            &mut fq,
            rcx,
            styles,
            &item,
            scx,
            text,
            &text_range,
            &char_range,
            infos,
            None,
            layout,
        );
    }

    // Process any remaining inline boxes whose index is greater than the length of the text
    if let Some((box_idx, _inline_box)) = current_box {
        layout.data.push_inline_box(box_idx);
    }
    for (box_idx, _inline_box) in inline_box_iter {
        layout.data.push_inline_box(box_idx);
    }
}

/// The characters of a text, or `None` if one is not printable ASCII.
fn printable_ascii(text: &str) -> Option<u128> {
    let mut used = 0u128;
    let mut other = false;
    for b in text.bytes() {
        used |= 1 << (b & 127);
        other |= !(b' '..=b'~').contains(&b);
    }
    (!other).then_some(used)
}

/// `known` is the set of characters of an item in one style, if it is
/// printable ASCII and the caller has been through it already.
fn shape_item<'a, B: Brush>(
    fq: &mut Query<'a>,
    rcx: &'a ResolveContext,
    styles: &'a [RangedStyle<B>],
    item: &Item,
    scx: &mut ShapeContext,
    text: &str,
    text_range: &core::ops::Range<usize>,
    char_range: &core::ops::Range<usize>,
    infos: &[(CharInfo, u16)],
    known: Option<u128>,
    layout: &mut Layout<B>,
) {
    let item_text = &text[text_range.clone()];
    let item_infos = &infos[char_range.start..char_range.end]; // Only process current item
    let first_style_index = item_infos[0].1;
    let web_metrics = fq.web_fallback();
    let mut font_selector =
        FontSelector::new(fq, rcx, styles, first_style_index, item.script, item.locale);

    // Parse text into clusters of the current item
    let tokens =
        item_text
            .char_indices()
            .zip(item_infos)
            .map(|((offset, ch), (info, style_index))| Token {
                ch,
                offset: (text_range.start + offset) as u32,
                len: ch.len_utf8() as u8,
                info: *info,
                data: *style_index as u32,
            });

    let mut parser = swash::text::cluster::Parser::new(item.script, tokens);
    let mut cluster = CharCluster::new();

    // Single-style printable ASCII has no combining marks or variation
    // selectors. If the first candidate covers every character, the entire
    // item is one segment. Keep HarfRust shaping and cluster indices intact.
    let mut single_face = None;
    let used = known.or_else(|| {
        item_infos.iter().all(|info| info.1 == first_style_index)
            .then(|| printable_ascii(item_text)).flatten()
    }).unwrap_or(0);
    if item_text.len() > 1 && used != 0 {
        font_selector.query.matches_with(|font| {
            // Ask a face about its whole printable range once, not about
            // every letter of every paragraph.
            let covered = *scx.ascii_coverage.entry(
                cache::ShapeDataKey::new(font.blob.id(), font.index),
                || font.charmap().map_or(0, |map| {
                    (b' '..=b'~').filter(|&b| map.map(b).unwrap_or(0) != 0)
                        .fold(0u128, |set, b| set | 1 << b)
                }),
            );
            if used & !covered == 0 {
                single_face = Some(font.clone());
            }
            // A later candidate may cover the item but lose individual
            // characters to an earlier face. Always segment on a miss.
            fontique::QueryStatus::Stop
        });
    }
    let whole_item = single_face.is_some();
    let mut current_font = if whole_item {
        single_face
    } else if parser.next(&mut cluster) {
        font_selector.select_font(&mut cluster, None).map(Cow::into_owned)
    } else {
        return;
    };

    while let Some(font) = current_font.take() {
        let (segment_start_offset, segment_end_offset) = if whole_item {
            (0, item_text.len())
        } else {
            let start = cluster.range().start as usize - text_range.start;
            let mut segment_end_offset = cluster.range().end as usize - text_range.start;
            loop {
                if !parser.next(&mut cluster) {
                    // End of current item - process final segment
                    break;
                }

                if let Some(next_font) = font_selector.select_font(&mut cluster, Some(&font)) {
                    if let Cow::Owned(next_font) = next_font {
                        current_font = Some(next_font);
                        break;
                    } else {
                        // Same font - add to current segment
                        segment_end_offset = cluster.range().end as usize - text_range.start;
                    }
                } else {
                    // No font found - skip this cluster
                    if !parser.next(&mut cluster) {
                        break;
                    }
                }
            }
            (start, segment_end_offset)
        };

        let segment_text = &item_text[segment_start_offset..segment_end_offset];
        // Plain Latin text in a face proven to place it pair by pair needs
        // the shaper only for the pairs it has not met yet.
        let mut plain = None;
        if whole_item && item.script == Script::Latin && item.level & 1 == 0
            && rcx.features(item.features).is_none_or(|f| f.is_empty())
            && rcx.variations(item.variations).is_none_or(|v| v.is_empty())
            && font.synthesis.variation_settings().is_empty()
        {
            let data = FontData::new(font.blob.clone(), font.index);
            plain = scx.plain_faces.entry_mut(
                cache::PlainFaceKey::new(font.blob.id(), font.index, item.locale),
                || plain::Entry::new(&data, item.locale),
            ).face(&data, item.locale, segment_text.len()).filter(|face| face.covers(used));
            if plain.as_ref().is_some_and(|face| {
                layout.data.push_run(
                    &mut scx.metrics,
                    data,
                    item.size,
                    font.synthesis,
                    font.mac_web_ascent && web_metrics,
                    Shaped::Plain(face, &mut scx.plain_infos, &mut scx.plain_positions),
                    item.level,
                    item.word_spacing,
                    item.letter_spacing,
                    false,
                    segment_text,
                    item_infos,
                    text_range.clone(),
                    &[],
                )
            }) {
                return;
            }
        }
        // Shape this font segment with harfrust
        // Shape the entire segment text including newlines
        // The line breaking algorithm will handle newlines automatically

        // TODO: How do we want to handle errors like this?
        let font_ref =
            harfrust::FontRef::from_index(font.blob.as_ref(), font.index).unwrap();

        // Create harfrust shaper
        let shaper_data = scx.shape_data_cache.entry(
            cache::ShapeDataKey::new(font.blob.id(), font.index),
            || harfrust::ShaperData::new(&font_ref),
        );
        let instance = scx.shape_instance_cache.entry(
            cache::ShapeInstanceKey::new(
                font.blob.id(),
                font.index,
                &font.synthesis,
                rcx.variations(item.variations),
            ),
            || {
                harfrust::ShaperInstance::from_variations(
                    &font_ref,
                    variations_iter(&font.synthesis, rcx.variations(item.variations)),
                )
            },
        );

        let direction = if item.level & 1 != 0 {
            harfrust::Direction::RightToLeft
        } else {
            harfrust::Direction::LeftToRight
        };
        let script = swash_convert::script_to_harfrust(item.script);
        let language = item
            .locale
            .and_then(|lang| lang.language().parse::<harfrust::Language>().ok());
        scx.features.clear();
        for feature in rcx.features(item.features).unwrap_or(&[]) {
            scx.features.push(harfrust::Feature::new(
                harfrust::Tag::from_u32(feature.tag),
                feature.value as u32,
                ..,
            ));
        }
        let harf_shaper = shaper_data
            .shaper(&font_ref)
            .instance(Some(instance))
            .point_size(Some(item.size))
            .build();
        let shaper_plan = scx.shape_plan_cache.entry(
            cache::ShapePlanKey::new(
                font.blob.id(),
                font.index,
                &font.synthesis,
                direction,
                script,
                language.clone(),
                &scx.features,
                rcx.variations(item.variations),
            ),
            || {
                harfrust::ShapePlan::new(
                    &harf_shaper,
                    direction,
                    Some(script),
                    language.as_ref(),
                    &scx.features,
                )
            },
        );

        // Prepare harfrust buffer
        let mut buffer = mem::take(&mut scx.unicode_buffer).unwrap();
        buffer.clear();

        // Use the entire segment text including newlines
        buffer.reserve(segment_text.len());
        for (i, ch) in segment_text.chars().enumerate() {
            // Ensure that each cluster's index matches the index into `infos`. This is required
            // for efficient cluster lookup within `data.rs`.
            //
            // In other words, instead of using `buffer.push_str`, which iterates `segment_text`
            // with `char_indices`, push each char individually via `.chars` with a cluster index
            // that matches its `infos` counterpart. This allows us to lookup `infos` via cluster
            // index in `data.rs`.
            buffer.add(ch, i as u32);
        }

        buffer.set_direction(direction);

        buffer.set_script(script);

        if let Some(lang) = language {
            buffer.set_language(lang);
        }

        let glyph_buffer = harf_shaper.shape_with_plan(shaper_plan, buffer, &scx.features);

        if let Some(face) = plain {
            face.learn(segment_text.as_bytes(), glyph_buffer.glyph_infos(), glyph_buffer.glyph_positions());
        }

        // Extract relevant CharInfo slice for this segment
        let char_start = char_range.start + item_text[..segment_start_offset].chars().count();
        let segment_char_start = char_start - char_range.start;
        let segment_char_count = segment_text.chars().count();
        let segment_infos =
            &item_infos[segment_char_start..(segment_char_start + segment_char_count)];

        // Push harfrust-shaped run for the entire segment
        layout.data.push_run(
            &mut scx.metrics,
            FontData::new(font.blob.clone(), font.index),
            item.size,
            font.synthesis,
            font.mac_web_ascent && web_metrics,
            Shaped::Glyphs(glyph_buffer.glyph_infos(), glyph_buffer.glyph_positions()),
            item.level,
            item.word_spacing,
            item.letter_spacing,
            matches!(item.script, Script::Arabic | Script::Syriac | Script::Mongolian | Script::Nko
                | Script::PhagsPa | Script::Mandaic | Script::Manichaean | Script::PsalterPahlavi),
            segment_text,
            segment_infos,
            (text_range.start + segment_start_offset)..(text_range.start + segment_end_offset),
            harf_shaper.coords(),
        );

        // Replace buffer to reuse allocation in next iteration.
        scx.unicode_buffer = Some(glyph_buffer.clear());
    }
}

fn real_script(script: Script) -> bool {
    script != Script::Common && script != Script::Unknown && script != Script::Inherited
}

fn variations_iter<'a>(
    synthesis: &'a fontique::Synthesis,
    item: Option<&'a [FontVariation]>,
) -> impl Iterator<Item = harfrust::Variation> + 'a {
    synthesis
        .variation_settings()
        .iter()
        .map(|(tag, value)| harfrust::Variation {
            tag: *tag,
            value: *value,
        })
        .chain(
            item.unwrap_or(&[])
                .iter()
                .map(|variation| harfrust::Variation {
                    tag: harfrust::Tag::from_u32(variation.tag),
                    value: variation.value,
                }),
        )
}

struct FontSelector<'a, 'b, B: Brush> {
    query: &'b mut Query<'a>,
    fonts_id: Option<usize>,
    rcx: &'a ResolveContext,
    styles: &'a [RangedStyle<B>],
    style_index: u16,
    attrs: fontique::Attributes,
    variations: &'a [FontVariation],
    features: &'a [FontFeature],
}

impl<'a, 'b, B: Brush> FontSelector<'a, 'b, B> {
    fn new(
        query: &'b mut Query<'a>,
        rcx: &'a ResolveContext,
        styles: &'a [RangedStyle<B>],
        style_index: u16,
        script: Script,
        locale: Option<Language>,
    ) -> Self {
        let style = &styles[style_index as usize].style;
        let fonts_id = style.font_stack.id();
        let fonts = rcx.stack(style.font_stack);
        let attrs = fontique::Attributes {
            width: style.font_width,
            weight: style.font_weight,
            style: style.font_style,
        };
        let variations = rcx.variations(style.font_variations).unwrap_or(&[]);
        let features = rcx.features(style.font_features).unwrap_or(&[]);
        query.set_families(fonts);

        let fb_script = crate::swash_convert::script_to_fontique(script);
        let fb_language = locale.and_then(crate::swash_convert::locale_to_fontique);
        query.set_fallbacks(fontique::FallbackKey::new(fb_script, fb_language.as_ref()));
        query.set_attributes(attrs);

        Self {
            query,
            fonts_id: Some(fonts_id),
            rcx,
            styles,
            style_index,
            attrs,
            variations,
            features,
        }
    }

    fn select_font<'f>(
        &mut self,
        cluster: &mut CharCluster,
        current: Option<&'f QueryFont>,
    ) -> Option<Cow<'f, QueryFont>> {
        let style_index = cluster.user_data() as u16;
        let is_emoji = cluster.info().is_emoji();
        if style_index != self.style_index || is_emoji || self.fonts_id.is_none() {
            self.style_index = style_index;
            let style = &self.styles[style_index as usize].style;

            let fonts_id = style.font_stack.id();
            let fonts = self.rcx.stack(style.font_stack);
            if is_emoji {
                use core::iter::once;
                let emoji_family = QueryFamily::Generic(fontique::GenericFamily::Emoji);
                // Leave explicit author fonts first. A scalar with default
                // presentation may be a monochrome symbol. Preserve emoji
                // selection for colour overrides and composite sequences.
                #[cfg(target_vendor = "apple")]
                let fonts = {
                    use swash::text::cluster::Emoji;
                    let chars = cluster.chars();
                    let mode = cluster.info().emoji();
                    let symbol = match chars {
                        [c] if mode != Emoji::Color =>
                            self.query.symbol_family(c.ch, mode == Emoji::Text),
                        [c, vs] if vs.ch == '\u{fe0e}' =>
                            self.query.symbol_family(c.ch, true),
                        _ => None,
                    };
                    fonts.chain(symbol.map(QueryFamily::Id))
                };
                self.query.set_families(fonts.chain(once(emoji_family)));
                self.fonts_id = None;
            } else if self.fonts_id != Some(fonts_id) {
                self.query.set_families(fonts);
                self.fonts_id = Some(fonts_id);
            }

            let attrs = fontique::Attributes {
                width: style.font_width,
                weight: style.font_weight,
                style: style.font_style,
            };
            if self.attrs != attrs {
                self.query.set_attributes(attrs);
                self.attrs = attrs;
            }
            self.variations = self.rcx.variations(style.font_variations).unwrap_or(&[]);
            self.features = self.rcx.features(style.font_features).unwrap_or(&[]);
        }
        // Keep the same segment identity test after coverage and fallback
        // selection. Consecutive clusters can borrow the active face rather
        // than cloning its blob and immediately releasing it again.
        let select = |candidate: &QueryFont| match current {
            Some(active) if active.family == candidate.family
                && active.synthesis == candidate.synthesis => Cow::Borrowed(active),
            _ => Cow::Owned(candidate.clone()),
        };
        let mut selected_font = None;
        self.query.matches_with(|font| {
            use swash::text::cluster::Status as MapStatus;

            let Some(charmap) = font.charmap() else {
                return fontique::QueryStatus::Continue;
            };

            let map_status = cluster.map(|ch| {
                charmap
                    .map(ch)
                    .map(|g| {
                        // HACK: in reality, we're only using swash to compute
                        // coverage so we only care about whether the font
                        // has a mapping for a particular glyph. Any non-zero
                        // value indicates the existence of a glyph so we can
                        // simplify this without a fallible conversion from u32
                        // to u16.
                        (g != 0) as u16
                    })
                    .unwrap_or_default()
            });

            match map_status {
                MapStatus::Complete => {
                    selected_font = Some(select(font));
                    fontique::QueryStatus::Stop
                }
                MapStatus::Keep => {
                    selected_font = Some(select(font));
                    fontique::QueryStatus::Continue
                }
                MapStatus::Discard => {
                    if selected_font.is_none() {
                        selected_font = Some(select(font));
                    }
                    fontique::QueryStatus::Continue
                }
            }
        });
        selected_font
    }
}
