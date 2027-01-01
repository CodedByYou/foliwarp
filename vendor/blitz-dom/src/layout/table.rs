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

#[derive(Clone, Copy)]
pub(super) struct PreparedCell {
    item: usize,
    width: f32,
    ink: f32,
    baseline: f32,
}

pub(super) struct CachedLine {
    // Retain the source so the address key cannot be recycled.
    _source: parley::Layout<crate::node::TextBrush>,
    width: f32,
    align: parley::Alignment,
    line: parley::Layout<crate::node::TextBrush>,
}

pub struct TableTreeWrapper<'doc> {
    pub(super) lines: std::collections::HashMap<usize, CachedLine>,
    pub(super) prepared: Vec<Option<PreparedCell>>,
    pub(crate) doc: &'doc mut BaseDocument,
    pub(crate) ctx: Arc<TableContext>,
    pub(super) widths: Option<Vec<(f32, f32)>>,
    pub(crate) resolved: Option<taffy::Style<Atom>>,
}

#[derive(Debug, Clone)]
pub struct TableContext {
    /// First resolved footer group, independent of source order.
    pub footer_group: Option<usize>,
    collapsed: Vec<bool>,
    fixed: bool,
    auto_columns: bool,
    spacing: Option<f32>,
    hints: Vec<(usize, Dimension)>,
    rtl: bool,
    percentage_table_rtl: Option<bool>,
    style: taffy::Style<Atom>,
    items: Vec<TableItem>,
    print_tracks: PrintTracks,
}

// Only the track pattern is shared. All physical measurements, paint
// styles, text, semantics and continuation decisions are per cell.
#[derive(Debug, Clone, Default)]
struct PrintTracks {
    columns: usize,
    regular: Vec<usize>,
    irregular: Vec<(usize, [usize; 4])>,
}

impl TableContext {
    fn layout_tracks(&self) -> impl Iterator<Item = (usize, [usize; 4])> + '_ {
        self.items.iter().filter(|i| i.kind == TableItemKind::Cell).map(|c| {
            let rows = match c.style.grid_row.end {
                taffy::GridPlacement::Span(n) => n,
                _ => 1,
            };
            let (col, span) = c.paint_columns.filter(|_| !self.rtl).unwrap_or((c.col, c.span));
            let (x, y) = (col as usize, c.row as usize - 1);
            (c.node_id, [x, y, x + span as usize, y + rows as usize])
        })
    }

    /// Return the physical track ranges used by grid layout, in source order.
    pub fn cell_tracks(&self) -> impl Iterator<Item = (usize, [usize; 4])> + '_ {
        let tracks = &self.print_tracks;
        let mut x = 0;
        let mut y = 0;
        let regular = tracks.regular.iter().map(move |&id| {
            let entry = (id, [x, y, x + 1, y + 1]);
            x += 1;
            if x == tracks.columns {
                y += 1;
                x = 0;
            }
            entry
        });
        regular.chain(tracks.irregular.iter().copied()).chain(self.layout_tracks())
    }

    #[cfg(feature = "headless-pdf")]
    pub(crate) fn finish_layout(&mut self) {
        // Keep small tables in place. For larger ones validate *every*
        // resolved track before replacing the grid input by a row pattern.
        if self.items.len() < crate::MIN_COMPACT_TABLE_ITEMS { return; }
        let columns = self.layout_tracks().take_while(|(_, rect)| rect[1] == 0).count();
        let mut ids = Vec::with_capacity(self.items.len());
        let mut x = 0;
        let mut y = 0;
        let regular = columns > 0 && self.layout_tracks().all(|(id, rect)| {
            if rect != [x, y, x + 1, y + 1] { return false; }
            ids.push(id);
            x += 1;
            if x == columns {
                x = 0;
                y += 1;
            }
            true
        });
        if regular && x == 0 {
            self.print_tracks.columns = columns;
            self.print_tracks.regular = ids;
        } else {
            // Preserve spans, reordered cells and incomplete rows exactly.
            drop(ids);
            let mut records = Vec::with_capacity(self.items.len());
            records.extend(self.layout_tracks());
            self.print_tracks.irregular = records;
        }
        self.items = Vec::new();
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
    Positioned,
    Row,
    Cell,
}

#[derive(Debug, Clone)]
pub struct TableItem {
    kind: TableItemKind,
    node_id: usize,
    // Shared with the cell while it is measured. A measurement must not copy it.
    style: crate::node::NodeStyle,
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
    if let Some(rows) = items.last().map(|i| i.row).filter(|&r| r >= 8) {
        let stride = items.len() / rows as usize;
        if stride > 1
            && stride <= u16::MAX as usize
            && collapse_regular_edges(doc, root, table_style, items, rows, (stride - 1) as u16)
        {
            return;
        }
    }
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
    // Only the first footer group is moved. Keep DOM order for selectors.
    let footer = children.iter().copied().find(|&id| {
        doc.nodes[id].primary_styles().is_some_and(|s|
            s.clone_display().inside() == DisplayInside::TableFooterGroup)
    });
    let mut positioned = Vec::new();
    for child_id in children.iter().copied().filter(|&id| Some(id) != footer).chain(footer) {
        // A positioned section with display:table establishes an independent
        // table. Keep its containing block, without contributing rows, column
        // widths or collapsed edges to the enclosing grid.
        if let Some(css) = doc.nodes[child_id].primary_styles()
            && css.clone_display().inside() == DisplayInside::Table
            && css.clone_position() == style::computed_values::position::T::Absolute
        {
            positioned.push(TableItem {
                kind: TableItemKind::Positioned, node_id: child_id,
                style: stylo_taffy::to_taffy_style(&css).into(),
                row: 0, col: 0, span: 0, paint_columns: None,
            });
            continue;
        }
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
    if doc.table_limit_error.is_some() {
        // Never pass a partial prefix or wrapped placement to Taffy.
        items.clear();
        column_sizes.clear();
        row = 0;
    }
    let mut collapsed = Vec::new();
    let mut hints = Vec::new();
    let auto_layout = !is_fixed && items.iter().any(|i| i.kind == TableItemKind::Cell)
        && (!collapse || items.iter().any(|i| i.kind == TableItemKind::Cell
            && doc.nodes[i.node_id].attr(local_name!("rowspan")).is_some())
            || (!rtl && style.size.width.tag() == taffy::CompactLength::PERCENT_TAG
                && items.iter().any(|i| i.kind == TableItemKind::Cell && i.span > 1))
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

    items.extend(positioned);
    let layout_children = items
        .iter()
        .filter(|item| item.kind != TableItemKind::Row)
        .map(|cell| cell.node_id)
        .collect();
    let root_node = &mut doc.nodes[table_root_node_id];
    root_node.children = children;

    let table = TableContext {
        footer_group: footer,
        fixed: is_fixed, collapsed, hints, spacing, style, items, print_tracks: PrintTracks::default(),
        auto_columns, rtl, percentage_table_rtl,
    };
    (table, layout_children)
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
    if doc.table_limit_error.is_some() {
        return;
    }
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
            // A TableItem includes a full grid style. For long row groups
            // doubling this vector can leave tens of MiB of unused slots.
            // Estimate storage from actual rows, never from span attributes.
            // CSS-generated and irregular rows still use ordinary growth.
            if children.len() >= 32 {
                let mut count = 0;
                for &id in &children {
                    let row = &doc.nodes[id];
                    if row.data.is_element_with_tag_name(&local_name!("tr")) {
                        count += 1 + row.children.iter().filter(|&&id| doc.nodes[id].is_element()).count();
                    }
                }
                cells.reserve(count);
            }
            for child_id in children.iter().copied() {
                doc.nodes[child_id]
                    .remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
                collect_table_cells(doc, child_id, is_fixed, row, col, cells, columns);
            }
            doc.nodes[node_id].children = children;
        }
        DisplayInside::TableRow => {
            node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
            if *row == i16::MAX as u16 {
                doc.table_limit_error = Some("general table layout supports at most 32767 rows including headers and footers");
                return;
            }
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
                    style: style.into(),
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
                TableItemKind::Positioned => false,
                TableItemKind::Row => node.parent == Some(prev.node_id),
                TableItemKind::Cell => node.parent == doc.nodes[prev.node_id].parent,
            });
            if !same_row {
                if *row == i16::MAX as u16 {
                    doc.table_limit_error = Some("general table layout supports at most 32767 rows including headers and footers");
                    return;
                }
                *row += 1;
                *col = 0;
            }
            // node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
            let stylo_style = &node.primary_styles().unwrap();
            let colspan: u16 = node
                .attr(local_name!("colspan"))
                .and_then(|val| val.parse().ok())
                .unwrap_or(1).clamp(1, 1000);
            if *col > i16::MAX as u16 - colspan {
                doc.table_limit_error = Some("general table layout supports at most 32767 columns including spans");
                return;
            }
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
                style: style.into(),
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

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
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
    fn child_count(&self, _node_id: taffy::NodeId) -> usize {
        // Match child_ids: synthetic row records occupy indices too.
        self.ctx.items.len()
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
            TableItemKind::Positioned => self.doc.compute_child_layout(cell.node_id.into(), inputs),
            TableItemKind::Row => {
                compute_leaf_layout(inputs, &*cell.style, resolve_calc_value, |_, _| {
                    taffy::Size::ZERO
                })
            }
            TableItemKind::Cell => {
                if inputs.run_mode == taffy::RunMode::PerformLayout
                    && let Some(slot) = self.prepared.get_mut(cell.col as usize)
                    && let Some(line) = slot.take()
                    && line.item == usize::from(node_id)
                    && inputs.known_dimensions.width == Some(line.width)
                    && let Some(height) = inputs.known_dimensions.height
                {
                    // Preserve the normal leaf box model, stretched content
                    // size and baseline without re-entering inline layout.
                    let mut out = compute_leaf_layout(inputs, &*cell.style, resolve_calc_value, |_, _| {
                        taffy::Size { width: line.width, height }
                    });
                    out.content_size.width = line.ink;
                    out.first_baselines.y = Some(line.baseline);
                    return out;
                }
                let node_id = taffy::NodeId::from(cell.node_id);
                if self.doc.nodes[cell.node_id].collapsed_borders.is_none() &&
                    (self.ctx.spacing.is_none() || self.doc.nodes[cell.node_id].style.size.width.tag() == taffy::CompactLength::AUTO_TAG) {
                    return self.doc.compute_child_layout(node_id, inputs);
                }
                let original = std::mem::replace(&mut self.doc.nodes[cell.node_id].style, cell.style.clone());
                let result = self.doc.compute_child_layout(node_id, inputs);
                self.doc.nodes[cell.node_id].style = original;
                result
            }
        }
    }
}

impl TableTreeWrapper<'_> {
    fn has_plain_cells(&self) -> bool {
        self.ctx.items.iter().filter(|i| i.kind == TableItemKind::Cell)
            .all(|cell| self.doc.has_plain_content(cell.node_id))
    }
}

impl taffy::LayoutGridContainer for TableTreeWrapper<'_> {
    fn prepare_table_cell(&mut self, node: taffy::NodeId, width: f32) -> Option<f32> {
        // The grid has committed to layout at this exact column width. Keep
        // just one row of prepared lines, keyed by both item and border-box width.
        let i = usize::from(node);
        let item = &self.ctx.items[i];
        let cell = &mut self.doc.nodes[item.node_id];
        if cell.before.is_some() || cell.after.is_some() || !cell.cache.is_empty()
            || cell.children.len() != 1
        {
            return None;
        }
        let align = {
            let css = cell.primary_styles()?;
            if css.clone_direction() != style::computed_values::direction::T::Ltr {
                return None;
            }
            super::inline::inline_alignment(&css)
        };
        if align == parley::layout::Alignment::Justify {
            return None;
        }
        let text = cell.element_data_mut()?.inline_layout_data.as_mut()?;
        if text.text.is_empty() || text.layout.is_rtl() || !text.layout.is_empty()
            || !text.layout.inline_boxes().is_empty()
        {
            return None;
        }
        let style = &item.style;
        let padding = style.padding.resolve_or_zero(None, resolve_calc_value);
        let border = style.border.resolve_or_zero(None, resolve_calc_value);
        let inset = padding + border;
        let available = width - inset.horizontal_components().sum();
        if !(available > 0. && text.content_widths().max <= available) {
            return None;
        }
        let key = text.layout.shared_plain_key();
        if let Some(line) = key.and_then(|key| self.lines.get(&key))
            && line.width == available && line.align == align
        {
            text.layout.replace_plain_line(&line.line);
        } else {
            let source = key.filter(|_| self.lines.len() < 2048)
                .map(|key| (key, text.layout.clone()));
            if !text.layout.try_break_single_line(available) {
                return None;
            }
            text.layout.align(Some(available), align, parley::AlignmentOptions { align_when_overflowing: false });
            text.layout.align_hanging_space(&text.text, align);
            if let Some((key, source)) = source {
                text.layout.share_plain();
                self.lines.insert(key, CachedLine {
                    _source: source, width: available, align, line: text.layout.clone(),
                });
            }
        }
        let baseline = text.layout.lines().next().unwrap().metrics().baseline;
        let height = text.layout.height() + inset.vertical_components().sum();
        if self.prepared.is_empty() {
            self.prepared.resize(self.ctx.style.grid_template_columns.len(), None);
        }
        self.prepared[item.col as usize] = Some(PreparedCell {
            item: i, width, ink: inset.left + text.layout.width(),
            baseline: baseline + padding.top + border.top,
        });
        Some(height)
    }

    fn regular_table_columns(&self) -> Option<&[(f32, f32)]> { self.widths.as_deref() }
    fn has_plain_items(&self, _node: taffy::NodeId) -> bool { self.has_plain_cells() }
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

impl TableTreeWrapper<'_> {
    // Preflight before writing any cell. A single irregular late row disqualifies
    // the whole table. Widths depend on the complete set of shaped runs.
    pub(super) fn regular_columns(&mut self, definite: bool) -> Option<Vec<(f32, f32)>> {
        use taffy::{AlignItems, CompactLength as L, Position};
        let ctx = Arc::clone(&self.ctx);
        // Never bypass resolved row constraints, orthogonal measurements,
        // or clipping-dependent automatic minima.
        let st = self.resolved.as_ref().unwrap_or(&ctx.style);
        let n = st.grid_template_columns.len();
        let rows = st.grid_template_rows.len();
        // The signed limit applies to CSS grid lines. The row-major
        // item index includes each row and all its cells, and uses u32.
        if rows > i16::MAX as usize
            || n == 0
            || (rows < 8 && !definite)
            || ctx.items.len() != (n + 1) * rows
            || (self.resolved.is_some() && st.grid_template_rows != ctx.style.grid_template_rows)
            || !ctx.collapsed.is_empty()
            || self.doc.viewport.scale() != 1.
            || !(ctx.fixed
                || ctx.percentage_table_rtl.is_some()
                || ctx.auto_columns
                || self.resolved.is_some())
            || st.aspect_ratio.is_some()
            || !st.size.height.is_auto()
            || !st.min_size.height.is_auto()
            || !st.max_size.height.is_auto()
            || st.gap.height != style_helpers::zero()
            || st.gap.width != style_helpers::zero()
            || !matches!(st.align_items, None | Some(AlignItems::Stretch))
            || !matches!(st.justify_items, None | Some(AlignItems::Stretch))
        {
            return None;
        }
        // Long tables of bare text keep their established minimum. Any other
        // table takes the general grid's own minimum, so both paths agree.
        let mut bare = rows >= 8;
        let mut measured = Vec::new();
        let mut widths = Vec::new();
        let mut rest = ctx.items.chunks_exact(n + 1).enumerate();
        if ctx.auto_columns {
            widths.resize(n, (0f32, 0f32));
        }
        'rows: while let Some((y, row)) = rest.next() {
            for (i, c) in row.iter().enumerate() {
                let s = &c.style;
                if c.row as usize != y + 1
                    || c.span != 1
                    || c.paint_columns.is_some()
                    || !matches!(s.grid_row.end, taffy::GridPlacement::Span(1))
                    || !s.size.height.is_auto()
                    || !s.min_size.height.is_auto()
                    || !s.max_size.height.is_auto()
                    || s.aspect_ratio.is_some()
                    || s.position != Position::Relative
                    || s.overflow.y == taffy::Overflow::Scroll
                    || s.overflow.x == taffy::Overflow::Scroll
                    || !matches!(s.align_self, None | Some(AlignItems::Stretch))
                    || !matches!(s.justify_self, None | Some(AlignItems::Stretch))
                    || s.margin != taffy::Rect::zero()
                    || s.padding.top.into_raw().tag() != L::LENGTH_TAG
                    || s.padding.bottom.into_raw().tag() != L::LENGTH_TAG
                    || s.padding.left.into_raw().tag() != L::LENGTH_TAG
                    || s.padding.right.into_raw().tag() != L::LENGTH_TAG
                {
                    return None;
                }
                if i == 0 {
                    if c.kind != TableItemKind::Row
                        || s.padding != taffy::Rect::zero()
                        || s.border != taffy::Rect::zero()
                    {
                        return None;
                    }
                    continue;
                }
                if c.kind != TableItemKind::Cell
                    || c.col as usize != (if ctx.rtl { n - i } else { i - 1 })
                    || !s.size.width.is_auto()
                    || !s.min_size.width.is_auto()
                    || !s.max_size.width.is_auto()
                {
                    return None;
                }
                let node = &self.doc.nodes[c.node_id];
                if node.primary_styles()?.writing_mode.is_vertical()
                    || !node.flags.is_inline_root()
                    || node.flags.has_sideways_text()
                {
                    return None;
                }
                let layout = &node.element_data()?.inline_layout_data.as_ref()?.layout;
                let boxed = !layout.inline_boxes().is_empty();
                if boxed || !matches!(node.children.as_slice(),[child] if self.doc.nodes[*child].is_text_node()) {
                    if !definite || !flat_cell(self.doc, node) {
                        return None;
                    }
                    if bare {
                        // Start over with the general minimum for every cell.
                        bare = false;
                        measured.clear();
                        widths.fill((0., 0.));
                        rest = ctx.items.chunks_exact(n + 1).enumerate();
                        continue 'rows;
                    }
                }
                if ctx.auto_columns {
                    if s.overflow.x != taffy::Overflow::Visible {
                        return None;
                    }
                    if boxed {
                        measured.push(y * (n + 1) + i);
                        continue;
                    }
                    // Match compute_inline_layout's intrinsic width ceiling before
                    // adding the resolved padding and shared half-borders.
                    let cw = layout.calculate_content_widths();
                    let nowrap = node.primary_styles()?.clone_text_wrap_mode()
                        == style::computed_values::text_wrap_mode::T::Nowrap;
                    let inset = (s.padding.left.into_raw().value() + s.border.left.into_raw().value())
                        + (s.padding.right.into_raw().value() + s.border.right.into_raw().value());
                    let min = if nowrap { cw.max } else if bare { cw.min } else {
                        layout.content_widths_at_positions(|v| (v * 64.).ceil() / 64.).min
                    };
                    // The constructor has already mirrored RTL cells into physical tracks.
                    let col = &mut widths[c.col as usize];
                    col.0 = col.0.max((min * 64.).ceil() / 64. + inset);
                    col.1 = col.1.max((cw.max * 64.).ceil() / 64. + inset);
                }
            }
        }
        // The same two requests the general grid makes for an item in an
        // intrinsic column. No percentage in the cell reads the parent size.
        for item in measured {
            let mut size = |space| {
                self.compute_child_layout(item.into(), taffy::tree::LayoutInput {
                    known_dimensions: taffy::Size::NONE,
                    parent_size: taffy::Size::NONE,
                    available_space: taffy::Size { width: space, height: space },
                    sizing_mode: taffy::SizingMode::InherentSize,
                    run_mode: taffy::RunMode::ComputeSize,
                    axis: taffy::tree::RequestedAxis::Horizontal,
                    vertical_margins_are_collapsible: taffy::Line::FALSE,
                }).size.width
            };
            let min = size(taffy::AvailableSpace::MinContent);
            let max = size(taffy::AvailableSpace::MaxContent);
            let col = &mut widths[ctx.items[item].col as usize];
            col.0 = col.0.max(min);
            col.1 = col.1.max(max);
        }
        Some(widths)
    }
}

// Text, plain inline elements and unfloated inline blocks of the same. Their
// widths never depend on the row height, so the grid would not size the
// columns a second time. Images, controls and nested formatting contexts do
// not qualify.
fn flat_cell(doc: &BaseDocument, cell: &crate::Node) -> bool {
    cell.children.iter().chain(&cell.before).chain(&cell.after).all(|&id| {
        let node = &doc.nodes[id];
        let Some(element) = node.element_data() else { return node.is_text_node() };
        let Some(css) = node.primary_styles() else { return false };
        let display = css.clone_display();
        let fixed = |v: taffy::CompactLength| {
            matches!(v.tag(), taffy::CompactLength::AUTO_TAG | taffy::CompactLength::LENGTH_TAG)
        };
        let s = &node.style;
        let sizes = [s.size, s.min_size, s.max_size];
        matches!(element.special_data, crate::layout::SpecialElementData::None)
            && display.outside() == DisplayOutside::Inline
            && matches!(display.inside(), DisplayInside::Flow | DisplayInside::FlowRoot)
            && !css.writing_mode.is_vertical()
            && css.clone_float() == style::values::computed::Float::None
            && node.style.position != taffy::Position::Absolute
            && node.style.aspect_ratio.is_none()
            && sizes.iter().all(|v| fixed(v.width.into_raw()) && fixed(v.height.into_raw()))
            && [s.margin.left, s.margin.right, s.margin.top, s.margin.bottom].iter().all(|v| fixed(v.into_raw()))
            && [s.padding.left, s.padding.right, s.padding.top, s.padding.bottom].iter().all(|v| fixed(v.into_raw()))
            && matches!(element.name.local.as_ref(), "span" | "strong" | "b" | "em" | "i" | "u" | "s"
                | "small" | "code" | "a" | "br" | "mark" | "label" | "abbr" | "time" | "var" | "sub" | "sup" | "bdi")
            && flat_cell(doc, node)
    })
}

// Adjacent unit cells share one segment. Keep the trailing edges of one
// row, resolving a joint as soon as its second candidate arrives. The
// earlier cell wins ties, but the later cell paints the shared edge.
fn collapse_regular_edges(
    doc: &mut BaseDocument,
    root: usize,
    table: &mut taffy::Style<Atom>,
    items: &mut [TableItem],
    rows: u16,
    cols: u16,
) -> bool {
    use crate::node::NodeFlags;
    use style::values::specified::BorderStyle as B;
    let stride = cols as usize + 1;
    if items.len() != rows as usize * stride
        || doc.nodes[root].primary_styles().unwrap().clone_direction()
            == style::computed_values::direction::T::Rtl
        || !items.chunks_exact(stride).enumerate().all(|(y, row)| {
            row[0].kind == TableItemKind::Row
                && row.iter().enumerate().all(|(x, c)| {
                    c.row as usize == y + 1
                        && (x == 0
                            || (c.kind == TableItemKind::Cell
                                && c.col as usize == x - 1
                                && c.span == 1
                                && matches!(c.style.grid_row.end, taffy::GridPlacement::Span(1))))
                })
        })
    {
        return false;
    }
    type Candidate = (Edge, u8);
    let stronger = |a: Candidate, b: Candidate| {
        if edge_rank(&b.0, b.1) > edge_rank(&a.0, a.1) {
            b
        } else {
            a
        }
    };
    let outer = border_edges(&doc.nodes[root]);
    let empty = outer.map(|e| (0., B::None, e.2, false));
    let mut outside = [0f32; 4];
    let mut above = vec![[(empty[0], 0); 4]; cols as usize];
    let first = border_edges(&doc.nodes[items[1].node_id])[0];
    let mut uniform =
        first.0 == 1. && matches!(first.1, B::Solid | B::Inset | B::Outset | B::Groove | B::Ridge);
    doc.nodes[root].collapsed_borders = Some(Box::new(empty));
    // Flush the preceding row as each bottom edge becomes final.
    for y in 0..=rows as usize {
        let row = y * stride;
        let row_edges = if y == rows as usize {
            empty
        } else {
            items[row].style.border = taffy::Rect::zero();
            let node = &mut doc.nodes[items[row].node_id];
            node.collapsed_borders = Some(Box::new(empty));
            border_edges(node)
        };
        for x in 0..cols as usize {
            let mut here = [(empty[0], 0); 4];
            if y < rows as usize {
                let raw = border_edges(&doc.nodes[items[row + x + 1].node_id]);
                let perimeter = [y == 0, x + 1 == cols as usize, y + 1 == rows as usize, x == 0];
                for side in 0..4 {
                    uniform &= raw[side].0 == first.0 && raw[side].1 == first.1;
                    let mut winner = (raw[side], 3);
                    if side % 2 == 0 || perimeter[side] {
                        winner = stronger(winner, (row_edges[side], 2));
                    }
                    if perimeter[side] {
                        winner = stronger(winner, (outer[side], 0));
                    }
                    here[side] = winner;
                }
                if x > 0 {
                    here[3] = stronger(above[x - 1][1], here[3]);
                    above[x - 1][1] = here[3];
                }
                if y > 0 {
                    here[0] = stronger(above[x][2], here[0]);
                    above[x][2] = here[0];
                }
            }
            if y > 0 {
                let item = &mut items[row - stride + x + 1];
                let perimeter = [y == 1, x + 1 == cols as usize, y == rows as usize, x == 0];
                let mut edges = above[x].map(|p| p.0);
                for (side, e) in edges.iter_mut().enumerate() {
                    uniform &=
                        e.0 == first.0 && (e.1 == first.1 || (first.1 == B::Inset && e.1 == B::Outset));
                    if matches!(e.1, B::None | B::Hidden) {
                        e.0 = 0.;
                    }
                    e.3 = side == 0 || side == 3 || perimeter[side];
                    if perimeter[side] {
                        outside[side] = outside[side].max(e.0 * 0.5);
                    }
                }
                item.style.border = border_rect(edges.map(|e| e.0 * 0.5));
                doc.nodes[item.node_id]
                    .flags
                    .remove(NodeFlags::JOIN_LEFT | NodeFlags::JOIN_TOP | NodeFlags::JOIN_RIGHT);
                doc.nodes[item.node_id].collapsed_borders = Some(Box::new(edges));
            }
            above[x] = here;
        }
    }
    if uniform {
        for c in items.iter().filter(|c| c.kind == TableItemKind::Cell) {
            let flags = &mut doc.nodes[c.node_id].flags;
            flags.set(NodeFlags::JOIN_LEFT, c.col > 0);
            flags.set(NodeFlags::JOIN_TOP, c.row > 1);
        }
    }
    table.border = border_rect(outside);
    table.padding = taffy::Rect::zero();
    table.gap = taffy::Size::zero();
    true
}
fn border_rect([top, right, bottom, left]: [f32; 4]) -> taffy::Rect<taffy::LengthPercentage> {
    taffy::Rect {
        top: style_helpers::length(top),
        right: style_helpers::length(right),
        bottom: style_helpers::length(bottom),
        left: style_helpers::length(left),
    }
}

#[cfg(feature = "headless-pdf")]
impl TableContext {
    /// Only the definite and unconstrained rectangular solvers are replayable.
    pub fn print_intrinsic_columns(&self) -> Option<bool> {
        if self.rtl || self.print_tracks.columns == 0 || self.spacing.is_some() {
            return None;
        }
        (self.auto_columns || self.fixed || self.percentage_table_rtl == Some(false))
            .then_some(self.auto_columns)
    }
}

#[cfg(feature = "headless-pdf")]
impl BaseDocument {
    /// Reuse a resolved single-text cell. No selector inputs are changed.
    /// A new font strut, overflow or another line invalidates the plan.
    pub fn shape_print_cell(&mut self, id: usize, value: &str,
        prepared: &mut Option<parley::PlainStyle<crate::node::TextBrush>>) -> Option<crate::node::TextLayout> {
        let cell = self.nodes.get(id)?;
        let &[child] = cell.children.as_slice() else {return None};
        let raw = &cell.unrounded_layout;
        let available = raw.size.width - ((raw.padding.left + raw.border.left)
            + (raw.padding.right + raw.border.right));
        let align = super::inline::inline_alignment(&*cell.primary_styles()?);
        if align == parley::Alignment::Justify { return None; }
        use style::values::specified::text::TextTransformCase;
        let plain = value.bytes().all(|b| (32..127).contains(&b))
            && matches!(cell.primary_styles()?.get_inherited_text().text_transform.case(), TextTransformCase::None);
        let mut text = std::mem::take(&mut **self.nodes[id].element_data_mut()?.inline_layout_data.as_mut()?);
        if plain && let Some(style) = prepared.as_mut()
            && style.reuse_digits(&text.text, value, &mut text.layout)
        {
            text.text.clear();
            text.text.push_str(value);
            return Some(text);
        }
        text.content_widths = None;
        let scale = self.viewport.scale();
        if plain && let Some(style) = prepared.as_mut() {
            text.text.clear();
            text.text.push_str(value);
            self.layout_ctx.build_plain(style, &mut *self.font_ctx.lock().ok()?, value, &mut text.layout);
            // A new fallback face can require a separately measured strut.
            if text.layout.has_uniform_fallback() { return None; }
        } else {
            let content = &mut self.nodes[child].text_data_mut()?.content;
            content.clear();
            content.push_str(value);
            super::construct::build_inline_layout_into(
                &self.nodes, &mut self.layout_ctx, &mut *self.font_ctx.lock().ok()?,
                &mut text, scale, id, None, false, None,
            );
            if plain {
                *prepared = self.layout_ctx.take_plain_style(&text.layout);
            }
        }
        if text.text != value || text.layout.is_rtl() || text.content_widths().max > available
            || !text.layout.try_break_single_line(available) || text.layout.styles().len()!=1 {
            return None;
        }
        text.layout.align(Some(available), align, parley::AlignmentOptions { align_when_overflowing:false });
        text.layout.align_hanging_space(value, align);
        Some(text)
    }
}
