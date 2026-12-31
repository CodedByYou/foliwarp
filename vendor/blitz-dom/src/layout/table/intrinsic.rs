// Automatic table widths in logical column order. Taffy still owns the row
// layout and the final layout of each cell at its assigned width.
use super::*;
use taffy::{
    AvailableSpace, BoxSizing, MaybeResolve, Size,
    tree::{LayoutInput, RequestedAxis},
};

// Keep the visibility mask in logical coordinates until colspan compaction.
pub(super) fn collapsed_slots(doc: &BaseDocument, children: &[usize], count: usize) -> Vec<bool> {
    use style::properties::longhands::visibility::computed_value::T as Visibility;
    let mut slots = Vec::new();
    let mut cursor = 0;
    for &id in children {
        let group = &doc.nodes[id];
        if !group.element_data().is_some_and(|e| e.name.local == local_name!("colgroup")) {
            continue;
        }
        let mut children = group.children.iter().map(|id| &doc.nodes[*id])
            .filter(|c| c.element_data().is_some_and(|e| e.name.local == local_name!("col"))).peekable();
        let empty = children.peek().is_none();
        for col in children.chain(empty.then_some(group)) {
            if cursor >= count { return slots; }
            let n = col.attr(local_name!("span")).and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(1).clamp(1, 1000);
            let end = (cursor + n).min(count);
            if col.primary_styles().is_some_and(|s| s.clone_visibility() == Visibility::Collapse) {
                slots.resize(count,false);
                slots[cursor..end].fill(true);
            }
            cursor = end;
        }
    }
    slots
}

pub(super) fn compact(
    doc: &BaseDocument,
    items: &mut [TableItem],
    children: &[usize],
    collapsed: &mut Vec<bool>,
) -> Vec<(usize, Dimension)> {
    // Spans occupy slots in the current row group. Rebuild logical positions
    // before mirroring the grid, skipping reserved slots on subsequent rows.
    let mut ends = std::collections::HashMap::new();
    for r in items.iter().filter(|c| c.kind == TableItemKind::Row) {
        ends.insert(doc.nodes[r.node_id].parent, r.row);
    }
    let mut occupied = Vec::new();
    let mut cursor = 0;
    let mut end = 0;
    let mut row = 0;
    for cell in items.iter_mut() {
        if cell.kind == TableItemKind::Row {
            cursor = 0;
            row = cell.row;
            end = ends[&doc.nodes[cell.node_id].parent];
            continue;
        }
        // A missing row box still starts a new track. It has no explicit
        // row-group span extent, so use this row as the span limit.
        if row != cell.row {
            row = cell.row;
            end = row;
            cursor = 0;
        }
        while occupied.get(cursor).is_some_and(|until| *until >= cell.row) {
            cursor += 1;
        }
        cell.col = cursor as u16;
        cursor += cell.span as usize;
        let remaining = end - cell.row + 1;
        let rows = match doc.nodes[cell.node_id]
            .attr(local_name!("rowspan"))
            .and_then(|s| s.parse::<u16>().ok())
        {
            Some(0) => remaining,
            Some(n) => n.min(remaining),
            None => 1,
        };
        if rows > 1 {
            if cursor > occupied.len() {
                occupied.resize(cursor, 0u16);
            }
            occupied[cell.col as usize..cursor].fill(cell.row + (rows - 1));
            cell.style.grid_row.end = style_helpers::span(rows);
        }
    }
    let mut hints = Vec::new();
    let mut index = 0;
    let mut grouped = false;
    for &id in children {
        let node = &doc.nodes[id];
        if !node
            .element_data()
            .is_some_and(|e| e.name.local == local_name!("colgroup"))
        {
            continue;
        }
        grouped = true;
        for &child in &node.children {
            let col = &doc.nodes[child];
            if !col
                .element_data()
                .is_some_and(|e| e.name.local == local_name!("col"))
            {
                continue;
            }
            let Some(css) = col.primary_styles() else {
                continue;
            };
            let dim = stylo_taffy::convert::dimension(&css.get_position().width);
            let count = col
                .attr(local_name!("span"))
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(1)
                .clamp(1, 1000);
            for _ in 0..count {
                if dim.tag() == taffy::CompactLength::LENGTH_TAG
                    || dim.tag() == taffy::CompactLength::PERCENT_TAG
                {
                    hints.push((index, dim));
                }
                index += 1;
            }
        }
    }

    // Interior columns with no originating cell carry neither space nor gaps.
    let mut starts: Vec<_> = items
        .iter()
        .filter(|c| c.kind == TableItemKind::Cell)
        .map(|c| c.col)
        .collect();
    let count = items
        .iter()
        .map(|c| c.col as usize + c.span as usize)
        .max()
        .unwrap_or(0);
    hints.retain(|&(i, _)| i < count);
    starts.extend(hints.iter().map(|&(i, _)| i as u16));
    // Rowspans can shift the final cell beyond the provisional row count.
    if grouped { *collapsed = collapsed_slots(doc,children,count); }
    if !collapsed.is_empty() {
        for cell in items.iter().filter(|c| c.kind == TableItemKind::Cell && c.span > 1) {
            let start = cell.col as usize;
            if let Some(i) = (start..start+cell.span as usize).find(|&i| !collapsed[i]) {
                starts.push(i as u16);
            }
        }
    }
    starts.sort_unstable();
    starts.dedup();
    if !collapsed.is_empty() {
        *collapsed = starts.iter().map(|&i| collapsed[i as usize]).collect();
    }
    for (i, _) in &mut hints {
        *i = starts.partition_point(|&v| (v as usize) < *i);
    }
    for cell in items.iter_mut().filter(|i| i.kind == TableItemKind::Cell) {
        let start = starts.partition_point(|c| *c < cell.col);
        let end = starts.partition_point(|c| *c < cell.col + cell.span);
        cell.paint_columns = Some((cell.col, cell.span));
        cell.col = start as u16;
        cell.span = (end - start) as u16;
        cell.style.grid_column.start = style_helpers::line((start + 1) as i16);
        cell.style.grid_column.end = style_helpers::span(cell.span);
    }
    hints
}

#[derive(Clone, Copy, Default, Debug)]
struct Column {
    min: f32,
    max: f32,
    fixed: bool,
    percent: Option<f32>,
    used: f32,
}
// Resolve a definite fixed table before the grid measures any rows.
// The track count can grow in later rows. Only row one supplies cell hints.
pub(super) fn fixed_columns(
    doc: &BaseDocument, children: &[usize], items: &[TableItem],
    style: &taffy::Style<Atom>, count: usize, widths: &mut Vec<Dimension>,
) {
    use taffy::CompactLength as L;
    let gap = style.gap.width.into_raw().value();
    let pad = style.padding.resolve_or_zero(None, resolve_calc_value);
    let border = style.border.resolve_or_zero(None, resolve_calc_value);
    let room = down((style.size.width.value() - pad.left - pad.right - border.left
        - border.right - (count-1) as f32 * gap).max(0.));
    let mut cols = vec![Column::default(); count];
    let mut cursor = 0;
    for &id in children {
        let group = &doc.nodes[id];
        if !group.element_data().is_some_and(|e| e.name.local == local_name!("colgroup")) {
            continue;
        }
        let mut nodes = group.children.iter().map(|&id| &doc.nodes[id])
            .filter(|n| n.element_data().is_some_and(|e| e.name.local == local_name!("col"))).peekable();
        let empty = nodes.peek().is_none();
        for node in nodes.chain(empty.then_some(group)) {
            if cursor >= count { break; }
            let n = node.attr(local_name!("span")).and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(1).clamp(1,1000);
            let end = (cursor+n).min(count);
            if let Some(css) = node.primary_styles() {
                let d = stylo_taffy::convert::dimension(&css.get_position().width);
                if d.tag() == L::LENGTH_TAG {
                    cols[cursor..end].fill(Column { fixed: true, max: down(d.value()), ..Column::default() });
                } else if d.tag() == L::PERCENT_TAG && d.value() > 0. {
                    cols[cursor..end].fill(Column { percent: Some(d.value()*100.), ..Column::default() });
                }
            }
            cursor = end;
        }
    }
    let row = items.iter().filter(|item| item.kind == TableItemKind::Cell && item.row == 1);
    for (cell,d) in row.zip(widths.iter()) {
        let start = cell.col as usize;
        let n = cell.span as usize;
        let span = &mut cols[start..start+n];
        if d.tag() == L::PERCENT_TAG && d.value() > 0. {
            let percent = (d.value()*100.) / n as f32;
            for c in span {
                if !c.fixed && (c.percent.is_none() || n == 1 && c.percent.unwrap() < percent) {
                    c.percent = Some(percent);
                    if n == 1 && cell.style.box_sizing == BoxSizing::ContentBox {
                        let pad = cell.style.padding.resolve_or_zero(None, resolve_calc_value);
                        let border = cell.style.border.resolve_or_zero(None, resolve_calc_value);
                        c.min = pad.left + pad.right + border.left + border.right;
                    }
                }
            }
        } else if d.tag() == L::LENGTH_TAG {
            let total = (down(d.value()) - (n-1) as f32 * gap).max(0.);
            let share = down(total / n as f32);
            for c in span.iter_mut().filter(|c| !c.fixed && c.percent.is_none()) {
                c.fixed = true;
                c.max = share;
            }
            span[n-1].max += total - share * n as f32;
        }
    }
    let total: f32 = cols.iter().filter_map(|c| c.percent).sum();
    let mut fixed = 0.;
    let mut percent = 0.;
    let mut auto = 0;
    for c in &mut cols {
        if let Some(p) = c.percent {
            let share = if total > 100. { p * 100. / total } else { p };
            c.used = down(room * share / 100.) + c.min;
            percent += c.used;
        } else if c.fixed {
            fixed += c.max;
        } else {
            auto += 1;
        }
    }
    let mut last = None;
    let mut free = room;
    let target = (room-percent).max(0.);
    let scale = if fixed > 0. && (fixed > room || auto == 0 && fixed < target) {
        target / fixed
    } else { 1. };
    for (i,c) in cols.iter_mut().enumerate() {
        if c.fixed && c.max > 0. {
            last = Some(i);
            c.used = down(c.max * scale);
            free -= c.used;
        }
    }
    let scale = if percent > 0. && (auto == 0 || percent > free) { free / percent } else { 1. };
    for (i,c) in cols.iter_mut().enumerate() {
        if c.percent.is_some() {
            last = Some(i);
            c.used = down(c.used * scale);
            free -= c.used;
        }
    }
    let all_zero = last.is_none() && auto == 0;
    if auto > 0 || all_zero {
        let share = down(free / if all_zero {count} else {auto} as f32);
        for (i,c) in cols.iter_mut().enumerate() {
            if all_zero || (!c.fixed && c.percent.is_none()) {
                c.used = share;
                last = Some(i);
                free -= share;
            }
        }
    }
    if let Some(i) = last { cols[i].used += free; }
    widths.clear();
    widths.extend(cols.into_iter().map(|c| -> Dimension { style_helpers::length(c.used) }));
}

fn down(n: f32) -> f32 {
    (n * 64.).floor() / 64.
}
fn up(n: f32) -> f32 {
    (n * 64.).ceil() / 64.
}

impl Column {
    fn kind(self) -> usize {
        if self.percent.is_some() {
            0
        } else if self.fixed {
            1
        } else {
            2
        }
    }
    fn goal(self, width: f32) -> f32 {
        self.percent
            .map_or(self.max, |p| down(width * p).max(self.min))
    }
    fn merge(&mut self, other: Self) {
        self.min = self.min.max(other.min);
        if self.fixed == other.fixed {
            self.max = self.max.max(other.max);
        } else if other.fixed {
            self.max = other.max;
        }
        self.max = self.max.max(self.min);
        self.fixed |= other.fixed;
        if let Some(p) = other.percent {
            self.percent = Some(p.max(self.percent.unwrap_or(0.)));
        }
    }
}

// Fill to percentage, specified, then preferred widths. Extra room goes to
// automatic columns first, weighted by preferred width. Assign all rounding
// residue to the last eligible logical column, even when the table is RTL.
fn distribute(cols: &mut [Column], width: f32, constrained: bool) {
    let mut left = width;
    let mut weight = [0.; 3];
    let mut count = [0; 3];
    for col in cols.iter_mut() {
        col.used = col.min;
        left -= col.min;
        weight[col.kind()] += col.goal(width) - col.min;
        count[col.kind()] += 1;
    }
    for phase in 0..4 {
        if left <= 0. {
            break;
        }
        let extra = phase == 3;
        let kind = if !extra {
            phase
        } else if count[2] > 0 {
            2
        } else if constrained && count[1] > 0 {
            1
        } else {
            0
        };
        if count[kind] == 0 {
            continue;
        }
        let factor = |c: &Column| {
            if !extra {
                c.goal(width) - c.min
            } else {
                c.percent.unwrap_or(c.max)
            }
        };
        let total = if extra {
            cols.iter().filter(|c| c.kind() == kind).map(factor).sum()
        } else {
            weight[kind]
        };
        if !extra && total == 0. {
            continue;
        }
        let share = if extra { left } else { left.min(total) };
        let mut residue = share;
        let mut last = 0;
        for (index, col) in cols
            .iter_mut()
            .enumerate()
            .filter(|(_, c)| c.kind() == kind)
        {
            last = index;
            let delta = if total == 0. {
                down(share / count[kind] as f32)
            } else if !extra && total == share {
                factor(col)
            } else {
                ((share as f64 * 64. * factor(col) as f64 / total as f64).floor() / 64.) as f32
            };
            col.used += delta;
            residue -= delta;
        }
        cols[last].used += residue;
        left -= share;
    }
}

fn apply_span(cols: &mut [Column], cell: Column, gap: f32) {
    let internal = gap * (cols.len() - 1) as f32;
    if let Some(p) = cell.percent {
        let remaining = p - cols.iter().filter_map(|c| c.percent).sum::<f32>();
        if remaining > 0. {
            let free = cols.iter().filter(|c| c.percent.is_none());
            let total: f32 = free.clone().map(|c| c.max).sum();
            let n = free.count();
            for c in cols.iter_mut().filter(|c| c.percent.is_none()) {
                c.percent = Some(if total > 0. {
                    remaining * c.max / total
                } else {
                    remaining / n as f32
                });
            }
        }
    }
    distribute(cols, cell.min - internal, true);
    for c in cols.iter_mut() {
        // The spanning minimum may have an odd-unit remainder. Keep
        // the original maximum as the weight of the preferred pass.
        c.min = c.used;
    }
    distribute(cols, cell.max - internal, cell.fixed);
    for c in cols {
        c.max = c.max.max(c.min).max(c.used);
    }
}

impl TableTreeWrapper<'_> {
    pub(crate) fn resolve_columns(&mut self, mut inputs: LayoutInput) -> LayoutInput {
        let Some(gap) = self.ctx.spacing else {
            return inputs;
        };
        let mut style = self.ctx.style.clone();
        let n = style.grid_template_columns.len();
        let mut cols = vec![Column::default(); n];
        for &(i, dim) in &self.ctx.hints {
            if dim.tag() == taffy::CompactLength::LENGTH_TAG {
                cols[i].fixed = true;
                cols[i].max = dim.value();
            } else {
                cols[i].percent = Some(dim.value());
            }
        }
        let mut spans = Vec::new();
        for (index, c) in self.ctx.items.iter().enumerate() {
            if c.kind != TableItemKind::Cell {
                continue;
            }
            let id = c.node_id;
            let dim = self.doc.nodes[id].style.size.width;
            let pad = c.style.padding.resolve_or_zero(None, resolve_calc_value);
            let border = c.style.border.resolve_or_zero(None, resolve_calc_value);
            let inset = pad.left + pad.right + border.left + border.right;
            let fixed = dim.tag() == taffy::CompactLength::LENGTH_TAG;
            let specified = dim.value()
                + if c.style.box_sizing == BoxSizing::ContentBox {
                    inset
                } else {
                    0.
                };
            let percent = (dim.tag() == taffy::CompactLength::PERCENT_TAG).then(|| dim.value());
            // A text-only cell has both intrinsic widths in its shaped run.
            let nowrap = self.doc.nodes[id].primary_styles().is_some_and(|s| {
                    s.clone_text_wrap_mode() == style::computed_values::text_wrap_mode::T::Nowrap
                });
            let scale = self.doc.viewport.scale();
            let sizes = self.doc.nodes[id]
                .element_data()
                .and_then(|e| e.inline_layout_data.as_ref())
                .filter(|t| t.layout.inline_boxes().is_empty())
                .map(|t| {
                    // A breakable segment is the difference of two
                    // cumulative positions on the CSS LayoutUnit grid.
                    if scale == 1. && !nowrap {
                        t.layout.content_widths_at_positions(up)
                    } else {
                        t.layout.calculate_content_widths()
                    }
                });
            // A definite nested table can exceed its declared width
            // when its own columns have larger intrinsic minima. The
            // containing block's generic width hint misses that overflow.
            // White-space constrains inline breaks. A table inside a
            // nowrap cell still has distinct intrinsic track minima. Let
            // its descendants apply their own inherited wrapping style.
            // A percentage containing table still needs the intrinsic
            // minimum of its auto-width child before resolving the share.
            let intrinsic_table = nowrap && sizes.is_none()
                && matches!(self.doc.nodes[id].layout_children.borrow().as_deref(), Some(&[child])
                    if self.doc.nodes[child].flags.is_table_root()
                    && (style.size.width.is_auto()
                        || (style.size.width.tag() == taffy::CompactLength::PERCENT_TAG
                            && self.doc.nodes[child].style.size.width.is_auto()))
                    && self.doc.nodes[child].style.position != taffy::Position::Absolute);
            let nested = if sizes.is_none() {
                let children = self.doc.nodes[id].layout_children.borrow();
                match children.as_deref() {
                    Some(&[child]) if self.doc.nodes[child].flags.is_table_root()
                        && self.doc.nodes[child].style.size.width.tag() == taffy::CompactLength::LENGTH_TAG
                        && self.doc.nodes[child].style.position != taffy::Position::Absolute => Some(child),
                    _ => None,
                }
            } else { None };
            let mut measure = |space| {
                if let Some(v) = &sizes {
                    return inset
                        + up(if space == AvailableSpace::MinContent {
                            v.min
                        } else {
                            v.max
                        } / scale);
                }
                let request = LayoutInput {
                    run_mode: taffy::RunMode::ComputeSize,
                    sizing_mode: taffy::SizingMode::ContentSize,
                    known_dimensions: Size::NONE,
                    parent_size: Size::NONE,
                    axis: RequestedAxis::Horizontal,
                    available_space: Size {
                        width: space,
                        height: AvailableSpace::MaxContent,
                    },
                    vertical_margins_are_collapsible: taffy::Line::FALSE,
                };
                if let Some(child) = nested {
                    let request = LayoutInput { sizing_mode: taffy::SizingMode::InherentSize, ..request };
                    return inset + up(self.doc.compute_child_layout(child.into(), request).size.width);
                }
                let original = self.doc.nodes[id].style.size.width;
                let border = std::mem::replace(&mut self.doc.nodes[id].style.border, c.style.border);
                self.doc.nodes[id].style.size.width = style_helpers::auto();
                // An open height would be finished with the original style.
                let request = LayoutInput { axis: RequestedAxis::Both, ..request };
                let size = self.doc.compute_child_layout(id.into(), request).size.width;
                self.doc.nodes[id].style.size.width = original;
                self.doc.nodes[id].style.border = border;
                up(size)
            };
            let min = if nowrap && !intrinsic_table {
                measure(AvailableSpace::MaxContent)
            } else {
                measure(AvailableSpace::MinContent)
            };
            let max = if fixed {
                specified
            } else {
                measure(AvailableSpace::MaxContent)
            };
            let col = Column {
                min,
                max: max.max(min),
                percent,
                fixed,
                used: 0.,
            };
            let span = c.span as usize;
            let start = if self.ctx.rtl {
                n - c.col as usize - span
            } else {
                c.col as usize
            };
            if span == 1 && self.doc.nodes[id].attr(local_name!("colspan")).is_none() {
                cols[start].merge(col);
            } else {
                spans.push((span, start, index, col));
            }
        }
        spans.sort_unstable_by_key(|&(span, start, index, _)| (span, start, index));
        for (span, start, _, cell) in spans {
            apply_span(&mut cols[start..start + span], cell, gap);
        }
        let mut pct = 0.;
        let mut min = 0.;
        let mut max = 0.;
        let mut unscaled = 0.;
        let mut preferred = 0.0_f32;
        let mut exhausted = false;
        for c in &mut cols {
            min += c.min;
            max += c.max;
            if let Some(p) = &mut c.percent {
                // A positive claim clipped to zero still needs room for
                // its intrinsic content. Preserve that fact before clamping.
                exhausted |= *p > 0. && pct >= 1. && c.max > 0.;
                *p = p.min(1. - pct).max(0.);
                pct += *p;
                if *p > 0. {
                    // Blink computes a percentage multiplier first.
                    // Dividing the width by the fraction can drop a unit.
                    let multiplier = 1.0 / *p;
                    preferred = preferred.max(down(multiplier * c.max));
                }
            } else {
                unscaled += c.max;
            }
        }
        if pct < 1. {
            preferred = preferred.max(down(unscaled / (1. - pct)));
        }
        // No finite preferred width accommodates the non-percentage
        // columns once the percentage tracks exhaust the entire budget.
        if pct >= 1. && (unscaled > 0. || exhausted) {
            if let AvailableSpace::Definite(w) = inputs.available_space.width {
                preferred = preferred.max(w);
            }
        }
        preferred = preferred.max(max);
        let pad = style
            .padding
            .resolve_or_zero(inputs.parent_size, resolve_calc_value);
        let border = style
            .border
            .resolve_or_zero(inputs.parent_size, resolve_calc_value);
        let extra = pad.left + pad.right + border.left + border.right + gap * (n - 1) as f32;
        let definite = inputs.known_dimensions.width.or_else(|| {
            if inputs.sizing_mode == taffy::SizingMode::ContentSize
                && inputs.available_space.width == AvailableSpace::MinContent
            {
                return None;
            }
            style
                .size
                .width
                .maybe_resolve(inputs.parent_size.width, resolve_calc_value)
        });
        let available = match inputs.available_space.width {
            AvailableSpace::Definite(w) => preferred.min(w - extra),
            AvailableSpace::MinContent => min,
            AvailableSpace::MaxContent => max,
        };
        // Resolve the table constraint before distributing the available
        // width among its columns. A narrower wrapper cannot retroactively
        // shrink tracks. GRIDMIN still takes precedence over max-width.
        let mut target = definite.map_or(available, |w| w - extra);
        if let Some(limit) = style.max_size.width.maybe_resolve(inputs.parent_size.width, resolve_calc_value) {
            target = target.min(limit - extra);
        }
        let target = down(target).max(min);
        distribute(&mut cols, target, true);
        if self.ctx.rtl {
            cols.reverse();
        }
        let mut groups = Vec::new();
        let mut last_group = None;
        for item in self
            .ctx
            .items
            .iter()
            .filter(|c| c.kind == TableItemKind::Row)
        {
            let parent = self.doc.nodes[item.node_id].parent;
            if parent == last_group {
                continue;
            }
            last_group = parent;
            let height = parent
                .and_then(|p| self.doc.nodes[p].primary_styles())
                .map(|s| stylo_taffy::convert::dimension(&s.get_position().height))
                .filter(|v| v.tag() == taffy::CompactLength::LENGTH_TAG)
                .map_or(0., |v| v.value());
            groups.push((item.row as usize - 1, height));
        }
        // The columns above settle the width. A handed-down height alone is
        // then no reason to size the rows.
        let settled = inputs.width_only() && self.ctx.collapsed.is_empty() && self.has_plain_cells();
        if style.size.height.tag() == taffy::CompactLength::LENGTH_TAG
            || (self.doc.print_inline_size.is_some() && inputs.known_dimensions.height.is_some() && !settled)
            || groups.iter().any(|&(_, h)| h > 0.)
            || self.ctx.items.iter().any(|c| {
                matches!(c.style.grid_row.end,taffy::GridPlacement::Span(s) if s>1)
                    || self.doc.nodes[c.node_id].style.size.height.tag() == taffy::CompactLength::LENGTH_TAG
                    || c.style.size.height.tag() == taffy::CompactLength::LENGTH_TAG
            })
        {
            self.resolve_rows(&mut style, &mut inputs, &cols, gap, &groups);
        }
        style.grid_template_columns = cols.iter().map(|c| style_helpers::length(c.used)).collect();
        inputs.known_dimensions.width = Some(target + extra);
        self.resolved = Some(style);
        inputs
    }
}

#[derive(Default, Clone, Copy)]
struct Row {
    height: f32,
    fixed: bool,
    starts_span: bool,
    percent: f32,
}

fn grow_rows(rows: &mut [Row], target: f32, spanning: bool) {
    let mut extra = target - rows.iter().map(|r| r.height).sum::<f32>();
    if extra <= 0. {
        return;
    }
    // Use the resolved section basis only. A rowspan minimum alone
    // is not a definite basis for percentage descendants.
    if !spanning && rows.iter().any(|r| r.percent > 0.) {
        let deficit = |r: &Row| ((down(target*r.percent) - r.height).max(0.)*64.) as i64;
        let total: i64 = rows.iter().map(deficit).sum();
        if total > 0 {
            let allocation = total.min((extra*64.) as i64);
            let mut remainder = allocation;
            let mut last = 0;
            for (i,row) in rows.iter_mut().enumerate() {
                let weight = deficit(row);
                if weight > 0 {
                    let part = (allocation as i128 * weight as i128 / total as i128) as i64;
                    row.height += part as f32 / 64.;
                    remainder -= part;
                    last = i;
                }
            }
            rows[last].height += remainder as f32 / 64.;
            extra -= allocation as f32 / 64.;
        }
        for row in rows.iter_mut() {
            row.fixed |= row.percent > 0.;
        }
    }
    if extra <= 0. { return; }
    if spanning {
        let origins = rows.iter().skip(1).filter(|r|r.starts_span).count();
        if origins != 0 {
            let each = down(extra / origins as f32);
            let mut rest = extra;
            let mut last = 0;
            for (i,row) in rows.iter_mut().enumerate().skip(1) {
                if row.starts_span {
                    row.height += each;
                    rest -= each;
                    last = i;
                }
            }
            rows[last].height += rest;
            return;
        }
    }
    let flexible = rows.iter().any(|r| r.height > 0. && !r.fixed);
    let empty = rows.iter().all(|r| r.height == 0.);
    if spanning && empty {
        rows.last_mut().unwrap().height += extra;
        return;
    }
    let fill_empty = !spanning && !flexible && rows.iter().any(|r| r.height == 0.);
    let free_empty = rows.iter().any(|r| r.height == 0. && !r.fixed);
    let weight = |r: &Row| {
        if fill_empty {
            if r.height == 0. && (!free_empty || !r.fixed) {
                1.
            } else {
                0.
            }
        } else if flexible && r.fixed {
            0.
        } else {
            r.height
        }
    };
    let total = rows.iter().map(weight).sum::<f32>();
    if total <= 0. {
        return;
    }
    let mut tail = 0;
    let mut rest = extra;
    for (i, r) in rows.iter_mut().enumerate() {
        let w = weight(r);
        if w > 0. {
            let amount = down(extra * w / total);
            r.height += amount;
            rest -= amount;
            tail = i;
        }
    }
    rows[tail].height += rest;
}

impl TableTreeWrapper<'_> {
    // Taffy's grid intrinsic minimum can be zero for a spanning item.
    // Measure the actual cell at the resolved width before sizing its rows.
    fn resolve_rows(
        &mut self,
        style: &mut taffy::Style<Atom>,
        inputs: &mut LayoutInput,
        cols: &[Column],
        gap: f32,
        groups: &[(usize, f32)],
    ) {
        let mut rows = vec![Row::default(); style.grid_template_rows.len()];
        let mut spans = Vec::new();
        let vertical = style
            .gap
            .resolve_or_zero(Size::NONE, resolve_calc_value)
            .height;
        for i in 0..self.ctx.items.len() {
            let c = &self.ctx.items[i];
            let start = c.row as usize - 1;
            let h = if c.kind == TableItemKind::Cell {
                self.doc.nodes[c.node_id].style.size.height
            } else { c.style.size.height };
            let fixed = h.tag() == taffy::CompactLength::LENGTH_TAG;
            if c.kind == TableItemKind::Row {
                if h.tag() == taffy::CompactLength::PERCENT_TAG {
                    rows[start].percent = h.value();
                }
                if fixed {
                    rows[start] = Row {
                        height: h.value(),
                        fixed, ..Row::default()
                    };
                }
                continue;
            }
            let span = match c.style.grid_row.end {
                taffy::GridPlacement::Span(s) => s as usize,
                _ => 1,
            };
            let x = c.col as usize;
            let width = cols[x..x + c.span as usize]
                .iter()
                .map(|c| c.used)
                .sum::<f32>()
                + gap * (c.span - 1) as f32;
            let request = LayoutInput {
                run_mode: taffy::RunMode::ComputeSize,
                sizing_mode: taffy::SizingMode::ContentSize,
                axis: RequestedAxis::Vertical,
                known_dimensions: Size {
                    width: Some(width),
                    height: None,
                },
                parent_size: Size {
                    width: Some(width),
                    height: None,
                },
                available_space: Size {
                    width: AvailableSpace::Definite(width),
                    height: AvailableSpace::MaxContent,
                },
                vertical_margins_are_collapsible: taffy::Line::FALSE,
            };
            let mut height = 0.0_f32;
            if fixed {
                let pad = c.style.padding.resolve_or_zero(None, resolve_calc_value);
                let border = c.style.border.resolve_or_zero(None, resolve_calc_value);
                let inset = pad.top + pad.bottom + border.top + border.bottom;
                height = h.value()
                    + if c.style.box_sizing == BoxSizing::ContentBox {
                        inset
                    } else {
                        0.
                    };
            }
            let measured = self.compute_child_layout(i.into(), request).size.height;
            height = height.max(measured);
            if span > 1 {
                rows[start].starts_span = true;
                spans.push((span, start, height));
            } else {
                rows[start].height = rows[start].height.max(height);
                rows[start].fixed |= fixed;
                if h.tag() == taffy::CompactLength::PERCENT_TAG {
                    rows[start].percent = rows[start].percent.max(h.value());
                }
            }
        }
        // Traverse contained intervals before their parent, preserving
        // start order for crossing intervals. Do not supply a non-transitive
        // containment predicate to a general-purpose comparison sort.
        if spans.len() > 1 {
            spans.sort_by(|a,b| a.1.cmp(&b.1).then(b.0.cmp(&a.0)).then(a.2.total_cmp(&b.2)));
            let mut pending = Vec::<(usize,usize,f32)>::new();
            let mut ordered = Vec::with_capacity(spans.len());
            for s in spans {
                while pending.last().is_some_and(|&(len,start,_)| start+len < s.1+s.0) {
                    ordered.push(pending.pop().unwrap());
                }
                pending.push(s);
            }
            ordered.extend(pending.into_iter().rev());
            spans = ordered;
        }
        for (span, start, height) in spans {
            grow_rows(
                &mut rows[start..start + span],
                height - vertical * (span - 1) as f32,
                true,
            );
        }
        for (i, &(start, height)) in groups.iter().enumerate() {
            if height <= 0. {
                continue;
            }
            let end = groups.get(i + 1).map_or(rows.len(), |v| v.0);
            grow_rows(
                &mut rows[start..end],
                height - vertical * (end - start - 1) as f32,
                false,
            );
        }
        let pad = style
            .padding
            .resolve_or_zero(inputs.parent_size, resolve_calc_value);
        let border = style
            .border
            .resolve_or_zero(inputs.parent_size, resolve_calc_value);
        let inset =
            pad.top + pad.bottom + border.top + border.bottom + vertical * (rows.len() - 1) as f32;
        if let Some(h) = inputs.known_dimensions.height.or_else(|| {
            style
                .size
                .height
                .maybe_resolve(inputs.parent_size.height, resolve_calc_value)
        }) {
            // Automatic header/body/footer groups with one body. Keep
            // the other groups at their minima and give the body the
            // remaining track space. Mixed section constraints need
            // the full section allocator, not this fast path.
            let body = if groups.len()>1 && groups.iter().all(|&(_,h)|h==0.) {
                let mut ranges = self.ctx.items.iter().filter(|c|c.kind == TableItemKind::Row)
                    .filter_map(|c| self.doc.nodes[c.node_id].parent.map(|id|(id,c.row as usize - 1)))
                    .filter(|&(id,_)|self.doc.nodes[id].element_data().is_some_and(|e|e.name.local.as_ref()=="tbody"))
                    .filter_map(|(_,start)|groups.iter().position(|g|g.0==start)
                        .map(|i|start..groups.get(i+1).map_or(rows.len(),|g|g.0)));
                ranges.next().filter(|_|ranges.next().is_none())
            } else { None };
            if let Some(range) = body {
                let outside = rows[..range.start].iter().chain(&rows[range.end..])
                    .map(|r|r.height).sum::<f32>();
                grow_rows(&mut rows[range],h-inset-outside,false);
            } else {
                grow_rows(&mut rows,h-inset,false);
            }
        }
        inputs.known_dimensions.height = Some(inset + rows.iter().map(|r| r.height).sum::<f32>());
        style.grid_template_rows = rows
            .iter()
            .map(|r| style_helpers::length(r.height))
            .collect();
    }
}
