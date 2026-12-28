use std::{ops::Range, sync::Arc};

use markup5ever::local_name;
use style::values::specified::box_::{DisplayInside, DisplayOutside};
use style::{Atom, computed_values::table_layout::T as TableLayout};
use taffy::{
    Dimension, LayoutPartialTree as _, ResolveOrZero, TrackSizingFunction, compute_leaf_layout,
    style_helpers,
};

use crate::BaseDocument;

use super::damage::{CONSTRUCT_BOX, CONSTRUCT_DESCENDENT, CONSTRUCT_FC};
use super::resolve_calc_value;

pub struct TableTreeWrapper<'doc> {
    pub(crate) doc: &'doc mut BaseDocument,
    pub(crate) ctx: Arc<TableContext>,
    pub(crate) resolved: Option<taffy::Style<Atom>>,
}

#[derive(Debug, Clone)]
pub struct TableContext {
    collapsed: Vec<bool>,
    auto_columns: bool,
    spacing: Option<f32>,
    hints: Vec<(usize, Dimension)>,
    rtl: bool,
    percentage_table_rtl: Option<bool>,
    style: taffy::Style<Atom>,
    items: Vec<TableItem>,
}

impl TableContext {
    /// Return the physical track ranges used by grid layout, in source order.
    pub fn cell_tracks(&self) -> impl Iterator<Item=(usize, [usize; 4])> + '_ {
        self.items.iter().filter(|i| i.kind == TableItemKind::Cell).map(|c| {
            let rows = match c.style.grid_row.end {
                taffy::GridPlacement::Span(n) => n,
                _ => 1,
            };
            let (col,span) = c.paint_columns.filter(|_| !self.rtl).unwrap_or((c.col,c.span));
            let (x,y) = (col as usize, c.row as usize - 1);
            (c.node_id, [x,y,x+span as usize,y+rows as usize])
        })
    }

    // resolve_columns supplies a definite grid width in this case even
    // when the parent passes a wider strip after print shrink. Preserve
    // the actual parent size. Only the redundant available width changes.
    pub(super) fn definite_inline_space(&self) -> Option<f32> {
        self.spacing?;
        let s = &self.style;
        if s.size.width.tag() != taffy::CompactLength::LENGTH_TAG
            || !s.size.height.is_auto()
            || s.aspect_ratio.is_some()
            || !s.min_size.width.is_auto() || !s.max_size.width.is_auto()
            || !s.min_size.height.is_auto() || !s.max_size.height.is_auto()
        {
            return None;
        }
        for edges in [s.padding, s.border] {
            for edge in [edges.top, edges.bottom, edges.left, edges.right] {
                if edge.into_raw().tag() != taffy::CompactLength::LENGTH_TAG {
                    return None;
                }
            }
        }
        Some(s.size.width.value())
    }
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub enum TableItemKind {
    Row,
    Cell,
}

#[derive(Debug, Clone)]
pub struct TableItem {
    kind: TableItemKind,
    node_id: usize,
    style: taffy::Style<Atom>,
    row: u16,
    col: u16,
    span: u16,
    // Logical columns before compaction removes tracks with no starting cell.
    paint_columns: Option<(u16, u16)>,
}

type Edge = (f32, style::values::specified::BorderStyle, style::color::AbsoluteColor, bool);

fn border_edges(node: &crate::Node) -> [Edge; 4] {
    let s = node.primary_styles().unwrap();
    let border = s.get_border();
    let current = s.clone_color();
    let colors = [s.clone_border_top_color(), s.clone_border_right_color(),
        s.clone_border_bottom_color(), s.clone_border_left_color()];
    let styles = [s.clone_border_top_style(), s.clone_border_right_style(),
        s.clone_border_bottom_style(), s.clone_border_left_style()];
    let widths = [border.border_top_width.to_f32_px(), border.border_right_width.to_f32_px(),
        border.border_bottom_width.to_f32_px(), border.border_left_width.to_f32_px()];
    std::array::from_fn(|i| (widths[i], styles[i], colors[i].resolve_to_absolute(&current), true))
}

fn edge_rank(edge: &Edge, origin: u8) -> (bool, u32, u8, u8) {
    use style::values::specified::BorderStyle as B;
    let rank = match edge.1 {
        B::Hidden => 10, B::Double => 9, B::Solid => 8, B::Dashed => 7,
        B::Dotted => 6, B::Ridge => 5, B::Outset => 4, B::Groove => 3,
        B::Inset => 2, B::None => 0,
    };
    (edge.1 == B::Hidden, if rank == 0 {0} else {edge.0.to_bits()}, rank, origin)
}

/// Resolve shared edges once, reserve half on either side, and paint each once.
/// Spanning cells need segmented edges; leave those on the existing path until
/// the grid adapter can expose per-track border segments safely.
fn collapse_cell_borders(doc: &mut BaseDocument, root: usize,
    table_style: &mut taffy::Style<Atom>, items: &mut [TableItem]) {
    use std::collections::HashMap;
    use style::values::specified::BorderStyle as B;
    let cells: Vec<_> = items.iter().filter(|i| i.kind == TableItemKind::Cell).collect();
    if cells.is_empty() || cells.iter().any(|i| i.span == 0) { return; }
    // Cell construction follows this pass. Clear join state here,
    // alongside the resolved borders, before any span fallback.
    for cell in &cells {
        use crate::node::NodeFlags;
        doc.nodes[cell.node_id].flags.remove(NodeFlags::JOIN_LEFT | NodeFlags::JOIN_RIGHT | NodeFlags::JOIN_TOP);
    }
    let rows = items.iter().map(|c|c.row).max().unwrap();
    let span_rows = |c: &TableItem| match c.style.grid_row.end {
        taffy::GridPlacement::Span(n) => n,
        _ => 1,
    };
    let vertical = cells.iter().any(|c| span_rows(c) > 1);
    // A rowspan covers several physical segments along each vertical
    // edge. Resolve them independently before assigning a single cell side.
    let end_row = |c: &TableItem| c.row.saturating_add(span_rows(c).saturating_sub(1));
    if vertical && cells.iter().any(|c| span_rows(c) == 0 || end_row(c) > rows) { return; }
    let cols = cells.iter().map(|c| c.col + c.span).max().unwrap();
    if cells.iter().map(|c| usize::from(c.span)*usize::from(span_rows(c))).sum::<usize>() != usize::from(rows) * usize::from(cols) { return; }
    // A uniform grid needs no conflict resolution across the segments of
    // a colspan. Let the lower and later cell paint each shared edge.
    let spanning = cells.iter().any(|c| c.span > 1);
    if vertical || spanning {
        let edge = border_edges(&doc.nodes[cells[0].node_id])[0];
        let outer = border_edges(&doc.nodes[root]);
        let legacy = doc.nodes[root].attr(local_name!("border")).is_some()
            && matches!(edge.1, B::Inset | B::Solid)
            && outer.iter().all(|e| matches!(e.1, B::Outset | B::Solid) && e.0 == edge.0 && e.2 == edge.2);
        if (!legacy && (edge.1 != B::Solid || outer.iter().any(|e| e.1 != B::None))) || edge.0 <= 0.0 ||
            items.iter().any(|i| border_edges(&doc.nodes[i.node_id]).iter().any(|e|
                if i.kind == TableItemKind::Row { e.1 != B::None } else { *e != edge })) {
            // Avoid expanding an adversarial grid of very wide spans.
            if usize::from(cols)*usize::from(rows) > cells.len().saturating_mul(4) {
                return;
            }
        } else {
            if legacy {
                doc.nodes[root].collapsed_borders = Some(Box::new([(0., B::None, edge.2, false); 4]));
            }
            let half = style_helpers::length(edge.0 * 0.5);
            table_style.border = taffy::Rect { left: half, right: half, top: half, bottom: half };
            table_style.padding = taffy::Rect::zero();
            table_style.gap = taffy::Size::zero();
            let rtl = doc.nodes[root].primary_styles().unwrap().clone_direction()
                == style::computed_values::direction::T::Rtl;
            for cell in items.iter_mut().filter(|i| i.kind == TableItemKind::Cell) {
                cell.style.border = table_style.border;
                // Uniform legacy collapsed rules share the solid edge painter.
                let mut sides = [if legacy { (edge.0, B::Solid, edge.2, edge.3) } else { edge }; 4];
                sides[1].3 = rtl || cell.col + cell.span == cols;
                sides[2].3 = cell.row + (span_rows(cell) - 1) == rows;
                sides[3].3 = !rtl || cell.col == 0;
                if !vertical || cell.row==1 {
                    use crate::node::NodeFlags;
                    let flags = &mut doc.nodes[cell.node_id].flags;
                    flags.set(NodeFlags::JOIN_LEFT, !rtl && cell.col>0);
                    flags.set(NodeFlags::JOIN_RIGHT, rtl && cell.col+cell.span<cols);
                    flags.set(NodeFlags::JOIN_TOP, cell.row>1);
                }
                doc.nodes[cell.node_id].collapsed_borders = Some(Box::new(sides));
            }
            return;
        }
    }
    let table_edges = border_edges(&doc.nodes[root]);
    let rtl = doc.nodes[root].primary_styles().unwrap().clone_direction()
        == style::computed_values::direction::T::Rtl;
    let row_edges: HashMap<_,_> = items.iter().filter(|i|i.kind == TableItemKind::Row)
        .map(|i|(i.row,border_edges(&doc.nodes[i.node_id]))).collect();
    // In an unspanned grid with equal cell border strengths, source
    // order decides the joint independently of which cell paints the
    // shared edge. An earlier logical neighbour owns the meeting pixel.
    let first_edges = border_edges(&doc.nodes[cells[0].node_id]);
    let first = first_edges[0];
    let mut uniform = first.0 == 1. && matches!(first.1,
        B::Solid | B::Inset | B::Outset | B::Groove | B::Ridge);
    let mut shared: HashMap<(bool,u16,u16),(Edge,u8,usize,u16)> = HashMap::new();
    let keys = |cell: &TableItem| {
        let (r,c) = (cell.row-1,cell.col);
        [(false,r,c),(true,c+cell.span,r),(false,end_row(cell),c),(true,c,r)]
    };
    for (i,cell) in cells.iter().enumerate() {
        let edges = if i == 0 { first_edges } else { border_edges(&doc.nodes[cell.node_id]) };
        uniform &= edges.iter().all(|e| e.0 == first.0 && e.1 == first.1);
        for (side,key) in keys(cell).into_iter().enumerate() {
            let outer = [cell.row == 1,cell.col+cell.span == cols,end_row(cell) == rows,cell.col == 0][side];
            // At most three candidates per side. Keep the same order and
            // reuse one hash entry for the entire conflict.
            let segments = if key.0 {span_rows(cell)} else {cell.span};
            for segment in 0..segments {
                let row = if side == 2 { end_row(cell) } else if key.0 { cell.row + segment } else { cell.row };
                let candidates = [
                    Some((edges[side],3)),
                    row_edges.get(&row).filter(|_| !key.0 || outer).map(|e| (e[side],2)),
                    outer.then_some((table_edges[side],0)),
                ];
                let key = (key.0, key.1, key.2 + segment);
                let entry = shared.entry(key).or_insert((edges[side],3,cell.node_id,cell.col));
                entry.2 = cell.node_id;
                for (edge,origin) in candidates.into_iter().flatten() {
                    let rank = edge_rank(&edge,origin);
                    let previous = edge_rank(&entry.0,entry.1);
                    if rank > previous || (rank == previous && key.0 && rtl && cell.col > entry.3) {
                        entry.0 = edge; entry.1 = origin; entry.3 = cell.col;
                    }
                }
            }
        }
    }
    // A cell currently stores one winner and one paint owner per side.
    // Reject mixed winners before changing any layout styles.
    if vertical || spanning {
        for cell in cells.iter().filter(|c| c.span > 1 || span_rows(c) > 1) {
            for key in keys(cell) {
                let count = if key.0 {span_rows(cell)} else {cell.span};
                if count == 1 { continue; }
                let (edge,_,owner,_) = shared[&key];
                for segment in 1..count {
                    let (other,_,painter,_) = shared[&(key.0,key.1,key.2+segment)];
                    if edge != other || (owner == cell.node_id) != (painter == cell.node_id) {return;}
                }
            }
        }
    }
    // Retain the general path for stronger row or table rules.
    let uniform = uniform && shared.values().all(|(e,_,_,_)|
        e.0 == first.0 && (e.1 == first.1 || (first.1 == B::Inset && e.1 == B::Outset)));
    drop(cells);
    let empty = table_edges.map(|mut e| {e.0=0.0;e.1=B::None;e.3=false;e});
    doc.nodes[root].collapsed_borders = Some(Box::new(empty));
    let mut outside = [0.0_f32;4];
    for item in items {
        if item.kind == TableItemKind::Row {
            item.style.border = taffy::Rect::zero();
            doc.nodes[item.node_id].collapsed_borders = Some(Box::new(empty));
            continue;
        }
        let edges = std::array::from_fn(|side| {
            let (mut edge,_,owner,_) = shared[&keys(item)[side]];
            if edge.1 == B::Hidden || edge.1 == B::None {edge.0=0.0;}
            edge.3 = owner == item.node_id;
            edge
        });
        let outer = [item.row == 1,item.col+item.span == cols,end_row(item) == rows,item.col == 0];
        for side in 0..4 { if outer[side] {outside[side]=outside[side].max(edges[side].0*0.5);} }
        item.style.border = taffy::Rect {
            top:style_helpers::length(edges[0].0*0.5),right:style_helpers::length(edges[1].0*0.5),
            bottom:style_helpers::length(edges[2].0*0.5),left:style_helpers::length(edges[3].0*0.5),
        };
        use crate::node::NodeFlags;
        let cell = &mut doc.nodes[item.node_id];
        cell.flags.set(NodeFlags::JOIN_LEFT, uniform && !rtl && item.col > 0);
        cell.flags.set(NodeFlags::JOIN_RIGHT, uniform && rtl && item.col + item.span < cols);
        cell.flags.set(NodeFlags::JOIN_TOP, uniform && item.row > 1);
        cell.collapsed_borders = Some(Box::new(edges));
    }
    table_style.border = taffy::Rect {top:style_helpers::length(outside[0]),right:style_helpers::length(outside[1]),
        bottom:style_helpers::length(outside[2]),left:style_helpers::length(outside[3])};
    table_style.padding = taffy::Rect::zero();
    table_style.gap = taffy::Size::zero();
}

pub(crate) fn build_table_context(
    doc: &mut BaseDocument,
    table_root_node_id: usize,
) -> (TableContext, Vec<usize>) {
    let mut items: Vec<TableItem> = Vec::new();
    let mut row = 0u16;
    let mut col = 0u16;

    let root_node = &mut doc.nodes[table_root_node_id];

    let children = std::mem::take(&mut root_node.children);

    let Some(stylo_styles) = root_node.primary_styles() else {
        panic!("Ignoring table because it has no styles");
    };

    let mut style = stylo_taffy::to_taffy_style(&stylo_styles);
    style.grid_auto_columns = Vec::new();
    style.grid_auto_rows = Vec::new();

    let is_fixed = match stylo_styles.clone_table_layout() {
        TableLayout::Fixed => true,
        TableLayout::Auto => false,
    };

    let rtl = stylo_styles.clone_direction() == style::computed_values::direction::T::Rtl;
    let collapse = stylo_styles.clone_border_collapse()
        == style::computed_values::border_collapse::T::Collapse;
    let css_gap = stylo_styles.clone_border_spacing().0;
    drop(stylo_styles);

    let mut column_sizes: Vec<taffy::Dimension> = Vec::new();
    for child_id in children.iter().copied() {
        collect_table_cells(
            doc,
            child_id,
            is_fixed,
            &mut row,
            &mut col,
            &mut items,
            &mut column_sizes,
        );
    }
    let mut collapsed = Vec::new();
    let mut hints = Vec::new();
    let auto_layout = !is_fixed && items.iter().any(|i| i.kind == TableItemKind::Cell)
        && (!collapse || items.iter().any(|i| i.kind == TableItemKind::Cell
            && doc.nodes[i.node_id].attr(local_name!("rowspan")).is_some())
            || (!rtl && doc.nodes[table_root_node_id].attr(local_name!("border")).is_some()) || (items.iter().all(|c| c.style.border == taffy::Rect::zero())
            && style.border == taffy::Rect::zero()));
    let fixed_spacing = is_fixed && !collapse && items.iter().any(|i|i.kind==TableItemKind::Cell);
    let mut spacing = None;
    if auto_layout || fixed_spacing {
        let (x, y) = if collapse { (0.,0.) } else { (css_gap.width.px(), css_gap.height.px()) };
        let pad = style.padding.resolve_or_zero(None, resolve_calc_value);
        style.padding = taffy::Rect {
            left:style_helpers::length(pad.left+x), right:style_helpers::length(pad.right+x),
            top:style_helpers::length(pad.top+y), bottom:style_helpers::length(pad.bottom+y),
        };
        style.gap = taffy::Size {width:style_helpers::length(x),height:style_helpers::length(y)};
        if auto_layout {
            hints = compact(doc, &mut items, &children, &mut collapsed);
            // Explicit cell heights constrain the row minimum. The cell
            // itself stretches over the used row tracks, including rowspans.
            for item in &mut items {
                if item.kind == TableItemKind::Cell &&
                    (item.style.size.height.tag() == taffy::CompactLength::LENGTH_TAG
                        || style.size.height.tag() == taffy::CompactLength::LENGTH_TAG
                        && item.style.size.height.tag() == taffy::CompactLength::PERCENT_TAG) {
                    item.style.size.height = style_helpers::auto();
                }
            }
            spacing = Some(x);
        } else {
            let n=items.iter().map(|i|i.col as usize+i.span as usize).max().unwrap_or(1);
            let minimum=pad.left+pad.right+(n+1) as f32*x;
            let min_width=style.min_size.width;
            if min_width.tag()==taffy::CompactLength::AUTO_TAG || (min_width.tag()==taffy::CompactLength::LENGTH_TAG && min_width.value()<minimum) {
                style.min_size.width=style_helpers::length(minimum);
            }
        }
    }
    // Use the widest row. A shorter last row must not truncate established tracks.
    let tracks = items.iter().filter(|i| i.kind == TableItemKind::Cell)
        .map(|i| i.col + i.span).max().unwrap_or(0);
    if !auto_layout {
        collapsed = intrinsic::collapsed_slots(doc, &children, tracks as usize);
    }
    if fixed_spacing && tracks > 0 && style.size.width.tag() == taffy::CompactLength::LENGTH_TAG {
        intrinsic::fixed_columns(doc, &children, &items, &style, tracks as usize, &mut column_sizes);
    }
    column_sizes.resize(tracks as usize, style_helpers::auto());
    if rtl {
        // Mirror physical grid tracks, retaining logical DOM order and cell spans.
        column_sizes.reverse();
        collapsed.reverse();
        for cell in items.iter_mut().filter(|i| i.kind == TableItemKind::Cell) {
            cell.col = tracks - cell.col - cell.span;
            cell.style.grid_column.start = style_helpers::line((cell.col + 1) as i16);
        }
    }

    doc.nodes[table_root_node_id].collapsed_borders = None;
    for item in &items {
        let n = &mut doc.nodes[item.node_id];
        n.collapsed_borders = None;
        let start = item.col as usize;
        let hidden = !collapsed.is_empty() && item.kind == TableItemKind::Cell &&
            collapsed[start..start+item.span as usize].iter().all(|&v| v);
        n.flags.set(crate::node::NodeFlags::COLLAPSED_CELL, hidden);
    }
    if collapse {
        collapse_cell_borders(doc, table_root_node_id, &mut style, &mut items);
        // In a definite auto-layout table, absolute hints are lower bounds.
        // Hand the surplus to the intrinsic solver after resolving shared edges.
        if !is_fixed && spacing.is_none() && !rtl && tracks > 0
            && style.size.width.tag() == taffy::CompactLength::LENGTH_TAG
            && column_sizes.iter().all(|d| d.tag() == taffy::CompactLength::LENGTH_TAG)
            && items.iter().filter(|i| i.kind == TableItemKind::Cell).all(|i|
                i.span == 1 && doc.nodes[i.node_id].collapsed_borders.is_some())
        {
            spacing = Some(0.);
        }
    }

    let auto_columns = spacing.is_none() && !is_fixed && column_sizes.iter().all(|v| v.tag() == taffy::CompactLength::AUTO_TAG)
        && items.iter().all(|i| i.span == 1);
    let percentage_table_rtl = ((is_fixed || (collapse && !auto_layout))
        && !column_sizes.is_empty()
        && column_sizes.iter().all(|v| v.tag() == taffy::CompactLength::PERCENT_TAG)
        && (column_sizes.iter().map(|v| v.into_raw().value()).sum::<f32>() - 1.0).abs() < 1e-6)
        .then_some(rtl);
    style.grid_template_columns = column_sizes
        .into_iter()
        .map(|dim| {
            if is_fixed && dim.tag() == taffy::CompactLength::AUTO_TAG {
                style_helpers::flex(1.0_f32)
            } else {
                TrackSizingFunction::from(dim).into()
            }
        })
        .collect();
    style.grid_template_rows = vec![style_helpers::auto(); row as usize];

    let layout_children = items
        .iter()
        .filter(|item| item.kind == TableItemKind::Cell)
        .map(|cell| cell.node_id)
        .collect();
    let root_node = &mut doc.nodes[table_root_node_id];
    root_node.children = children;

    (TableContext { collapsed, hints, spacing, style, items, auto_columns, rtl, percentage_table_rtl }, layout_children)
}

pub(crate) fn collect_table_cells(
    doc: &mut BaseDocument,
    node_id: usize,
    is_fixed: bool,
    row: &mut u16,
    col: &mut u16,
    cells: &mut Vec<TableItem>,
    columns: &mut Vec<Dimension>,
) {
    let node = &doc.nodes[node_id];

    if !node.is_element() {
        return;
    }

    let Some(display) = node.primary_styles().map(|s| s.clone_display()) else {
        println!("Ignoring table descendent because it has no styles");
        return;
    };

    if display.outside() == DisplayOutside::None {
        node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
        return;
    }

    match display.inside() {
        DisplayInside::TableRowGroup
        | DisplayInside::TableHeaderGroup
        | DisplayInside::TableFooterGroup
        | DisplayInside::Contents => {
            let children = std::mem::take(&mut doc.nodes[node_id].children);
            for child_id in children.iter().copied() {
                doc.nodes[child_id]
                    .remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
                collect_table_cells(doc, child_id, is_fixed, row, col, cells, columns);
            }
            doc.nodes[node_id].children = children;
        }
        DisplayInside::TableRow => {
            node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
            *row += 1;
            *col = 0;

            {
                let stylo_style = &node.primary_styles().unwrap();
                let mut style = stylo_taffy::to_taffy_style(stylo_style);
                style.grid_column = taffy::Line {
                    start: style_helpers::line(0),
                    end: style_helpers::line(-1),
                };
                style.grid_row = taffy::Line {
                    start: style_helpers::line(*row as i16),
                    end: style_helpers::span(1),
                };
                cells.push(TableItem {
                    kind: TableItemKind::Row,
                    node_id,
                    style,
                    row: *row, col: 0, span: 1, paint_columns: None,
                });
            }

            let children = std::mem::take(&mut doc.nodes[node_id].children);
            for child_id in children.iter().copied() {
                collect_table_cells(doc, child_id, is_fixed, row, col, cells, columns);
            }
            doc.nodes[node_id].children = children;
        }
        DisplayInside::TableCell => {
            // CSS cells need not have a DOM row. Consecutive cells sharing
            // a parent form a single anonymous row with a one-based index.
            let same_row = cells.last().is_some_and(|prev| match prev.kind {
                TableItemKind::Row => node.parent == Some(prev.node_id),
                TableItemKind::Cell => node.parent == doc.nodes[prev.node_id].parent,
            });
            if !same_row {
                *row += 1;
                *col = 0;
            }
            // node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
            let stylo_style = &node.primary_styles().unwrap();
            let colspan: u16 = node
                .attr(local_name!("colspan"))
                .and_then(|val| val.parse().ok())
                .unwrap_or(1).clamp(1, 1000);
            let mut style = stylo_taffy::to_taffy_style(stylo_style);

            super::damage::quantize_padding(&mut style.padding);
            // TODO: account for padding/border/margin
            if *row == 1 {
                let column = match style.size.width.tag() {
                    taffy::CompactLength::LENGTH_TAG => {
                        let len = style.size.width.value();
                        let padding = style.padding.resolve_or_zero(None, resolve_calc_value);
                        if style.box_sizing == taffy::BoxSizing::BorderBox {
                            style_helpers::length(len)
                        } else {
                            style_helpers::length(len + padding.left + padding.right)
                        }
                    }
                    taffy::CompactLength::PERCENT_TAG => {
                        style_helpers::percent(style.size.width.value())
                    }
                    taffy::CompactLength::AUTO_TAG => style_helpers::auto(),
                    _ => unreachable!(),
                };
                columns.push(column);
            } else if !is_fixed
                && (*col as usize) < columns.len()
                && taffy::CompactLength::LENGTH_TAG == style.size.width.tag()
            {
                let new_len = style.size.width.value();
                let tag = columns[*col as usize].tag();
                let value = columns[*col as usize].value();
                columns[*col as usize] = match tag {
                    taffy::CompactLength::LENGTH_TAG => style_helpers::length(value.max(new_len)),
                    taffy::CompactLength::AUTO_TAG => style_helpers::length(new_len),
                    taffy::CompactLength::PERCENT_TAG => style_helpers::percent(value),
                    _ => unreachable!(),
                }
            }

            style.grid_column = taffy::Line {
                start: style_helpers::line((*col + 1) as i16),
                end: style_helpers::span(colspan),
            };
            style.grid_row = taffy::Line {
                start: style_helpers::line(*row as i16),
                end: style_helpers::span(1),
            };
            style.size.width = style_helpers::auto();
            cells.push(TableItem {
                kind: TableItemKind::Cell,
                node_id,
                style,
                row: *row, col: *col, span: colspan, paint_columns: None,
            });

            *col += colspan;
        }
        DisplayInside::Flow
        | DisplayInside::FlowRoot
        | DisplayInside::Flex
        | DisplayInside::Grid => {
            node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
            // Probably a table caption: ignore
            // println!(
            //     "Warning: ignoring non-table typed descendent of table ({:?})",
            //     display.inside()
            // );
        }
        DisplayInside::TableColumnGroup | DisplayInside::TableColumn | DisplayInside::Table => {
            node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
            //Ignore
        }
        DisplayInside::None => {
            node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
            // Ignore
        }
    }
}

pub struct RangeIter(Range<usize>);

impl Iterator for RangeIter {
    type Item = taffy::NodeId;

    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(taffy::NodeId::from)
    }
}

impl taffy::TraversePartialTree for TableTreeWrapper<'_> {
    type ChildIter<'a>
        = RangeIter
    where
        Self: 'a;

    #[inline(always)]
    fn child_ids(&self, _node_id: taffy::NodeId) -> Self::ChildIter<'_> {
        RangeIter(0..self.ctx.items.len())
    }

    #[inline(always)]
    fn child_count(&self, node_id: taffy::NodeId) -> usize {
        self.doc.child_count(node_id)
    }

    #[inline(always)]
    fn get_child_id(&self, _node_id: taffy::NodeId, index: usize) -> taffy::NodeId {
        index.into()
    }
}
impl taffy::TraverseTree for TableTreeWrapper<'_> {}

impl taffy::LayoutPartialTree for TableTreeWrapper<'_> {
    type CoreContainerStyle<'a>
        = &'a taffy::Style<Atom>
    where
        Self: 'a;

    type CustomIdent = Atom;

    fn get_core_container_style(&self, _node_id: taffy::NodeId) -> &taffy::Style<Atom> {
        self.resolved.as_ref().unwrap_or(&self.ctx.style)
    }

    fn resolve_calc_value(&self, calc_ptr: *const (), parent_size: f32) -> f32 {
        resolve_calc_value(calc_ptr, parent_size)
    }

    fn set_unrounded_layout(&mut self, node_id: taffy::NodeId, layout: &taffy::Layout) {
        let item = &self.ctx.items[usize::from(node_id)];
        let cell = &self.doc.nodes[item.node_id];
        // Resolve the in-flow block offset after the row and span have
        // their final sizes. Reconstruct from the inset on each pass so
        // cached child layout never accumulates the previous translation.
        if item.kind == TableItemKind::Cell && !cell.flags.is_inline_root()
            && let Some(child) = { cell.layout_children.borrow().as_deref()
                .and_then(|ids| match ids { [id] => Some(*id), _ => None }) }
            && let block = &self.doc.nodes[child]
            && block.flags.is_table_root() && block.style.position == taffy::Position::Relative
            && block.unrounded_layout.margin.top == 0. && block.unrounded_layout.margin.bottom == 0.
            && block.style.inset.top.is_auto() && block.style.inset.bottom.is_auto()
            && let Some(align) = { cell.primary_styles().map(|s| s.clone_vertical_align()) }
        {
            use style::values::generics::box_::{VerticalAlign, VerticalAlignKeyword};
            let start = layout.padding.top + layout.border.top;
            let free = (layout.size.height - start - layout.padding.bottom - layout.border.bottom
                - block.unrounded_layout.size.height).max(0.);
            let offset = match align {
                VerticalAlign::Keyword(VerticalAlignKeyword::Middle) => (free * 32.).floor() / 64.,
                VerticalAlign::Keyword(VerticalAlignKeyword::Bottom) => free,
                _ => 0.,
            };
            self.doc.nodes[child].unrounded_layout.location.y = start + offset;
        }
        if self.doc.nodes[item.node_id].flags.contains(crate::node::NodeFlags::COLLAPSED_CELL) {
            let mut hidden = *layout;
            hidden.size.width = 0.;
            self.doc.set_unrounded_layout(item.node_id.into(), &hidden)
        } else {
            self.doc.set_unrounded_layout(item.node_id.into(), layout)
        }
    }

    fn compute_child_layout(
        &mut self,
        node_id: taffy::NodeId,
        inputs: taffy::tree::LayoutInput,
    ) -> taffy::LayoutOutput {
        let cell = &self.ctx.items[usize::from(node_id)];
        match cell.kind {
            TableItemKind::Row => {
                compute_leaf_layout(inputs, &cell.style, resolve_calc_value, |_, _| {
                    taffy::Size::ZERO
                })
            }
            TableItemKind::Cell => {
                let node_id = taffy::NodeId::from(cell.node_id);
                if self.doc.nodes[cell.node_id].collapsed_borders.is_none() &&
                    (self.ctx.spacing.is_none() || self.doc.nodes[cell.node_id].style.size.width.tag() == taffy::CompactLength::AUTO_TAG) {
                    return self.doc.compute_child_layout(node_id, inputs);
                }
                let original = std::mem::replace(&mut *self.doc.nodes[cell.node_id].style, cell.style.clone());
                let result = self.doc.compute_child_layout(node_id, inputs);
                *self.doc.nodes[cell.node_id].style = original;
                result
            }
        }
    }
}

impl taffy::LayoutGridContainer for TableTreeWrapper<'_> {
    fn collapsed_columns(&self) -> &[bool] { &self.ctx.collapsed }
    fn table_rtl(&self) -> bool { self.ctx.rtl }
    fn percentage_table_rtl(&self) -> Option<bool> { self.ctx.percentage_table_rtl }
    fn interpolate_table_columns(&self) -> bool { self.ctx.auto_columns }
    type GridContainerStyle<'a>
        = &'a taffy::Style<Atom>
    where
        Self: 'a;

    type GridItemStyle<'a>
        = &'a taffy::Style<Atom>
    where
        Self: 'a;

    fn get_grid_container_style(&self, node_id: taffy::NodeId) -> Self::GridContainerStyle<'_> {
        self.get_core_container_style(node_id)
    }

    fn get_grid_child_style(&self, child_node_id: taffy::NodeId) -> Self::GridItemStyle<'_> {
        &self.ctx.items[usize::from(child_node_id)].style
    }
}

mod intrinsic;
use intrinsic::compact;
