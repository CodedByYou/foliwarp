//! Page-bounded column sets. A break token identifies both the next
//! block and the first unconsumed line within that block.
use super::*;
use crate::drawables::{Drawables, ParagraphSlice, ParagraphSlicesEntry};
use crate::multicol_layout::MulticolGeometryTable;

#[derive(Default)]
pub(crate) struct PagedColumns {
    slices: BTreeMap<usize, (usize, Vec<Part>)>,
    reflow: Vec<(usize, TextLayout)>,
}

struct Part {
    page: u32,
    lines: std::ops::Range<usize>,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

impl PagedColumns {
    pub(crate) fn prepare(&mut self, doc: &mut BaseDocument) {
        for (id, layout) in self.reflow.drain(..) {
            if let Some(t) = doc
                .get_node_mut(id)
                .and_then(|n| n.element_data_mut())
                .and_then(|e| e.inline_layout_data.as_mut())
            {
                t.layout = layout;
            }
        }
    }

    pub(crate) fn install(self, out: &mut Drawables) {
        for (source, (container_node_id, parts)) in self.slices {
            let Some(para) = out.paragraphs.get_mut(&source) else {
                continue;
            };
            // The tag collector still consults the source for per-run links.
            // Otherwise move the shaped lines instead of cloning their glyphs.
            let source_lines = if crate::render::para_has_link_runs(para) {
                para.lines.clone()
            } else {
                std::mem::take(&mut para.lines)
            };
            let mut remaining = source_lines.into_iter();
            let mut slices = Vec::with_capacity(parts.len());
            let mut consumed = crate::units::Pt::ZERO;
            for part in parts {
                let mut lines: Vec<_> = remaining.by_ref().take(part.lines.len()).collect();
                for line in &mut lines {
                    line.baseline -= consumed;
                    for item in &mut line.items {
                        if let crate::paragraph::LineItem::Image(img) = item {
                            img.computed_y -= consumed;
                        }
                    }
                }
                for line in &lines {
                    consumed += line.height;
                }
                slices.push(ParagraphSlice {
                    page: Some(part.page),
                    origin_pt: (part.x.as_px().in_pt(), part.y.as_px().in_pt()),
                    size_pt: (part.w.as_px().in_pt(), part.h.as_px().in_pt()),
                    lines,
                });
            }
            out.paragraph_slices.insert(
                source,
                ParagraphSlicesEntry {
                    container_node_id,
                    slices,
                },
            );
        }
    }
}

type TextLayout = parley::Layout<blitz_dom::node::TextBrush>;

struct Item<'a> {
    id: usize,
    before: f32,
    after: f32,
    left: f32,
    height: f32,
    lines: Vec<f32>,
    limits: (usize, usize),
    row_ends: Vec<usize>,
    row_end_gap: f32,
    row: Vec<usize>,
    gap: f32,
    span: bool,
    forced: bool,
    inset: f32,
    tail: f32,
    inner_x: f32,
    atoms: Option<&'a TextLayout>,
}

#[derive(Default, Clone, Copy, PartialEq)]
struct Cursor {
    block: usize,
    line: usize,
}

struct Piece {
    item: usize,
    lines: std::ops::Range<usize>,
    col: u32,
    y: f32,
    height: f32,
}

// Trials never register geometry or consume nodes. Only the accepted
// column set is materialised. This also keeps widow backtracking local.
fn fill(
    items: &[Item],
    mut cursor: Cursor,
    columns: u32,
    capacity: f32,
    can_overflow: bool,
    mut emit: impl FnMut(Piece),
) -> (Cursor, f32) {
    let mut tallest = 0f32;
    for col in 0..columns {
        let start = cursor;
        let mut y = 0f32;
        let mut trailing = 0f32;
        while let Some(item) = items.get(cursor.block) {
            if item.forced && cursor.line == 0 && cursor != start {
                break;
            }
            let margin = if cursor.line != 0
                || (cursor == start
                    && cursor.block != 0
                    && !item.forced
                    && (col != 0 || !items[cursor.block - 1].span))
            {
                0.
            } else {
                collapse(trailing, item.before)
            };
            // The first row owns the opening table edge even at the
            // start of a column. Resuming the table consumes no new edge.
            let opening_row = cursor.line == 0
                && !item.row.is_empty()
                && (cursor.block == 0 || items[cursor.block - 1].id != item.id);
            let top = y
                + margin
                + if cursor == start && !opening_row {
                    0.
                } else {
                    item.gap
                };
            let inset = if cursor.line == 0 { item.inset } else { 0. };
            let room = capacity - top - inset;
            let mut end = cursor.line;
            let mut h = 0.;
            if item.lines.is_empty() {
                if item.height > room && cursor != start {
                    break;
                }
                h = item.height;
            } else {
                while end < item.lines.len() && h + item.lines[end] <= room {
                    h += item.lines[end];
                    end += 1;
                }
                // Avoid separating the last line of any cell from its bottom edge.
                if h + item.tail > room && cursor != start && item.row_ends.contains(&end) {
                    break;
                }
                if end < item.lines.len() {
                    let (orphans, widows) = item.limits;
                    let minimum = if cursor.line > 0 {
                        orphans.max(widows)
                    } else {
                        orphans
                    };
                    let min = cursor.line.saturating_add(minimum);
                    if !can_overflow && end < min && cursor == start {
                        break;
                    }
                    if end < min && cursor != start {
                        break;
                    }
                    end = end
                        .min(item.lines.len().saturating_sub(widows).max(min))
                        .max(cursor.line + 1);
                    h = item.lines[cursor.line..end].iter().sum();
                }
            }
            h += inset
                + if end == item.lines.len() {
                    item.tail + item.row_end_gap
                } else {
                    0.
                };
            // Below a full-width spanner even an empty column can have
            // less than one row of space. Retry on the next sheet instead
            // of forcing a clipped row into every remaining column.
            if cursor == start && top + h > capacity && !can_overflow {
                return (cursor, tallest);
            }
            emit(Piece {
                item: cursor.block,
                lines: cursor.line..end,
                col,
                y: top,
                height: h,
            });
            y = top + h;
            if end < item.lines.len() {
                cursor.line = end;
                break;
            }
            trailing = item.after;
            cursor = Cursor {
                block: cursor.block + 1,
                line: 0,
            };
        }
        tallest = tallest.max(y);
        if cursor.block == items.len() {
            break;
        }
    }
    (cursor, tallest)
}

#[derive(Default)]
struct Source {
    id: usize,
    offset: f32,
    before: f32,
    after: f32,
    row: Vec<usize>,
    row_height: f32,
    gap: f32,
}

fn collapse(a: f32, b: f32) -> f32 {
    a.max(b).max(0.) + a.min(b).min(0.)
}

struct RowLines {
    lines: Vec<f32>,
    ends: Vec<usize>,
    inset: f32,
    tail: f32,
}

// Only share a break token when every cell has the same line boundaries.
// A shorter cell still needs its own last-line break check for padding.
fn shared_lines(doc: &BaseDocument, row: &[usize], limits: (usize, usize)) -> Option<RowLines> {
    let first = doc.get_node(*row.first()?)?.unrounded_layout;
    let mut grid = RowLines {
        lines: Vec::new(),
        ends: Vec::with_capacity(row.len()),
        inset: first.padding.top + first.border.top,
        tail: first.padding.bottom + first.border.bottom,
    };
    for &id in row {
        let cell = doc.get_node(id)?;
        let raw = cell.unrounded_layout;
        let text = &cell.element_data()?.inline_layout_data.as_ref()?.layout;
        if !cell.style.size.height.is_auto()
            || cell.attr(blitz_dom::LocalName::from("rowspan")).is_some()
            || !text.inline_boxes().is_empty()
            || raw.padding.top + raw.border.top != grid.inset
            || raw.padding.bottom + raw.border.bottom != grid.tail
            || raw.size.height != first.size.height
        {
            return None;
        }
        grid.ends.push(text.len());
        for (index, line) in text.lines().enumerate() {
            let height = line.metrics().line_height;
            if index == grid.lines.len() {
                grid.lines.push(height);
            } else if grid.lines[index] != height {
                return None;
            }
        }
    }
    let natural = grid.inset + grid.lines.iter().sum::<f32>() + grid.tail;
    (grid.lines.len() > limits.0.max(limits.1) && (natural - first.size.height).abs() <= 1. / 64.)
        .then_some(grid)
}

// Look through ordinary block formatting contexts. Their line boxes,
// list items and rows supply break opportunities inside a column.
#[allow(clippy::too_many_arguments)]
fn sources(
    doc: &BaseDocument,
    styles: Option<&crate::column_css::ColumnStyleTable>,
    id: usize,
    offset: f32,
    height: f32,
    page_height: f32,
    fragment_box: bool,
    depth: usize,
    out: &mut Vec<Source>,
) {
    let Some(child) = doc.get_node(id) else {
        return;
    };
    let raw = child.unrounded_layout;
    if !child.flags.is_inline_root()
        && (raw.size.height > height
            || fragment_box
            || crate::blitz_adapter::is_multicol_container(child))
        && depth < crate::MAX_DOM_DEPTH
    {
        let kids = child.layout_children.borrow();
        let ids = kids.as_deref().unwrap_or(&child.children);
        let start = out.len();
        if child.flags.is_table_root() && !ids.is_empty() {
            let mut previous = 0.;
            for row in ids.chunk_by(|a, b| {
                doc.get_node(*a)
                    .zip(doc.get_node(*b))
                    .is_some_and(|(a, b)| a.parent == b.parent)
            }) {
                let Some(first) = doc.get_node(row[0]) else {
                    continue;
                };
                let l = first.unrounded_layout;
                let gap = l.location.y - previous;
                previous = l.location.y + l.size.height;
                // Limited room above the first page break does not make a row
                // taller than a fresh column. Keep its cells together.
                if l.size.height > page_height {
                    for &cell in row {
                        sources(
                            doc,
                            styles,
                            cell,
                            offset,
                            height,
                            page_height,
                            false,
                            depth + 1,
                            out,
                        )
                    }
                } else {
                    out.push(Source {
                        id,
                        offset,
                        row: row.to_vec(),
                        row_height: l.size.height,
                        gap,
                        ..Default::default()
                    });
                }
            }
            // Border spacing is inside the table, separate from the
            // collapsing paragraph margin on either side.
            if out.len() > start {
                out.last_mut().unwrap().row_height += (raw.size.height - previous).max(0.);
            }
        } else if !ids.is_empty() && !child.flags.has_sideways_text() {
            for &key in ids {
                let Some(k) = doc.get_node(key) else { continue };
                if k.style.display != taffy::Display::None
                    && k.style.position != taffy::Position::Absolute
                {
                    sources(
                        doc,
                        styles,
                        key,
                        offset + raw.padding.left + raw.border.left + raw.margin.left,
                        height,
                        page_height,
                        fragment_box
                            && !styles.and_then(|s| s.get(&key)).is_some_and(|s| {
                                matches!(
                                    s.break_inside,
                                    Some(crate::draw_primitives::BreakInside::Avoid)
                                )
                            })
                            && k.style.size.height.is_auto()
                            && (k.style.display == taffy::Display::Block
                                || k.flags.is_table_root()),
                        depth + 1,
                        out,
                    );
                }
            }
        }
        if out.len() > start {
            out[start].before =
                collapse(out[start].before, raw.margin.top) + raw.padding.top + raw.border.top;
            let last = out.last_mut().unwrap();
            last.after =
                collapse(last.after, raw.margin.bottom) + raw.padding.bottom + raw.border.bottom;
            return;
        }
    }
    out.push(Source {
        id,
        offset,
        ..Default::default()
    });
}

// A spanner ends a column set and begins another below its full-width box.
// Each set has its own final balance search and shares the same page budget.
fn sheet_plan(
    items: &[Item],
    mut token: Cursor,
    n: u32,
    capacity: f32,
    balance: bool,
    fresh: bool,
    pieces: &mut Vec<Piece>,
) -> (Cursor, f32) {
    let mut y = 0.;
    while token.block < items.len() {
        let start = token.block;
        if items[start].span {
            let item = &items[start];
            let h = item.height;
            let top = y + item.before;
            if (!fresh || y > 0.) && top + h > capacity {
                break;
            }
            pieces.push(Piece {
                item: start,
                lines: 0..item.lines.len(),
                col: 0,
                y: top,
                height: h,
            });
            y = top + h + item.after;
            token.block += 1;
            if y >= capacity {
                break;
            }
            continue;
        }
        let stop = items[start..]
            .iter()
            .position(|i| i.span)
            .map_or(items.len(), |i| start + i);
        let set = &items[..stop];
        let before = pieces.len();
        let room = capacity - y;
        // Overflow is a last resort only on an empty sheet. A fresh
        // column beside earlier content can still have a reduced height.
        let allow_overflow = fresh && y <= 0.;
        let (next, mut used) = fill(set, token, n, room, allow_overflow, |p| pieces.push(p));
        if next.block == stop && (balance || stop < items.len()) {
            let mut hi = (room * 64.).ceil() as i64;
            // Blink's initial unfragmented strip includes the trailing
            // margin. A spanner must follow at least this balanced height.
            let mut lo = 0;
            if stop < items.len()
                && set[stop - 1].after > 0.
                && !set[start..].iter().any(|i| i.forced)
            {
                let (_, strip) = fill(set, token, 1, f32::MAX, true, |_| {});
                lo = (((strip + set[stop - 1].after) * 64. / n as f32).ceil() as i64).min(hi);
            }
            let ideal = lo as f32 / 64.;
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                let trial = mid as f32 / 64.;
                let (end, tallest) = fill(set, token, n, trial, false, |_| {});
                if end.block == stop && tallest <= trial {
                    hi = mid
                } else {
                    lo = mid + 1
                }
            }
            pieces.truncate(before);
            used = fill(set, token, n, hi as f32 / 64., allow_overflow, |p| {
                pieces.push(p)
            })
            .1
            .max(ideal);
        }
        // Blink shrinks a sequential set only if it used a single
        // column. After flow reaches the next column the row is full.
        if !balance && stop == items.len() && pieces[before..].last().is_some_and(|p| p.col > 0) {
            used = room;
        }
        for part in &mut pieces[before..] {
            part.y += y;
        }
        y += used;
        token = next;
        if token.block < stop || y >= capacity {
            break;
        }
    }
    (token, y)
}
// Carry the in-flow path down through a wrapper. Siblings before the
// column set stay on its opening sheet. Siblings after it are relative
// to its final consumed block edge, not the unfragmented column height.
struct Wrapper {
    id: usize,
    x: f32,
    y: f32,
    width: f32,
    trailing: f32,
    siblings: Vec<(usize, bool, f32)>,
}

fn wrapper_path(
    doc: &BaseDocument,
    columns: &MulticolGeometryTable,
    root: usize,
    mut x: f32,
    mut y: f32,
    height: f32,
) -> Option<(Vec<Wrapper>, usize, f32, f32)> {
    let mut current = doc.get_node(root)?;
    let mut ancestors = Vec::new();
    while !columns.contains_key(&current.id) {
        if ancestors.len() >= crate::MAX_DOM_DEPTH {
            return None;
        }
        let children = current.layout_children.borrow();
        let ids = children.as_deref()?;
        let mut siblings = Vec::new();
        let key = if let [key] = ids {
            *key
        } else {
            if current.style.display != taffy::Display::Block {
                return None;
            }
            let mut large = ids.iter().filter(|&&k| {
                doc.get_node(k)
                    .is_some_and(|n| n.unrounded_layout.size.height > height)
            });
            let key = *large.next()?;
            if large.next().is_some() {
                return None;
            }
            key
        };
        let child = doc.get_node(key)?;
        let raw = child.unrounded_layout;
        if child.style.position == taffy::Position::Absolute || y + raw.location.y >= height {
            return None;
        }
        let mut prior = true;
        let mut edge = raw.location.y + raw.size.height;
        for &other in ids {
            if other == key {
                prior = false;
                continue;
            }
            let n = doc.get_node(other)?;
            if n.style.position == taffy::Position::Absolute
                || n.style.display == taffy::Display::None
            {
                continue;
            }
            let l = n.unrounded_layout;
            if prior {
                if y + l.location.y + l.size.height > height {
                    return None;
                }
                siblings.push((other, true, y + l.location.y))
            } else {
                siblings.push((other, false, l.location.y - edge));
                edge = l.location.y + l.size.height;
            }
        }
        ancestors.push(Wrapper {
            id: current.id,
            x,
            y,
            siblings,
            width: current.unrounded_layout.size.width,
            trailing: (current.unrounded_layout.size.height - edge).max(0.),
        });
        x += raw.location.x;
        y += raw.location.y;
        current = child;
    }
    Some((ancestors, current.id, x, y))
}
#[allow(clippy::too_many_arguments)]
pub(super) fn paginate(
    doc: &BaseDocument,
    geometry: &mut PaginationGeometryTable,
    columns: &mut MulticolGeometryTable,
    pages: &mut PagedColumns,
    styles: Option<&crate::column_css::ColumnStyleTable>,
    id: usize,
    mut sheet: u32,
    x: f32,
    mut top: f32,
    first_inset: f32,
    height: f32,
    body: bool,
) -> Option<(u32, f32, usize)> {
    let node = doc.get_node(id)?;
    if !columns.contains_key(&id) {
        if body || columns.is_empty() || node.unrounded_layout.size.height <= height {
            return None;
        }
        if let Some((ancestors, target, cx, cy)) = wrapper_path(doc, columns, id, x, top, height)
            && let Some((mut last, mut end, _)) = paginate(
                doc,
                geometry,
                columns,
                pages,
                styles,
                target,
                sheet,
                cx,
                cy,
                first_inset,
                height,
                false,
            )
        {
            for wrapper in ancestors.into_iter().rev() {
                for (other, prior, offset) in wrapper.siblings {
                    let Some(sibling) = doc.get_node(other) else {
                        continue;
                    };
                    let l = sibling.unrounded_layout;
                    let sx = wrapper.x + l.location.x;
                    let (page_index, sy) = if prior {
                        (sheet, offset)
                    } else {
                        let mut sy = end + offset;
                        if sy + l.size.height > height && last + 1 < crate::MAX_PAGES {
                            last += 1;
                            sy = 0.;
                        }
                        end = sy + l.size.height;
                        (last, sy)
                    };
                    geometry.entry(other).or_default().fragments.push(Fragment {
                        page_index,
                        x: sx.as_px(),
                        y: sy.as_px(),
                        width: l.size.width.as_px(),
                        height: l.size.height.as_px(),
                    });
                    record_subtree_descendants(geometry, doc, other, page_index, sy, sx, 1);
                }
                end += wrapper.trailing;
                for page_index in sheet..=last {
                    let y = if page_index == sheet { wrapper.y } else { 0. };
                    let bottom = if page_index == last { end } else { height };
                    geometry
                        .entry(wrapper.id)
                        .or_default()
                        .fragments
                        .push(Fragment {
                            page_index,
                            x: wrapper.x.as_px(),
                            y: y.as_px(),
                            width: wrapper.width.as_px(),
                            height: (bottom - y).as_px(),
                        });
                }
            }
            return Some((last, end, (last - sheet + 1) as usize));
        }
        // An enclosing formatting context with other in-flow siblings
        // cannot be represented as a single translated column set.
        // Preserve the measured lines in one sequential track.
        if !contains_columns(doc, columns, id) {
            return None;
        }
    }
    let group = columns.get(&id).and_then(|c| c.groups.first());
    let l = node.unrounded_layout;
    let mut n = group.map_or(1, |g| g.n.max(1));
    if ((!node.style.size.height.is_auto() || !node.style.max_size.height.is_auto() || n < 2)
        && l.size.height <= height)
        || node.flags.has_sideways_text()
        || !height.is_finite()
        || height <= 0.
    {
        return None;
    }
    let w = group.map_or(l.size.width, |g| g.col_w.to_f32());
    let stride = w + group.map_or(0., |g| g.gap.to_f32());
    let left = group.map_or(l.padding.left + l.border.left, |g| g.x_offset.to_f32());
    let first = group.map_or(l.padding.top + l.border.top, |g| g.y_offset.to_f32());
    let bottom = l.padding.bottom + l.border.bottom;
    let rtl = node
        .primary_styles()
        .is_some_and(|s| s.clone_direction() == style::computed_values::direction::T::Rtl);
    let mut reflow = None;
    let kids = node.layout_children.borrow();
    let ids = if node.flags.is_inline_root() {
        let mut layout = node
            .element_data()?
            .inline_layout_data
            .as_ref()?
            .layout
            .clone();
        layout.break_all_lines(Some(w));
        let align = node
            .primary_styles()
            .map(|s| crate::convert::css_text_align_to_parley_alignment(s.clone_text_align()))
            .unwrap_or_default();
        layout.align(Some(w), align, Default::default());
        reflow = Some(layout);
        std::slice::from_ref(&id)
    } else {
        kids.as_deref().unwrap_or(&node.children)
    };
    let mut items = Vec::new();
    let mut sheet_height = height - if sheet == 0 { first_inset } else { 0. };
    // All columns on the opening sheet start below the preceding content.
    // A wrapper that fits an empty page can overflow even a fresh column
    // here. Expose its internal breakpoints before fill commits any pieces.
    let opening_room = (sheet_height - top - first).max(0.);
    let mut flow = Vec::new();
    let mut after_span = false;
    for &key in ids {
        if key == id {
            flow.push(Source {
                id,
                ..Default::default()
            })
        } else {
            let child = doc.get_node(key)?;
            // The final height of the balanced set above a spanner is
            // unknown here. Keep row breaks available for the following set.
            let split_table = after_span && child.flags.is_table_root();
            // The provisional balance pass can move descendants to another
            // track, even for a short wrapper. Rebuild its flow in source
            // order instead of reusing offsets relative to the old cut.
            let provisional = columns.get(&id).is_some_and(|c| {
                c.groups
                    .iter()
                    .any(|g| g.box_slices.iter().any(|&(node, _)| node == key))
            });
            sources(
                doc,
                styles,
                key,
                0.,
                opening_room,
                height,
                split_table
                    || provisional
                    || (child.style.size.height.is_auto()
                        && (child.style.display == taffy::Display::Block
                            || child.flags.is_table_root())
                        && !styles.and_then(|s| s.get(&key)).is_some_and(|s| {
                            matches!(
                                s.break_inside,
                                Some(crate::draw_primitives::BreakInside::Avoid)
                            )
                        })),
                0,
                &mut flow,
            );
            after_span |= crate::blitz_adapter::has_column_span_all(child);
        }
    }
    for source in flow {
        let key = source.id;
        let child = doc.get_node(key)?;
        if child.style.display == taffy::Display::None {
            continue;
        }
        if key != id && child.style.position == taffy::Position::Absolute {
            continue;
        }
        if key != id && crate::blitz_adapter::is_multicol_container(child) {
            n = 1;
        }
        let raw = child.unrounded_layout;
        let control = styles.and_then(|s| s.get(&key));
        let text = reflow.as_ref().or_else(|| {
            child
                .element_data()?
                .inline_layout_data
                .as_ref()
                .map(|t| &t.layout)
        });
        let mut lines = Vec::new();
        let mut atoms = None;
        if let Some(text) = text
            && (key == id
                || raw.size.height > height
                || (child.style.size.height.is_auto()
                    && (!control.is_some_and(|s| {
                        matches!(
                            s.break_inside,
                            Some(crate::draw_primitives::BreakInside::Avoid)
                        )
                    }))))
        {
            lines.extend(text.lines().map(|line| line.metrics().line_height));
            atoms = (!text.inline_boxes().is_empty()).then_some(text);
        }
        let margin = if key == id {
            taffy::Rect::ZERO
        } else {
            raw.margin
        };
        let decorated = key != id && !lines.is_empty();
        let table_row = !source.row.is_empty();
        let limits = paragraph_limits(doc, styles, key);
        let mut row_inset = 0.;
        let mut row_tail = 0.;
        let mut row_ends = Vec::new();
        let avoid = source
            .row
            .first()
            .is_some_and(|&id| super::rows::avoids_break(doc, styles, id));
        let mut row_end_gap = 0.;
        if table_row
            && !avoid
            && let Some(grid) = shared_lines(doc, &source.row, limits)
        {
            // The final row also owns the space after the last cell.
            // Charge it once, after the last line, never on a continuation cut.
            let natural = grid.inset + grid.tail + grid.lines.iter().sum::<f32>();
            row_end_gap = (source.row_height - natural).max(0.);
            lines = grid.lines;
            row_ends = grid.ends;
            row_inset = grid.inset;
            row_tail = grid.tail;
        }
        items.push(Item {
            span: key != id
                && raw.size.height <= height
                && crate::blitz_adapter::has_column_span_all(child),
            forced: control.is_some_and(|s| {
                matches!(
                    s.break_before,
                    Some(crate::draw_primitives::BreakBefore::Column)
                )
            }),
            inset: if decorated {
                raw.padding.top + raw.border.top
            } else {
                row_inset
            },
            tail: if decorated {
                raw.padding.bottom + raw.border.bottom
            } else {
                row_tail
            },
            inner_x: if decorated {
                raw.padding.left + raw.border.left
            } else {
                0.
            },
            row: source.row,
            row_ends,
            row_end_gap,
            gap: source.gap,
            id: key,
            before: if table_row {
                source.before
            } else {
                collapse(source.before, margin.top)
            },
            after: if table_row {
                source.after
            } else {
                collapse(source.after, margin.bottom)
            },
            left: source.offset + margin.left,
            height: if table_row {
                source.row_height
            } else {
                raw.size.height
            },
            lines,
            atoms,
            limits,
        });
    }
    if items.is_empty() {
        return None;
    }
    let mut token = Cursor::default();
    let mut count = 0;
    let mut pieces = Vec::new();
    let opening = &items[0];
    let initial_sheet = sheet;
    let need = if opening.lines.is_empty() {
        opening.height
    } else {
        opening.lines.iter().take(opening.limits.0).sum()
    };
    if top > 0.
        && top + first + opening.before + need > sheet_height
        && sheet + 1 < crate::MAX_PAGES
    {
        top = 0.;
        sheet += 1;
        sheet_height = height;
    }
    loop {
        let inset = if count == 0 { first } else { 0. };
        let capacity = (sheet_height - top - inset).max(0.);
        let balance = !styles
            .and_then(|s| s.get(&id))
            .is_some_and(|s| matches!(s.fill, Some(crate::column_css::ColumnFill::Auto)));
        let (next, used) = sheet_plan(&items, token, n, capacity, balance, top <= 0., &mut pieces);
        let last = next.block == items.len();
        if count == 0
            && last
            && !body
            // A table that fits on one sheet may still need several
            // columns. The unsplit fallback has no second-column rows.
            && !pieces.iter().any(|p| p.col != 0 && !items[p.item].row.is_empty())
            && initial_sheet == sheet
            && group.is_some()
            && !items
                .iter()
                .any(|i| i.forced || (after_span && !i.row.is_empty()))
        {
            return None;
        }
        let extent = if last {
            inset + used + bottom
        } else {
            sheet_height - top
        };
        geometry.entry(id).or_default().fragments.push(Fragment {
            page_index: sheet,
            x: x.as_px(),
            y: top.as_px(),
            width: l.size.width.as_px(),
            height: extent.as_px(),
        });
        for p in pieces.drain(..) {
            let item = &items[p.item];
            let col = if item.span {
                0
            } else if rtl {
                n - 1 - p.col
            } else {
                p.col
            };
            let dx = left + (col as f32 * stride * 64.).round() / 64. + item.left;
            let dy = inset + p.y;
            let key = item.id;
            let frag = Fragment {
                page_index: sheet,
                x: (x + dx).as_px(),
                y: (top + dy).as_px(),
                width: w.as_px(),
                height: p.height.as_px(),
            };
            if key != id {
                let entry = geometry.entry(key).or_default();
                if entry.fragments.last().is_none_or(|f| f.page_index != sheet) {
                    entry.fragments.push(frag.clone());
                }
            }
            if !item.row.is_empty() {
                for &cell in &item.row {
                    let Some(child) = doc.get_node(cell) else {
                        continue;
                    };
                    let raw = child.unrounded_layout;
                    let cx = x + dx + raw.location.x;
                    if p.lines.len() != item.lines.len() {
                        let n = child
                            .element_data()?
                            .inline_layout_data
                            .as_ref()?
                            .layout
                            .len();
                        if p.lines.start < n {
                            pages
                                .slices
                                .entry(cell)
                                .or_insert_with(|| (id, Vec::new()))
                                .1
                                .push(Part {
                                    page: sheet,
                                    x: dx + raw.location.x + raw.padding.left + raw.border.left,
                                    y: dy + if p.lines.start == 0 { item.inset } else { 0. },
                                    lines: p.lines.start..p.lines.end.min(n),
                                    w: raw.size.width,
                                    h: p.height,
                                });
                        }
                    }
                    geometry.entry(cell).or_default().fragments.push(Fragment {
                        page_index: sheet,
                        x: cx.as_px(),
                        y: frag.y,
                        width: raw.size.width.as_px(),
                        height: if p.lines.len() == item.lines.len() {
                            raw.size.height
                        } else {
                            p.height
                        }
                        .as_px(),
                    });
                    record_subtree_descendants(geometry, doc, cell, sheet, top + dy, cx, 1);
                }
            } else if item.lines.is_empty() {
                record_subtree_descendants(geometry, doc, key, sheet, top + dy, x + dx, 0);
            } else {
                if let Some(text) = item.atoms {
                    let line_top = text
                        .get(p.lines.start)
                        .map_or(0., |l| l.metrics().min_coord);
                    for line in p.lines.clone().filter_map(|i| text.get(i)) {
                        for atom in line.items() {
                            let parley::PositionedLayoutItem::InlineBox(a) = atom else {
                                continue;
                            };
                            let cid = a.id as usize;
                            let Some(child) = doc.get_node(cid) else {
                                continue;
                            };
                            let sz = child.final_layout.size;
                            let atom_x = x + dx + a.x;
                            let atom_y = top + dy + (a.y - line_top);
                            geometry.entry(cid).or_default().fragments.push(Fragment {
                                page_index: sheet,
                                x: atom_x.as_px(),
                                y: atom_y.as_px(),
                                width: sz.width.as_px(),
                                height: sz.height.as_px(),
                            });
                            record_subtree_descendants(
                                geometry, doc, cid, sheet, atom_y, atom_x, 1,
                            );
                        }
                    }
                }
                if key == id || p.lines.len() != item.lines.len() {
                    pages
                        .slices
                        .entry(key)
                        .or_insert_with(|| (id, Vec::new()))
                        .1
                        .push(Part {
                            page: sheet,
                            x: dx + item.inner_x,
                            y: dy + if p.lines.start == 0 { item.inset } else { 0. },
                            lines: p.lines,
                            w,
                            h: p.height,
                        });
                }
            }
        }
        count += 1;
        if last || sheet + 1 >= crate::MAX_PAGES {
            // Page-local placements supersede the provisional, unbounded
            // column pass. Do not convert its slices a second time.
            if let Some(container) = columns.get_mut(&id) {
                for g in &mut container.groups {
                    g.paragraph_splits.clear();
                    g.box_slices.clear();
                }
            }
            if let Some(layout) = reflow {
                pages.reflow.push((id, layout))
            }
            return Some((sheet, top + extent, count));
        }
        token = next;
        sheet += 1;
        top = 0.;
        sheet_height = height;
    }
}

pub(super) fn contains_columns(
    doc: &BaseDocument,
    columns: &MulticolGeometryTable,
    id: usize,
) -> bool {
    columns.keys().any(|&key| {
        let mut at = Some(key);
        for _ in 0..crate::MAX_DOM_DEPTH {
            let Some(c) = at.and_then(|i| doc.get_node(i)) else {
                break;
            };
            if c.id == id {
                return true;
            }
            at = c.layout_parent.get().or(c.parent);
        }
        false
    })
}
