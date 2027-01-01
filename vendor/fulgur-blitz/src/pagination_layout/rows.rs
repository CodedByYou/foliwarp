//! Independent row progress for spanning cells and tall block contents.
//! Build the complete plan privately. Unsupported formatting contexts
//! return to the recursive path without publishing partial fragments.
use super::*;
#[derive(Clone, Copy, PartialEq, PartialOrd)]
struct Position {
    page: u32,
    y: f32,
}
impl Position {
    fn advance(&self, h: f32) -> Self {
        Self {
            page: self.page,
            y: self.y + h,
        }
    }
    fn next(&self) -> Self {
        Self {
            page: self.page + 1,
            y: 0.,
        }
    }
    fn extend(&mut self, end: Self) {
        if end > *self {
            *self = end;
        }
    }
}
// A cell may contain a sequence of ordinary blocks. Preserve block
// boundaries: the opening lines of the next paragraph can move while
// the preceding block (for example a summary) stays on this page.
struct Block {
    id: usize,
    x: f32,
    width: f32,
    offset: f32,
    height: f32,
    inset: f32,
    tail: f32,
    margin_end: f32,
    limits: (usize, usize),
    lines: Vec<f32>,
    children: Vec<Block>,
}
impl Block {
    fn measure(
        doc: &BaseDocument,
        styles: Option<&crate::column_css::ColumnStyleTable>,
        id: usize,
        parent_x: f32,
        depth: usize,
    ) -> Option<Self> {
        if depth >= crate::MAX_DOM_DEPTH {
            return None;
        }
        let c = doc.get_node(id)?;
        let l = c.unrounded_layout;
        if c.flags.has_sideways_text()
            || c.style.position == taffy::Position::Absolute
            || styles.and_then(|s| s.get(&id)).is_some_and(|s| {
                s.break_before.is_some() || s.break_after.is_some() || s.break_inside.is_some()
            })
        {
            return None;
        }
        let x = parent_x + l.location.x;
        let mut children = Vec::new();
        let mut lines = Vec::new();
        if let Some(t) = c.element_data()?.inline_layout_data.as_ref() {
            if !t.layout.inline_boxes().is_empty() {
                return None;
            }
            lines.extend(t.layout.lines().map(|l| l.metrics().line_height));
        } else {
            if c.flags.is_table_root()
                || c.style.display != taffy::Display::Block
                || crate::blitz_adapter::is_multicol_container(c)
            {
                return None;
            }
            for &key in c.layout_children.borrow().as_deref()? {
                let child = doc.get_node(key)?;
                if child.style.display == taffy::Display::None {
                    continue;
                }
                children.push(Self::measure(doc, styles, key, x, depth + 1)?);
            }
        }
        if lines.is_empty() && children.is_empty() {
            return None;
        }
        Some(Self {
            id,
            x,
            width: l.size.width,
            offset: l.location.y,
            height: l.size.height,
            inset: l.padding.top + l.border.top,
            tail: l.padding.bottom + l.border.bottom,
            margin_end: l.margin.bottom,
            limits: paragraph_limits(doc, styles, id),
            lines,
            children,
        })
    }

    fn opening(&self) -> f32 {
        match self.children.first() {
            Some(c) => c.offset + c.opening(),
            None => self.inset + self.lines.iter().take(self.limits.0).sum::<f32>(),
        }
    }

    fn place(
        &self,
        plan: &mut PaginationGeometryTable,
        from: Position,
        gap: &impl Fn(u32) -> f32,
        cap: &impl Fn(u32) -> f32,
    ) -> Option<Position> {
        let mut at = from;
        if !self.children.is_empty() {
            let mut prev = 0.;
            for c in &self.children {
                at.y += c.offset - prev;
                if prev > 0. && at.y + c.opening() > cap(at.page) {
                    at = at.next().advance(gap(at.page + 1));
                }
                at = c.place(plan, at, gap, cap)?;
                prev = c.offset + c.height;
            }
            if self.tail > 0. {
                at.y += self.children.last()?.margin_end;
            }
            at.y += self.tail;
            self.cover(plan, from, at, cap);
            return Some(at);
        }
        let mut start = 0;
        let parts = &mut plan.entry(self.id).or_default().fragments;
        while start < self.lines.len() {
            if at.page >= crate::MAX_PAGES {
                return None;
            }
            let inset = if start == 0 { self.inset } else { 0. };
            let room = cap(at.page) - at.y - inset;
            let mut used = 0.;
            let mut i = start;
            while i < self.lines.len() && (i == start || used + self.lines[i] <= room) {
                used += self.lines[i];
                i += 1;
            }
            if i < self.lines.len() {
                i = i.min(
                    self.lines
                        .len()
                        .saturating_sub(self.limits.1)
                        .max(start.saturating_add(self.limits.0))
                        .max(start + 1),
                );
                used = self.lines[start..i].iter().sum();
            }
            parts.push(Fragment {
                page_index: at.page,
                x: self.x.as_px(),
                width: self.width.as_px(),
                y: at.y.as_px(),
                height: used.as_px(),
            });
            at = if i < self.lines.len() {
                at.next().advance(gap(at.page + 1))
            } else if at.page > from.page
                && used <= room
                && used + self.tail > room
                && self.tail <= cap(at.page + 1)
            {
                // A continued row cannot be moved intact. Consume its end
                // decoration on the next sheet before placing siblings.
                at.next().advance(gap(at.page + 1)).advance(self.tail)
            } else {
                at.advance(used + self.tail + inset)
            };
            start = i;
        }
        Some(at)
    }

    // A short cell still owns a frame beside a continuing sibling.
    fn cover(
        &self,
        plan: &mut PaginationGeometryTable,
        from: Position,
        to: Position,
        cap: &impl Fn(u32) -> f32,
    ) {
        let parts = &mut plan.entry(self.id).or_default().fragments;
        if parts.len() > 1 {
            return;
        }
        parts.clear();
        for p in from.page..=to.page {
            let y = if p == from.page { from.y } else { 0. };
            let end = if p == to.page { to.y } else { cap(p) };
            parts.push(Fragment {
                page_index: p,
                x: self.x.as_px(),
                width: self.width.as_px(),
                y: y.as_px(),
                height: (end - y).max(0.).as_px(),
            });
        }
    }
}

pub(super) fn avoids_break(
    doc: &BaseDocument,
    styles: Option<&crate::column_css::ColumnStyleTable>,
    cell: usize,
) -> bool {
    doc.get_node(cell)
        .and_then(|c| c.parent)
        .and_then(|id| styles?.get(&id))
        .is_some_and(|s| {
            matches!(
                s.break_inside,
                Some(crate::draw_primitives::BreakInside::Avoid)
            )
        })
}

// Reserve the common opening of parallel cells, not the entire row.
pub(super) fn first_row_opening(
    doc: &BaseDocument,
    styles: Option<&crate::column_css::ColumnStyleTable>,
    ids: &[usize],
    height: f32,
    room: f32,
) -> Option<f32> {
    let first = doc.get_node(*ids.first()?)?;
    let mut opening = 0_f32;
    let mut splits = false;
    for &id in ids {
        let cell = doc.get_node(id)?;
        if cell.parent != first.parent {
            break;
        }
        if !cell.style.size.height.is_auto() {
            return None;
        }
        let block = Block::measure(doc, styles, id, 0., 0)?;
        splits |= block.lines.len() > block.limits.0 || block.height > height;
        let content = block.inset + block.lines.iter().sum::<f32>();
        if !block.lines.is_empty()
            && content <= room
            && content + block.tail > room
            && content + block.tail <= height
        {
            return Some(content + block.tail);
        }
        opening = opening.max(block.opening());
    }
    splits.then_some(opening)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn paginate(
    doc: &BaseDocument,
    geometry: &mut PaginationGeometryTable,
    styles: Option<&crate::column_css::ColumnStyleTable>,
    table: usize,
    ids: &[usize],
    x: f32,
    width: f32,
    page: u32,
    top: f32,
    origin: f32,
    height: f32,
    next_height: f32,
) -> Option<(u32, f32)> {
    let table_node = doc.get_node(table)?;
    let intrinsic_rows = ids.iter().all(|&id| {
        doc.get_node(id)
            .is_some_and(|c| c.style.size.height.is_auto())
    });
    let has_footer = footer_group(table_node).is_some();
    if ids.is_empty()
        || height <= 0.
        || next_height <= 0.
        || !ids.iter().any(|&id| {
            doc.get_node(id).is_some_and(|c| {
                let layout = c.unrounded_layout;
                // A span wholly inside the first fragment needs no special
                // handling. Even a short span can cross a later break.
                ((has_footer || layout.size.height > height) && !c.flags.is_inline_root())
                    || (intrinsic_rows && splittable(doc, styles, id))
                    || (top + (layout.location.y - origin).max(0.) + layout.size.height > height
                        && (intrinsic_rows || table_node.unrounded_layout.size.height > height)
                        && c.attr(blitz_dom::LocalName::from("rowspan")).is_some())
            })
        })
    {
        return None;
    }
    let mut cells = Vec::with_capacity(ids.len());
    for &id in ids {
        cells.push(Block::measure(doc, styles, id, x, 0)?);
    }
    let separated = cells
        .windows(2)
        .any(|pair| pair[1].offset > pair[0].offset + pair[0].height + 1. / 128.);
    let cap = |p| if p == page { height } else { next_height };
    let mut plan = PaginationGeometryTable::new();
    let mut pos = Position {
        page,
        y: top + if origin == 0. { cells[0].offset } else { 0. },
    };
    let mut pending = Vec::<(f32, Position, Position, &Block)>::new();
    let gap = if separated {
        table_node
            .primary_styles()?
            .clone_border_spacing()
            .0
            .height
            .px()
    } else {
        0.
    };
    let mut rows = cells.chunk_by(|a, b| a.offset == b.offset).peekable();
    while let Some(row) = rows.next() {
        let next = rows.peek().map_or(f32::INFINITY, |r| r[0].offset);
        let bottom = row.iter().map(|c| c.offset + c.height).fold(next, f32::min);
        // Prefer breaking before the row to breaking between the last
        // line and the bottom decoration. Still allow a real line break
        // when a cell has more text than the available space.
        // A resumed span is a row in the section iterator until its own
        // block extent is consumed. The next row then pays one inter-row
        // gap, even if the span finished painting its text much earlier.
        let last_span_page = if gap > 0. {
            pending
                .iter()
                .filter_map(|&(_, _, start, cell)| {
                    let rest = cell.height - (cap(start.page) - start.y);
                    (rest > 0.).then(|| {
                        start
                            .page
                            .saturating_add((rest / next_height).ceil() as u32)
                    })
                })
                .max()
        } else {
            None
        };
        let resume = |page| {
            if last_span_page.is_some_and(|last| page <= last) {
                gap
            } else {
                0.
            }
        };
        // Retry an avoided row once before permitting internal line breaks.
        let avoid_row = avoids_break(doc, styles, row[0].id);
        if avoid_row && pos.y > 0. && !(top == 0. && row[0].id == ids[0]) {
            let extent = row.iter().map(|b| b.height).fold(0_f32, f32::max);
            if pos.y + extent > cap(pos.page) {
                pos = pos.next().advance(resume(pos.page + 1));
                // An avoided oversized row can be deferred while the
                // preceding span continues across separated tracks.
                // Derive progress from its original fragment, never from
                // the deferred row, or each retry would extend the span.
                if extent > next_height
                    && let Some(last) = last_span_page
                {
                    pos.page = pos.page.max(last.checked_add(1)?);
                    if pos.page >= crate::MAX_PAGES {
                        return None;
                    }
                    pos.y = resume(pos.page);
                }
            }
        }
        let opening = row.iter().map(Block::opening).fold(0_f32, f32::max);
        let room = cap(pos.page) - pos.y;
        let splits_decoration = row.iter().any(|c| {
            let (end, tail) = if let Some(last) = c.children.last() {
                // A nested block can break before its own end margin.
                let content_end = last.offset + last.height;
                if c.children.len() > 1
                    && c.height > next_height
                    && content_end + last.margin_end > room
                {
                    return false;
                }
                (content_end, last.margin_end + c.tail)
            } else {
                (c.inset + c.lines.iter().sum::<f32>(), c.tail)
            };
            end <= room && end + tail > room && end + tail <= next_height
        });
        if pos.y > 0. && (splits_decoration || pos.y + opening > cap(pos.page)) {
            pos = pos.next().advance(resume(pos.page + 1))
        }
        let mut end = pos;
        for c in row {
            let at = c.place(&mut plan, pos, &resume, &cap)?;
            // Constrain the last track of the span, never the intermediate starts.
            pending.push((c.offset + c.height, at, pos, c));
        }
        for &(limit, at, _, _) in &pending {
            if limit <= next + (1. / 128.) {
                end.extend(at)
            }
        }
        if end.page == pos.page {
            end.y = end.y.max(pos.y + bottom - row[0].offset).min(cap(pos.page));
        }
        pending.retain(|&(limit, _, start, cell)| {
            if limit > next + (1. / 128.) {
                return true;
            }
            cell.cover(&mut plan, start, end, &cap);
            false
        });
        // The measured gap belongs to the track, including nested cells.
        if next.is_finite() && next > bottom {
            end.y = (end.y + (next - bottom)).min(cap(end.page));
        }
        pos = end;
    }
    // A repeated band owns the outer edge when it rebases the fragments.
    // A standalone table must carry the edge to its following sibling here.
    if origin == 0. {
        let tail = doc
            .get_node(*ids.last()?)?
            .collapsed_borders
            .as_ref()
            .map_or(gap, |edges| edges[2].0 * 0.5);
        pos.y = (pos.y + tail).min(cap(pos.page));
    }
    for p in page..=pos.page {
        let y = if p == page { top } else { 0. };
        let h = if p == pos.page { pos.y } else { cap(p) };
        plan.entry(table).or_default().fragments.push(Fragment {
            page_index: p,
            x: x.as_px(),
            width: width.as_px(),
            y: y.as_px(),
            height: (h - y).max(0.).as_px(),
        });
    }
    geometry.append(&mut plan);
    Some((pos.page, pos.y))
}

// A paragraph may need to relax one limit when no fully legal
// breakpoint exists. The placer enforces both limits where possible.
pub(super) fn splittable(
    doc: &BaseDocument,
    styles: Option<&crate::column_css::ColumnStyleTable>,
    id: usize,
) -> bool {
    doc.get_node(id)
        .and_then(|c| c.element_data())
        .and_then(|e| e.inline_layout_data.as_ref())
        .is_some_and(|text| {
            // Both CSS limits are positive. A single line has no break
            // opportunity, regardless of the inherited values.
            let lines = text.layout.len();
            if lines <= 1 {
                return false;
            }
            let (orphans, widows) = paragraph_limits(doc, styles, id);
            lines > orphans.max(widows)
        })
}

// One shared cut works for a single flow. Parallel multiline cells
// can need different breakpoints and independent consumed heights.
pub(super) fn parallel_lines(doc: &BaseDocument, ids: &[usize]) -> bool {
    let mut row = None;
    for &id in ids {
        let Some(cell) = doc.get_node(id) else {
            continue;
        };
        if cell
            .element_data()
            .and_then(|e| e.inline_layout_data.as_ref())
            .is_some_and(|text| text.layout.len() > 1)
        {
            if row.is_some() && row == cell.parent {
                return true;
            }
            row = cell.parent;
        }
    }
    false
}
