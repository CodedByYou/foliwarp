use super::*;

/// Dispatcher entry for `<table>` elements. Returns `true` when an entry
/// was inserted into `out.tables` (and any cell descendants registered).
pub(super) fn try_convert(
    doc: &BaseDocument,
    node_id: usize,
    ctx: &mut super::ConvertContext<'_>,
    depth: usize,
    out: &mut crate::drawables::Drawables,
) -> bool {
    let Some(node) = doc.get_node(node_id) else {
        return false;
    };
    let Some(elem_data) = node.element_data() else {
        return false;
    };
    if elem_data.name.local.as_ref() != "table" && !(node.flags.is_table_root() && positioned::is_absolutely_positioned(node)) {
        return false;
    }
    convert_table(doc, node, ctx, depth, out);
    true
}

// Row decorations occupy the full strip on a break. A cell's line cursor
// advances by only the lines that fit, and may finish before its siblings.
// Keep the original line fragments for the paragraph painter.
fn extend_row_frames(
    doc: &BaseDocument,
    ids: &[usize],
    ctx: &mut ConvertContext<'_>,
    out: &mut crate::drawables::Drawables,
) {
    let Some((_, height)) = ctx.viewport_size_px else {
        return;
    };
    let geometry = &mut ctx.pagination_geometry;
    for row in ids.chunk_by(|a, b| {
        doc.get_node(*a)
            .zip(doc.get_node(*b))
            .is_some_and(|(a, b)| {
                a.final_layout.location.y == b.final_layout.location.y
                    && a.final_layout.size.height == b.final_layout.size.height
            })
    }) {
        let Some(cell) = doc.get_node(row[0]) else {
            continue;
        };
        if cell.final_layout.size.height <= height {
            continue;
        }
        let Some(reference) = row
            .iter()
            .filter_map(|id| geometry.get(id))
            .filter(|g| g.is_split())
            .max_by_key(|g| g.fragments.len())
        else {
            continue;
        };
        let frames = &reference.fragments;
        if !row.iter().all(|&id| {
            doc.get_node(id).is_some_and(|c| c.flags.is_inline_root())
                && geometry.get(&id).is_some_and(|g| {
                    !g.is_repeat
                        && !g.fragments.is_empty()
                        && g.fragments.len() <= frames.len()
                        && g.fragments
                            .iter()
                            .zip(frames)
                            .all(|(f, r)| f.page_index == r.page_index && f.y == r.y)
                })
        }) {
            continue;
        }
        let Some((end, head)) = frames.split_last() else {
            continue;
        };
        let mut frames = head.to_vec();
        for f in &mut frames {
            f.height = (height - f.y.to_f32()).max(0.).as_px();
        }
        let mut end = end.clone();
        for &id in row {
            let Some(last) = geometry[&id].fragments.last() else {
                continue;
            };
            if last.page_index == end.page_index {
                let Some(cell) = doc.get_node(id) else {
                    continue;
                };
                let l = cell.final_layout;
                if cell.attr(blitz_dom::LocalName::from("rowspan")).is_some()
                    && last.height.to_f32() > cell.element_data().and_then(|e| e.inline_layout_data.as_ref())
                        .map_or(0., |t| t.layout.height()) { continue; }
                end.height = end
                    .height
                    .max(last.height + (l.padding.bottom + l.border.bottom).as_px());
            }
        }
        frames.push(end);
        for &id in row {
            let Some(g) = geometry.get_mut(&id) else {
                continue;
            };
            let original = std::mem::replace(&mut g.fragments, frames.clone());
            for f in &mut g.fragments {
                f.x = original[0].x;
                f.width = original[0].width;
            }
            out.cell_line_fragments.insert(id, original);
        }
    }
}

fn convert_table(
    doc: &BaseDocument,
    node: &Node,
    ctx: &mut ConvertContext<'_>,
    depth: usize,
    out: &mut crate::drawables::Drawables,
) {
    let (width, height) = size_in_pt(node.final_layout.size);
    let style = extract_block_style(node, ctx.assets);
    let clipping = style.has_overflow_clip();
    let (opacity, visible) = extract_opacity_visible(node);

    out.tables.insert(
        node.id,
        crate::drawables::TableEntry {
            style,
            opacity,
            visible,
            id: extract_block_id(node),
            layout_size: Some(Size { width, height }),
            width,
            cached_height: height,
            clip_descendants: Vec::new(),
        },
    );

    let mark = clipping.then(|| out.draw_mark());

    // A page break discards the fractional position of the rows above it.
    // Recover the first body row origin on each continuation page.
    let cells = node.layout_children.borrow();
    let ids = cells.as_deref().unwrap_or_default();
    // A table immediately following a page-spanning table starts at the
    // latter's local outer edge, including any fractional part lost at the break.
    if let Some((parent, page, end, local_end)) = out.continued_table_end.take()
        && node.layout_parent.get() == parent
        && (node.unrounded_layout.location.y - end).abs() < 0.001
    {
        // Carry the page-local bottom through a contiguous second table.
        let raw = &node.unrounded_layout;
        if ctx.pagination_geometry.get(&node.id).is_some_and(|g|
            g.fragments.len() == 1 && g.fragments[0].page_index == page)
        {
            out.continued_table_end = Some((parent, page, end + raw.size.height,
                local_end + raw.size.height));
        }
        for &id in ids {
            let Some(cell) = doc.get_node(id) else { continue };
            let Some(geom) = ctx.pagination_geometry.get(&id) else { continue };
            if geom.fragments.len() != 1 || geom.fragments[0].page_index != page { continue; }
            let offset = local_end + cell.unrounded_layout.location.y - geom.fragments[0].y.to_f32();
            if offset.abs() < 1.0 { out.cell_y.insert(id, offset); }
        }
    }
    if ctx.pagination_geometry.get(&node.id).is_some_and(|g| g.is_split()) {
        if !ctx.column_styles.get(&node.id).is_some_and(|s|s.clone_decoration==Some(true)) {
            out.split_cells.insert(node.id);
        }
        // Ordinary multipage tables split between rows. Avoid building
        // row groups unless at least one cell actually crossed a sheet.
        if ids.iter().any(|id| ctx.pagination_geometry.get(id).is_some_and(|g| g.is_split() && !g.is_repeat)) {
            extend_row_frames(doc, ids, ctx, out);
            for &id in ids {
                if !ctx.pagination_geometry.get(&id).is_some_and(|g| g.is_split() && !g.is_repeat) {
                    continue;
                }
                out.split_cells.insert(id);
                if node.collapsed_borders.is_none() && out.split_cells.contains(&node.id)
                    && !ctx.column_styles.get(&id).is_some_and(|s| s.clone_decoration == Some(true))
                {
                    out.split_row_frames.insert(node.id);
                    out.split_row_frames.insert(id);
                }
            }
        }
    }
    let generated_grid = ctx.running_store.paged_js && node.element_data()
        .is_some_and(|e|crate::blitz_adapter::get_attr(e,"data-repeat-container").is_some());
    let mut resumed = Vec::new();
    let mut page_padding = 0.0;
    let mut repeated_end = None;
    let mut page_bottoms = std::collections::BTreeMap::<u32, f32>::new();
    if let Some(table) = ctx.pagination_geometry.get(&node.id)
        && table.fragments.len() > 1
        // A cut within a cell already has a physical continuation height.
        // Rebasing the next row would erase small nonzero remainders.
        && !ids.iter().any(|id| ctx.pagination_geometry.get(id)
            .is_some_and(|g| !g.is_repeat && g.fragments.len() > 1))
        && let Some(first) = table.fragments.first()
        && let Some(last) = table.fragments.last()
    {
        let mut first_row = std::collections::BTreeMap::<u32, f32>::new();
        let mut body_top = f32::INFINITY;
        for &id in ids {
            let Some(cell) = doc.get_node(id) else { continue };
            let Some(geom) = ctx.pagination_geometry.get(&id) else { continue };
            if geom.is_repeat || geom.fragments.len() != 1 { continue; }
            let y = cell.unrounded_layout.location.y;
            let fragment = &geom.fragments[0];
            if fragment.page_index < last.page_index {
                page_bottoms.entry(fragment.page_index)
                    .and_modify(|v| *v = v.max(y + cell.unrounded_layout.size.height))
                    .or_insert(y + cell.unrounded_layout.size.height);
            }
            body_top = body_top.min(y);
            first_row.entry(geom.fragments[0].page_index)
                .and_modify(|v| *v = v.min(y)).or_insert(y);
        }
        let mut padding = 0.0;
        let mut ancestor = node.layout_parent.get();
        while let Some(n) = ancestor.and_then(|id| doc.get_node(id)) {
            if n.unrounded_layout.padding.top > 0.0
                && !(ctx.pagination_geometry.get(&n.id).is_some_and(|g| g.is_split())
                    && n.element_data().is_some_and(|e| matches!(e.name.local.as_ref(),"td" | "th"))
                    && !ctx.column_styles.get(&n.id).is_some_and(|s|s.clone_decoration == Some(true))) {
                padding = n.unrounded_layout.padding.top;
            }
            ancestor = n.layout_parent.get();
        }
        page_padding = padding;
        // The repeated header ends at the resumed body's block-start.
        // Its subpixel phase is independent of the original table margin.
        if body_top.is_finite() { repeated_end = Some(padding + body_top); }
        let repeats_header = ids.iter().any(|other| ctx.pagination_geometry.get(other)
            .is_some_and(|row| row.is_repeat));
        // A cloned header is a separate box in a generated sheet.
        // The first resumed row no longer shares its top border with it.
        let detached = generated_grid && repeats_header;
        let mut band_offset = 0.;
        if detached {
            // Cloned rows are outside the table grid. The collapsed
            // outer half-edge is not part of the cloned header height.
            let inset = ids.iter().filter(|id| ctx.pagination_geometry.get(id)
                .is_some_and(|g|g.is_repeat))
                .filter_map(|&id| doc.get_node(id))
                .map(|c| c.unrounded_layout.location.y)
                .reduce(f32::min).unwrap_or(0.);
            let outer = crate::pagination_layout::enclosing_repeat_band(doc,node.id)
                .filter(|n| ctx.pagination_geometry.get(&n.id).is_some_and(|g|g.is_repeat))
                .map_or(0., |n| n.unrounded_layout.size.height);
            band_offset = outer - inset;
            // A detached header closes its own grid. Its origin includes
            // any preceding repeated group and the fractional page inset.
            let phase = doc.print_offset.1 - doc.print_offset.1.round();
            repeated_end = repeated_end.map(|end| end + outer + phase);
        }
        // A top caption can move with the first fragment of a table.
        // Its previous sibling's fractional end then belongs to the old
        // sheet. Preserve only the caption-to-grid distance on the new one.
        let fresh_grid = first.page_index > 0 && !generated_grid
            && node.layout_parent.get().and_then(|id| doc.get_node(id)).is_some_and(|wrapper| {
                wrapper.flags.contains(blitz_dom::node::NodeFlags::CAPTION_WRAPPER)
                    && wrapper.children.last() == Some(&node.id)
                    && wrapper.children.first().and_then(|id| ctx.pagination_geometry.get(id))
                        .and_then(|g| g.fragments.first())
                        .is_some_and(|caption| caption.page_index == first.page_index
                            && caption.y.to_f32() == 0.)
            });
        for &id in ids {
            let Some(cell) = doc.get_node(id) else { continue };
            let Some(geom) = ctx.pagination_geometry.get(&id) else { continue };
            if fresh_grid && let Some(f) = geom.fragments.first()
                && f.page_index == first.page_index && cell.collapsed_borders.is_some()
            {
                let y = node.unrounded_layout.location.y + cell.unrounded_layout.location.y;
                let phase = y - f.y.to_f32();
                if phase.abs() <= 1. { out.cell_y.insert(id, phase); }
            }
            if geom.is_repeat || geom.fragments.len() != 1 { continue; }
            let f = &geom.fragments[0];
            if f.page_index <= first.page_index { continue; }
            // A reallocated row already has its page-local origin.
            if f.height.to_f32() > cell.final_layout.size.height
                || (f.y.to_f32() == 0. && cell.collapsed_borders.is_none() && padding == 0.
                    && node.final_layout.border.top == 0. && node.final_layout.padding.top == 0.)
            { continue; }
            let mut local = padding + body_top + (cell.unrounded_layout.location.y - first_row[&f.page_index]);
            if detached && let Some(edges) = cell.collapsed_borders.as_ref() {
                if last.page_index==f.page_index && !clipping {
                    out.positioned_cells.insert(id);
                }
                // When the header is detached, its final row cannot win
                // the resumed body's first collapsed border.
                if cell.unrounded_layout.location.y == first_row[&f.page_index]
                    && cell.primary_styles().is_some_and(|s|s.get_border().border_top_width.to_f32_px()==0.) {
                    resumed.push(id);
                }
                local += band_offset;
                local -= edges[0].0 * 0.5;
            }
            let offset = local - f.y.to_f32();
            if offset.abs() < 3.0 {
                // The resumed row starts at the shared edge's center, with
                // no fresh table block-start inset. This does not alter
                // the separately accounted outer end of the table.
                let at_edge = f.y.to_f32() == 0. && padding == 0.
                    && cell.collapsed_borders.as_ref().is_some_and(|e| e[0].0 > 0.)
                    && cell.unrounded_layout.location.y == first_row[&f.page_index]
                    && node.unrounded_layout.padding.top == 0.
                    && !repeats_header;
                let phase = if at_edge { 0. } else { offset };
                out.cell_y.insert(id, phase);
                if f.page_index == last.page_index
                    && let Some(edges) = cell.collapsed_borders.as_ref()
                    && edges[2].3
                {
                    let raw = &node.unrounded_layout;
                    let end = cell.unrounded_layout.location.y + cell.unrounded_layout.size.height + edges[2].0 * 0.5;
                    if (raw.size.height - end).abs() < 0.001 {
                        out.continued_table_end = Some((node.layout_parent.get(), f.page_index,
                            raw.location.y + raw.size.height,
                            local + cell.unrounded_layout.size.height + edges[2].0 * 0.5));
                    }
                }
            }
        }
    }
    // Resolve a nested table's cells from their containing cell's
    // physical origin. A snapped stitched offset can be on the other
    // side of a half-border after the containing row changes page.
    if !out.cell_y.is_empty() && node.collapsed_borders.is_some()
        && let Some(owner) = node.layout_parent.get()
        && let Some(&phase) = out.cell_y.get(&owner)
        && doc.get_node(owner).is_some_and(|cell| cell.collapsed_borders.is_some())
        && let Some(outer) = ctx.pagination_geometry.get(&owner)
        && let [parent] = outer.fragments.as_slice()
        && parent.page_index > 0 && parent.y.to_f32() == 0.
        && ctx.pagination_geometry.get(&node.id).is_some_and(|g| !g.is_split())
    {
        let top = parent.y.to_f32() + phase + node.unrounded_layout.location.y;
        for &id in ids {
            let Some(cell) = doc.get_node(id) else { continue };
            let Some(geom) = ctx.pagination_geometry.get(&id) else { continue };
            let [f] = geom.fragments.as_slice() else { continue };
            if f.page_index == parent.page_index && !geom.is_repeat {
                let local = top + cell.unrounded_layout.location.y;
                out.cell_y.insert(id, local - f.y.to_f32());
            }
        }
    }
    // At a break between complete rows a rowspan can continue
    // beside a shared edge. Close only the cells ending on that edge.
    if page_bottoms.is_empty() && node.collapsed_borders.is_some()
        && let Some(g) = ctx.pagination_geometry.get(&node.id)
        && let [first, second] = g.fragments.as_slice()
        && first.page_index < second.page_index
    {
        let mut end = f32::NEG_INFINITY;
        let mut start = f32::INFINITY;
        for &id in ids {
            let Some(cell) = doc.get_node(id) else { continue };
            let Some(geom) = ctx.pagination_geometry.get(&id) else { continue };
            let [f] = geom.fragments.as_slice() else { continue };
            let raw = &cell.unrounded_layout;
            if f.page_index == first.page_index {
                end = end.max(raw.location.y + raw.size.height);
            } else if f.page_index == second.page_index {
                start = start.min(raw.location.y);
            }
        }
        if end == start {
            page_bottoms.insert(first.page_index, end);
        }
    }
    // A physical page cut can create a new perimeter. Keep these on
    // the existing fragment closure path.
    // A later cell's background can cover an earlier segment because
    // the current painter interleaves fills and borders. Trimming that
    // later edge is only safe when all cell backgrounds are clear.
    let join = node.collapsed_borders.is_some()
        && ctx.pagination_geometry.get(&node.id).is_some_and(|g| !g.is_repeat)
        && ids.iter().all(|&id| doc.get_node(id).is_some_and(|n|
            n.primary_styles().is_some_and(|s|
                s.clone_background_color().resolve_to_absolute(&s.clone_color()).is_transparent()
                && s.clone_background_image().0.iter().all(|i|
                    matches!(i, ::style::values::computed::image::Image::None)))));
    // An early footer moves after all body groups in the content stream
    // as well as in the grid. Keep source IDs intact for CSS and links.
    let mut footer_order = None;
    let footer = crate::pagination_layout::footer_group(node);
    // Walk table children to recurse cells.
    for &child_id in &node.children {
        let Some(child_node) = doc.get_node(child_id) else {
            continue;
        };
        let start = (footer == Some(child_id) && node.children.last() != Some(&child_id))
            .then(|| out.draw_mark());
        let is_thead = is_table_section(child_node, "thead");
        collect_table_cells(doc, child_id, is_thead, join, ctx, depth, out);
        // Layout flattens rows into cells, but their paint layers survive.
        // Resolve each part once, in group → row → cell paint order.
        if is_thead || is_table_section(child_node, "tbody") || is_table_section(child_node, "tfoot") {
            paint_table_part(doc, child_node, true, ctx, out);
            for &row in &child_node.children {
                if let Some(row) = doc.get_node(row).filter(|n| is_table_section(n, "tr")) {
                    paint_table_part(doc, row, false, ctx, out);
                }
            }
        } else if is_table_section(child_node, "tr") {
            paint_table_part(doc, child_node, false, ctx, out);
        }
        if let Some(mark) = start {
            footer_order = Some((out.drawn_since(mark), out.draw_mark()));
        }
    }
    if let Some((footer, mark)) = footer_order
        && let Some(&last) = out.drawn_since(mark).last()
    {
        let anchor = last.saturating_add(1);
        out.anonymous_order.extend(footer.into_iter().map(|id| (anchor, id)));
    }

    // A shared border must follow all cell backgrounds. Anchor it at the
    // last cell only when the complete uniform single-fragment grid validates.
    let late = !join && !clipping && !ids.is_empty()
        && ctx.pagination_geometry.get(&node.id).is_some_and(|g| !g.is_repeat && g.fragments.len() == 1)
        && ids.iter().all(|id| out.block_styles.get(id).is_some_and(|cell|
            cell.style.collapsed_borders.is_some() && !cell.style.has_overflow_clip() && cell.style.rule_segments.is_none()));
    let segmented = (join || late) && segment_rules(doc, node, ids, ctx, out, late).is_some();
    // Paint an adjoining nested table frame in the background phase
    // before the neighbouring cell's inline replacement is composited.
    if !clipping && node.collapsed_borders.is_none() && visible && opacity == 1. {
        for pair in ids.windows(2) {
            let [before,after] = *pair else {continue};
            let (Some(first), Some(second)) = (doc.get_node(before),doc.get_node(after)) else {continue};
            if first.parent != second.parent { continue; }
            let ([image],[nested]) = (first.children.as_slice(),second.children.as_slice()) else {continue};
            if !out.block_styles.get(image).is_some_and(|e|e.style.empty_image_frame) {continue;}
            if !out.tables.get(nested).is_some_and(|e| e.visible && e.opacity==1.
                && e.style.rule_segments.is_some() && !e.style.has_overflow_clip()) { continue; }
            if [before,after].iter().all(|id| out.block_styles.get(id).is_none_or(|b|
                !b.style.has_overflow_clip() && b.visible && b.opacity==1. && b.style.background_color.is_none()
                && b.style.background_layers.is_empty())) {
                out.visible_overflow.push((before,*nested));
            }
        }
    }
    if !segmented {
        for id in resumed {
            if let Some(block) = out.block_styles.get_mut(&id)
                && let Some(edges) = block.style.collapsed_borders.as_mut() {
                edges[0].1=false;
            }
        }
    }
    // Repeated headers have a new subpixel origin on continuation pages.
    if !page_bottoms.is_empty() {
        for &id in ids {
            let Some(geom) = ctx.pagination_geometry.get(&id) else { continue };
            if !geom.is_repeat || geom.fragments.len() < 2 { continue; }
            let Some(cell) = doc.get_node(id) else { continue };
            let Some(block) = out.block_styles.get_mut(&id) else { continue };
            if generated_grid && !clipping {out.positioned_cells.insert(id);}
            // An independently repeated header fragment closes its bottom
            // edge even where the following body row owns the same rule.
            if !segmented && let Some(end) = repeated_end
                && block.style.collapsed_borders.is_some_and(|edges|
                !edges[2].1 && edges[2].0.to_f32() == 0.75)
                && block.style.border_colors[2][3] == 255
                && let Some(row) = cell.parent.and_then(|id|doc.get_node(id))
                && let Some(section) = row.parent.and_then(|id|doc.get_node(id))
                && is_table_section(section,"thead")
                && section.children.iter().rev().filter_map(|&id|doc.get_node(id))
                    .find(|n|n.element_data().is_some_and(|e|e.name.local.as_ref()=="tr")).is_some_and(|n|n.id == row.id) {
                block.style.repeat_close_after = Some((geom.fragments[0].page_index, end));
            }
            let raw = &cell.unrounded_layout;
            let snap = &cell.final_layout;
            let inset = raw.padding.top + raw.border.top - snap.padding.top - snap.border.top;
            let mut original = inset;
            let mut cursor = Some(cell);
            while let Some(n) = cursor {
                original += n.unrounded_layout.location.y - n.final_layout.location.y;
                cursor = n.layout_parent.get().and_then(|id| doc.get_node(id));
            }
            let repeated = page_padding + raw.location.y - geom.fragments[1].y.to_f32() + inset;
            if (repeated - original).abs() < 1.0 {
                block.style.repeat_baseline_delta =
                    ((repeated + 0.5).floor() - (original + 0.5).floor()) * 0.75;
            }
            if generated_grid && !segmented && !clipping
                && let Some((_,end)) = block.style.repeat_close_after
                && let Some(css) = cell.primary_styles()
                && let Some(edges) = block.style.collapsed_borders {
                // The absolutely positioned clone starts at the grid's
                // inner edge. Resolve the new outside half-borders against
                // the header itself instead of borrowing the table's.
                let b=css.get_border();
                let left=b.border_left_width.to_f32_px();
                let right=b.border_right_width.to_f32_px();
                let start = raw.location.x == node.unrounded_layout.border.left || raw.location.x==edges[3].0.to_f32()/1.5;
                let finish = (raw.location.x + raw.size.width + edges[1].0.to_f32()/1.5-node.unrounded_layout.size.width).abs()<1./64.;
                if (start && edges[3].0.to_f32()>0.) || (finish && edges[1].0.to_f32()>0.) {
                    let mut copy=block.clone();
                    let x=if start {left*0.5} else {0.};
                    let r=if finish {right*0.5} else {0.};
                    let u=doc.print_offset.0 + raw.location.x;
                    let dx=(u+x).round()-u.round();
                    let dr=(u+raw.size.width-r).round()-(u+raw.size.width).round();
                    if let Some(size) = copy.layout_size.as_mut() {
                        size.width=(snap.size.width+dr-dx).as_px().in_pt();
                        size.height=(end.round()-geom.fragments[1].y.to_f32()).as_px().in_pt();
                    }
                    let style=&mut copy.style;
                    if left>0. && right>0. && start && finish {
                        // An independent closed frame owns both corner joints.
                        style.repeat_close_after=None;
                        style.edge_delta[2]=(end.floor()-end.round())*0.75;
                        if let Some(e)=style.collapsed_borders.as_mut(){e[2].1=true;}
                    }
                    if start {
                        style.padding[3]=(style.padding[3].to_f32()+(left-raw.border.left-dx)*0.75).as_pt();
                        style.edge_delta[3]-=dx*0.75;
                    }
                    if finish {style.edge_delta[1]-=dr*0.75;}
                    if let Some(e)=style.collapsed_borders.as_mut(){
                        if start && left==0. {e[3].1=false;}
                        if finish && right==0. {e[1].1=false;}
                    }
                    out.detached_headers.insert(id,(dx*0.75,copy));
                }
            }
        }
    }
    // The next row owns a shared horizontal edge in continuous layout.
    // When it lands on another page, close the preceding fragment as well.
    // A segmented grid already emits that edge at its page boundary.
    if !segmented && !page_bottoms.is_empty() {
        for &id in ids {
            let Some(geom) = ctx.pagination_geometry.get(&id) else { continue };
            if geom.is_repeat || geom.fragments.len() != 1 { continue; }
            let Some(&end) = page_bottoms.get(&geom.fragments[0].page_index) else { continue };
            let Some(cell) = doc.get_node(id) else { continue };
            let raw = &cell.unrounded_layout;
            if (raw.location.y + raw.size.height - end).abs() < 0.01
                && let Some(block) = out.block_styles.get_mut(&id)
            {
                close_row_edge(&mut block.style);
            }
        }
    }
    if generated_grid && !segmented && !clipping {
        let mut head_end = 0.;
        let mut spans = Vec::new();
        let mut previous_end = None::<(f32, f32, bool)>;
        for &id in ids {
            let Some(cell)=doc.get_node(id) else {continue};
            let Some(block)=out.block_styles.get_mut(&id) else {continue};
            let style=&mut block.style;
            let Some(edges)=style.collapsed_borders else {continue};
            if !edges.iter().all(|e|matches!(e.0.to_f32(),0.|0.75)) {continue;}
            let raw=&cell.unrounded_layout;
            if cell.parent.and_then(|i|doc.get_node(i)).and_then(|r|r.parent)
                .and_then(|i|doc.get_node(i)).is_some_and(|n|is_table_section(n,"thead")) {
                head_end = f32::max(head_end,raw.location.y+raw.size.height);
                if cell.attr("colspan".into()).is_some_and(|v|v.parse::<usize>().is_ok_and(|n|n>1)) {
                    spans.push(raw.location.x..raw.location.x+raw.size.width);
                }
            }
            let after_header = head_end>0. && raw.location.y==head_end;
            style.grid_paint_order=!after_header;
            if edges[0].0.to_f32()==0. && style.edge_phase[0] {style.edge_delta[0]+=0.75;}
            if edges[3].0.to_f32()==0.75 && cell.unrounded_layout.location.x>0.5
                && !(after_header && spans.iter().any(|r|r.start<raw.location.x && raw.location.x<r.end)) {
                style.join_trim[0]=true;
            }
            style.join_trim[2]=raw.location.y > 0.5 && edges[0].0.to_f32()>0.;
            // A vertical cell border ties its own closing border at the joint.
            // A closing border from the cell outranks a table-owned side.
            if edges[2].0.to_f32() > 0. && let Some(css) = cell.primary_styles() {
                let border = css.get_border();
                // At a shared joint a preceding cell's closing border wins
                // a tie with a side supplied only by the following cell.
                let start = raw.location.x;
                let bottom = raw.location.y + raw.size.height;
                let has_end = border.border_right_width.to_f32_px() > 0.;
                let earlier_closure = previous_end.is_some_and(|(x, y, side)|
                    !side && y == bottom && (x - start).abs() < 1. / 64.);
                style.trim_inline_ends = [
                    !has_end,
                    border.border_left_width.to_f32_px() == 0. || earlier_closure,
                ];
                previous_end = Some((start + raw.size.width, bottom, has_end));
            }
        }
    }
    if !segmented && !clipping && !page_bottoms.is_empty() {
        let _ = repeated_rules(doc,node,ids,ctx,out);
    }
    if let Some(mark) = mark {
        let descendants: Vec<usize> = out
            .drawn_since(mark)
            .into_iter()
            .filter(|&id| id != node.id)
            .collect();
        if let Some(entry) = out.tables.get_mut(&node.id) {
            entry.clip_descendants = descendants;
        }
    }
}

fn is_table_section(node: &Node, section_name: &str) -> bool {
    if let Some(elem) = node.element_data() {
        elem.name.local.as_ref() == section_name
    } else {
        false
    }
}

// A repeated header creates a second set of closing horizontal rules.
// Resolve the cell edges first and defer the uniform grid until every
// background on this page has been painted. A body cell with a single
// fragment serves as an anchor. Unsupported grids keep the cell painter.
fn repeated_rules(doc:&BaseDocument,node: &Node, ids: &[usize], ctx: &ConvertContext<'_>,
    out: &mut crate::drawables::Drawables) -> Option<()> {
    use blitz_dom::node::SpecialElementData;
    use crate::draw_primitives::{BorderStyleValue, collapsed_rect};
    let SpecialElementData::TableRoot(table) = &node.element_data()?.special_data else {return None};
    let roots = &ctx.pagination_geometry.get(&node.id)?.fragments;
    if roots.len()<2 || ids.is_empty() {return None;}
    let rtl = node.primary_styles()?.clone_direction()==::style::computed_values::direction::T::Rtl;
    let width = table.cell_tracks().map(|(_, [_,_,r,_])|r).max()?;
    if width==0 || width>ids.len() {return None;}
    let color = out.block_styles.get(ids.first()?)?.style.border_colors[0];
    if color[3]!=255 {return None;}
    let mut cuts=vec![None;width+1];
    let mut sheets=vec![(None,Vec::new()); roots.len()];
    let mut has_repeat=false;
    let mut last_row=None;
    let mut continued_group=false;
    let mut section=None;
    let mut first_row=None;
    let mut clear=true;
    let mut count=0;
    for (id,[l,t,r,b]) in table.cell_tracks() {
        if ids.get(count)!=Some(&id) || b!=t+1 || l>=r || r>width {return None;}
        count+=1;
        let entry=out.block_styles.get(&id)?;
        let style=&entry.style;
        let group=doc.get_node(doc.get_node(id)?.parent?)?.parent;
        if group!=section {
            first_row=section.map(|_|t);
            section=group;
        }
        clear &= style.background_color.is_none_or(|c| c[3]==0) && style.background_layers.is_empty();
        let size=entry.layout_size.as_ref()?;
        let edges=style.collapsed_borders?;
        if !entry.visible || entry.opacity!=1. || style.rule_segments.is_some()
            || style.border_colors!=[color;4] || style.has_overflow_clip()
            || out.transforms.contains_key(&id) || edges.iter().any(|e| e.0.to_f32()!=0.75)
            || style.border_styles.iter().any(|s| !matches!(s, BorderStyleValue::Solid)) {return None;}
        let geom=ctx.pagination_geometry.get(&id)?;
        if !geom.is_repeat && geom.fragments.len()!=1 {return None;}
        has_repeat|=geom.is_repeat && geom.fragments.len()>1;
        for f in &geom.fragments {
            let page=(f.page_index.checked_sub(roots[0].page_index)?) as usize;
            if roots.get(page)?.page_index!=f.page_index {return None;}
            let (anchor,parts)=sheets.get_mut(page)?;
            let x=f.x.in_pt().to_f32();
            let y=f.y.in_pt().to_f32();
            let w=size.width.to_f32();
            let h=if geom.fragments.len()>1 && f.height.to_f32()>0. {f.height.in_pt().to_f32()}else{size.height.to_f32()};
            if !geom.is_repeat {
                if last_row!=Some(t) {
                    continued_group=anchor.is_some() || page==0;
                    last_row=Some(t);
                }
                *anchor=Some((id,x,y));
            }
            let close=style.repeat_close_after.filter(|&(first,_)|f.page_index>first)
                .map(|(_,end)| end-f.y.to_f32());
            let col=if rtl {width-r} else {l};
            if r==l+1 {
                let left=x+style.edge_delta[3];
                let start=left+if style.join_trim[0]{0.75}else{0.};
                let center=left+if style.edge_phase[3]{0.75}else{0.};
                cuts[l]=Some((start,center));
            }
            for side in [3,1,0,2] {
                if !edges[side].1 && !(side==2 && close.is_some()){continue;}
                let mut rect=collapsed_rect(style,side,x,y,w,h,close);
                if rect[2]<=0. || rect[3]<=0. {continue;}
                // At a row-group boundary the preceding section paints
                // the entire shared horizontal edge before the new row.
                let first=side==0 && first_row==Some(t) && continued_group;
                let end=side==2;
                let vertical=side%2==1;
                let slot=if vertical && ((side==1)!=rtl) {col+(r-l)} else {col};
                // Keep each underlying track as a separate fill even when
                // the row above or below has a spanning cell.
                let right=rect[0]+rect[2];
                if !vertical && r>l+1 {
                    if rtl {return None;}
                    for k in l+1..r {
                        let (start,center)=cuts[k]?;
                        let cut=if end {center}else{start};
                        if cut<=rect[0] || cut>=right {return None;}
                        parts.push(((t,end,!first,k-1,true),[rect[0],rect[1],cut-rect[0],rect[3]]));
                        rect[0]=cut;
                    }
                    rect[2]=right-rect[0];
                }
                parts.push(((t,end,!first,if vertical {slot}else{col+r-l-1},!vertical),rect));
            }
        }
    }
    if !has_repeat || count!=ids.len() || sheets.iter().any(|s|s.0.is_none()){return None;}
    for id in ids {
        let style=&mut out.block_styles.get_mut(id)?.style;
        for edge in style.collapsed_borders.as_mut()? {edge.1=false;}
        style.repeat_close_after=None;
    }
    for (page,(anchor,mut parts)) in sheets.into_iter().enumerate() {
        let (id,x,y)=anchor?;
        if clear && page==0
            && let Some(parent)=node.layout_parent.get().and_then(|i|doc.get_node(i))
            && parent.style.display==taffy::Display::Block
            && let Some(ids)=parent.layout_children.borrow().as_deref()
            && let Some([prev,_])=ids.windows(2).find(|pair|pair[1]==node.id)
            && let Some(before)=doc.get_node(*prev)
            && before.style.overflow.y==taffy::Overflow::Visible
            && [before,node].iter().all(|n|n.primary_styles().is_some_and(|s|
                matches!(s.get_box().clone_position(),::style::properties::longhands::position::computed_value::T::Static))
                && !crate::blitz_adapter::node_is_floating(n))
            && let Some(frame)=out.tables.get(&node.id)
            && frame.style.background_color.is_none_or(|c|c[3]==0) && frame.style.background_layers.is_empty()
        {
            // A static transparent grid paints behind overflowing inline ink.
            if let Some(pair)=out.visible_overflow.iter_mut().find(|p|**p==(*prev,node.id)) {
                pair.1=id;
            } else { out.visible_overflow.push((*prev,id)); }
        }
        parts.sort_unstable_by_key(|p| p.0);
        let plan=parts.into_iter().map(|(_, [a,b,w,h])| [a-x,b-y,w,h]).collect();
        out.block_styles.get_mut(&id)?.style.rule_segments=Some(plan);
    }
    Some(())
}

// A spanning cell suppresses interior edges but not the track boundaries
// along its perimeter. Keep the earliest source owner for each segment.
// For uniform rules, both axes can win at a corner of the same owner.
fn segment_rules(doc: &BaseDocument, node: &Node, ids: &[usize], ctx: &ConvertContext<'_>,
    out: &mut crate::drawables::Drawables, late: bool) -> Option<()> {
    use blitz_dom::node::SpecialElementData;
    let SpecialElementData::TableRoot(table) = &node.element_data()?.special_data else {return None};
    let roots = &ctx.pagination_geometry.get(&node.id)?.fragments;
    let root = roots.first()?;
    let split = roots.len()>1;
    // Nested frames participate in the cell background phase. A shared
    // grid that precedes them can invert coverage even with a gap between
    // the two borders. Pick a later paint anchor on each physical page.
    let nested=ids.iter().any(|&id| doc.get_node(id).is_some_and(|cell|
        cell.children.iter().any(|child|out.tables.contains_key(child))));
    let mut width = 0;
    let mut height = 0;
    for (_, [_,_,r,b]) in table.cell_tracks() {
        width = width.max(r);
        height = height.max(b);
    }
    if width==0 || height==0 || width.checked_mul(height)? > ids.len()*8 {return None;}
    // A row can move as a unit. Reuse logical edge ownership, but
    // resolve the start and end on each side of the cut independently.
    // Fall back for repeated rows, a split within a row, or a page
    // without an untransformed single-page cell to anchor its rules.
    let mut rows = if split { vec![None;height] } else {Vec::new()};
    let mut coordinates = vec![None;width+height+2];
    let (xs,ys) = coordinates.split_at_mut(width+1);
    let mut phases = vec![false;width+height+2];
    let (xc,yc) = phases.split_at_mut(width+1);
    let mut color = None;
    // The two entries at a grid point own the horizontal and vertical
    // segments that start there. Absent segments never win intersections.
    let stride = width+2;
    let mut owners = vec![[usize::MAX;2];stride*(height+2)];
    let index = |x:usize,y:usize| (y+1)*stride + x+1;
    let mut budget = ids.len()*12;
    let mut boundaries = vec![false;height+1];
    let mut group=None;
    for (order,(id,[l,t,r,b])) in table.cell_tracks().enumerate() {
        if ids.get(order)!=Some(&id) || l>=r || t>=b { return None; }
        let n = doc.get_node(id)?;
        let section = n.parent.and_then(|i|doc.get_node(i)).and_then(|row|row.parent);
        if group != section {
            boundaries[t]=group.is_some();
            group=section;
        }
        let cell = out.block_styles.get(&id)?;
        let style = &cell.style;
        let edges = style.collapsed_borders?;
        let tint = *color.get_or_insert(style.border_colors[0]);
        if tint[3]!=255 || style.border_colors != [tint;4] || edges.iter().any(|e|e.0.to_f32()!=0.75)
            || !style.border_styles.iter().all(|s|matches!(s, crate::draw_primitives::BorderStyleValue::Solid
                | crate::draw_primitives::BorderStyleValue::Inset | crate::draw_primitives::BorderStyleValue::Outset))
            || !cell.visible || cell.opacity!=1. || out.transforms.contains_key(&id) { return None; }
        let geom = ctx.pagination_geometry.get(&id)?;
        let frag = geom.fragments.first()?;
        let [dt,dr,db,dl] = style.edge_delta;
        [yc[t],xc[r],yc[b],xc[l]] = style.edge_phase;
        let x = frag.x.to_f32()-root.x.to_f32();
        let size = n.final_layout.size;
        if *xs[l].get_or_insert(x+dl/0.75) != x+dl/0.75
            || *xs[r].get_or_insert(x+size.width+dr/0.75) != x+size.width+dr/0.75 {return None;}
        if split {
            if geom.is_repeat || style.has_overflow_clip() || geom.fragments.len()>b-t {return None;}
            if b==t+1 {
                let start = frag.y.to_f32()+dt/0.75;
                let end = (frag.y.to_f32()+frag.height.to_f32()+db/0.75).round();
                let row = rows[t].get_or_insert((frag.page_index,start,end,id,frag.x.to_f32(),frag.y.to_f32()));
                if row.0!=frag.page_index || row.1!=start {return None;}
                row.2=row.2.max(end);
                if nested && style.rule_segments.is_none() {
                    (row.3,row.4,row.5)=(id,frag.x.to_f32(),frag.y.to_f32());
                }
            }
        } else {
            if geom.fragments.len()!=1 || frag.page_index!=root.page_index {return None;}
            let y = frag.y.to_f32()-root.y.to_f32();
            // Use the same snapped cell extent as collect_table_cells.
            // Mixing a stitched height with local deltas invents a gap
            // between adjacent rows and disables shared border painting.
            let h = geom.moved_box().map_or(size.height, |f| f.height.to_f32());
            let bottom = y + h + db / 0.75;
            if *ys[t].get_or_insert(y+dt/0.75)!=y+dt/0.75
                || *ys[b].get_or_insert(bottom) != bottom {return None;}
        }
        budget = budget.checked_sub(r-l+b-t)?;
        for i in l..r {
            for j in [t,b] {let slot=&mut owners[index(i,j)][0]; *slot=(*slot).min(order);}
        }
        for j in t..b {
            for i in [l,r] {let slot=&mut owners[index(i,j)][1]; *slot=(*slot).min(order);}
        }
    }
    // A merged track without a separate physical start has zero extent.
    for i in (1..width).rev() {if xs[i].is_none(){xs[i]=xs[i+1];xc[i]=xc[i+1];}}
    for j in 1..height {if ys[j].is_none(){ys[j]=ys[j-1];yc[j]=yc[j-1];}}
    // Validate the complete plan before suppressing individual cell edges.
    if split {
        for (id,[_,t,_,b]) in table.cell_tracks() {
            let mut fragments = ctx.pagination_geometry.get(&id)?.fragments.iter();
            let mut previous = None;
            for row in &rows[t..b] {
                let page = (*row)?.0;
                if previous != Some(page) {
                    if fragments.next()?.page_index!=page {return None;}
                    previous = Some(page);
                }
            }
            if fragments.next().is_some() {return None;}
        }
    }
    let mut plans = Vec::with_capacity(if split {roots.len()} else {0});
    let rtl=node.primary_styles()?.clone_direction()==::style::computed_values::direction::T::Rtl;
    let mut lo=0;
    for root in roots {
        let (hi,anchor,dx,dy) = if split {
            let (page,..) = (*rows.get(lo)?)?;
            if page!=root.page_index {return None;}
            let mut hi=lo;
            while hi<height {
                let (next,y,end,_,_,_)=rows[hi]?;
                if next!=page {break;}
                if hi>lo && ys[hi]!=Some(y) {return None;}
                ys[hi]=Some(y);
                ys[hi+1]=Some(end);
                hi+=1;
            }
            let (_,_,_,id,ax,ay)=if nested {rows[hi-1]?} else {rows[lo]?};
            (hi,Some(id),root.x.to_f32()-ax,-ay)
        } else if late || nested {
            let last = *ids.last()?;
            if out.block_styles.get(&last)?.style.rule_segments.is_some() {return None;}
            let at = ctx.pagination_geometry.get(&last)?.fragments.first()?;
            (height, Some(last), root.x.to_f32()-at.x.to_f32(), root.y.to_f32()-at.y.to_f32())
        } else {(height,None,0.,0.)};
        let mut parts=Vec::with_capacity((hi-lo)*(width+1)*2);
        for j in lo..=hi {
            // Traverse in logical inline order. Adjacent opaque strokes
            // still share antialiased edge samples on fractional devices.
            // Traverse section closing edges as a horizontal run.
            let separated=boundaries[j] && j>lo && j<hi;
            for k in 0..2*(width+1) {
                let (column,axis)=if separated {(k%(width+1),k/(width+1))}
                    else {(k/2,1-k%2)};
                {
                    if axis==0 && column==width {continue;}
                    let i=if rtl {width-column-usize::from(axis==0)} else {column};
                    let start=index(i,j);
                    if axis==1 && j==hi {continue;}
                    let owner=owners[start][axis];
                    if owner==usize::MAX {continue;}
                    let end=start+if axis==0 {1} else {stride};
                    let extension = |p:usize, at_end:bool| {
                        let h = owners[p][0].min(owners[p-1][0]);
                        let v = if split && p/stride == lo+1 {owners[p][1]}
                            else {owners[p][1].min(owners[p-stride][1])};
                        let grow = if h==usize::MAX || v==usize::MAX {
                            if axis==0 {xc[i+usize::from(at_end)]}else{yc[j+usize::from(at_end)]}
                        } else { (owner==h.min(v))==at_end };
                        if grow {1.} else {0.}
                    };
                    let a=if split && lo>0 && j==lo && axis==1 {0.} else {extension(start,false)};
                    let z=extension(end,true);
                    // Coincident tracks still have a painted join. A horizontal
                    // cap survives a merged column. A vertical through an empty
                    // row starts at the previous join instead of skipping it.
                    let part=if axis==0 {
                        let len = xs[i+1]?-xs[i]?+z-a;
                        let cap = xs[i] != xs[width] && xs[i] == xs[i+1] && owners[start][1]==usize::MAX && owners[start-stride][1]==usize::MAX;
                        [xs[i]?+a,ys[j]?,if cap {len.max(1.)} else {len},1.]
                    } else {
                        let a = if j>0 && j+1<height && ys[j]==ys[j-1] && owners[start][0]==usize::MAX
                            && owners[start-1][0]==usize::MAX {0.} else {a};
                        [xs[i]?,ys[j]?+a,1.,ys[j+1]?-ys[j]?+z-a]
                    };
                    let [x,y,w,h] = part;
                    let clipped = if split && lo>0 {y.min(0.)} else {0.};
                    if w>0. && h+clipped>0. {
                        parts.push([x+dx,y-clipped+dy,w,h+clipped].map(|v|v*0.75));
                    }
                }
            }
        }
        if let Some(id) = anchor {
            plans.push((id,parts.into_boxed_slice()));
        } else {
            let style=&mut out.tables.get_mut(&node.id)?.style;
            style.border_colors[0]=color?;
            style.rule_segments=Some(parts.into_boxed_slice());
        }
        lo=hi;
    }
    if lo!=height {return None;}
    for (id,parts) in plans {
        // The last eligible cell may itself hold a table, for example
        // when its neighbour spans the break. Its nested frame must
        // precede this grid. Keep all cell text in document order.
        if nested && let Some(child)=joinable_anchor(doc,ctx,out,id)
            && child > id && !out.visible_overflow.iter().any(|&(source,_)| source==id)
        {
            out.visible_overflow.push((id,child));
        }
        let style = &mut out.block_styles.get_mut(&id)?.style;
        style.border_colors[0]=color?;
        style.rule_segments=Some(parts);
    }
    for id in ids {
        if let Some(edges)=out.block_styles.get_mut(id)?.style.collapsed_borders.as_mut() {
            for edge in edges {edge.1=false;}
        }
    }
    Some(())
}

fn joinable_anchor(doc: &BaseDocument, ctx: &ConvertContext<'_>,
    out: &crate::drawables::Drawables, id: usize) -> Option<usize> {
    let cell = out.block_styles.get(&id)?;
    let style = &cell.style;
    if !cell.visible || cell.opacity != 1. || style.has_overflow_clip()
        || style.background_color.is_some_and(|c| c[3] != 0)
        || !style.background_layers.is_empty() {return None;}
    let child = *doc.get_node(id)?.children.iter().find(|c| out.tables.contains_key(*c))?;
    let geom = ctx.pagination_geometry.get(&child)?;
    (!geom.is_repeat && geom.fragments.len()==1).then_some(child)
}

fn paint_table_part(doc: &BaseDocument, part: &Node, group: bool,
    ctx: &ConvertContext<'_>, out: &mut crate::drawables::Drawables) {
    let Some(styles) = part.primary_styles() else { return };
    if styles.clone_background_color().resolve_to_absolute(&styles.clone_color()).is_transparent()
        && styles.get_background().background_image.0.iter().all(|i|
            matches!(i, ::style::values::computed::image::Image::None)) { return; }
    let mut paint = extract_block_style(part, ctx.assets);
    let paint = std::sync::Arc::new(crate::draw_primitives::BlockStyle {
        background_color: paint.background_color,
        background_layers: std::mem::take(&mut paint.background_layers),
        ..Default::default()
    });
    let mut raw_origin = [f32::INFINITY; 2];
    let mut cells = Vec::new();
    let (mut left, mut top, mut right, mut bottom) =
        (f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY);
    let rows = if group { part.children.as_slice() } else { std::slice::from_ref(&part.id) };
    for &row in rows {
        let Some(row) = doc.get_node(row) else { continue };
        for &id in &row.children {
            let Some(cell) = doc.get_node(id) else { continue };
            if !(is_table_section(cell, "td") || is_table_section(cell, "th"))
                || cell.flags.contains(blitz_dom::node::NodeFlags::COLLAPSED_CELL) { continue; }
            let l = &cell.final_layout;
            if l.size.width <= 0. || l.size.height <= 0. { continue; }
            left = left.min(l.location.x);
            top = top.min(l.location.y);
            right = right.max(l.location.x + l.size.width);
            bottom = bottom.max(l.location.y + l.size.height);
            let raw = cell.unrounded_layout.location;
            raw_origin[0] = raw_origin[0].min(raw.x);
            raw_origin[1] = raw_origin[1].min(raw.y);
            cells.push(cell);
        }
    }
    for cell in cells {
        let l = &cell.final_layout;
        if !out.block_styles.contains_key(&cell.id) {
            let (w, h) = size_in_pt(l.size);
            super::block::insert_block_entry(cell, extract_block_style(cell, ctx.assets), w, h, out);
        }
        if let Some(entry) = out.block_styles.get_mut(&cell.id) {
            // Painting a second opaque fill under an opaque cell can
            // double the antialiased coverage at its outer edges.
            if entry.style.background_color.is_some_and(|c| c[3] == 255) { continue; }
            entry.style.table_backgrounds.get_or_insert_with(Default::default)
                .push(crate::draw_primitives::TableBackground {
                    unsnapped_offset: [cell.unrounded_layout.location.x - raw_origin[0],
                        cell.unrounded_layout.location.y - raw_origin[1]].map(|v|v*0.75),
                    unsnapped_size: [cell.unrounded_layout.size.width, cell.unrounded_layout.size.height].map(|v|v*0.75),
                    paint: paint.clone(),
                    area: [left - l.location.x, top - l.location.y, right - left, bottom - top]
                        .map(|v| v * 0.75),
                });
        }
    }
}

fn collect_table_cells(
    doc: &BaseDocument,
    node_id: usize,
    is_header: bool,
    join: bool,
    ctx: &mut ConvertContext<'_>,
    depth: usize,
    out: &mut crate::drawables::Drawables,
) {
    if depth >= MAX_DOM_DEPTH {
        return;
    }
    let Some(node) = doc.get_node(node_id) else {
        return;
    };

    let layout_children_guard = node.layout_children.borrow();
    let effective_children = layout_children_guard.as_deref().unwrap_or(&node.children);
    for &child_id in effective_children {
        let Some(child_node) = doc.get_node(child_id) else {
            continue;
        };
        if matches!(&child_node.data, NodeData::Comment) {
            continue;
        }
        if is_non_visual_element(child_node) {
            continue;
        }

        if child_node.flags.contains(blitz_dom::node::NodeFlags::COLLAPSED_CELL) {
            continue;
        }
        let cw = child_node.final_layout.size.width.as_px().in_pt();
        let ch = child_node.final_layout.size.height.as_px().in_pt();

        let child_effective_is_empty = child_node
            .layout_children
            .borrow()
            .as_deref()
            .unwrap_or(&child_node.children)
            .is_empty();
        if ch == Pt::ZERO && cw == Pt::ZERO && !child_effective_is_empty {
            let child_is_header = is_header || is_table_section(child_node, "thead");
            collect_table_cells(doc, child_id, child_is_header, join, ctx, depth + 1, out);
            continue;
        }

        if ch == Pt::ZERO && cw == Pt::ZERO {
            continue;
        }

        // Actual cell — recurse via convert_node so its block / paragraph
        // entries land in the standard maps.
        convert_node(doc, child_id, ctx, depth + 1, out);
        // A detached table owns its own edges and row geometry.
        if !child_node.flags.is_table_root() {
            finish_cell(doc, child_node, ctx, out, join);
        }
    }
}

// Closing rule ownership is shared by full and streamed fragments.
pub(crate) fn close_row_edge(style: &mut crate::draw_primitives::BlockStyle) {
    if let Some(edges) = style.collapsed_borders.as_mut()
        && edges[2].0.to_f32() > 0.0
    {
        // The vertical rule stops at the snapped row centre. The closing
        // horizontal rule starts at the outer edge, half a CSS px above.
        style.trim_fragment_end = edges[2].0.to_f32() == 0.75 && !style.edge_phase[2];
        edges[2].1 = true;
    }
}

pub(crate) fn finish_cell(doc: &BaseDocument, child_node: &Node, ctx: &ConvertContext<'_>,
    out: &mut crate::drawables::Drawables, join: bool) {
    let child_id = child_node.id;
    // A stretched row may grow on the next page. A rebased row
    // can also shrink when its two edges snap on a new sheet.
    // Empty cells use layout_size directly when painting borders.
    if let Some(g) = ctx.pagination_geometry.get(&child_id)
        && let [frag] = g.fragments.as_slice()
        && frag.page_index > 0
        && (frag.height.to_f32() > child_node.final_layout.size.height || g.moved_box().is_some())
        && let Some(size) = out.block_styles.get_mut(&child_id).and_then(|e|e.layout_size.as_mut())
    {
        size.height = frag.height.in_pt();
    }
    if let Some(entry) = out.block_styles.get_mut(&child_id)
        && entry.style.collapsed_borders.is_some()
    {
        // A leading edge owned by this cell is painted after its own
        // background, even if earlier cells have opaque backgrounds.
        let owns_leading = entry.style.collapsed_borders.is_some_and(|edges|
            edges.iter().all(|(w,_)|w.to_f32()==0.75) &&
            ((edges[3].1 && child_node.flags.contains(blitz_dom::node::NodeFlags::JOIN_LEFT))
            || (edges[1].1 && child_node.flags.contains(blitz_dom::node::NodeFlags::JOIN_RIGHT))));
        use blitz_dom::node::NodeFlags as Flags;
        // An interior transparent cell can join on both axes. The
        // preceding vertical segment already paints the intersection.
        // A cell background may conceal it, so retain the overlap there.
        let clear_cell = entry.style.background_color.is_none_or(|c|c[3] == 0)
            && entry.style.background_layers.is_empty();
        let owns_top = child_node.flags.contains(Flags::JOIN_TOP)
            && (clear_cell || !child_node.flags.intersects(Flags::JOIN_LEFT | Flags::JOIN_RIGHT))
            && entry.style.collapsed_borders.is_some_and(|edges| edges[0].1
                && edges.iter().all(|(w,_)|w.to_f32()==0.75))
            && entry.style.border_colors[0][3] == 255
            && entry.style.border_colors == [entry.style.border_colors[0];4];
        if join || owns_leading || owns_top {
            use blitz_dom::node::NodeFlags;
            let flags = child_node.flags;
            // A row-spanning edge can own the closing intersection
            // ahead of the preceding cell of the final row.
            entry.style.join_open_only = child_node.attr("rowspan".into())
                .is_some_and(|v| v.parse::<u16>().is_ok_and(|n| n>1));
            entry.style.join_trim = [flags.contains(NodeFlags::JOIN_LEFT),
                flags.contains(NodeFlags::JOIN_RIGHT), (join || owns_top) && flags.contains(NodeFlags::JOIN_TOP)
                    && ctx.pagination_geometry.get(&child_id).is_some_and(|g|g.fragments.first()
                        .is_some_and(|f| f.y.to_f32()>0.))];
        }
        let mut cursor = Some(child_node);
        let mut dx = 0.0;
        let mut dy = 0.0;
        while let Some(n) = cursor {
            dx += n.unrounded_layout.location.x - n.final_layout.location.x;
            dy += n.unrounded_layout.location.y - n.final_layout.location.y;
            cursor = n.layout_parent.get().and_then(|id| doc.get_node(id));
        }
        dy = out.cell_y.get(&child_id).copied().unwrap_or(dy);
        let size = child_node.unrounded_layout.size;
        let snap = child_node.final_layout.size;
        let mut height = snap.height;
        if let Some(g) = ctx.pagination_geometry.get(&child_id)
            && let Some(f) = g.moved_box()
        {
            dy = g.local_y - f.y.to_f32();
            height = f.height.to_f32();
            if let Some(s) = entry.layout_size.as_mut() { s.height = f.height.in_pt(); }
        }
        // Collapsed edges are floored in physical sheet coordinates.
        dx += doc.print_offset.0 - doc.print_offset.0.round();
        vertical_edges(&mut entry.style,dy,doc.print_offset.1,size.height,height);
        for (i, value) in [(1,dx + size.width - snap.width),(3,dx)] {
            let origin = out.print_origin_x;
            let outer = (value - origin).floor() + origin;
            entry.style.edge_delta[i] = outer * 0.75;
            entry.style.edge_phase[i] = value - outer >= 0.5;
            if ctx.running_store.paged_js && entry.style.collapsed_borders.is_some_and(|edges|edges[i].0.to_f32()==0.) {
                entry.style.edge_delta[i] = ((value + 0.5).floor() - if i==1 {1.} else {0.})*0.75;
            }
        }
    }
}

pub(crate) fn vertical_edges(
    style: &mut crate::draw_primitives::BlockStyle,
    mut dy: f32,
    offset: f32,
    raw_height: f32,
    height: f32,
) {
    dy += offset - offset.round();
    for (i, value) in [(0, dy), (2, dy + raw_height - height)] {
        let outer = value.floor();
        style.edge_delta[i] = outer * 0.75;
        style.edge_phase[i] = value - outer >= 0.5;
    }
}

#[cfg(test)]
mod tests {
    // --- overflow: hidden on <table> — clip_descendants path ---
    //
    // A table with `overflow: hidden` (or any non-Visible overflow) triggers
    // `has_overflow_clip()` → `clipping = true` → `draw_mark()` fires →
    // the `if let Some(mark) = mark { ... entry.clip_descendants = ... }` block
    // executes (lines 62–70 of table.rs). Without this test that entire block
    // is dead from the test runner's perspective.
    #[test]
    fn table_overflow_hidden_produces_valid_pdf() {
        let html = "<!DOCTYPE html><html><body>\
            <table style=\"overflow: hidden; width: 200px;\">\
                <tr><td style=\"width: 100px; height: 20px;\">Cell</td></tr>\
            </table>\
            </body></html>";
        let pdf = crate::engine::Engine::builder()
            .build()
            .render(html)
            .expect("render");
        assert!(pdf.starts_with(b"%PDF"));
    }

    // Targeted assertion: `clip_descendants` must be non-empty for a table
    // with `overflow: hidden` that contains real cell content.  This verifies
    // the assignment `entry.clip_descendants = descendants` (table.rs:70)
    // rather than just confirming the engine doesn't panic.
    #[test]
    fn table_overflow_hidden_populates_clip_descendants() {
        use crate::units::F32Units;
        use std::ops::DerefMut;

        let html = "<!DOCTYPE html><html><body>\
            <table style=\"overflow: hidden; width: 200px;\">\
                <tr><td style=\"width: 100px; height: 20px;\">A</td></tr>\
            </table>\
            </body></html>";

        let mut doc = crate::blitz_adapter::parse_and_layout(
            html,
            595.0_f32.as_px(),
            842.0_f32.as_px(),
            &[],
            true,
        );
        let column_styles = crate::blitz_adapter::extract_column_style_table(&doc, &[]);
        let multicol_geometry = crate::multicol_layout::run_pass(doc.deref_mut(), &column_styles);
        let pagination_geometry = crate::pagination_layout::run_pass(doc.deref_mut(), 842.0);
        let running_store = crate::gcpm::running::RunningElementStore::new();
        let mut ctx = crate::convert::ConvertContext {
            running_store: &running_store,
            assets: None,
            font_cache: Default::default(),
            string_set_by_node: Default::default(),
            counter_ops_by_node: Default::default(),
            bookmark_by_node: Default::default(),
            column_styles,
            multicol_geometry,
            pagination_geometry,
            link_cache: Default::default(),
            viewport_size_px: Some((595.0, 842.0)),
        };
        let d = crate::convert::dom_to_drawables(&doc, &mut ctx);

        assert!(!d.tables.is_empty(), "table entry must exist");
        let has_clipped = d.tables.values().any(|t| !t.clip_descendants.is_empty());
        assert!(
            has_clipped,
            "a table with overflow: hidden must have non-empty clip_descendants"
        );
    }

    // --- comment node inside <tbody> ---
    //
    // HTML5 keeps comment nodes inside their table-section parent rather than
    // foster-parenting them. `collect_table_cells` must skip them via the
    // `NodeData::Comment` guard (table.rs:104) rather than trying to lay them
    // out, so the real cell content still reaches the drawable maps.
    #[test]
    fn table_comment_in_tbody_produces_valid_pdf() {
        let html = "<!DOCTYPE html><html><body>\
            <table>\
                <tbody>\
                    <!-- comment node exercises NodeData::Comment guard -->\
                    <tr><td>Cell</td></tr>\
                </tbody>\
            </table>\
            </body></html>";
        let pdf = crate::engine::Engine::builder()
            .build()
            .render(html)
            .expect("render");
        assert!(pdf.starts_with(b"%PDF"));
    }

    // Regression: a table entry must be created even when the only content
    // before the first real row is an HTML comment.
    #[test]
    fn table_comment_before_rows_still_registers_table_entry() {
        use crate::units::F32Units;
        use std::ops::DerefMut;

        let html = "<!DOCTYPE html><html><body>\
            <table>\
                <tbody>\
                    <!-- comment before rows -->\
                    <tr><td style=\"width:50px;height:20px\">A</td></tr>\
                </tbody>\
            </table>\
            </body></html>";

        let mut doc = crate::blitz_adapter::parse_and_layout(
            html,
            595.0_f32.as_px(),
            842.0_f32.as_px(),
            &[],
            true,
        );
        let column_styles = crate::blitz_adapter::extract_column_style_table(&doc, &[]);
        let multicol_geometry = crate::multicol_layout::run_pass(doc.deref_mut(), &column_styles);
        let pagination_geometry = crate::pagination_layout::run_pass(doc.deref_mut(), 842.0);
        let running_store = crate::gcpm::running::RunningElementStore::new();
        let mut ctx = crate::convert::ConvertContext {
            running_store: &running_store,
            assets: None,
            font_cache: Default::default(),
            string_set_by_node: Default::default(),
            counter_ops_by_node: Default::default(),
            bookmark_by_node: Default::default(),
            column_styles,
            multicol_geometry,
            pagination_geometry,
            link_cache: Default::default(),
            viewport_size_px: Some((595.0, 842.0)),
        };
        let d = crate::convert::dom_to_drawables(&doc, &mut ctx);

        assert!(
            !d.tables.is_empty(),
            "table entry must be present in drawables even when tbody has a leading comment"
        );
        // Stronger assertion: the cell content must also have been converted.
        // `collect_table_cells` inserts `<td>` content via `convert_node`, which
        // produces paragraph entries for inline text. A non-empty `paragraphs`
        // map proves `collect_table_cells` walked past the comment and processed
        // the real `<tr><td>` — something `!d.tables.is_empty()` alone cannot
        // verify, since `TableEntry` is inserted before the child walk.
        assert!(
            !d.paragraphs.is_empty(),
            "cell content must be converted to paragraph drawables, \
             proving collect_table_cells walked past the comment node"
        );
    }
}
