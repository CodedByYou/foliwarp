use super::*;
use super::{positioned, pseudo};

/// Catch-all dispatch for nodes not matched by list_item / table / replaced /
/// inline_root. Inserts a `BlockEntry` into `out.block_styles` (and walks
/// children recursively into `out`) — a leaf with no visual style and no
/// pseudo content registers nothing, matching the v1 zero-height spacer
/// behaviour where the dispatcher had no per-NodeId payload to record.
pub(super) fn convert(
    doc: &BaseDocument,
    node_id: usize,
    ctx: &mut super::ConvertContext<'_>,
    depth: usize,
    out: &mut crate::drawables::Drawables,
) {
    let Some(node) = doc.get_node(node_id) else {
        return;
    };
    let (width, height) = size_in_pt(node.final_layout.size);

    let height = if let Some(frag) = ctx.pagination_geometry.get(&node_id).and_then(|g|g.moved_box())
        { frag.height.in_pt() } else { height };
    let layout_children_guard = node.layout_children.borrow();
    let children: &[usize] = layout_children_guard.as_deref().unwrap_or(&node.children);

    if children.is_empty() {
        let mut style = extract_block_style(node, ctx.assets);
        if let Some(img) = node.element_data().filter(|e| e.name.local.as_ref() == "img")
            && get_attr(img, "src").is_none()
            && get_attr(img, "srcset").is_none()
            && get_attr(img, "alt").or_else(|| get_attr(img,"title")).is_none_or(|s| s.is_empty())
            && !node.parent.and_then(|id| doc.get_node(id)).and_then(|n| n.element_data())
                .is_some_and(|e| e.name.local.as_ref() == "picture")
        {
            let l = &node.unrounded_layout;
            style.empty_image_frame = l.size.width - l.border.left - l.border.right
                - l.padding.left - l.padding.right > 2.
                && l.size.height - l.border.top - l.border.bottom
                - l.padding.top - l.padding.bottom > 2.;
        }
        // For a single moved image use the fragment's locally snapped
        // extent. Split and repeated boxes retain their own slicing rules.
        let height = if style.empty_image_frame
            && let Some(g) = ctx.pagination_geometry.get(&node_id)
            && !g.is_repeat && let [frag] = g.fragments.as_slice() && frag.page_index > 0
        { frag.height.in_pt() } else { height };
        let content_box = compute_content_box(node, &style);
        // Check for pseudo images even on childless elements — e.g.
        // `<div class="icon"></div>` with `.icon::before { content: url(...) }`.
        let has_pseudo = pseudo::register_pseudo_content(doc, node, ctx, depth, content_box, out);
        if style.needs_block_wrapper() || has_pseudo {
            insert_block_entry(node, style, width, height, out);
        }
        // Plain leaf with neither style nor pseudo: nothing to record.
        return;
    }

    // Container node — walk children, snapshot before/after to compute
    // clip / opacity descendants.
    let style = extract_block_style(node, ctx.assets);
    let content_box = compute_content_box(node, &style);
    let clipping = style.has_overflow_clip();
    let (opacity, _visible) = extract_opacity_visible(node);
    // Track an opacity scope only when the block has fractional opacity
    // AND does NOT also clip — clip's `draw_under_clip` already wraps
    // descendants in `draw_with_opacity`, so the dual case is covered
    // there and recording it again would double-track.
    let opacity_scope = !clipping && opacity < 1.0;
    let mark = (clipping || opacity_scope).then(|| out.draw_mark());

    // Always insert the block entry — the dispatcher silently no-ops
    // when neither paint nor clip nor opacity applies, so leaving an
    // unstyled entry costs nothing and keeps abs/fixed descendants able
    // to look up their CB at render time.
    insert_block_entry(node, style, width, height, out);

    // A flex/grid split can run through a containing block rather
    // than a direct grid child. Follow a single wrapper to the split
    // formatting context. Tables own their border slicing separately.
    if (node.final_layout.border.top > 0. || node.final_layout.border.bottom > 0.)
        && ctx.pagination_geometry.get(&node_id).is_some_and(|g| g.is_split())
        && !ctx.column_styles.get(&node_id).is_some_and(|s| s.clone_decoration == Some(true))
        && (node.style.display == taffy::Display::Grid || children.iter().any(|&id| {
            let Some(child) = doc.get_node(id) else { return false };
            let split = |n: &blitz_dom::Node| ctx.pagination_geometry.get(&n.id).is_some_and(|g|g.is_split());
            if matches!(child.style.display, taffy::Display::Grid | taffy::Display::Flex) && split(child) { return true; }
            // A float can move intact while its decorated parent has
            // already started on the previous page. Slice that frame.
            if children.len() == 1 && crate::blitz_adapter::node_is_floating(child)
 { return true; }
            if children.len() != 1 || !split(child) { return false; }
            if child.flags.is_table_root() { return true; }
            // A continued column row does not restart its wrapper.
            if crate::blitz_adapter::is_multicol_container(child) { return true; }
            let ids = child.layout_children.borrow();
            let Some([inner]) = ids.as_deref() else { return false };
            doc.get_node(*inner).is_some_and(|inner| if inner.flags.is_table_root() {
                split(inner)
            } else {
                (inner.style.display == taffy::Display::Grid && split(inner))
                || (child.style.display == taffy::Display::Flex
                    && (inner.style.aspect_ratio.is_some() || inner.style.position == taffy::Position::Absolute))
            })
        }))
    {
        out.split_cells.insert(node_id);
    }

    // Walk in-flow children.
    positioned::walk_children_into_drawables(doc, children, ctx, depth, out);
    // Walk pseudo + absolutely-positioned descendants.
    pseudo::register_pseudo_content(doc, node, ctx, depth, content_box, out);

    if let Some(mark) = mark {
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

/// Insert a `BlockEntry` keyed by `node.id`. Idempotent in the sense that
/// callers may re-insert; the most recent value wins. Callers should pass
/// the canonical `style` derived from the node.
pub(super) fn insert_block_entry(
    node: &Node,
    style: BlockStyle,
    width: crate::units::Pt,
    height: crate::units::Pt,
    out: &mut crate::drawables::Drawables,
) {
    let (opacity, visible) = extract_opacity_visible(node);
    out.block_styles.insert(
        node.id,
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
}
