use super::*;
use super::{list_marker, positioned, pseudo};
use crate::paragraph::{InlinePaint, InlineBoxItem, ParagraphRender};
use crate::units::F32Units;
use std::sync::Arc;

#[cfg(test)]
mod inline_box_css_sizes {
    use crate::units::F32Units;
    fn icon_width(css: &str) -> f32 {
        let html=format!("<html><body><div style='position:absolute;display:flex;width:200px'><span style='white-space:nowrap'><i style='{css}'>i</i> following text</span></div></body></html>");
        let doc=crate::blitz_adapter::parse_and_layout(&html,400.0.as_px(),600.0.as_px(),&[],true);
        fn find(doc:&blitz_dom::BaseDocument,id:usize)->Option<usize>{
            let node=doc.get_node(id)?;
            if node.element_data().is_some_and(|e|e.name.local.as_ref()=="i"){return Some(id);}
            node.children.iter().find_map(|&child|find(doc,child))
        }
        doc.get_node(find(&doc,doc.root_node().id).unwrap()).unwrap().final_layout.size.width
    }
    #[test]
    fn declared_inline_block_width_is_not_replaced_by_glyph_advance(){
        assert!((icon_width("display:inline-block;width:40px")-40.0).abs()<1.1);
    }
    #[test]
    fn inline_block_min_width_is_honored(){
        assert!(icon_width("display:inline-block;min-width:35px")>=34.0);
    }
    #[test]
    fn ordinary_inline_still_ignores_width(){
        assert!(icon_width("display:inline;width:40px")<20.0);
    }
}

/// Dispatcher entry for inline-root nodes (those with `node.flags.is_inline_root()`).
///
/// Builds a `ParagraphEntry` and inserts it into `out.paragraphs`. When the
/// node has visual style or pseudo content, also inserts a `BlockEntry` so
/// the dispatcher paints background / border / opacity around the paragraph.
///
/// Returns `true` when at least one entry was registered for this node.
/// Returns `false` to fall through (when the node is not an inline root,
/// or when an inline root has no text and no inline pseudo images).
pub(crate) fn try_convert(
    doc: &BaseDocument,
    node_id: usize,
    ctx: &mut super::ConvertContext<'_>,
    depth: usize,
    out: &mut crate::drawables::Drawables,
) -> bool {
    let Some(node) = doc.get_node(node_id) else {
        return false;
    };
    if !node.flags.is_inline_root() {
        return false;
    }
    let (width, height) = size_in_pt(node.final_layout.size);

    // Snapshot must be taken BEFORE `extract_paragraph` because the latter
    // recurses into inline-box children (registering their drawable
    // entries into `out`); placing the snapshot after would miss the
    // non-inline-box nodes (abs-positioned / pseudo children registered by
    // `register_pseudo_content`) that belong in the
    // `clip_descendants`/`opacity_descendants` diff.
    //
    // The `id != node_id` filter drops the inline-root's own id from the
    // descendant list. The diff still *contains* inline-box subtree
    // members, because this is a plain before/after set difference — but
    // those must NOT be painted from the descendant list: they are owned
    // by paragraph-time `LineItem::InlineBox` dispatch. `render.rs`
    // filters them out against `inline_box_subtree_skip` in all three
    // descendant walks (the top-level dispatch loop, `draw_under_clip`,
    // and `draw_under_opacity`). Dropping that filter double-paints the
    // subtree, and the duplicate compounds exponentially with nesting.
    let style = extract_block_style(node, ctx.assets);
    let (opacity, visible) = extract_opacity_visible(node);
    let needs_block_pre = style.needs_block_wrapper()
        || pseudo::node_has_block_pseudo_image(doc, node)
        || pseudo::node_has_absolute_pseudo(doc, node);
    let clipping_pre = needs_block_pre && style.has_overflow_clip();
    let height = if needs_block_pre {
        ctx.pagination_geometry.get(&node_id).and_then(|g| g.moved_box())
            .map_or(height, |f| f.height.in_pt())
    } else { height };
    let opacity_scope_pre = needs_block_pre && !clipping_pre && opacity < 1.0;
    let pre_mark = (clipping_pre || opacity_scope_pre).then(|| out.draw_mark());

    let paragraph_opt = extract_paragraph(doc, node, ctx, depth, out);
    let content_box = compute_content_box(node, &style);

    // Inline pseudo images.
    let before_inline = node
        .before
        .and_then(|id| doc.get_node(id))
        .filter(|p| !pseudo::is_block_pseudo(p))
        .and_then(|p| {
            pseudo::build_inline_pseudo_image(p, content_box.width, content_box.height, ctx.assets)
        })
        .map(|mut img| {
            pseudo::attach_link_to_inline_image(&mut img, doc, node.id);
            img
        });
    let after_inline = node
        .after
        .and_then(|id| doc.get_node(id))
        .filter(|p| !pseudo::is_block_pseudo(p))
        .and_then(|p| {
            pseudo::build_inline_pseudo_image(p, content_box.width, content_box.height, ctx.assets)
        })
        .map(|mut img| {
            pseudo::attach_link_to_inline_image(&mut img, doc, node.id);
            img
        });

    if let Some(mut paragraph) = paragraph_opt {
        // Inject pseudo images BEFORE the list marker so the marker stays
        // at index 0 of the first line after both injections.
        if before_inline.is_some() || after_inline.is_some() {
            pseudo::inject_inline_pseudo_images(&mut paragraph.lines, before_inline, after_inline);
            recalculate_paragraph_line_boxes(&mut paragraph.lines);
            paragraph.cached_height = paragraph.lines.iter().map(|l| l.height.to_f32()).sum();
        }

        // Inside list-style-image marker injection.
        if !paragraph.lines.is_empty() {
            let first_line_height = paragraph.lines[0].height;
            if let Some(inline_img) =
                list_marker::resolve_inside_image_marker(node, first_line_height, ctx.assets)
            {
                let shift = inline_img.width;
                for item in &mut paragraph.lines[0].items {
                    match item {
                        LineItem::Text(run) => run.x_offset += shift,
                        LineItem::Image(i) => i.x_offset += shift,
                        LineItem::InlineBox(ib) => ib.x_offset += shift,
                    }
                }
                paragraph.lines[0]
                    .items
                    .insert(0, LineItem::Image(inline_img));
                recalculate_paragraph_line_boxes(&mut paragraph.lines);
                paragraph.cached_height = paragraph.lines.iter().map(|l| l.height.to_f32()).sum();
            }
        }

        // Block / abs pseudo wrapping decision (mirrors `needs_block_pre`
        // computed up top so the snapshot side matches).
        let needs_block = needs_block_pre;
        let clipping = clipping_pre;
        let _opacity_scope = opacity_scope_pre;

        // Ordinary block line boxes stay above the backgrounds of later
        // in-flow blocks. Paint anonymous descendants of positioned boxes
        // inside their own paint group, before later positioned siblings.
        if node.is_anonymous() && !needs_block
            && std::iter::successors(node.layout_parent.get(), |&id| {
                doc.get_node(id)?.layout_parent.get()
            }).take(MAX_DOM_DEPTH).any(|id| {
                use ::style::properties::longhands::position::computed_value::T as Pos;
                doc.get_node(id).and_then(|n| n.primary_styles()).is_some_and(|s|
                    !matches!(s.get_box().clone_position(),Pos::Static))
            })
            && let Some(&anchor) = node.children.first()
            && anchor < node_id
        {
            out.anonymous_order.push((anchor,node_id));
        }
        // Always insert the paragraph entry keyed by the inline-root id.
        out.paragraphs.insert(
            node_id,
            crate::drawables::ParagraphEntry {
                sideways: node.flags.has_sideways_text().then(|| {
                    let l = node.unrounded_layout;
                    let width = l.size.width - l.padding.left - l.padding.right - l.border.left - l.border.right;
                    (node.primary_styles().unwrap().writing_mode.is_vertical_lr(), width.as_px().in_pt().to_f32())
                }),
                lines: paragraph.lines,
                opacity: if needs_block { 1.0 } else { opacity },
                visible,
                id: extract_block_id(node),
            },
        );
        if needs_block {
            out.block_styles.insert(
                node_id,
                crate::drawables::BlockEntry {
                    style,
                    opacity,
                    visible,
                    id: extract_block_id(node),
                    layout_size: Some(Size { width, height }),
                    clip_descendants: Vec::new(),
                    opacity_descendants: Vec::new(),
                },
            );
            // Register pseudo content (block-pseudo images + abs children).
            pseudo::register_pseudo_content(doc, node, ctx, depth, content_box, out);
            if let Some(mark) = pre_mark {
                let descendants: Vec<usize> = out
                    .drawn_since(mark)
                    .into_iter()
                    .filter(|&id| id != node_id)
                    .collect();
                if let Some(entry) = out.block_styles.get_mut(&node_id) {
                    if clipping {
                        entry.clip_descendants = descendants;
                    } else {
                        entry.opacity_descendants = descendants;
                    }
                }
            }
        }
        return true;
    } else if before_inline.is_some() || after_inline.is_some() {
        // Synthesize a minimal paragraph for pseudo-only elements.
        let mut line = ShapedLine {
            height: crate::units::Pt::ZERO,
            baseline: crate::units::Pt::ZERO,
            items: vec![],
        };
        pseudo::inject_inline_pseudo_images(
            std::slice::from_mut(&mut line),
            before_inline,
            after_inline,
        );
        let font_metrics = metrics_from_line(&line);
        crate::paragraph::recalculate_line_box(&mut line, &font_metrics);
        let lines = vec![line];

        let needs_block = needs_block_pre;
        let clipping = clipping_pre;
        let _opacity_scope = opacity_scope_pre;

        out.paragraphs.insert(
            node_id,
            crate::drawables::ParagraphEntry {
                sideways: None,
                lines,
                opacity: if needs_block { 1.0 } else { opacity },
                visible,
                id: extract_block_id(node),
            },
        );
        if needs_block {
            out.block_styles.insert(
                node_id,
                crate::drawables::BlockEntry {
                    style,
                    opacity,
                    visible,
                    id: extract_block_id(node),
                    layout_size: Some(Size { width, height }),
                    clip_descendants: Vec::new(),
                    opacity_descendants: Vec::new(),
                },
            );
            pseudo::register_pseudo_content(doc, node, ctx, depth, content_box, out);
            if let Some(mark) = pre_mark {
                let descendants: Vec<usize> = out
                    .drawn_since(mark)
                    .into_iter()
                    .filter(|&id| id != node_id)
                    .collect();
                if let Some(entry) = out.block_styles.get_mut(&node_id) {
                    if clipping {
                        entry.clip_descendants = descendants;
                    } else {
                        entry.opacity_descendants = descendants;
                    }
                }
            }
        }
        return true;
    }

    // Inline root with no text and no inline pseudo images — fall through.
    false
}

/// Extract `LineFontMetrics` from a `ShapedLine`'s Text items using skrifa.
pub(super) fn metrics_from_line(line: &ShapedLine) -> LineFontMetrics {
    let default = LineFontMetrics {
        ascent: 12.0,
        descent: 4.0,
        x_height: 8.0,
        subscript_offset: 4.0,
        superscript_offset: 6.0,
    };
    for item in &line.items {
        let run = match item {
            LineItem::Text(r) => r,
            LineItem::Image(_) => continue,
            LineItem::InlineBox(_) => continue,
        };
        if let Ok(font_ref) = skrifa::FontRef::from_index(&run.font_data, run.font_index) {
            let metrics = font_ref.metrics(
                skrifa::instance::Size::new(run.font_size.to_f32()),
                skrifa::instance::LocationRef::default(),
            );
            return LineFontMetrics {
                ascent: metrics.ascent,
                descent: metrics.descent.abs(),
                x_height: metrics.x_height.unwrap_or(metrics.ascent * 0.5),
                subscript_offset: metrics.ascent * 0.3,
                superscript_offset: metrics.ascent * 0.4,
            };
        }
    }
    default
}

/// Recalculate line boxes for all lines in a paragraph.
pub(super) fn recalculate_paragraph_line_boxes(lines: &mut [ShapedLine]) {
    let mut original_y_acc = crate::units::Pt::ZERO;
    let mut new_y_acc = crate::units::Pt::ZERO;
    for line in lines.iter_mut() {
        let original_height = line.height;
        let font_metrics = metrics_from_line(line);
        line.baseline -= original_y_acc;
        crate::paragraph::recalculate_line_box(line, &font_metrics);
        for item in &mut line.items {
            if let LineItem::Image(img) = item {
                img.computed_y += new_y_acc;
            }
        }
        line.baseline += new_y_acc;
        original_y_acc += original_height;
        new_y_acc += line.height;
    }
}

/// Walk up from `start_id` to find the closest `<a href>` ancestor and
/// build a `LinkSpan`.
pub(super) fn resolve_enclosing_anchor(
    doc: &BaseDocument,
    start_id: usize,
) -> Option<(usize, LinkSpan)> {
    let mut cur = Some(start_id);
    let mut depth: usize = 0;
    while let Some(id) = cur {
        if depth >= MAX_DOM_DEPTH {
            return None;
        }
        let node = doc.get_node(id)?;
        if let NodeData::Element(el) = &node.data {
            if el.name.local.as_ref() == "a" {
                let href = crate::blitz_adapter::get_attr(el, "href")?.trim();
                if href.is_empty() {
                    return None;
                }
                let target = if let Some(frag) = href.strip_prefix('#') {
                    LinkTarget::Internal(Arc::new(frag.to_string()))
                } else {
                    LinkTarget::External(Arc::new(href.to_string()))
                };
                let alt = crate::blitz_adapter::element_text(doc, id);
                let alt_text = if alt.is_empty() { None } else { Some(alt) };
                return Some((id, LinkSpan { target, alt_text }));
            }
        }
        cur = node.parent;
        depth += 1;
    }
    None
}

/// CSS 2.1 §10.8.1: return the offset from an inline-block's top edge to
/// the baseline used for `vertical-align: baseline` (the baseline of the
/// *last* line box inside). Returns `None` when no in-flow baseline is
/// available, in which case the caller falls back to the bottom margin
/// edge (zero `baseline_shift`).
///
/// Drawables-aware baseline lookup. Inline-box content is represented by an
/// `InlineBoxPlaceholder` carrying only `node_id`, so there is
/// no trait tree to walk. Read the baseline from `out.paragraphs[node_id]`
/// (the inline-root case) or recurse into the node's Taffy children
/// (flex / grid / ordinary block) to find the last in-flow descendant that
/// contributes a baseline.
///
/// Returns `None` when:
/// - the inline-block has `overflow: clip|hidden|scroll|auto` (the spec
///   fallback),
/// - no descendant contributes a CSS line baseline (a leaf `<img>` /
///   `<svg>` / `<canvas>` inline-box).
pub(super) fn inline_box_baseline_offset_from_drawables(
    doc: &BaseDocument,
    out: &crate::drawables::Drawables,
    node_id: usize,
) -> Option<crate::units::Pt> {
    if let Some(block) = out.block_styles.get(&node_id)
        && block.style.has_overflow_clip()
    {
        return None;
    }
    pageable_last_baseline_from_drawables(doc, out, node_id, 0)
}

/// Recursive worker for `inline_box_baseline_offset_from_drawables`.
/// Walks the block's child list in REVERSE, deriving children from
/// `node.layout_children` / `node.children` (Taffy DOM). `top_inset` of
/// each container adds its own `border-top + padding-top`; child layout
/// `location.y` adds the child's offset within the container; the
/// recursive call returns the inner baseline relative to the child's top
/// edge.
fn pageable_last_baseline_from_drawables(
    doc: &BaseDocument,
    out: &crate::drawables::Drawables,
    node_id: usize,
    depth: usize,
) -> Option<crate::units::Pt> {
    if depth >= MAX_DOM_DEPTH {
        return None;
    }
    // 1) If this node has a paragraph entry (inline-root), use the last
    //    line's baseline + the node's top_inset (border + padding).
    if let Some(para) = out.paragraphs.get(&node_id) {
        if para.sideways.is_some() { return None; }
        let top_inset = out
            .block_styles
            .get(&node_id)
            .map(|b| b.style.border_widths[0] + b.style.padding[0])
            .unwrap_or(crate::units::Pt::ZERO);
        if let Some(line) = para.lines.last() {
            return Some(top_inset + line.baseline);
        }
    }
    // 2) Otherwise walk DOM children in REVERSE. Use Blitz's
    //    `layout_children` when available so anonymous block wrappers
    //    around inline-level siblings are visited correctly.
    let node = doc.get_node(node_id)?;
    // A table's flattened cell list is not a block flow. Without
    // an exported table baseline retain the measured atomic box.
    if node.flags.is_table_root() { return None; }
    let layout_children_borrow = node.layout_children.borrow();
    // An explicit `Some([])` from Blitz means "no in-flow children" and is
    // authoritative — fall back to `node.children` only when Blitz has not
    // populated `layout_children` at all. Otherwise an inline-block whose
    // only descendants are absolutely-positioned would walk those out-of-flow
    // nodes here and report a bogus baseline.
    let walk_children: &[usize] = layout_children_borrow.as_deref().unwrap_or(&node.children);
    for &child_id in walk_children.iter().rev() {
        let Some(child) = doc.get_node(child_id) else {
            continue;
        };
        if let Some(inner) = pageable_last_baseline_from_drawables(doc, out, child_id, depth + 1) {
            // Child y inside this container, in PDF pt. The child
            // recursively returns its inner baseline relative to its
            // own top edge; the container's own `top_inset` is folded
            // in by branch (1) above.
            return Some(child.final_layout.location.y.as_px().in_pt() + inner);
        }
    }
    None
}

/// Recursively convert the Blitz node referenced by a Parley `InlineBox.id`.
///
/// Returns `Some(node_id)` for normal inline boxes so that
/// `paragraph::draw_shaped_lines` can look up the content's geometry /
/// drawables entry and dispatch it through
/// `render::dispatch_inline_box_content`. Returns `None` for
/// absolutely-positioned pseudos — those are re-emitted by
/// `walk_absolute_pseudo_children` at the CSS-correct position and must
/// not be dispatched via the inline-box path.
///
/// The side-effect call to `convert_node` registers the inline-box subtree
/// into `out` so the v2 dispatcher can find it.
fn convert_inline_box_node(
    doc: &BaseDocument,
    node_id: usize,
    ctx: &mut ConvertContext<'_>,
    depth: usize,
    out: &mut crate::drawables::Drawables,
) -> Option<usize> {
    // Suppress the rendering path for absolutely-positioned pseudos that
    // Blitz routes through Parley's inline layout — they are re-emitted by
    // `walk_absolute_pseudo_children` at the CSS-correct position. Letting
    // them register here would double-paint via the inline-box dispatch.
    // Returning `None` causes `paragraph::draw_shaped_lines` to skip the
    // inline-box dispatch for this item.
    if let Some(node) = doc.get_node(node_id) {
        if positioned::is_absolutely_positioned(node) && is_pseudo_node(doc, node) {
            return None;
        }
    }
    convert_node(doc, node_id, ctx, depth + 1, out);
    Some(node_id)
}

/// Extract a `ParagraphRender` from an inline root node. The caller
/// (`try_convert` above, or `list_item::build_list_item_body`) consumes
/// the returned paragraph and inserts a `ParagraphEntry` into `out`. We
/// keep returning `Option<ParagraphRender>` instead of writing into `out`
/// here so callers can inject pseudo images / list markers BEFORE
/// committing the entry — the pre-PR-8i interface in that respect.
///
/// The `out` parameter still flows through because inline-box recursion
/// registers its subtree directly into `out` via `convert_node`. After the
/// recursion completes we record `inline_box_subtree_skip` /
/// `inline_box_subtree_descendants` so the v2 dispatcher knows to defer
/// dispatch to the paragraph render path.
pub(crate) fn extract_paragraph(
    doc: &BaseDocument,
    node: &Node,
    ctx: &mut ConvertContext<'_>,
    depth: usize,
    out: &mut crate::drawables::Drawables,
) -> Option<ParagraphRender> {
    extract_into(doc, node, ctx, depth, out, Vec::new())
}

pub(crate) fn cell_middle(
    node: &Node,
    geometry: Option<&crate::pagination_layout::PaginationGeometry>,
    text_height: f32,
) -> f32 {
    let raw = &node.unrounded_layout;
    let snap = &node.final_layout;
    let mut middle = 0.0;
    if node
        .element_data()
        .is_some_and(|e| matches!(e.name.local.as_ref(), "td" | "th"))
        && !geometry.is_some_and(|g| !g.is_repeat && g.fragments.len() > 1)
        && node.primary_styles().is_some_and(|s| {
            matches!(
                s.clone_vertical_align(),
                ::style::values::generics::box_::VerticalAlign::Keyword(
                    ::style::values::generics::box_::VerticalAlignKeyword::Middle
                )
            )
        })
    {
        let height = geometry
            .and_then(|g| g.fragments.first())
            .map(|f| f.height.to_f32())
            .filter(|&h| h > snap.size.height)
            .unwrap_or(raw.size.height);
        let inner =
            height - raw.padding.top - raw.padding.bottom - raw.border.top - raw.border.bottom;
        middle = ((inner - text_height) * 0.5).max(0.0);
    }
    middle
}

// A single continued row has a page-local dy and no preceding line.
// Keep the original order of operations when adding the fractional inset.
pub(crate) fn cell_baseline(
    node: &Node,
    baseline: f32,
    middle: f32,
    dy: f32,
    phase: f32,
    y: f32,
) -> crate::units::Pt {
    cell_row_baseline(node, dy, phase, y).offset(baseline, middle)
}

#[derive(Clone, Copy)]
pub(crate) struct CellRowBaseline {
    dy: f32,
    phase: f32,
    snap: f32,
}

impl CellRowBaseline {
    pub(crate) fn offset(self, baseline: f32, middle: f32) -> crate::units::Pt {
        let shift = (self.dy + middle + self.phase + 0.5).floor();
        (baseline + shift + self.snap).as_px().in_pt()
    }
}

// Shared by cells whose row extent and top insets were validated together.
// Preserve the addition order through the per-cell vertical alignment.
pub(crate) fn cell_row_baseline(
    node: &Node,
    mut dy: f32,
    phase: f32,
    y: f32,
) -> CellRowBaseline {
    let raw = &node.unrounded_layout;
    let snap = &node.final_layout;
    dy +=
        (raw.padding.top * 64.).trunc() / 64. + raw.border.top - snap.padding.top - snap.border.top;
    CellRowBaseline { dy, phase, snap: y.round() - y }
}

/// A streamed row has already been painted before the slot is reused.
/// Recycle storage only, re-evaluating geometry and paint state on every use.
pub(crate) fn extract_into(
    doc: &BaseDocument,
    node: &Node,
    ctx: &mut ConvertContext<'_>,
    depth: usize,
    out: &mut crate::drawables::Drawables,
    mut shaped_lines: Vec<ShapedLine>,
) -> Option<ParagraphRender> {
    let elem_data = node.element_data()?;
    let text_layout = elem_data.inline_layout_data.as_ref()?;

    let parley_layout = &text_layout.layout;
    // Recover the subpixel origin for text without moving snapped borders.
    let unit = |v: f32| (v * 64.0).trunc() / 64.0;
    let mut dx = doc.print_offset.0 - doc.print_offset.0.round();
    let mut dy = 0.0;
    // Right-aligned A4 sheets have a fractional print origin independent
    // of their truncated CSS width. Positioned descendants also inherit
    // the containing sheet origin before resolving their own insets.
    let rtl_sheet = out.print_origin_x != 0.0;
    let mut needs_origin = rtl_sheet;
    let geometry = ctx.pagination_geometry.get(&node.id);
    let phase = if ctx.running_store.baseline_phase.is_empty() { 0. } else {
        geometry.and_then(|g|g.fragments.first())
            .and_then(|f|ctx.running_store.baseline_phase.get(f.page_index as usize)).copied().unwrap_or(0.)
    };
    // A fractional flow cursor survives through fragmentation. Its whole
    // pixel part is already present in final_layout. Snap the physical
    // text origin only, without changing the next fragment's coordinates.
    let origin_adjust = geometry.and_then(|g| g.fragments.first())
        .map(|f| f.y.to_f32()).filter(|y| y.fract() != 0.
            && !node.flags.has_sideways_text() && parley_layout.inline_boxes().is_empty()
            && !positioned::is_absolutely_positioned(node))
        .map_or(0., |y| y.round() - y);
    let continuation = geometry
        .is_some_and(|g| g.fragments.first().is_some_and(|f| f.page_index > 0));
    // A cloned repeating band is a complete box. Its first line
    // does not inherit the split wrapper's first-letter reset.
    let repeated = geometry.is_some_and(|g|g.is_repeat);
    let reset_letter = ctx.running_store.paged_js && continuation
        && node.collapsed_borders.is_none() && !positioned::is_absolutely_positioned(node)
        && node.parent.and_then(|i|doc.get_node(i)).is_some_and(|parent|{
            let resumed=|id|ctx.pagination_geometry.get(&id).zip(geometry)
                .is_some_and(|(p,g)|p.is_split() && p.fragments[0].page_index < g.fragments[0].page_index);
            resumed(parent.id) || (parent.parent.is_some_and(resumed) &&
                parent.children.iter().find(|&&id|doc.get_node(id).is_some_and(|n|n.final_layout.size.height>0.))==Some(&node.id))
        });
    let mut cursor = Some(node);
    while let Some(n) = cursor {
        let mut x = if rtl_sheet && n.collapsed_borders.is_some() {
            (n.unrounded_layout.location.x * 64.0).round() / 64.0
        } else { unit(n.unrounded_layout.location.x) };
        if needs_origin {
            let sheet_width = 210.0_f32 * 96.0 / 25.4;
            if x == 0.0 && n.unrounded_layout.size.width == unit(sheet_width) {
                x += out.print_origin_x - (unit(sheet_width) - sheet_width.round());
                needs_origin = false;
            }
        }
        if x != n.unrounded_layout.location.x && !rtl_sheet
            && n.layout_parent.get().and_then(|p| doc.get_node(p)).is_some_and(|p| p.flags.is_inline_root())
            && !positioned::is_absolutely_positioned(n)
        {
            // A logical inline advance is rounded up to the next LayoutUnit.
            x = (n.unrounded_layout.location.x * 64.).ceil() / 64.;
        }
        dx += x - n.final_layout.location.x;
        let y = unit(n.unrounded_layout.location.y);
        // A child starting at a continuation's content origin has no
        // fractional offset left over from the pages before this one.
        let fresh = continuation && y != 0.0 && ctx.pagination_geometry.get(&n.id).is_some_and(|g| {
            let [f] = g.fragments.as_slice() else { return false };
            f.page_index > 0 && n.layout_parent.get()
                .and_then(|id| ctx.pagination_geometry.get(&id))
                .is_some_and(|parent| parent.fragments.len() > 1 && parent.fragments.iter()
                    .any(|p| p.page_index == f.page_index && p.y == f.y))
        });
        if !fresh {
            dy += y - n.final_layout.location.y;
        }
        cursor = n.layout_parent.get().and_then(|id| doc.get_node(id));
    }
    if needs_origin && !ctx.running_store.paged_js
        && doc.root_element().unrounded_layout.size.width == (210.0_f32 * 96.0 / 25.4).round()
    {
        dx += out.print_origin_x;
    }
    // A direct column child already has the physical page's snap.
    // Stitched ancestor offsets must not shift this baseline again.
    if continuation && node.unrounded_layout.location.y.fract() != 0.
        && node.layout_parent.get().and_then(|id|doc.get_node(id))
            .is_some_and(crate::blitz_adapter::is_multicol_container)
    {
        dy = 0.;
    }
    if let Some(&page_local_dy) = out.cell_y.get(&node.id) {
        dy = page_local_dy;
    }
    if let Some((parent, page, end, local_end)) = out.continued_table_end
        && node.layout_parent.get() == parent
        && let Some(geom) = ctx.pagination_geometry.get(&node.id)
        && geom.fragments.len() == 1 && geom.fragments[0].page_index == page
    {
        let offset = local_end + (node.unrounded_layout.location.y - end) - geom.fragments[0].y.to_f32();
        if offset.abs() < 1.0 { dy = offset; }
    }
    let raw = &node.unrounded_layout;
    let snap = &node.final_layout;
    // Retain the page-local remainder for centered cells and
    // nested baseline groups. Two independently rounded edges can
    // differ from their common unsnapped origin by one pixel.
    let local_origin = geometry.filter(|g| g.local_y.is_finite());
    if let Some(g) = local_origin && let [fragment] = g.fragments.as_slice() && !g.is_repeat {
        let relative = g.local_y - fragment.y.to_f32();
        let centered_cell = node.collapsed_borders.is_some() && relative.abs() <= 1.;
        if centered_cell || g.moved_box().is_some() || node.layout_parent.get().and_then(|p| doc.get_node(p)).is_some_and(|p|
            p.style.display == taffy::Display::Flex && p.style.align_items == Some(taffy::AlignItems::Baseline)
                && p.layout_parent.get().and_then(|a| doc.get_node(a)).is_some_and(|n| n.flags.is_inline_root()))
        {
            dy = relative;
        }
    }
    let local_origin = local_origin.map(|g| g.local_y);
    dx += unit(raw.padding.left) + raw.border.left - snap.padding.left - snap.border.left;
    dy += unit(raw.padding.top) + raw.border.top - snap.padding.top - snap.border.top;
    let middle = cell_middle(node, geometry, parley_layout.height());
    // Materialize the paragraph text as `Arc<str>` once so each `ShapedGlyphRun`
    // stores a cheap Arc bump instead of a full String clone. All runs of a
    // paragraph share the same buffer; Blitz owns the original `String` and
    // drops it with the DOM, so we can't borrow.
    let text: Arc<str> = Arc::from(text_layout.text.as_str());

    let mut recycled = shaped_lines.pop().map(|line| line.items);
    shaped_lines.clear();
    shaped_lines.reserve_exact(parley_layout.len());
    let mut accumulated_line_top = crate::units::Pt::ZERO;

    let ascii = text.is_ascii();
    let isolates = !rtl_sheet && !ascii && text.contains(['\u{2066}', '\u{2067}', '\u{2068}']);
    let clamp = ctx.column_styles.get(&node.id).and_then(|s| s.line_paint);
    let text_ellipsis = !parley_layout.is_rtl() && !node.flags.has_sideways_text()
        && matches!(node.style.overflow.x, taffy::Overflow::Hidden | taffy::Overflow::Clip)
        && node.primary_styles().is_some_and(|s| matches!(s.clone_text_overflow().second,
            ::style::values::specified::text::TextOverflowSide::Ellipsis));
    // Negative leading can leave glyph ink below the last line box.
    // The next static block's decorations paint before this foreground,
    // including when the inline root is a normal-flow flex or grid item.
    let spills = node.style.overflow.y == taffy::Overflow::Visible
        && parley_layout.lines().last().is_some_and(|l| l.metrics().leading < 0.);
    if spills || clamp.is_some_and(|(_,hidden)| !hidden) {
        use ::style::properties::longhands::position::computed_value::T as Pos;
        let mut owner = node;
        if spills && let Some(parent) = node.layout_parent.get().and_then(|id|doc.get_node(id))
            && matches!(parent.style.display, taffy::Display::Grid | taffy::Display::Flex)
            && !parent.flags.is_table_root() && parent.style.overflow.y == taffy::Overflow::Visible
        { owner = parent; }
        if let Some(parent) = node.layout_parent.get().and_then(|id| doc.get_node(id))
            && ctx.column_styles.get(&parent.id).is_some_and(|s| s.legacy_box == Some(true))
        { owner = parent; }
        if let Some(container) = owner.layout_parent.get().and_then(|id| doc.get_node(id))
            && container.style.display == taffy::Display::Block
            && let Some(ids) = container.layout_children.borrow().as_deref()
            && let Some([_, next]) = ids.windows(2).find(|pair|pair[0] == owner.id)
            && let Some(sibling) = doc.get_node(*next)
            && [owner, node, sibling].iter().all(|n| n.primary_styles().is_some_and(|s|
                matches!(s.get_box().clone_position(),Pos::Static))
                && !crate::blitz_adapter::node_is_floating(n))
        {
            out.visible_overflow.push((node.id, sibling.id));
        }
    }
    // Retain scratch capacity only for the lifetime of this paragraph.
    let mut shifts = Vec::new();
    for (index, line) in parley_layout.lines().enumerate() {
        if clamp.is_some_and(|(n, hidden)| hidden && index >= n) { break; }
        let metrics = line.metrics();
        let mut items = recycled.take().unwrap_or_default();
        let mut pool = match items.pop() {
            Some(LineItem::Text(t)) => Some(t.glyphs),
            _ => None,
        };
        items.clear();
        items.reserve_exact(line.len());
        // In a rotated run the inline advance maps to physical Y.
        // Keep its snapped origin and apply fractional X across the baseline.
        let mut line_dx = if node.flags.has_sideways_text() { 0. } else { dx };
        // Quantize the width of each directional span independently. Keep
        // individual glyphs fractional and exclude hanging wrap spaces.
        // A preserved terminal space is part of the final directional
        // span. Only a soft wrap produces a hanging separator.
        let terminal_space = rtl_sheet && metrics.trailing_whitespace > 0.
            && line.break_reason() == parley::layout::BreakReason::None;
        // A counter and surrounding literal text can share a shaping run.
        // Blink measures them as separate inline items before alignment.
        let generated_items = ctx.running_store.generated_margin && !rtl_sheet
            && !parley_layout.is_rtl() && metrics.trailing_whitespace == 0.
            && line.runs().nth(1).is_none();
        let mut item_padding = 0.;
        shifts.clear();
        // Parley uses a negative start offset when an RTL line overflows.
        // It still aligns to the content edge. Round the directional span
        // just as for positive free space, without snapping glyph advances.
        let rtl_overflow = parley_layout.is_rtl() && metrics.offset < 0.
            && metrics.trailing_whitespace == 0. && !node.flags.has_sideways_text()
            && (metrics.offset + metrics.advance - (raw.size.width - raw.padding.left
                - raw.padding.right - raw.border.left - raw.border.right)).abs() < 1. / 64.;
        if rtl_sheet || rtl_overflow || metrics.offset > 0.0 || line.runs().nth(1).is_some()
            || (parley_layout.is_rtl() && metrics.trailing_whitespace > 0. && metrics.offset < 0.) {
            let mut total = 0.0;
            let mut extra = 0.0;
            let mut direction = None;
            let mut width = 0.0;
            let padding = |v: f32| (v * 64.0).ceil() / 64.0 - v;
            let mut first_space = 0.0;
            let mut previous_end = None;
            for run in line.runs() {
                let rtl = run.is_rtl();
                let style_id = if rtl_sheet { None } else { run.get(0).map(|c| c.first_style().brush.id) };
                // Reordering can put runs with the same direction but
                // different embedding levels next to one another.
                let range = run.text_range();
                let disjoint = rtl_sheet && previous_end.is_some_and(|end|
                    end != if rtl { range.end } else { range.start });
                previous_end = Some(if rtl { range.start } else { range.end });
                if isolates || disjoint || direction != Some((rtl, style_id)) {
                    extra += padding(width);
                    width = 0.0;
                    direction = Some((rtl, style_id));
                }
                if extra != 0.0 {
                    shifts.resize(run.index() + 1, 0.0);
                    shifts[run.index()] = extra;
                }
                let mut advance = run.advance();
                if !terminal_space && run.text_range().end == line.text_range().end && metrics.trailing_whitespace > 0.0 {
                    advance -= metrics.trailing_whitespace;
                    if rtl { first_space = metrics.trailing_whitespace; }
                }
                width += advance;
                total += advance;
            }
            // Alignment already excluded kerning with the hanging space.
            // Recover the same visible width before ceiling the terminal
            // span. Otherwise the removed kern also shifts the right edge.
            total += metrics.hanging_delta;
            width += metrics.hanging_delta;
            extra += padding(width);
            if generated_items {
                extra = line.items().map(|item| match item {
                    parley::PositionedLayoutItem::GlyphRun(g) => padding(g.advance()),
                    _ => 0.,
                }).sum();
            }
            // A soft wrap can leave a hanging space on the left of
            // a right-aligned line even on a left-to-right page.
            let hanging_right = (rtl_sheet || parley_layout.is_rtl()) && first_space > 0. && metrics.offset < 0.
                && metrics.offset + first_space > 0.;
            if metrics.offset > 0.0 || hanging_right || rtl_overflow {
                // Adding the ink width back to the alignment offset in f32
                // can overshoot an exact 1/64 boundary by one ULP. Recover
                // the available edge only when it round-trips within the
                // error of these additions. Keep authored offsets otherwise.
                let computed = metrics.offset + first_space + total;
                let available = raw.size.width - raw.padding.left - raw.padding.right
                    - raw.border.left - raw.border.right;
                let free = if (computed - available).abs() <= 2. * f32::EPSILON * available.abs() {
                    available
                } else { computed };
                // A small negative offset can also fit the center-alignment
                // tolerance. Overflow in RTL is always right aligned here.
                if !rtl_overflow && !rtl_sheet && (2.0 * metrics.offset + total - (raw.size.width - raw.padding.left - raw.padding.right)).abs() < 0.1 {
                    line_dx += unit(metrics.offset - extra * 0.5 + 0.0001) - metrics.offset;
                } else {
                    let right = if rtl_sheet { (free * 64.0).round() } else { (free * 64.0 - 0.001).ceil() };
                    line_dx += right / 64.0 - total - extra - first_space - metrics.offset;
                }
            }
        }
        if metrics.offset>0. && metrics.trailing_whitespace>0. && !rtl_sheet && !parley_layout.is_rtl() {
            let close = line.runs().filter_map(|r| r.visual_clusters().find_map(|c| {
                let css = doc.get_node(c.first_style().brush.id)?.primary_styles()?;
                let pad = css.get_padding().padding_right.0.to_length().map_or(0.,|l|l.px());
                (pad > 0.).then_some(pad)
            })).last().unwrap_or(0.);
            if close>0. && metrics.advance>raw.size.width {
                line_dx = dx - metrics.offset;
            }
        }
        // An LTR island may have multiple style fragments in a single
        // shaped run. Fit the fragments as logical inline items, without
        // quantizing any glyph advances within them.
        let right = metrics.offset + metrics.advance - metrics.trailing_whitespace;
        let content_width = raw.size.width - raw.padding.left - raw.padding.right
            - raw.border.left - raw.border.right;
        let mut island_x = None;
        if parley_layout.is_rtl() && !node.flags.has_sideways_text()
            && (right - content_width).abs() < 1./64.
            && line.runs().all(|r| !r.is_rtl())
        {
            let mut sum = 0.;
            let mut visible = 0.;
            for item in line.items() {
                if let parley::PositionedLayoutItem::GlyphRun(g) = item {
                    let a = g.advance();
                    let trailing = if g.run().text_range().end == line.text_range().end
                        && g.glyphs().last().is_some_and(|g| g.advance == metrics.trailing_whitespace)
                    { metrics.trailing_whitespace } else { 0. };
                    sum += ((a - trailing)*64.).ceil()/64.;
                    visible += a;
                }
            }
            if (visible - metrics.advance).abs() < 0.001 {
                // Preserve the alignment edge selected above. The grid
                // track can still be fractional at the line boundary.
                let edge = if rtl_sheet { (right*64.).round() } else { (right*64. - 0.001).ceil() };
                island_x = Some(dx + edge/64. - sum);
            }
        }
        for item in line.items() {
            match item {
                parley::PositionedLayoutItem::GlyphRun(glyph_run) => {
                    let run = glyph_run.run();
                    let font_ref = run.font();
                    let font_index = font_ref.index;
                    let font_arc = ctx.get_or_insert_font(font_ref);
                    let font_size_parley = run.font_size();
                    let font_size = font_size_parley.as_px().in_pt();

                    let brush = &glyph_run.style().brush;
                    let color = get_text_color(doc, brush.id);
                    let mut decoration = get_text_decoration(doc, brush.id);
                    if !decoration.line.is_none() {
                        let local_y = accumulated_line_top.to_f32() / 0.75 + middle;
                        let flow_y = local_origin
                            .map_or(dy, |y| y + unit(raw.padding.top) + raw.border.top) + local_y;
                        decoration.baseline_fraction = flow_y - (flow_y + 0.5).floor();
                    }
                    let link = ctx.link_cache.lookup(doc, brush.id);

                    // Use Parley's actual style window. Traverse each cluster
                    // with its glyphs once, retaining the full ligature range.
                    let window = glyph_run.glyph_range();
                    let mut glyphs = pool.take().unwrap_or_default();
                    glyphs.clear();
                    glyphs.reserve_exact(window.len());
                    // The pool is also Krilla's input slice. Skip the visual
                    // cluster iterator and temporary Parley glyphs for plain runs.
                    if !(ascii && glyph_run.style().baseline_shift == 0.
                        && run.visit_inline_glyphs(window.clone(), |id, advance, x, text_range| {
                            glyphs.push(ShapedGlyph {
                                id,
                                x_advance: ShapedGlyph::normalize_by_font_size(advance, font_size_parley),
                                x_offset: ShapedGlyph::normalize_by_font_size(x, font_size_parley),
                                y_offset: 0.,
                                text_range,
                            });
                        }))
                    {
                        glyphs.clear();
                        let annotated = run
                            .visual_clusters()
                            .flat_map(|cluster| {
                                let mut r = cluster.text_range();
                                if cluster.is_ligature_start() {
                                    // Parley attaches the glyph to the first visual
                                    // component. Map every logical byte for copy/search.
                                    let mut next = cluster.next_visual();
                                    while let Some(part) = next.filter(|c| c.is_ligature_continuation()) {
                                        let bytes = part.text_range();
                                        if bytes.start != r.end && bytes.end != r.start { break; }
                                        r.start = r.start.min(bytes.start);
                                        r.end = r.end.max(bytes.end);
                                        next = part.next_visual();
                                    }
                                }
                                cluster.glyphs().map(move |g| (r.clone(), g))
                            })
                            .skip(window.start).take(window.len());


                        for (text_range, g) in annotated {
                            // Isolation markers convey direction to Parley only.
                            // Avoid adding invisible controls to copied phone numbers.
                            if g.advance == 0.0 && matches!(text.get(text_range.clone()),
                                Some("\u{2066}" | "\u{2067}" | "\u{2068}" | "\u{2069}"))
                            {
                                continue;
                            }
                            glyphs.push(ShapedGlyph {
                                id: g.id,
                                x_advance: ShapedGlyph::normalize_by_font_size(
                                    g.advance,
                                    font_size_parley,
                                ),
                                x_offset: ShapedGlyph::normalize_by_font_size(g.x, font_size_parley),
                                y_offset: ShapedGlyph::normalize_by_font_size(
                                    g.y - glyph_run.style().baseline_shift, font_size_parley,
                                ),
                                text_range,
                            });
                        }

                    }

                    // The generated sheet resets ::first-letter on direct
                    // children of continued boxes. Even when all properties
                    // inherit, the letter ends its own inline fragment.
                    if reset_letter && index==0 && metrics.offset==0.
                        && glyph_run.offset()==0. && !run.is_rtl() && glyphs.len()>1 && font_size_parley>0.
                        && glyphs[0].text_range.len()==1
                    {
                        let a=glyphs[0].x_advance*font_size_parley;
                        let snapped = (a * 64.).ceil() / 64. / font_size_parley;
                        if repeated {
                            out.split_initials.insert(node.id, snapped);
                        } else {
                            glyphs[0].x_advance = snapped;
                        }
                    }
                    // Test the inline-end ink edge, including the side bearing.
                    // Rotation maps the inline axis to physical Y.
                    let sideways = node.flags.has_sideways_text();
                    let overflow = if sideways { node.style.overflow.y } else { node.style.overflow.x };
                    if matches!(overflow, taffy::Overflow::Hidden | taffy::Overflow::Clip)
                        && decoration.line.is_none() && link.is_none()
                        && !run.is_rtl() && !run.synthesis().any() && run.normalized_coords().is_empty()
                        && glyphs.len() > 1
                    {
                        let end = if sideways {
                            snap.size.height - snap.border.top - snap.border.bottom - snap.padding.top
                        } else {
                            snap.size.width - snap.border.left - snap.border.right - snap.padding.left
                        };
                        let mut pen = glyph_run.offset() + line_dx + shifts.get(run.index()).copied().unwrap_or(0.)
                            + glyph_run.advance();
                        if end > 0. && pen > end
                            && let Ok(font) = skrifa::FontRef::from_index(&font_arc, font_index)
                        {
                            use skrifa::MetadataProvider;
                            let metrics = font.glyph_metrics(skrifa::instance::Size::new(font_size_parley),
                                skrifa::instance::LocationRef::default());
                            while let Some(last) = glyphs.last() {
                                pen -= last.x_advance * font_size_parley;
                                if glyphs.len() == 1
                                    || glyphs[glyphs.len()-2].text_range == last.text_range
                                    || metrics.bounds(skrifa::GlyphId::new(last.id)).is_none_or(|b|
                                        pen + last.x_offset * font_size_parley + b.x_min <= end)
                                { break; }
                                glyphs.pop();
                            }
                        }
                    }
                    if !glyphs.is_empty() {
                        let mut run_text = Arc::clone(&text);
                        // Detached marks can share a cluster with their base.
                        // The writer replaces these runs from the original
                        // source. Unicode Alphabetic also includes vowel marks,
                        // so reversing their scalars here would corrupt them.
                        if run.is_rtl() && !glyphs.windows(2).any(|w| w[0].text_range == w[1].text_range) {
                            // A ligature maps several characters to a single PDF
                            // glyph. Readers reverse the whole visual RTL span.
                            let mut visual = None;
                            for glyph in &glyphs {
                                let r = glyph.text_range.clone();
                                let s = &text[r.clone()];
                                if s.chars().nth(1).is_some() && s.chars().all(|c| c.is_alphabetic()) {
                                    visual.get_or_insert_with(|| text.to_string())
                                        .replace_range(r, &s.chars().rev().collect::<String>());
                                }
                            }
                            if let Some(mapped) = visual {
                                run_text = Arc::from(mapped);
                            }
                        }
                        let mut run_x = glyph_run.offset() + line_dx + shifts.get(run.index()).copied().unwrap_or(0.0);
                        if !rtl_sheet && !run.is_rtl() && !node.flags.has_sideways_text() {
                            // Adjacent style fragments in the same shaped
                            // run have independent 1/64 px inline advances.
                            if generated_items {
                                run_x += item_padding;
                                let advance = glyph_run.advance();
                                item_padding += (advance * 64.).ceil() / 64. - advance;
                            } else if glyph_run.glyph_range().start>0 && glyph_run.offset()>0. && metrics.offset==0.
                                && (ctx.running_store.generated_margin
                                    || glyphs.first().is_some_and(|g| g.x_offset > 0.)
                                    || node.children.iter().any(|&id| doc.get_node(id).is_some_and(|child|
                                        child.children.is_empty() && child.element_data().is_some() && !positioned::is_absolutely_positioned(child)))) {
                                run_x += (glyph_run.offset()*64.).ceil()/64. - glyph_run.offset();
                            }
                            if brush.id != node.id && let Some(n)=doc.get_node(brush.id)
                                && let Some(css) = n.primary_styles() {
                                let bd = css.get_border();
                                let l = bd.border_left_width.to_f32_px();
                                let r = bd.border_right_width.to_f32_px();
                                let bg = css.clone_background_color().resolve_to_absolute(&css.clone_color());
                                let frame = l > 0. && r == l && bd.border_top_width.to_f32_px() == l
                                    && bd.border_bottom_width.to_f32_px() == l
                                    && bd.border_top_color == bd.border_left_color
                                    && bd.border_right_color == bd.border_left_color
                                    && bd.border_bottom_color == bd.border_left_color
                                    && [css.clone_border_top_style(), css.clone_border_left_style(),
                                        css.clone_border_right_style(), css.clone_border_bottom_style()]
                                        .iter().all(|s| *s == ::style::values::specified::BorderStyle::Solid);
                                if !bg.is_transparent() && ((l == 0. && r == 0.) || frame)
                                    && font_size_parley > 0. && !run.is_rtl()
                                    && !glyphs.iter().all(|g| text[g.text_range.clone()].trim().is_empty())
                                    && css.clone_display().outside() == ::style::values::specified::box_::DisplayOutside::Inline && css.clone_display().inside() == ::style::values::specified::box_::DisplayInside::Flow
                                    && let [leaf] = n.children.as_slice()
                                    && doc.get_node(*leaf).is_some_and(|n| n.text_data().is_some())
                                    && let Some(pt) = css.get_padding().padding_top.0.to_length()
                                    && let Some(pb) = css.get_padding().padding_bottom.0.to_length()
                                {
                                    let pad = |x:f32| (x * 64.).floor() / 64.;
                                    // Snap the inline box around the font metrics
                                    // and padding. Keep the glyph origin relative
                                    // to that box, including its fractional inset.
                                    let inset = l + pad(pt.px()) + run.metrics().ascent.round();
                                    let below = l + pad(pb.px()) + run.metrics().descent.round();
                                    let prior = accumulated_line_top.to_f32() / 0.75;
                                    let position = prior + dy + middle + phase;
                                    let delta = position - (position + 0.5).floor();
                                    let top = (delta - inset + 0.5).floor();
                                    let height = (delta + below + 0.5).floor() - top;
                                    let corner = css.clone_border_top_left_radius();
                                    let radius = if corner == css.clone_border_top_right_radius()
                                        && corner == css.clone_border_bottom_left_radius()
                                        && corner == css.clone_border_bottom_right_radius()
                                        && corner.0.width == corner.0.height {
                                        corner.0.width.0.to_length().map_or(0., |x| pad(x.px()))
                                    } else { 0. };
                                    let width = glyph_run.advance();
                                    decoration.paint = InlinePaint::Background {
                                        top, height, radius, width, color: super::style::absolute_to_rgba(bg),
                                        stroke: l, edge: if frame {super::style::absolute_to_rgba(
                                            bd.border_left_color.resolve_to_absolute(&css.clone_color()))} else {[0;4]},
                                    };
                                    let offset = (top + inset) / font_size_parley;
                                    for glyph in &mut glyphs { glyph.y_offset -= offset; }
                                }
                                if matches!(decoration.paint, InlinePaint::None) && (l>0. || r>0.) && (l==0. || css.clone_border_left_style()==::style::values::specified::BorderStyle::Solid)
                                    && (r==0. || css.clone_border_right_style()==::style::values::specified::BorderStyle::Solid)
                                    && bd.border_left_color.is_currentcolor() && bd.border_right_color.is_currentcolor() {
                                    let first = glyphs[0].x_offset*font_size_parley;
                                    let last = glyphs.last().unwrap();
                                    let trailing = (last.x_advance-last.x_offset)*font_size_parley;
                                    decoration.paint = InlinePaint::Edges([if first>=l {l} else {0.}, if trailing>=r {r} else {0.},0.], color);
                                }
                            } else if node.children.len()>1 && glyphs.last().unwrap().text_range.end < text.len()
                                && let [first,edge,..] = node.children.as_slice()
                                && doc.get_node(*first).and_then(|n|n.text_data()).is_some_and(|t|t.content.len()==glyphs.last().unwrap().text_range.end)
                                && let Some(n) = doc.get_node(*edge) && n.children.is_empty()
                                && let Some(css)=n.primary_styles()
                            {
                                let bd = css.get_border();
                                let w = bd.border_left_width.to_f32_px();
                                if w>0. && css.clone_border_left_style()==::style::values::specified::BorderStyle::Solid
                                    && bd.border_right_width.to_f32_px()==w && bd.border_top_width.to_f32_px()==w
                                    && bd.border_bottom_width.to_f32_px()==w {
                                    decoration.paint = InlinePaint::Edges([w,w,w], super::style::absolute_to_rgba(bd.border_left_color.resolve_to_absolute(&css.clone_color())));
                                }
                            }
                        }
                        if !decoration.line.is_none() && glyphs.iter().all(|g|text[g.text_range.clone()].trim().is_empty())
                            && metrics.trailing_whitespace>0. {
                            decoration.line = Default::default();
                        }
                        decoration.trim_space = !decoration.line.is_none()
                            && metrics.trailing_whitespace > 0.
                            && glyphs.last().is_some_and(|g| g.text_range.end == line.text_range().end
                                && &text[g.text_range.clone()] == " ");
                        if let Some(cursor) = &mut island_x {
                            let range = glyphs[0].text_range.start..glyphs.last().unwrap().text_range.end;
                            let (open, close) = parley_layout.rtl_fragment_edges(range.clone());
                            let trailing = if range.end == line.text_range().end {
                                metrics.trailing_whitespace
                            } else { 0. };
                            run_x = *cursor + close;
                            *cursor += ((glyph_run.advance() - trailing)*64.).ceil()/64.;
                            // Padding measured for fitting is outside the ink.
                            // Keep shaping offsets and remove only the two
                            // advances explicitly attributed to this fragment.
                            glyphs[0].x_offset -= open/font_size_parley;
                            glyphs[0].x_advance -= open/font_size_parley;
                            glyphs.last_mut().unwrap().x_advance -= close/font_size_parley;
                        }
                        // Line fitting attaches the closing inset to a collapsible
                        // separator. Resolve its real owner at the paint boundary.
                        if !rtl_sheet && !run.is_rtl() && brush.id == node.id
                            && glyph_run.glyph_range().start == 1 && metrics.offset == 0.
                            && let Some(LineItem::Text(prev)) = items.last()
                            && let [space] = prev.glyphs.as_slice()
                            && text.get(space.text_range.clone()) == Some(" ")
                            && space.text_range.end == glyphs[0].text_range.start
                            && let [span,tail] = node.children.as_slice()
                            && let Some(span) = doc.get_node(*span)
                            && let [child] = span.children.as_slice()
                            && let Some(inside) = doc.get_node(*child).and_then(|n| n.text_data())
                            && let Some(after) = doc.get_node(*tail).and_then(|n| n.text_data())
                            && let Some(css) = span.primary_styles()
                            && let Some((_,close)) = blitz_dom::inline_insets(&css)
                            && close > 0.
                        {
                            if inside.content.ends_with(char::is_whitespace) {
                                let advance = space.x_advance * font_size_parley;
                                run_x += (advance * 64.).ceil() / 64. - advance;
                            } else if after.content.starts_with(char::is_whitespace)
                                && prev.font_index == font_index && Arc::ptr_eq(&prev.font_data, &font_arc)
                                && prev.font_size == font_size && prev.link.is_none() && prev.decoration.line.is_none()
                            {
                                run_x = prev.x_offset.to_f32() / 0.75 + close;
                                let Some(LineItem::Text(mut prev)) = items.pop() else { unreachable!() };
                                let mut blank = prev.glyphs.pop().unwrap();
                                blank.x_advance -= close / font_size_parley;
                                glyphs.insert(0,blank);
                            }
                        }
                        // A script boundary can split a neutral space from
                        // the same-face LTR run it precedes. Preserve the
                        // font's own advance when the pens actually meet.
                        if cfg!(feature = "chrome-print") && !run.is_rtl() && link.is_none()
                            && decoration.line.is_none() && matches!(decoration.paint, InlinePaint::None)
                            && !decoration.trim_space && !glyphs.is_empty()
                            && let Some(LineItem::Text(prev)) = items.last()
                            && let [space] = prev.glyphs.as_slice()
                            && prev.link.is_none() && prev.decoration.line.is_none()
                            && matches!(prev.decoration.paint, InlinePaint::None) && !prev.decoration.trim_space
                            && prev.color == color && prev.font_size == font_size
                            && prev.font_index == font_index && Arc::ptr_eq(&prev.font_data, &font_arc)
                            && Arc::ptr_eq(&prev.text, &run_text)
                            && space.text_range.end == glyphs[0].text_range.start
                            && run_text.get(space.text_range.clone()) == Some(" ")
                            && space.x_offset == 0. && space.y_offset == 0.
                            && (prev.x_offset.to_f32()/0.75 + space.x_advance * font_size_parley - run_x).abs()
                                <= 2. * f32::EPSILON * run_x.abs()
                        {
                            run_x = prev.x_offset.to_f32()/0.75;
                            let Some(LineItem::Text(mut prev)) = items.pop() else { unreachable!() };
                            glyphs.insert(0, prev.glyphs.pop().unwrap());
                        }
                        // Hanging whitespace on an RTL line is visually
                        // first. Start the visible pen after that separator
                        // so the blank cannot shift later f32 pen rounding.
                        if cfg!(feature = "chrome-print") && run.is_rtl()
                            && !terminal_space && metrics.trailing_whitespace > 0. && glyphs.len() > 1
                            && link.is_none() && decoration.line.is_none()
                            && glyphs[0].text_range.end == line.text_range().end
                            && run_text.get(glyphs[0].text_range.clone()) == Some(" ")
                            && (glyphs[0].x_advance * font_size_parley - metrics.trailing_whitespace).abs() < 0.001
                        {
                            run_x += metrics.trailing_whitespace;
                            glyphs.remove(0);
                        }
                        // A reverse-direction separator may begin another
                        // script run while still sharing the preceding pen.
                        if cfg!(feature = "chrome-print") && run.is_rtl() && link.is_none()
                            && decoration.line.is_none() && matches!(decoration.paint, InlinePaint::None)
                            && !decoration.trim_space && glyphs.first().is_some_and(|g|
                                run_text.get(g.text_range.clone()) == Some(" "))
                            && let Some(LineItem::Text(prev)) = items.last_mut()
                            && prev.link.is_none() && prev.decoration.line.is_none()
                            && matches!(prev.decoration.paint, InlinePaint::None) && !prev.decoration.trim_space
                            && prev.color == color && prev.font_size == font_size
                            && prev.font_index == font_index && Arc::ptr_eq(&prev.font_data, &font_arc)
                            && Arc::ptr_eq(&prev.text, &run_text)
                            && prev.glyphs.last().is_some_and(|g| g.text_range.start == glyphs[0].text_range.end)
                            && (prev.x_offset.to_f32()/0.75 + prev.glyphs.iter()
                                .map(|g|g.x_advance*font_size_parley).sum::<f32>() - run_x).abs()
                                <= 4. * f32::EPSILON * run_x.abs()
                        {
                            prev.glyphs.extend(glyphs);
                            continue;
                        }
                        // A directional span starts on a layout-unit edge. The
                        // line offset and the width of the hanging separator
                        // can cancel with a few ulps of error on long lines.
                        if rtl_sheet && metrics.trailing_whitespace > 0. {
                            let edge = ((run_x - dx) * 64.).round() / 64. + dx;
                            if (edge - run_x).abs() <= (4. * f32::EPSILON * content_width).min(1. / 1024.) {
                                run_x = edge;
                            }
                        }
                        let run_x_offset = run_x.as_px().in_pt();
                        items.push(LineItem::Text(ShapedGlyphRun {
                            synthetic_italic: run.synthesis().is_fallback_skew() || run.synthesis().skew().is_some()
                                && !doc.get_node(brush.id).and_then(|n| n.primary_styles()).is_some_and(|s|
                                    s.custom_properties().inherited.get(&blitz_dom::Atom::from("foliwarp-font-synthesis-style"))
                                    .and_then(|v|v.as_universal()).is_some_and(|v|v.css.trim().eq_ignore_ascii_case("none"))),
                            font_data: font_arc,
                            font_index,
                            font_size,
                            color,
                            decoration,
                            glyphs,
                            text: run_text,
                            x_offset: run_x_offset,
                            link,
                        }));
                    }
                }
                parley::PositionedLayoutItem::InlineBox(positioned) => {
                    let node_id = positioned.id as usize;
                    if let Some(box_node) = doc.get_node(node_id) {
                        if positioned::is_absolutely_positioned(box_node)
                            && is_pseudo_node(doc, box_node)
                        {
                            continue;
                        }
                    }
                    // Mark before recursing so we can compute the inline-box
                    // descendant set for the v2 dispatcher's skip table.
                    let mark = out.draw_mark();
                    let cell_atom = node.collapsed_borders.is_some() && positioned.baseline.is_some()
                        && doc.get_node(node_id).is_some_and(|n| n.flags.is_inline_root()
                            && n.style.display == taffy::Display::Block
                            && !positioned::is_absolutely_positioned(n));
                    let atom_origin = dy + middle + positioned.y;
                    let atom_top = (atom_origin + 0.5).floor();
                    if cell_atom {
                        out.cell_y.insert(node_id, atom_origin - atom_top);
                    }
                    let content = convert_inline_box_node(doc, node_id, ctx, depth, out);
                    if cell_atom && let Some(entry) = out.block_styles.get_mut(&node_id)
                        && let Some(size) = entry.layout_size.as_mut() {
                        size.height = ((atom_origin + positioned.height + 0.5).floor() - atom_top).as_px().in_pt();
                    }
                    // Record the descendants the paragraph render path
                    // owns under its offset transform. Filter against
                    // already-recorded skip entries so nested inline-boxes
                    // don't double-register.
                    let descendants: Vec<crate::drawables::NodeId> = out
                        .drawn_since(mark)
                        .into_iter()
                        .filter(|id| *id != node_id)
                        .filter(|id| !out.inline_box_subtree_skip.contains(id))
                        .collect();
                    out.inline_box_subtree_skip.insert(node_id);
                    out.inline_box_subtree_skip
                        .extend(descendants.iter().copied());
                    out.inline_box_subtree_descendants
                        .insert(node_id, descendants);

                    let link = ctx.link_cache.lookup(doc, node_id);
                    let height = positioned.height.as_px().in_pt();
                    // Read baseline from `out` (Drawables). The Drawables-aware
                    // lookup queries `out.paragraphs[node_id]` (and
                    // `block_styles[node_id]` for top-inset) directly.
                    let baseline_shift = if positioned.baseline.is_some() {
                        crate::units::Pt::ZERO
                    } else {
                        inline_box_baseline_offset_from_drawables(doc, out, node_id)
                            .map(|bo| height - bo)
                            .unwrap_or(crate::units::Pt::ZERO)
                    };
                    // Resolve the page-local cell origin before placing an
                    // inline image. Snap ties toward the next physical pixel.
                    let placeholder = out.block_styles.get(&node_id)
                        .is_some_and(|entry| entry.style.empty_image_frame);
                    let local_image = placeholder || node.collapsed_borders.is_some()
                        && out.images.get(&node_id).is_some_and(|entry| entry.contain);
                    let iy = if cell_atom { atom_top - positioned.y } else if local_image { (dy + middle + 0.5).floor() } else { 0.0 };
                    let computed_y =
                        (positioned.y + iy).as_px().in_pt() - accumulated_line_top + baseline_shift;
                    let visible = doc
                        .get_node(node_id)
                        .map(super::style::extract_opacity_visible)
                        .map(|(_, v)| v)
                        .unwrap_or(true);
                    // Descendant text already recovers the atom's subpixel
                    // offset in dx. Anchor paint to the physical box once.
                    let x = if placeholder {
                        let image = &doc.get_node(node_id).unwrap().unrounded_layout;
                        let local_x = image.location.x - raw.padding.left - raw.border.left;
                        (dx + local_x + 0.5).floor()
                    } else if !rtl_sheet && doc.get_node(node_id).is_some_and(|n|
                        !positioned::is_absolutely_positioned(n)
                        && n.layout_children.borrow().as_ref().is_some_and(|c| !c.is_empty()))
                    {
                        // A following LTR text run starts after the same logical
                        // inline advance as the atom. Carry the fractional tail
                        // once without snapping the individual shaped glyphs.
                        if !parley_layout.is_rtl() && !node.flags.has_sideways_text()
                            && metrics.offset == 0. && positioned.x > 0.
                        {
                            line_dx = dx + ((positioned.x * 64.).ceil() / 64. - positioned.x);
                        }
                        (positioned.x + 0.5).floor()
                    } else if !rtl_sheet && !parley_layout.is_rtl() && !node.flags.has_sideways_text()
                        && doc.get_node(node_id).is_some_and(|n|
                        positioned::is_absolutely_positioned(n) && n.style.inset.left.is_auto()
                        && n.style.inset.right.is_auto())
                    {
                        // The marker occupies its enclosing inline edges. The
                        // static origin inside those edges was resolved by Blitz.
                        let left = doc.get_node(node_id).unwrap().unrounded_layout.location.x
                            - node.unrounded_layout.padding.left - node.unrounded_layout.border.left;
                        if positioned.x > 0. && metrics.offset == 0. {
                            // A terminal static position excludes collapsible
                            // space. The child's text already owns the
                            // fractional part of its raw origin.
                            let space = if text.ends_with(' ') && line.text_range().end==text.len() {
                                line.runs().last().and_then(|r|r.visual_clusters().last().map(|c|c.advance())).unwrap_or_default()
                            } else { 0. };
                            ((left-space)*64.).ceil()/64. - (left-left.round())
                        } else { left }
                    } else if !rtl_sheet && !node.flags.has_sideways_text()
                        && doc.get_node(node_id).is_some_and(|n| n.children.is_empty()
                            && !positioned::is_absolutely_positioned(n)
                            && n.element_data().is_some_and(|e| !matches!(e.name.local.as_ref(),
                                "img" | "svg" | "button" | "input" | "textarea" | "select"))
                            && n.style.display == taffy::Display::Block
                            && n.unrounded_layout.size.width.fract() == 0.
                            && n.primary_styles().is_some_and(|s|
                                s.get_box().transform.0.is_empty()
                                && !s.clone_background_color().resolve_to_absolute(&s.clone_color()).is_transparent()))
                    {
                        // A leaf's background starts on a physical edge,
                        // while the next glyph retains its logical advance.
                        (positioned.x + 0.5).floor()
                    } else { positioned.x };
                    let (x, computed_y) = if let Some(input) = doc.get_node(node_id)
                        .filter(|n|n.element_data().is_some_and(|e| e.name.local.as_ref()=="input"))
                    {
                        use taffy::LayoutPartialTree;
                        let margin = input.style.margin;
                        let resolve = |m: taffy::LengthPercentageAuto| m.resolve_to_option(
                            raw.size.width, |ptr,w| doc.resolve_calc_value(ptr,w)).unwrap_or_default();
                        ((x + resolve(margin.left)).round(), computed_y + resolve(margin.top).as_px().in_pt())
                    } else { (x, computed_y) };
                    items.push(LineItem::InlineBox(InlineBoxItem {
                        node_id: content,
                        width: positioned.width.as_px().in_pt(),
                        height,
                        x_offset: x.as_px().in_pt(),
                        computed_y,
                        link,
                        opacity: 1.0,
                        visible,
                    }));
                }
            }
        }

        let available = raw.size.width - raw.padding.left - raw.padding.right - raw.border.left - raw.border.right;
        let ellipsize = clamp.is_some_and(|(n, _)| index + 1 == n)
            || text_ellipsis && metrics.advance - metrics.trailing_whitespace > available;
        if ellipsize && !parley_layout.is_rtl() && items.len() > 1
            && items.iter().all(|i|matches!(i,LineItem::Text(_)))
        {
            use skrifa::MetadataProvider;
            // The marker belongs to the block style. A trailing space
            // in that style may start beyond the clip. Back up across
            // entire style runs before fitting complete clusters.
            if let Some(LineItem::Text(end)) = items.last()
                && let Ok(font) = skrifa::FontRef::from_index(&end.font_data,end.font_index)
                && let Some(gid) = font.charmap().map('…')
                && let Some(width) = font.glyph_metrics(skrifa::instance::Size::new(end.font_size.to_f32()),
                    skrifa::instance::LocationRef::default()).advance_width(gid)
                && end.x_offset.to_f32() + width > available * 0.75
            {
                let Some(LineItem::Text(mut marker)) = items.pop() else { unreachable!() };
                let mut at = 0.;
                while let Some(LineItem::Text(run)) = items.last_mut() {
                    let em = run.font_size.to_f32();
                    let start = run.x_offset.to_f32();
                    let mut pen = start + run.glyphs.iter().map(|g|g.x_advance * em).sum::<f32>();
                    while pen + width > available * 0.75 {
                        let Some(last) = run.glyphs.last() else {break};
                        let cluster = last.text_range.clone();
                        while run.glyphs.last().is_some_and(|g|g.text_range == cluster) {
                            pen -= run.glyphs.pop().unwrap().x_advance * em;
                        }
                    }
                    if !run.glyphs.is_empty() {
                        at = (pen / 0.75 * 64.).ceil() / 64. * 0.75;
                        break;
                    }
                    items.pop();
                }
                marker.x_offset = at.as_pt();
                marker.glyphs.clear();
                items.push(LineItem::Text(marker));
            }
        }
        if ellipsize {
            use skrifa::MetadataProvider;
            let rtl = parley_layout.is_rtl();
            if let Some(LineItem::Text(run)) = items.last_mut()
                && let Ok(font) = skrifa::FontRef::from_index(&run.font_data, run.font_index)
                && let Some(gid) = font.charmap().map('…')
            {
                let em = run.font_size.to_f32();
                let face = font.glyph_metrics(skrifa::instance::Size::new(em),
                    skrifa::instance::LocationRef::default());
                if let Some(width) = face.advance_width(gid) {
                    let available = node.unrounded_layout.size.width * 0.75;
                    let mut pen = run.x_offset.to_f32() + run.glyphs.iter().map(|g| g.x_advance * em).sum::<f32>();
                    while !rtl && pen + width > available {
                        let Some(last) = run.glyphs.last() else { break };
                        let cluster = last.text_range.clone();
                        while run.glyphs.last().is_some_and(|g| g.text_range == cluster) {
                            pen -= run.glyphs.pop().unwrap().x_advance * em;
                        }
                    }
                    let start = run.text.len();
                    run.text = Arc::from(format!("{}…",run.text));
                    if !rtl && let Some(last) = run.glyphs.last_mut()
                        && run.text.get(last.text_range.clone()) == Some(" ") {
                        let rounded = (pen / 0.75 * 64.).ceil() / 64. * 0.75;
                        last.x_advance += (rounded - pen) / em;
                        pen = rounded;
                    }
                    run.glyphs.push(ShapedGlyph {
                        id: gid.to_u32(), x_advance: width / em,
                        x_offset: {
                            let x = if rtl { run.x_offset.to_f32() - width } else { pen };
                            ((x / 0.75 * 64.).ceil() / 64. * 0.75 - pen) / em
                        },
                        y_offset: 0., text_range: start..start + '…'.len_utf8(),
                    });
                }
            }
        }
        let line_height = metrics.line_height.as_px().in_pt();
        shaped_lines.push(ShapedLine {
            height: line_height,
            baseline: {
                let prior = accumulated_line_top.to_f32() / 0.75;
                let residual = prior - prior.round();
                // Snap after adding the page-area origin. The transform
                // later supplies the integral part of the sheet origin.

                let shift = if node.flags.has_sideways_text() { -dx }
                    else { (dy + middle + residual + phase + 0.5).floor() };
                (metrics.baseline + shift + origin_adjust).as_px().in_pt()
            },
            items,
        });
        accumulated_line_top += line_height;
    }

    // Baselines are paragraph-relative until the page slicer subtracts
    // consumed height. Restart just the rounding phase on continuation.
    if let Some(g) = ctx.pagination_geometry.get(&node.id)
        && g.is_split() && middle == 0. && clamp.is_none()
        && crate::pagination_layout::fractional_text_lines(node)
    {
        let cloned_top = node.layout_parent.get().and_then(|p| doc.get_node(p))
            .filter(|p| ctx.column_styles.get(&p.id).is_some_and(|s| s.clone_decoration == Some(true)))
            .map(|p| (p.final_layout.padding.top, p.unrounded_layout.padding.top));
        let mut slices = g.fragments.as_slice();
        let mut start = 0.;
        let mut top = 0_f32;
        for (line, source) in shaped_lines.iter_mut().zip(parley_layout.lines()) {
            let metrics = source.metrics();
            while slices.len() > 1 && top >= start + slices[0].height.to_f32() {
                start += slices[0].height.to_f32();
                slices = &slices[1..];
            }
            let page_y = slices[0].y.to_f32();
            let inset = cloned_top.filter(|(snapped, _)| *snapped == page_y);
            if start > 0. && (page_y == 0. || inset.is_some()) {
                let residual = inset.map_or(0., |(_, raw)| raw - page_y);
                let ascent = metrics.baseline - top.round();
                line.baseline = (ascent + start + (top - start + residual).round()).as_px().in_pt();
            }
            top += metrics.line_height;
        }
    }

    if shaped_lines.is_empty() {
        return None;
    }

    Some(ParagraphRender::new(shaped_lines).with_id(extract_block_id(node)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blitz_adapter::BaseDocument;
    use crate::image::ImageFormat;
    use crate::paragraph::{
        InlineBoxItem, InlineImage, LineItem, LinkTarget, ShapedGlyphRun, ShapedLine,
        TextDecoration, VerticalAlign,
    };
    use crate::units::F32Units;
    use blitz_html::HtmlDocument;
    use std::ops::Deref;
    use std::sync::Arc;

    // ── Helpers ────────────────────────────────────────────────────────────

    fn approx(a: f32, b: f32) -> bool {
        (a - b).abs() < 0.01
    }

    /// Compare a migrated `Pt` coordinate against a raw `f32` expectation.
    fn approx_pt(a: crate::units::Pt, b: f32) -> bool {
        (a.to_f32() - b).abs() < 0.01
    }

    /// A line with no items (text-only placeholder) and a paragraph-relative
    /// baseline. `baseline` here is the offset from the paragraph top, matching
    /// the convention used by `extract_paragraph` (which stores
    /// `parley_metrics.baseline.as_px().in_pt()` — a paragraph-relative value).
    fn text_line(height: f32, baseline: f32) -> ShapedLine {
        ShapedLine {
            height: height.as_pt(),
            baseline: baseline.as_pt(),
            items: Vec::new(),
        }
    }

    fn make_text_run(font_data: Vec<u8>) -> LineItem {
        LineItem::Text(ShapedGlyphRun {
            synthetic_italic: false,
            font_data: Arc::new(font_data),
            font_index: 0,
            font_size: 12.0_f32.as_pt(),
            color: [0, 0, 0, 255],
            decoration: TextDecoration::default(),
            glyphs: Vec::new(),
            text: Arc::from(""),
            x_offset: crate::units::Pt::ZERO,
            link: None,
        })
    }

    fn make_image(width: f32, height: f32, va: VerticalAlign) -> LineItem {
        LineItem::Image(InlineImage {
            data: Arc::new(vec![]),
            format: ImageFormat::Png,
            width: width.as_pt(),
            height: height.as_pt(),
            x_offset: crate::units::Pt::ZERO,
            vertical_align: va,
            opacity: 1.0,
            visible: true,
            computed_y: crate::units::Pt::ZERO,
            link: None,
        })
    }

    fn make_inline_box() -> LineItem {
        LineItem::InlineBox(InlineBoxItem {
            node_id: None,
            width: 10.0_f32.as_pt(),
            height: 10.0_f32.as_pt(),
            x_offset: crate::units::Pt::ZERO,
            computed_y: crate::units::Pt::ZERO,
            link: None,
            opacity: 1.0,
            visible: true,
        })
    }

    /// Collect `computed_y` from every `Image` item in `items`.
    /// Called with text-only lines (covering `_ => None`) and image lines
    /// (covering the `Image` arm) so both arms are always exercised.
    fn image_ys(items: &[LineItem]) -> Vec<f32> {
        items
            .iter()
            .filter_map(|item| match item {
                LineItem::Image(img) => Some(img.computed_y.to_f32()),
                _ => None,
            })
            .collect()
    }

    // Expected fallback values from the `default` literal in `metrics_from_line`.
    const DEF_ASCENT: f32 = 12.0;
    const DEF_DESCENT: f32 = 4.0;
    const DEF_X_HEIGHT: f32 = 8.0;
    const DEF_SUBSCRIPT: f32 = 4.0;
    const DEF_SUPERSCRIPT: f32 = 6.0;

    // ── metrics_from_line ──────────────────────────────────────────────────

    #[test]
    fn metrics_from_line_empty_line_returns_defaults() {
        let line = text_line(16.0, 12.0);
        let m = metrics_from_line(&line);
        assert!(approx(m.ascent, DEF_ASCENT), "ascent={}", m.ascent);
        assert!(approx(m.descent, DEF_DESCENT), "descent={}", m.descent);
        assert!(approx(m.x_height, DEF_X_HEIGHT), "x_height={}", m.x_height);
        assert!(
            approx(m.subscript_offset, DEF_SUBSCRIPT),
            "subscript={}",
            m.subscript_offset
        );
        assert!(
            approx(m.superscript_offset, DEF_SUPERSCRIPT),
            "superscript={}",
            m.superscript_offset
        );
    }

    /// `LineItem::Image` arms hit the `continue` branch — the function skips
    /// all image items and falls through to the default return.
    #[test]
    fn metrics_from_line_image_only_returns_defaults() {
        let mut line = text_line(16.0, 12.0);
        line.items
            .push(make_image(10.0, 8.0, VerticalAlign::Baseline));
        let m = metrics_from_line(&line);
        assert!(approx(m.ascent, DEF_ASCENT), "ascent={}", m.ascent);
    }

    /// `LineItem::InlineBox` arms hit the `continue` branch — same fallback.
    #[test]
    fn metrics_from_line_inline_box_only_returns_defaults() {
        let mut line = text_line(16.0, 12.0);
        line.items.push(make_inline_box());
        let m = metrics_from_line(&line);
        assert!(approx(m.ascent, DEF_ASCENT), "ascent={}", m.ascent);
    }

    /// Empty / invalid font bytes cause `skrifa::FontRef::from_index` to fail.
    /// The `if let Ok(...)` guard is not entered, so the loop continues and the
    /// function returns defaults after exhausting all items.
    #[test]
    fn metrics_from_line_invalid_font_bytes_returns_defaults() {
        let mut line = text_line(16.0, 12.0);
        line.items.push(make_text_run(vec![]));
        let m = metrics_from_line(&line);
        assert!(approx(m.ascent, DEF_ASCENT), "ascent={}", m.ascent);
        assert!(approx(m.descent, DEF_DESCENT), "descent={}", m.descent);
    }

    /// Mixed line: one image (skipped), one text with bad font (falls through),
    /// one inline-box (skipped) — all paths return defaults.
    #[test]
    fn metrics_from_line_mixed_non_text_items_return_defaults() {
        let mut line = text_line(16.0, 12.0);
        line.items.push(make_image(5.0, 5.0, VerticalAlign::Middle));
        line.items.push(make_text_run(vec![0, 1, 2, 3]));
        line.items.push(make_inline_box());
        let m = metrics_from_line(&line);
        assert!(approx(m.ascent, DEF_ASCENT), "ascent={}", m.ascent);
        assert!(
            approx(m.subscript_offset, DEF_SUBSCRIPT),
            "subscript={}",
            m.subscript_offset
        );
    }

    // ── recalculate_paragraph_line_boxes ──────────────────────────────────

    #[test]
    fn recalculate_paragraph_line_boxes_empty_slice_is_noop() {
        let mut lines: Vec<ShapedLine> = Vec::new();
        recalculate_paragraph_line_boxes(&mut lines);
        assert!(lines.is_empty());
    }

    /// A text-only line has no images, so `recalculate_line_box` is a no-op
    /// for both height and baseline.  For the first line `original_y_acc` and
    /// `new_y_acc` are both 0 — the normalization/de-normalization cancels out
    /// and the stored values are unchanged.
    #[test]
    fn recalculate_paragraph_line_boxes_text_only_single_line_unchanged() {
        let mut lines = vec![{
            let mut l = text_line(16.0, 12.0);
            l.items.push(make_text_run(vec![]));
            l
        }];
        recalculate_paragraph_line_boxes(&mut lines);
        let h = lines[0].height;
        assert!(approx_pt(h, 16.0), "height={h:?}");
        assert!(
            approx_pt(lines[0].baseline, 12.0),
            "baseline={:?}",
            lines[0].baseline
        );
    }

    /// Two text-only lines: for each line `new_y_acc == original_y_acc`
    /// (no expansion), so `baseline -= original_y_acc` and
    /// `baseline += new_y_acc` cancel out — both baselines are unchanged.
    #[test]
    fn recalculate_paragraph_line_boxes_two_text_lines_baselines_unchanged() {
        // Paragraph-relative baselines: line 0 baseline=12, line 1 baseline=26
        // (line 0 is 16pt tall, line 1 has 10pt line-relative baseline → 16+10=26).
        let mut lines = vec![
            {
                let mut l = text_line(16.0, 12.0);
                l.items.push(make_text_run(vec![]));
                l
            },
            {
                let mut l = text_line(14.0, 26.0);
                l.items.push(make_text_run(vec![]));
                l
            },
        ];
        recalculate_paragraph_line_boxes(&mut lines);
        assert!(
            approx_pt(lines[0].height, 16.0),
            "line0 height={:?}",
            lines[0].height
        );
        assert!(
            approx_pt(lines[0].baseline, 12.0),
            "line0 baseline={:?}",
            lines[0].baseline
        );
        assert!(
            approx_pt(lines[1].height, 14.0),
            "line1 height={:?}",
            lines[1].height
        );
        assert!(
            approx_pt(lines[1].baseline, 26.0),
            "line1 baseline={:?}",
            lines[1].baseline
        );
    }

    /// A Baseline-aligned image that fits inside the first line's box causes no
    /// height expansion. `recalculate_line_box` sets `img.computed_y` to
    /// `img_top` (baseline − image_height).  For the first line `new_y_acc==0`,
    /// so the final paragraph-relative `computed_y` equals the line-relative
    /// `img_top`.
    ///
    /// Line: height=16, baseline=12.  img height=8 → img_top = 12−8 = 4.
    #[test]
    fn recalculate_paragraph_line_boxes_baseline_image_in_first_line_sets_computed_y() {
        let mut lines = vec![{
            let mut l = text_line(16.0, 12.0);
            l.items.push(make_image(10.0, 8.0, VerticalAlign::Baseline));
            l
        }];
        recalculate_paragraph_line_boxes(&mut lines);
        let h = lines[0].height;
        assert!(approx_pt(h, 16.0), "height={h:?}");
        assert!(
            approx_pt(lines[0].baseline, 12.0),
            "baseline={:?}",
            lines[0].baseline
        );
        if let LineItem::Image(img) = &lines[0].items[0] {
            assert!(
                approx_pt(img.computed_y, 4.0),
                "computed_y={:?}",
                img.computed_y
            );
        } else {
            panic!("expected Image at index 0");
        }
    }

    /// An image in the SECOND line receives `new_y_acc` (the height of the
    /// first line) added to its computed_y, making the result paragraph-relative.
    ///
    /// Line 0: height=10, baseline=8, text-only  → new_y_acc becomes 10.
    /// Line 1: height=16, paragraph-relative baseline=18 (line-relative 8),
    ///         image (Baseline, height=2) → line-relative img_top = 8−2 = 6.
    ///         After `img.computed_y += new_y_acc(10)` → paragraph-relative = 16.
    #[test]
    fn recalculate_paragraph_line_boxes_image_in_second_line_gets_paragraph_offset() {
        let line1_para_baseline = 10.0 + 8.0; // accumulated height(10) + line-relative baseline(8)
        let mut lines = vec![
            {
                // Line 0: text-only, height=10, paragraph-relative baseline=8.
                let mut l = text_line(10.0, 8.0);
                l.items.push(make_text_run(vec![]));
                l
            },
            {
                // Line 1: one small image (height=2, Baseline). The image fits
                // within the line box after normalization so no height expansion
                // occurs: line height stays 16.
                let mut l = text_line(16.0, line1_para_baseline);
                l.items.push(make_image(5.0, 2.0, VerticalAlign::Baseline));
                l
            },
        ];
        recalculate_paragraph_line_boxes(&mut lines);

        // Line 0 must be unchanged.
        assert!(
            approx_pt(lines[0].height, 10.0),
            "line0 height={:?}",
            lines[0].height
        );

        // For line 1: normalize baseline → 18-10=8; img_top=8-2=6; no expansion;
        // img.computed_y = 6 → += new_y_acc(10) → 16.
        if let LineItem::Image(img) = &lines[1].items[0] {
            assert!(
                approx_pt(img.computed_y, 16.0),
                "computed_y={:?}",
                img.computed_y
            );
        } else {
            panic!("expected Image in line 1 at index 0");
        }
    }

    // ── metrics_from_line: happy path with real font bytes ─────────────────

    /// Exercises the `Ok(font_ref)` branch of `metrics_from_line`: when the
    /// text run carries valid TTF bytes, skrifa parses the font and returns
    /// real metrics rather than the hard-coded fallback values.
    ///
    /// We only assert that the values are positive and that ascent is NOT
    /// the fallback (12.0), which would indicate the font branch was entered.
    #[test]
    fn metrics_from_line_real_font_returns_font_metrics() {
        let noto_sans = crate::test_fonts::noto_sans_regular_ttf();

        let mut line = text_line(16.0, 12.0);
        line.items.push(make_text_run(noto_sans.to_vec()));
        let m = metrics_from_line(&line);

        // The real font branch was taken, so values differ from the fallback.
        assert!(
            m.ascent != DEF_ASCENT,
            "expected real font ascent, got fallback 12.0"
        );
        assert!(m.ascent > 0.0, "ascent={}", m.ascent);
        assert!(m.descent > 0.0, "descent={}", m.descent);
        assert!(m.x_height > 0.0, "x_height={}", m.x_height);
        // Derived fields follow ascent proportionally.
        let expected_sub = m.ascent * 0.3;
        let expected_sup = m.ascent * 0.4;
        assert!(approx(m.subscript_offset, expected_sub));
        assert!(approx(m.superscript_offset, expected_sup));
    }

    /// When multiple items precede the first valid-font text run, the function
    /// must skip non-text items and continue to find the first parseable font.
    #[test]
    fn metrics_from_line_real_font_skips_non_text_items_before_it() {
        let noto_sans = crate::test_fonts::noto_sans_regular_ttf();

        let mut line = text_line(16.0, 12.0);
        // image and inline-box come first, then a valid-font text run.
        line.items
            .push(make_image(5.0, 5.0, VerticalAlign::Baseline));
        line.items.push(make_inline_box());
        line.items.push(make_text_run(noto_sans.to_vec()));
        let m = metrics_from_line(&line);

        assert!(m.ascent != DEF_ASCENT, "expected real font, got default");
        assert!(m.ascent > 0.0, "ascent={}", m.ascent);
    }

    // ── recalculate_paragraph_line_boxes: divergent new_y_acc ─────────────

    /// When a tall Baseline image causes line 0 to expand (height 16 → 24),
    /// `new_y_acc` and `original_y_acc` diverge after line 0:
    ///   original_y_acc = 16 (original height)
    ///   new_y_acc      = 24 (expanded height)
    ///
    /// Line 1's baseline must be adjusted by `new_y_acc` (24), not
    /// `original_y_acc` (16). Without this, subsequent text would land at
    /// the wrong vertical position inside the expanded paragraph box.
    ///
    /// Setup (all values in PDF pt, default font metrics: ascent=12, descent=4):
    ///   Line 0: height=16, para-relative baseline=12
    ///           Baseline image height=20 → img_top = 12-20 = -8 < line_top(0)
    ///           After recalculate_line_box: line_top=-8, height=24, baseline=20
    ///   Line 1: height=12, para-relative baseline=24 (original line 0 height + 8)
    ///           No images.
    ///           Normalize:   baseline -= original_y_acc(16) → 24-16 = 8
    ///           Recalculate: no change (text-only)
    ///           De-normalize: baseline += new_y_acc(24)    → 8+24  = 32
    #[test]
    fn recalculate_paragraph_line_boxes_expanding_line_shifts_subsequent_baseline() {
        let mut lines = vec![
            {
                // Line 0: tall Baseline image forces expansion.
                let mut l = text_line(16.0, 12.0);
                l.items.push(make_image(5.0, 20.0, VerticalAlign::Baseline));
                l
            },
            {
                // Line 1: text-only. Para-relative baseline = original line-0
                // height (16) + line-local baseline (8) = 24.
                let mut l = text_line(12.0, 24.0);
                l.items.push(make_text_run(vec![]));
                l
            },
        ];
        recalculate_paragraph_line_boxes(&mut lines);

        // Line 0 must expand.
        let (h0, b0) = (lines[0].height, lines[0].baseline);
        assert!(approx_pt(h0, 24.0));
        assert!(approx_pt(b0, 20.0));

        // Line 1 height unchanged; baseline adjusted by new_y_acc=24 not 16.
        let (h1, b1) = (lines[1].height, lines[1].baseline);
        assert!(approx_pt(h1, 12.0));
        assert!(approx_pt(b1, 32.0));
        // Text-only line has no images; this call covers the `_ => None` arm of image_ys.
        assert!(image_ys(&lines[1].items).is_empty());
    }

    /// Companion to the above: an image in line 1 must receive `new_y_acc=24`
    /// (the expanded first-line height) as its paragraph-offset, not the
    /// original 16. This exercises `img.computed_y += new_y_acc` when
    /// `new_y_acc != original_y_acc`.
    ///
    /// Line 1: height=12, baseline=24 (para-relative), image height=4 (Baseline).
    ///   Normalize baseline: 24-16=8
    ///   img_top = 8-4=4, img_bottom=8 → within [0,12), no expansion.
    ///   img.computed_y = 4, then += new_y_acc(24) → 28.
    #[test]
    fn recalculate_paragraph_line_boxes_image_in_second_line_uses_expanded_new_y_acc() {
        let mut lines = vec![
            {
                let mut l = text_line(16.0, 12.0);
                l.items.push(make_image(5.0, 20.0, VerticalAlign::Baseline));
                l
            },
            {
                // Line 1 has a small Baseline image (height=4).
                let mut l = text_line(12.0, 24.0);
                l.items.push(make_image(5.0, 4.0, VerticalAlign::Baseline));
                l
            },
        ];
        recalculate_paragraph_line_boxes(&mut lines);

        // Line 0: verify expansion occurred so the test is meaningful.
        let h0 = lines[0].height;
        assert!(approx_pt(h0, 24.0));

        // Line 1 image: computed_y = line-local img_top(4) + new_y_acc(24) = 28.
        // image_ys covers the LineItem::Image arm; the _ => None arm is covered in
        // recalculate_paragraph_line_boxes_expanding_line_shifts_subsequent_baseline.
        assert!(approx(image_ys(&lines[1].items)[0], 28.0));
    }

    // ── Helpers for Blitz-backed tests ────────────────────────────────────────

    fn parse_doc(html: &str) -> HtmlDocument {
        crate::blitz_adapter::parse_and_layout(
            html,
            595.0_f32.as_px(),
            842.0_f32.as_px(),
            &[],
            false,
        )
    }

    fn find_first_by_tag(doc: &BaseDocument, start_id: usize, tag: &str) -> Option<usize> {
        let node = doc.get_node(start_id)?;
        if node
            .element_data()
            .is_some_and(|e| e.name.local.as_ref() == tag)
        {
            return Some(start_id);
        }
        for &c in &node.children {
            if let Some(found) = find_first_by_tag(doc, c, tag) {
                return Some(found);
            }
        }
        None
    }

    fn find_tag(doc: &HtmlDocument, tag: &str) -> usize {
        let root = doc.root_element();
        find_first_by_tag(doc.deref(), root.id, tag)
            .unwrap_or_else(|| panic!("<{tag}> not found in document"))
    }

    fn make_paragraph_entry(baselines: &[f32]) -> crate::drawables::ParagraphEntry {
        crate::drawables::ParagraphEntry {
            sideways: None,
            lines: baselines
                .iter()
                .map(|&b| ShapedLine {
                    height: 16.0_f32.as_pt(),
                    baseline: b.as_pt(),
                    items: vec![],
                })
                .collect(),
            opacity: 1.0,
            visible: true,
            id: None,
        }
    }

    fn make_block_entry_plain() -> crate::drawables::BlockEntry {
        crate::drawables::BlockEntry {
            style: crate::draw_primitives::BlockStyle::default(),
            opacity: 1.0,
            visible: true,
            id: None,
            layout_size: None,
            clip_descendants: vec![],
            opacity_descendants: vec![],
        }
    }

    // ── resolve_enclosing_anchor ──────────────────────────────────────────────

    #[test]
    fn resolve_enclosing_anchor_returns_none_when_no_anchor_ancestor() {
        let doc = parse_doc("<html><body><div><span>text</span></div></body></html>");
        let span_id = find_tag(&doc, "span");
        assert!(
            super::resolve_enclosing_anchor(doc.deref(), span_id).is_none(),
            "no <a> ancestor must return None"
        );
    }

    #[test]
    fn resolve_enclosing_anchor_external_href_returns_external_target() {
        let doc = parse_doc(
            r#"<html><body><a href="https://example.com"><span>link</span></a></body></html>"#,
        );
        let span_id = find_tag(&doc, "span");
        let result = super::resolve_enclosing_anchor(doc.deref(), span_id);
        assert!(result.is_some(), "external href must produce Some");
        let (_anchor_id, link_span) = result.unwrap();
        match &link_span.target {
            LinkTarget::External(url) => {
                assert_eq!(url.as_str(), "https://example.com");
            }
            other => panic!("expected External, got {:?}", other),
        }
    }

    #[test]
    fn resolve_enclosing_anchor_internal_href_returns_internal_target() {
        let doc =
            parse_doc(r##"<html><body><a href="#section"><span>link</span></a></body></html>"##);
        let span_id = find_tag(&doc, "span");
        let result = super::resolve_enclosing_anchor(doc.deref(), span_id);
        assert!(result.is_some(), "fragment href must produce Some");
        match &result.unwrap().1.target {
            LinkTarget::Internal(frag) => {
                assert_eq!(frag.as_str(), "section");
            }
            other => panic!("expected Internal, got {:?}", other),
        }
    }

    #[test]
    fn resolve_enclosing_anchor_empty_href_returns_none() {
        let doc = parse_doc(r#"<html><body><a href=""><span>link</span></a></body></html>"#);
        let span_id = find_tag(&doc, "span");
        assert!(
            super::resolve_enclosing_anchor(doc.deref(), span_id).is_none(),
            "empty href must return None"
        );
    }

    #[test]
    fn resolve_enclosing_anchor_returns_none_when_a_has_no_href() {
        let doc = parse_doc(r#"<html><body><a><span>no href</span></a></body></html>"#);
        let span_id = find_tag(&doc, "span");
        assert!(
            super::resolve_enclosing_anchor(doc.deref(), span_id).is_none(),
            "<a> with no href attr → None"
        );
    }

    #[test]
    fn resolve_enclosing_anchor_includes_alt_text_when_anchor_has_text() {
        let doc =
            parse_doc(r#"<html><body><a href="https://example.com">Click here</a></body></html>"#);
        let a_id = find_tag(&doc, "a");
        let result = super::resolve_enclosing_anchor(doc.deref(), a_id);
        let (_, span) = result.expect("anchor finds itself");
        assert!(
            span.alt_text.is_some(),
            "anchor with text content → alt_text set"
        );
    }

    #[test]
    fn resolve_enclosing_anchor_walks_multiple_levels_to_find_anchor() {
        // <span> is nested three levels deep inside a valid <a>. The function
        // must walk up span → p → div → a to find the enclosing anchor.
        // (Nested <a> elements are invalid HTML5 and would be parsed as
        // siblings, so we use a real multi-element nesting instead.)
        let doc = parse_doc(
            r#"<html><body><a href="https://example.com"><div><p><span>deep</span></p></div></a></body></html>"#,
        );
        let span_id = find_tag(&doc, "span");
        let result = super::resolve_enclosing_anchor(doc.deref(), span_id);
        let (_, span) = result.expect("anchor found via multi-level walk");
        match &span.target {
            LinkTarget::External(url) => {
                assert_eq!(url.as_str(), "https://example.com");
            }
            other => panic!("expected External, got {other:?}"),
        }
    }

    #[test]
    fn resolve_enclosing_anchor_returns_anchor_node_id_not_span() {
        let doc =
            parse_doc(r#"<html><body><a href="https://x.com"><span>x</span></a></body></html>"#);
        let span_id = find_tag(&doc, "span");
        let anchor_id = find_tag(&doc, "a");
        let (returned_id, _) = super::resolve_enclosing_anchor(doc.deref(), span_id).unwrap();
        assert_eq!(
            returned_id, anchor_id,
            "returned id must be the <a> node's id, not the span's"
        );
    }

    // ── inline_box_baseline_offset_from_drawables ─────────────────────────────

    #[test]
    fn inline_box_baseline_overflow_clip_x_returns_none() {
        let doc = parse_doc("<html><body><div>x</div></body></html>");
        let mut out = crate::drawables::Drawables::new();
        let node_id = 9999;
        let mut entry = make_block_entry_plain();
        entry.style = crate::draw_primitives::BlockStyle {
            overflow_x: crate::draw_primitives::Overflow::Clip,
            ..Default::default()
        };
        out.block_styles.insert(node_id, entry);
        let result = super::inline_box_baseline_offset_from_drawables(doc.deref(), &out, node_id);
        assert!(
            result.is_none(),
            "overflow_x=Clip must short-circuit to None"
        );
    }

    #[test]
    fn inline_box_baseline_no_overflow_clip_delegates_to_pageable_last() {
        // No block entry → overflow-clip guard skipped → pageable_last called.
        // A paragraph entry for node_id means branch 1 fires and returns the baseline.
        let doc = parse_doc("<html><body><div>x</div></body></html>");
        let mut out = crate::drawables::Drawables::new();
        let node_id = 9998;
        out.paragraphs
            .insert(node_id, make_paragraph_entry(&[12.0]));
        let result = super::inline_box_baseline_offset_from_drawables(doc.deref(), &out, node_id);
        assert_eq!(
            result,
            Some(12.0_f32.as_pt()),
            "no overflow clip + paragraph entry → Some(baseline)"
        );
    }

    #[test]
    fn inline_box_baseline_overflow_visible_block_does_not_short_circuit() {
        // Block entry with default (visible) overflow must NOT trigger the guard.
        // With a paragraph also present the function should return Some.
        let doc = parse_doc("<html><body><div>x</div></body></html>");
        let mut out = crate::drawables::Drawables::new();
        let node_id = 9997;
        out.block_styles.insert(node_id, make_block_entry_plain()); // overflow Visible
        out.paragraphs.insert(node_id, make_paragraph_entry(&[9.0]));
        let result = super::inline_box_baseline_offset_from_drawables(doc.deref(), &out, node_id);
        assert_eq!(
            result,
            Some(9.0_f32.as_pt()),
            "visible overflow must not short-circuit"
        );
    }

    // ── pageable_last_baseline_from_drawables ──────────────────────────────────

    #[test]
    fn pageable_last_baseline_returns_none_at_max_depth() {
        let doc = parse_doc("<html><body><div>x</div></body></html>");
        let out = crate::drawables::Drawables::new();
        let result = super::pageable_last_baseline_from_drawables(
            doc.deref(),
            &out,
            0,
            crate::MAX_DOM_DEPTH,
        );
        assert!(
            result.is_none(),
            "at MAX_DOM_DEPTH must return None immediately"
        );
    }

    #[test]
    fn pageable_last_baseline_uses_last_line_of_multi_line_paragraph() {
        // Multi-line paragraph: the function must return the LAST line's baseline,
        // not the first.
        let doc = parse_doc("<html><body><div>x</div></body></html>");
        let mut out = crate::drawables::Drawables::new();
        let node_id = 9997;
        out.paragraphs
            .insert(node_id, make_paragraph_entry(&[12.0, 26.0]));
        let result = super::pageable_last_baseline_from_drawables(doc.deref(), &out, node_id, 0);
        assert_eq!(
            result,
            Some(26.0_f32.as_pt()),
            "must return last line baseline (26.0), not first (12.0)"
        );
    }

    #[test]
    fn pageable_last_baseline_adds_border_and_padding_top_inset() {
        // Block entry with border-top=4pt and padding-top=2pt adds top_inset=6pt
        // to the paragraph baseline.
        let doc = parse_doc("<html><body><div>x</div></body></html>");
        let mut out = crate::drawables::Drawables::new();
        let node_id = 9996;
        out.paragraphs
            .insert(node_id, make_paragraph_entry(&[12.0]));
        let mut entry = make_block_entry_plain();
        entry.style.border_widths[0] = 4.0_f32.as_pt(); // top border
        entry.style.padding[0] = 2.0_f32.as_pt(); // top padding
        out.block_styles.insert(node_id, entry);
        let result = super::pageable_last_baseline_from_drawables(doc.deref(), &out, node_id, 0);
        // top_inset = 4 + 2 = 6; baseline = 12 → Some(18).
        assert!(
            result.is_some_and(|v| (v.to_f32() - 18.0).abs() < 0.001),
            "expected Some(18.0), got {:?}",
            result
        );
    }

    #[test]
    fn pageable_last_baseline_empty_paragraph_lines_falls_through_to_dom_walk() {
        // A paragraph entry with no lines causes `lines.last()` to return None,
        // so branch 1 is not taken. The function then tries the DOM walk, but
        // node_id 9995 does not exist in the Blitz doc, so `doc.get_node` fails
        // and the function returns None.
        let doc = parse_doc("<html><body><div>x</div></body></html>");
        let mut out = crate::drawables::Drawables::new();
        let node_id = 9995;
        out.paragraphs.insert(node_id, make_paragraph_entry(&[])); // no lines
        let result = super::pageable_last_baseline_from_drawables(doc.deref(), &out, node_id, 0);
        assert!(
            result.is_none(),
            "empty lines + non-existent node must return None"
        );
    }

    #[test]
    fn pageable_last_baseline_walks_dom_children_in_reverse_to_find_paragraph() {
        // Parse a doc with section→div(text). Insert a ParagraphEntry only for
        // the div. Calling on section (no paragraph entry) must walk children in
        // reverse, find the div's ParagraphEntry, and return its baseline plus
        // the div's layout y-offset.
        let doc = parse_doc("<html><body><section><div>text content</div></section></body></html>");
        let section_id = find_tag(&doc, "section");
        let div_id = find_tag(&doc, "div");
        let mut out = crate::drawables::Drawables::new();
        out.paragraphs.insert(div_id, make_paragraph_entry(&[12.0]));
        let result = super::pageable_last_baseline_from_drawables(doc.deref(), &out, section_id, 0);
        // section has no paragraph entry → DOM walk finds div → Some(y_offset + 12.0).
        // y_offset >= 0, so result >= 12.0.
        assert!(
            result.is_some(),
            "reverse DOM walk must find child's paragraph entry"
        );
        assert!(
            result.unwrap().to_f32() >= 12.0,
            "baseline must be at least the child paragraph's baseline"
        );
    }

    // ── smoke tests for try_convert code paths ────────────────────────────────

    // Minimal 1×1 red PNG — shared by all smoke tests that need an image asset.
    const RED_1X1_PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
        0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0xF8,
        0xCF, 0xC0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0xC9, 0xFE, 0x92, 0xEF, 0x00, 0x00, 0x00,
        0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    fn make_engine_with_dot_png() -> crate::engine::Engine {
        let mut bundle = crate::asset::AssetBundle::default();
        bundle.add_image("dot.png", RED_1X1_PNG.to_vec());
        crate::engine::Engine::builder().assets(bundle).build()
    }

    fn pdf_has_image(pdf: &[u8]) -> bool {
        pdf.windows(b"/Subtype /Image".len())
            .any(|w| w == b"/Subtype /Image")
            | pdf
                .windows(b"/Subtype/Image".len())
                .any(|w| w == b"/Subtype/Image")
    }

    #[test]
    fn smoke_try_convert_inline_root_with_overflow_clip() {
        // A <p> with overflow:hidden is an inline root. needs_block_wrapper() is
        // true (has_overflow_clip), so needs_block_pre=true and clipping_pre=true.
        // This exercises the pre_snapshot + clip_descendants tracking path.
        let pdf = crate::engine::Engine::builder()
            .build()
            .render(
                r#"<!doctype html><html><body>
                <p style="overflow:hidden;height:30px;background:#abc">Clipped text</p>
                </body></html>"#,
            )
            .expect("render failed");
        assert!(pdf.starts_with(b"%PDF"));
    }

    #[test]
    fn smoke_try_convert_inline_root_with_opacity_scope() {
        // A <p> with background (visual style) and opacity < 1.0 activates
        // needs_block_pre=true and opacity_scope_pre=true in try_convert.
        // The pre_snapshot + opacity_descendants path is exercised.
        let pdf = crate::engine::Engine::builder()
            .build()
            .render(
                r#"<!doctype html><html><body>
                <p style="opacity:0.5;background:#def">Faded paragraph</p>
                </body></html>"#,
            )
            .expect("render failed");
        assert!(pdf.starts_with(b"%PDF"));
    }

    // try_convert: before_inline map closure (lines 63-65) +
    // inject into existing paragraph (lines 82-84).
    // A <p> with text AND a ::before pseudo-image triggers both:
    // - build_inline_pseudo_image returns Some → the .map() closure runs
    // - paragraph_opt is Some (text present) → inject_inline_pseudo_images runs.
    #[test]
    fn smoke_before_inline_image_on_paragraph_with_text() {
        let mut bundle = crate::asset::AssetBundle::default();
        bundle.add_image("dot.png", RED_1X1_PNG.to_vec());
        bundle.add_css(r#"p::before { content: url("dot.png"); width: 8px; height: 8px; }"#);
        let pdf = crate::engine::Engine::builder()
            .assets(bundle)
            .build()
            .render(r#"<!doctype html><html><body><p>Hello world</p></body></html>"#)
            .expect("render failed");
        assert!(pdf.starts_with(b"%PDF"));
        assert!(
            pdf_has_image(&pdf),
            "image XObject missing — ::before pseudo-image injection branch may have been skipped"
        );
    }

    // try_convert: after_inline map closure (lines 74-76) +
    // inject into existing paragraph (lines 82-84).
    #[test]
    fn smoke_after_inline_image_on_paragraph_with_text() {
        let mut bundle = crate::asset::AssetBundle::default();
        bundle.add_image("dot.png", RED_1X1_PNG.to_vec());
        bundle.add_css(r#"p::after { content: url("dot.png"); width: 8px; height: 8px; }"#);
        let pdf = crate::engine::Engine::builder()
            .assets(bundle)
            .build()
            .render(r#"<!doctype html><html><body><p>Hello world</p></body></html>"#)
            .expect("render failed");
        assert!(pdf.starts_with(b"%PDF"));
        assert!(
            pdf_has_image(&pdf),
            "image XObject missing — ::after pseudo-image injection branch may have been skipped"
        );
    }

    // try_convert: both before and after inline images, with text present —
    // exercises both map closures and the combined inject path.
    #[test]
    fn smoke_before_and_after_inline_images_on_paragraph_with_text() {
        let mut bundle = crate::asset::AssetBundle::default();
        bundle.add_image("dot.png", RED_1X1_PNG.to_vec());
        bundle.add_css(
            r#"p::before { content: url("dot.png"); width: 6px; height: 6px; }
               p::after  { content: url("dot.png"); width: 6px; height: 6px; }"#,
        );
        let pdf = crate::engine::Engine::builder()
            .assets(bundle)
            .build()
            .render(r#"<!doctype html><html><body><p>Both sides</p></body></html>"#)
            .expect("render failed");
        assert!(pdf.starts_with(b"%PDF"));
        assert!(
            pdf_has_image(&pdf),
            "image XObject missing — ::before/::after combined injection branch may have been skipped"
        );
    }

    // try_convert: pseudo-only inline root — element with ::before image but no
    // text content. paragraph_opt is None; before_inline is Some, so the
    // "synthesize minimal paragraph" branch (lines 162-222) is taken if the
    // element is flagged as an inline root by Blitz.
    #[test]
    fn smoke_pseudo_only_before_image_empty_inline_root() {
        let mut bundle = crate::asset::AssetBundle::default();
        bundle.add_image("dot.png", RED_1X1_PNG.to_vec());
        bundle
            .add_css(r#"p.marker::before { content: url("dot.png"); width: 10px; height: 10px; }"#);
        let pdf = crate::engine::Engine::builder()
            .assets(bundle)
            .build()
            .render(
                r#"<!doctype html><html><body>
                <p class="marker"></p>
                </body></html>"#,
            )
            .expect("render failed");
        assert!(pdf.starts_with(b"%PDF"));
        assert!(
            pdf_has_image(&pdf),
            "image XObject missing — pseudo-only paragraph synthesis branch may have been skipped"
        );
    }

    // try_convert: inside list-style-image on an inline-root <li> (lines 88-107).
    // The <li> directly contains text (making it an inline root). With
    // list-style-position: inside and list-style-image: url(bullet.png),
    // resolve_inside_image_marker returns Some and the shift loop runs.
    #[test]
    fn smoke_inside_list_image_marker_on_inline_root_li() {
        let mut bundle = crate::asset::AssetBundle::default();
        bundle.add_image("bullet.png", RED_1X1_PNG.to_vec());
        let pdf = crate::engine::Engine::builder()
            .assets(bundle)
            .build()
            .render(
                r#"<!doctype html><html><body>
                <ul style="list-style-position: inside;
                           list-style-image: url('bullet.png')">
                    <li>Item with inside image marker</li>
                    <li>Second item</li>
                </ul>
                </body></html>"#,
            )
            .expect("render failed");
        assert!(pdf.starts_with(b"%PDF"));
        assert!(
            pdf_has_image(&pdf),
            "image XObject missing — inside list-style-image marker shift branch may have been skipped"
        );
    }

    // try_convert: inside list-style-image where the <li> also has a ::before
    // inline pseudo image — both marker shift and before_inline inject run.
    #[test]
    fn smoke_inside_list_image_marker_with_before_pseudo_on_inline_root_li() {
        let mut bundle = crate::asset::AssetBundle::default();
        bundle.add_image("bullet.png", RED_1X1_PNG.to_vec());
        bundle.add_image("dot.png", RED_1X1_PNG.to_vec());
        bundle.add_css(r#"li::before { content: url("dot.png"); width: 6px; height: 6px; }"#);
        let pdf = crate::engine::Engine::builder()
            .assets(bundle)
            .build()
            .render(
                r#"<!doctype html><html><body>
                <ul style="list-style-position: inside;
                           list-style-image: url('bullet.png')">
                    <li>Marker + before pseudo</li>
                </ul>
                </body></html>"#,
            )
            .expect("render failed");
        assert!(pdf.starts_with(b"%PDF"));
        assert!(
            pdf_has_image(&pdf),
            "image XObject missing — inside marker + ::before combined injection branch may have been skipped"
        );
    }

    // inline_box_baseline_from_drawables: the `make_engine_with_dot_png` helper
    // is used here to ensure the helper compiles and its asset bundle is wired.
    #[test]
    fn smoke_make_engine_with_dot_png_helper_compiles() {
        let pdf = make_engine_with_dot_png()
            .render(r#"<!doctype html><html><body><p>ok</p></body></html>"#)
            .expect("render failed");
        assert!(pdf.starts_with(b"%PDF"));
    }

    // try_convert: pseudo-only (before_inline=Some, paragraph_opt=None) where
    // needs_block_pre=true via background (has_visual_style), but clipping_pre=false
    // and opacity_scope_pre=false (opacity=1.0). Exercises the `if needs_block {}`
    // block insertion at lines 191-203 WITHOUT a pre_mark.
    #[test]
    fn smoke_pseudo_only_with_background_covers_needs_block_no_pre_mark() {
        let pdf = make_engine_with_dot_png()
            .render(
                r#"<!doctype html><html><head>
                <style>
                  p.marker::before { content: url("dot.png"); width: 10px; height: 10px; }
                </style>
                </head><body>
                <p class="marker" style="background: #eee; padding: 4px;"></p>
                </body></html>"#,
            )
            .expect("render failed");
        assert!(pdf.starts_with(b"%PDF"));
        assert!(
            pdf_has_image(&pdf),
            "image XObject missing — pseudo-only needs_block (no pre_mark) path may have been skipped"
        );
    }

    // try_convert: pseudo-only where needs_block_pre=true and clipping_pre=true
    // (overflow:hidden). Exercises the pre_mark + clip_descendants path at
    // lines 204-215 inside the needs_block block.
    #[test]
    fn smoke_pseudo_only_with_overflow_hidden_covers_clip_descendants() {
        let pdf = make_engine_with_dot_png()
            .render(
                r#"<!doctype html><html><head>
                <style>
                  p.marker::before { content: url("dot.png"); width: 10px; height: 10px; }
                </style>
                </head><body>
                <p class="marker" style="overflow: hidden; height: 20px;"></p>
                </body></html>"#,
            )
            .expect("render failed");
        assert!(pdf.starts_with(b"%PDF"));
        assert!(
            pdf_has_image(&pdf),
            "image XObject missing — pseudo-only clip_descendants path may have been skipped"
        );
    }

    // try_convert: pseudo-only where needs_block_pre=true via background and
    // opacity_scope_pre=true (opacity<1.0, no overflow:hidden). Exercises the
    // pre_mark + opacity_descendants path at lines 204-215 inside needs_block.
    #[test]
    fn smoke_pseudo_only_with_opacity_covers_opacity_descendants() {
        let pdf = make_engine_with_dot_png()
            .render(
                r#"<!doctype html><html><head>
                <style>
                  p.marker::before { content: url("dot.png"); width: 10px; height: 10px; }
                </style>
                </head><body>
                <p class="marker" style="background: #eee; opacity: 0.5;"></p>
                </body></html>"#,
            )
            .expect("render failed");
        assert!(pdf.starts_with(b"%PDF"));
        assert!(
            pdf_has_image(&pdf),
            "image XObject missing — pseudo-only opacity_descendants path may have been skipped"
        );
    }

    // pageable_last_baseline_from_drawables: exercises line 393 (closing `}` of
    // the `if let Some(inner) = …` arm when the recursive call returns None).
    // DOM order inside <section>: [div(text), aside(empty)]. Reversed: [aside, div].
    // The aside yields None from the recursive call (no paragraph, no children),
    // so the if-let condition is false and its closing `}` is reached. The div
    // then yields Some and the function returns.
    #[test]
    fn pageable_last_baseline_walk_past_empty_sibling_to_find_baseline() {
        let doc = parse_doc(
            "<html><body><section><div>text</div><aside></aside></section></body></html>",
        );
        let section_id = find_tag(&doc, "section");
        let div_id = find_tag(&doc, "div");
        let mut out = crate::drawables::Drawables::new();
        out.paragraphs.insert(div_id, make_paragraph_entry(&[12.0]));
        let result = super::pageable_last_baseline_from_drawables(doc.deref(), &out, section_id, 0);
        assert!(
            result.is_some(),
            "must find div paragraph baseline via DOM walk past empty aside sibling"
        );
        assert!(
            result.unwrap().to_f32() >= 12.0,
            "baseline must be at least the child paragraph's baseline"
        );
    }
}
