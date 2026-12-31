//! Taffy custom layout hook for CSS Multi-column Layout.
//!
//! [`FulgurLayoutTree`] wraps a [`blitz_dom::BaseDocument`] as a Taffy
//! `LayoutPartialTree`, intercepts multicol containers, and routes them
//! through [`compute_multicol_layout`]. Direct children are partitioned
//! by `column-span: all` into alternating `ColumnGroup` / `SpanAll`
//! segments: columnar segments run through `layout_column_group`
//! (balance distribution at `col_w`), and `SpanAll` segments occupy the
//! full container width and stack vertically between column groups.
//!
//! Everything else delegates to `BaseDocument`'s built-in dispatch. The
//! pattern follows blitz's own
//! [`blitz_dom::BaseDocument::compute_inline_layout`], where Parley is
//! wired into Taffy via `compute_leaf_layout`; multicol uses the same
//! mechanism one layer up.

use crate::units::F32Units;
use blitz_dom::BaseDocument;
use std::collections::BTreeMap;
use taffy::{
    AvailableSpace, CacheTree, CollapsibleMarginSet, CoreStyle, LayoutPartialTree, Line, NodeId,
    Point, RequestedAxis, ResolveOrZero, RoundTree, RunMode, Size, SizingMode, TraversePartialTree,
    TraverseTree,
};

/// Physical continuations relative to the first fragment, in CSS px.
#[derive(Clone, Copy, Debug)]
pub struct ColumnBoxSlices {
    pub clone_edges: bool,
    pub count: u32,
    pub stride: f32,
    pub budget: f32,
    pub first_y: f32,
    pub last_height: f32,
    /// Unused space before an unsplittable block-end decoration.
    pub before_last_gap: f32,
}

impl ColumnBoxSlices {
    pub fn parts(self) -> impl Iterator<Item = (f32, f32, f32)> {
        (0..self.count).map(move |i| {
            let y = if i == 0 { self.first_y } else { 0. };
            let height = if i+1 == self.count { self.last_height }
                else if i+2 == self.count { self.budget - y - self.before_last_gap }
                else { self.budget - y };
            (i as f32 * self.stride, y - self.first_y, height)
        })
    }
}

/// Per-column slice of an inline-root paragraph distributed across
/// columns by `layout_column_group`.
///
/// `line_range.is_empty()` is the **placeholder marker**: the entry was
/// padded into `ParagraphSplitEntry::column_slices` to keep the vector
/// length equal to `ColumnGroupGeometry.n`, and the column receives no
/// content from this paragraph. In that case `origin` and `size` are
/// both zero (`Default` values) — consumers MUST check
/// `line_range.is_empty()` before reading them. For non-empty slices,
/// `origin` is in the segment-relative content-box frame (same frame
/// as `ColumnGroupGeometry::col_heights`); absolute coordinates are
/// `(group.x_offset + origin.x, group.y_offset + origin.y)`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ColumnLineSlice {
    /// Half-open parley line index range. Indices reference the parley
    /// layout reachable through `source_node_id`'s `inline_layout_data`.
    /// Empty range = placeholder slot; see the type-level doc.
    pub line_range: std::ops::Range<usize>,
    /// Slice top-left in CSS pixels, relative to the column group
    /// segment (matches `ColumnGroupGeometry::col_heights`'s frame).
    /// Zero for placeholder entries — gate on `line_range.is_empty()`.
    pub origin: taffy::Point<crate::units::Px>,
    /// Slice size — `col_w × Σ line_height(line_range)`. CSS pixels.
    /// Zero for placeholder entries.
    pub size: taffy::Size<crate::units::Px>,
}

/// Plan for one paragraph distributed across `ColumnGroupGeometry`'s
/// columns. `column_slices.len() == ColumnGroupGeometry.n` always; entries
/// for unused columns have empty `line_range`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ParagraphSplitEntry {
    /// DOM `usize` NodeId whose `inline_layout_data` was sliced. In Case A
    /// this equals the multicol container's own NodeId; in Case B it's
    /// the inline-root child's NodeId.
    pub source_node_id: usize,
    pub column_slices: Vec<ColumnLineSlice>,
}

/// Per-`ColumnGroup` geometry recorded by the Taffy multicol hook.
///
/// `layout_column_group` builds one of these every time it balances a run of
/// columnar children. Consumers use the geometry to paint `column-rule`
/// lines between adjacent non-empty columns without re-running layout: the
/// rule at gutter `i ↔ i+1` starts at `y_offset` and extends
/// `min(col_heights[i], col_heights[i+1])` downward.
///
/// Conventions:
///
/// - `y_offset` is measured from the multicol container's content box top,
///   not from the page or the viewport.
/// - `col_heights` always has length `n`; an entry is `0.0` when the column
///   contains no placements.
/// - `col_w` and `gap` are in CSS pixels (Taffy's native unit), matching the
///   rest of the multicol hook.
/// - `x_offset` / `y_offset` are relative to the multicol container's
///   **border-box** top-left. They already include the container's own
///   padding + border.
#[derive(Clone, Debug, Default)]
pub struct ColumnGroupGeometry {
    /// Horizontal offset from the container's border-box left to column 0's
    /// left edge. Equals the container's (padding-left + border-left).
    pub x_offset: crate::units::Px,
    /// Vertical offset from the container's border-box top to this group's
    /// top. Includes the container's (padding-top + border-top); subsequent
    /// groups accumulate prior segment heights on top of that.
    pub y_offset: crate::units::Px,
    /// Width of a single column, in CSS pixels.
    pub col_w: crate::units::Px,
    /// Horizontal gap between adjacent columns, in CSS pixels.
    pub gap: crate::units::Px,
    /// Number of columns this group balances across.
    pub n: u32,
    /// Per-column filled height. `col_heights[i]` is the bottom-most
    /// placement's `(location.y + size.height)` minus `y_offset` for column
    /// `i`, clamped to `>= 0.0`. An entry of `0.0` means column `i` received
    /// no placements. Always has length == `n`.
    pub col_heights: Vec<crate::units::Px>,
    /// Inline-root paragraphs distributed across the columns of this
    /// group. Empty when no child paragraph needed splitting.
    pub paragraph_splits: Vec<ParagraphSplitEntry>,
    pub box_slices: Vec<(usize, ColumnBoxSlices)>,
}

/// Full per-container multicol geometry record.
///
/// One `ColumnGroupGeometry` per `Segment::ColumnGroup` in source order.
/// `SpanAll` segments do not contribute geometry because they span the full
/// container width — there are no inter-column gutters to draw a rule in.
#[derive(Clone, Debug, Default)]
pub struct MulticolGeometry {
    pub groups: Vec<ColumnGroupGeometry>,
}

/// Side-table mapping multicol container `usize` NodeIds to their geometry.
///
/// Keyed by raw `usize` (same convention as
/// [`crate::column_css::ColumnStyleTable`]) so convert-side lookups can use
/// the DOM node id directly. `BTreeMap`, not `HashMap`, because iteration
/// order may feed into PDF byte order downstream.
pub type MulticolGeometryTable = BTreeMap<usize, MulticolGeometry>;

/// One top-level slice of a multicol container's flattened child list.
///
/// Children are partitioned by `column-span: all` **on direct children
/// only** — nested descendants with `column-span: all` deep inside a
/// non-span child are ignored (CSS Multi-column Level 1).
#[derive(Debug)]
pub(crate) enum Segment {
    /// Children that participate in the balanced column grid.
    ColumnGroup(Vec<NodeId>),
    /// A single child that spans the full container width.
    SpanAll(NodeId),
}

/// Walk the direct children of `container_id`, grouping runs of non-span
/// children into `Segment::ColumnGroup` and emitting `Segment::SpanAll`
/// for each direct child carrying `column-span: all`.
pub(crate) fn partition_children_into_segments(
    doc: &BaseDocument,
    container_id: usize,
) -> Vec<Segment> {
    let Some(container) = doc.get_node(container_id) else { return Vec::new() };
    let layout_children = container.layout_children.borrow();
    let children = layout_children.as_deref().filter(|c| !c.is_empty())
        .unwrap_or(&container.children);
    let mut out: Vec<Segment> = Vec::new();
    let mut group: Vec<NodeId> = Vec::new();
    for &child_id in children {
        let Some(child_node) = doc.get_node(child_id) else {
            continue;
        };
        // Skip text nodes that are entirely whitespace — they're HTML
        // pretty-printing noise with no layout content. Non-whitespace
        // text nodes (real inline content between block children) stay in
        // the ColumnGroup so they are not silently dropped.
        if let Some(text) = child_node.text_data()
            && text.content.chars().all(char::is_whitespace)
        {
            continue;
        }
        // `column-span: all` only applies to element children; non-elements
        // (text content, comments) flow through as ordinary members of the
        // current ColumnGroup so their layout is preserved.
        let is_span = child_node.element_data().is_some()
            && crate::blitz_adapter::has_column_span_all(child_node);
        if is_span {
            if !group.is_empty() {
                out.push(Segment::ColumnGroup(std::mem::take(&mut group)));
            }
            out.push(Segment::SpanAll(NodeId::from(child_id)));
        } else {
            group.push(NodeId::from(child_id));
        }
    }
    if !group.is_empty() {
        out.push(Segment::ColumnGroup(group));
    }
    out
}

/// Taffy tree wrapper around a `BaseDocument` that intercepts multicol
/// containers and routes them through fulgur's own layout.
///
/// `column_styles` carries the Phase A `column-*` side-table harvested by
/// [`crate::blitz_adapter::extract_column_style_table`] — the multicol
/// layout branch will read `column-fill` from it to switch between balanced
/// and greedy ("auto") column filling. It is borrowed (rather than owned)
/// because the tree lives for a single layout pass; the engine keeps the
/// owning `ColumnStyleTable` alive across both this pass and the subsequent
/// convert pass.
pub struct FulgurLayoutTree<'a> {
    pub(crate) doc: &'a mut BaseDocument,
    // Read by `compute_multicol_layout` to resolve `column-fill` before
    // delegating to `layout_column_group`. Populated by the engine via
    // `extract_column_style_table` before the multicol pass runs.
    pub(crate) column_styles: &'a crate::column_css::ColumnStyleTable,
    /// Per-container geometry populated by `compute_multicol_layout` as it
    /// balances each `ColumnGroup` segment. Owned (not borrowed) because the
    /// table is produced during this layout pass and must outlive the tree —
    /// callers drain it via [`FulgurLayoutTree::take_geometry`] and thread
    /// it into the convert pipeline. `BTreeMap` keeps iteration order
    /// deterministic across runs.
    pub(crate) geometry: MulticolGeometryTable,
}

/// One-shot entry used by the render pipeline after `blitz_adapter::resolve`.
/// Runs the multicol Taffy hook on every multicol subtree in the document,
/// then returns the geometry table so downstream passes (convert → draw)
/// can paint `column-rule` lines without re-walking layout.
///
/// `column_styles` is the Phase A side-table harvested by
/// [`crate::blitz_adapter::extract_column_style_table`]. Callers that do not
/// need `column-fill` / `column-rule` resolution can pass an empty table
/// (e.g. test helpers — see the `FulgurLayoutTree::new` call sites in the
/// unit-test modules below) and simply drop the returned geometry.
pub fn run_pass(
    doc: &mut BaseDocument,
    column_styles: &crate::column_css::ColumnStyleTable,
) -> MulticolGeometryTable {
    let mut tree = FulgurLayoutTree::new(doc, column_styles);
    tree.layout_multicol_subtrees();
    tree.take_geometry()
}

pub(crate) fn run_pass_with_ids(
    doc: &mut BaseDocument,
    column_styles: &crate::column_css::ColumnStyleTable,
    ids: &[usize],
) -> MulticolGeometryTable {
    if ids.is_empty() { return MulticolGeometryTable::default(); }
    let mut tree = FulgurLayoutTree::new(doc, column_styles);
    tree.layout_columns_by_id(ids);
    tree.take_geometry()
}

// A table can exceed the measure of its track. A continued row may
// occupy the last column even if the preliminary balance put it earlier.
fn column_table_width(doc: &BaseDocument, id: usize, depth: usize) -> f32 {
    if depth >= crate::MAX_DOM_DEPTH {
        return 0.;
    }
    let Some(c) = doc.get_node(id) else {
        return 0.;
    };
    if c.flags.is_table_root() {
        return c
            .layout_children
            .borrow()
            .as_deref()
            .unwrap_or(&c.children)
            .iter()
            .filter_map(|&i| doc.get_node(i))
            // A cell ends at the centre of a collapsed outer border.
            .map(|n| n.unrounded_layout.location.x + n.unrounded_layout.size.width
                + n.collapsed_borders.as_ref().map_or(0., |b| b[1].0 * 0.5))
            .fold(c.unrounded_layout.size.width, f32::max);
    }
    if c.flags.is_inline_root()
        || c.style.overflow.x != taffy::Overflow::Visible
        || c.style.position == taffy::Position::Absolute
        || c.style.display == taffy::Display::None
    {
        return 0.;
    }
    c.layout_children
        .borrow()
        .as_deref()
        .unwrap_or(&c.children)
        .iter()
        .map(|&key| column_table_width(doc, key, depth + 1))
        .fold(0_f32, f32::max)
}

/// Include additional horizontal tracks in the physical print overflow.
/// Negative (RTL) overflow and tracks clipped by a scrollport don't grow
/// the right edge of a horizontal sheet.
pub(crate) fn column_right(
    doc: &BaseDocument,
    groups: &MulticolGeometryTable,
    page_height: f32,
) -> f32 {
    let mut right = 0.0_f32;
    for (&id, columns) in groups {
        let Some(node) = doc.get_node(id) else {
            continue;
        };
        if node
            .primary_styles()
            .is_some_and(|s| s.clone_direction() == style::computed_values::direction::T::Rtl)
        {
            continue;
        }
        let mut edge = 0.0_f32;
        let table_width = if node.unrounded_layout.size.height > page_height {
            column_table_width(doc, id, 0)
        } else {
            0.
        };
        for g in &columns.groups {
            if table_width > g.col_w.to_f32() && g.n > 1 {
                // Diffuse fractional space over the full stride before snapping.
                let offset = (g.col_w.to_f32() + g.gap.to_f32()) * (g.n - 1) as f32;
                edge = edge.max(g.x_offset.to_f32() + (offset * 64.).round() / 64. + table_width);
            }
            let filled = g
                .col_heights
                .iter()
                .rposition(|h| h.to_f32() > 0.)
                .map_or(0, |i| i + 1);
            if filled > 0 {
                edge = edge.max(
                    g.x_offset.to_f32() + (g.col_w.to_f32() + g.gap.to_f32()) * filled as f32
                        - g.gap.to_f32(),
                );
            }
        }
        if edge <= node.unrounded_layout.size.width {
            continue;
        }
        let mut current = Some(node);
        for _ in 0..crate::MAX_DOM_DEPTH {
            let Some(n) = current else {
                right = right.max(edge);
                break;
            };
            if n.style.overflow.x != taffy::Overflow::Visible {
                break;
            }
            edge += n.unrounded_layout.location.x;
            current = n.layout_parent.get().and_then(|id| doc.get_node(id));
        }
    }
    right
}

impl<'a> FulgurLayoutTree<'a> {
    pub fn new(
        doc: &'a mut BaseDocument,
        column_styles: &'a crate::column_css::ColumnStyleTable,
    ) -> Self {
        Self {
            doc,
            column_styles,
            geometry: BTreeMap::new(),
        }
    }

    /// Drain the accumulated per-container geometry table.
    ///
    /// Uses `mem::take` so a second call on the same tree returns an empty
    /// table rather than double-counting (the tree keeps a `BTreeMap::new()`
    /// in place). Callers normally invoke this once after
    /// [`FulgurLayoutTree::layout_multicol_subtrees`] has finished.
    pub fn take_geometry(&mut self) -> MulticolGeometryTable {
        std::mem::take(&mut self.geometry)
    }

    /// Re-run Taffy layout for each multicol container in the tree.
    ///
    /// Intended to be called after blitz's `resolve()` has produced an
    /// initial (block-shaped) layout. We walk the tree to find every
    /// multicol container and, for each one:
    ///
    /// 1. Invoke [`taffy::compute_root_layout`] on the container's subtree
    ///    through our wrapper. That makes the multicol node the Taffy root
    ///    for its own layout pass, so our `compute_child_layout` sees it
    ///    first and dispatches to [`compute_multicol_layout`].
    /// 2. Compare the new container height against the blitz-assigned one
    ///    and propagate the delta up the ancestor chain so siblings
    ///    positioned after the multicol move with it.
    ///
    /// Inside-out order: nested multicol resolves before its outer
    /// container, so the outer pass sees post-inner sizes.
    ///
    /// Returns the number of multicol subtrees laid out.
    pub fn layout_multicol_subtrees(&mut self) -> usize {
        self.layout_columns_by_id(&collect_multicol_node_ids(self.doc))
    }

    fn layout_columns_by_id(&mut self, multicol_ids: &[usize]) -> usize {
        // For a long document every height change used to copy and
        // shift the entire remaining body. A later top-level sibling
        // has already been laid out (reverse DOM order). Batch those
        // translations only, keeping nested reflow and cache invalidation
        // synchronous. Never defer inside a multicol body.
        let mut body_offsets = if multicol_ids.len() > 1 {
            self.doc.root_element().children.iter().find_map(|&id| {
                let node = self.doc.get_node(id)?;
                (node.element_data()?.name.local.as_ref() == "body"
                    && !crate::blitz_adapter::is_multicol_container(node))
                    .then(|| (id, BTreeMap::<usize, f32>::new()))
            })
        } else { None };
        for id in multicol_ids.iter().rev() {
            let node_id = NodeId::from(*id);
            let prior_layout = self.doc.get_unrounded_layout(node_id);
            let prior_final = self
                .doc
                .get_node(*id)
                .map(|n| n.final_layout)
                .unwrap_or_default();
            let prior = prior_layout.size;
            let available_space = taffy::Size {
                width: AvailableSpace::Definite(prior.width),
                height: AvailableSpace::Definite(prior.height.max(1.0)),
            };
            clear_subtree_cache(self.doc, *id);
            taffy::compute_root_layout(self, node_id, available_space);
            taffy::round_layout(self, node_id);

            // `compute_root_layout` resets the subtree root's `location`
            // to (0, 0) because it treats the node as a Taffy root. The
            // multicol is NOT a root in the full document tree; it sits
            // at the position blitz originally placed it. Restore that
            // position in both unrounded and final layouts.
            if let Some(node) = self.doc.get_node_mut(*id) {
                node.unrounded_layout.location = prior_layout.location;
                node.final_layout.location = prior_final.location;
            }

            let new_h = self.doc.get_unrounded_layout(node_id).size.height;
            let delta = new_h - prior.height;
            if delta.abs() > 0.01 {
                propagate_delta(self.doc, *id, delta, body_offsets.as_mut());
            }
        }
        if let Some((body, offsets)) = body_offsets && !offsets.is_empty() {
            let children = self.doc.get_node(body).unwrap().children.clone();
            let mut shift = 0.;
            for id in children {
                let own = offsets.get(&id).copied().unwrap_or_default();
                if (shift != 0. || own != 0.) && let Some(node) = self.doc.get_node_mut(id) {
                    node.unrounded_layout.location.y += shift;
                    let raw = node.unrounded_layout;
                    let y = raw.location.y;
                    if shift.fract() != 0. || own.fract() != 0. {
                        node.final_layout.location.y = y.round();
                        node.final_layout.size.height = (y + raw.size.height).round() - y.round();
                    } else {
                        node.final_layout.location.y += shift;
                    }
                }
                shift += own;
            }
        }
        multicol_ids.len()
    }

    fn is_multicol(&self, node_id: NodeId) -> bool {
        self.doc
            .get_node(usize::from(node_id))
            .is_some_and(crate::blitz_adapter::is_multicol_container)
    }
}

// ── Trait delegation to BaseDocument ─────────────────────────────────────

impl TraversePartialTree for FulgurLayoutTree<'_> {
    type ChildIter<'a>
        = <BaseDocument as TraversePartialTree>::ChildIter<'a>
    where
        Self: 'a;

    fn child_ids(&self, node_id: NodeId) -> Self::ChildIter<'_> {
        self.doc.child_ids(node_id)
    }

    fn child_count(&self, node_id: NodeId) -> usize {
        self.doc.child_count(node_id)
    }

    fn get_child_id(&self, node_id: NodeId, index: usize) -> NodeId {
        self.doc.get_child_id(node_id, index)
    }
}

impl TraverseTree for FulgurLayoutTree<'_> {}

impl CacheTree for FulgurLayoutTree<'_> {
    fn cache_get(
        &self,
        node_id: NodeId,
        known_dimensions: Size<Option<f32>>,
        available_space: Size<AvailableSpace>,
        run_mode: taffy::RunMode,
    ) -> Option<taffy::LayoutOutput> {
        self.doc
            .cache_get(node_id, known_dimensions, available_space, run_mode)
    }

    fn cache_store(
        &mut self,
        node_id: NodeId,
        known_dimensions: Size<Option<f32>>,
        available_space: Size<AvailableSpace>,
        run_mode: taffy::RunMode,
        layout_output: taffy::LayoutOutput,
    ) {
        self.doc.cache_store(
            node_id,
            known_dimensions,
            available_space,
            run_mode,
            layout_output,
        );
    }

    #[inline]
    fn cache_lookup(&self, node_id: NodeId, inputs: &taffy::tree::LayoutInput) -> taffy::CacheLookup {
        self.doc.cache_lookup(node_id, inputs)
    }

    #[inline]
    fn cache_store_request(&mut self, node_id: NodeId, inputs: &taffy::tree::LayoutInput, output: taffy::LayoutOutput) {
        self.doc.cache_store_request(node_id, inputs, output)
    }

    fn cache_clear(&mut self, node_id: NodeId) {
        self.doc.cache_clear(node_id);
    }
}

impl LayoutPartialTree for FulgurLayoutTree<'_> {
    type CoreContainerStyle<'a>
        = &'a taffy::Style<style::Atom>
    where
        Self: 'a;

    type CustomIdent = style::Atom;

    fn get_core_container_style(&self, node_id: NodeId) -> Self::CoreContainerStyle<'_> {
        self.doc.get_core_container_style(node_id)
    }

    fn set_unrounded_layout(&mut self, node_id: NodeId, layout: &taffy::Layout) {
        self.doc.set_unrounded_layout(node_id, layout);
    }

    fn resolve_calc_value(&self, calc_ptr: *const (), parent_size: f32) -> f32 {
        self.doc.resolve_calc_value(calc_ptr, parent_size)
    }

    fn compute_child_layout(
        &mut self,
        node_id: NodeId,
        inputs: taffy::tree::LayoutInput,
    ) -> taffy::LayoutOutput {
        if self.is_multicol(node_id) {
            return compute_multicol_layout(self, node_id, inputs);
        }
        // Delegate to blitz for everything else. Recursion inside blitz stays
        // within BaseDocument's dispatch — nested multicol under an
        // inline-root / table / replaced subtree is not intercepted by this
        // scaffold. Top-level and nested-within-block multicols *are*
        // intercepted because Taffy's block layout recurses via `tree`,
        // which is our wrapper.
        self.doc.compute_child_layout(node_id, inputs)
    }
}

impl RoundTree for FulgurLayoutTree<'_> {
    fn get_unrounded_layout(&self, node_id: NodeId) -> taffy::Layout {
        self.doc.get_unrounded_layout(node_id)
    }

    fn set_final_layout(&mut self, node_id: NodeId, layout: &taffy::Layout) {
        self.doc.set_final_layout(node_id, layout);
    }
}

/// Resolve the CSS `column-count` / `column-width` pair into a concrete
/// `(used_count, used_column_width)` for the given content width.
///
/// Spec reference: <https://drafts.csswg.org/css-multicol/#cw>.
pub fn resolve_column_layout(
    content_w: f32,
    count: Option<u32>,
    width: Option<f32>,
    gap: f32,
) -> (u32, f32) {
    // How many columns of width `w` (with `gap` between them) fit in `content_w`?
    let fits_count = |w: f32| -> u32 {
        let denom = w + gap;
        if denom > 0.0 {
            (((content_w + gap) / denom).floor() as u32).max(1)
        } else {
            1
        }
    };
    // Clamp to `[1, MAX_COLUMN_COUNT]` at this single choke point. The used
    // count `n` multiplies retained layout metadata downstream (`col_heights`,
    // per-split `column_slices`, `slice_lines_by_budget`), all of which read
    // this returned `n`; bounding it here bounds every sink at once and blocks
    // the unbounded-`column-count` memory-exhaustion DoS. Applies to both the
    // explicit-count and width-derived paths (every branch routes through
    // `capped`).
    let capped = |n: u32| -> (u32, f32) {
        let n = n.clamp(1, crate::MAX_COLUMN_COUNT);
        let col_w = ((content_w - gap * (n as f32 - 1.0)) / n as f32).max(0.0);
        (n, col_w)
    };

    let width = width.filter(|&w| w > 0.0);
    match (count, width) {
        (Some(n), None) => capped(n),
        (None, Some(w)) => capped(fits_count(w)),
        (Some(n), Some(w)) => capped(n.min(fits_count(w))),
        (None, None) => (1, content_w.max(0.0)),
    }
}

/// Main multicol layout entry.
///
/// Pipeline:
///
/// 1. Read `column-count` / `column-width` / `column-gap` from the node.
/// 2. Derive `(n, col_w)` from the container width.
/// 3. Partition direct element children into `ColumnGroup` / `SpanAll`
///    segments via `partition_children_into_segments` (nested
///    `column-span: all` inside a non-span child is ignored per CSS
///    Multi-column Level 1).
/// 4. For each segment, stacking vertically:
///    - `ColumnGroup`: delegate to `layout_column_group` at `col_w`
///      with greedy balance (auto fallback when content overflows
///      `avail_h * n`).
///    - `SpanAll`: lay out the child at `container_w` as a single block.
/// 5. Write each child's placement back via
///    [`LayoutPartialTree::set_unrounded_layout`] with the per-segment
///    width (`col_w` for column members, `container_w` for `SpanAll`).
/// 6. Return the container's total size (`container_w × cursor_y`).
pub fn compute_multicol_layout(
    tree: &mut FulgurLayoutTree<'_>,
    node_id: NodeId,
    inputs: taffy::tree::LayoutInput,
) -> taffy::LayoutOutput {
    // 1. MulticolProps
    let Some(props) = tree
        .doc
        .get_node(usize::from(node_id))
        .and_then(crate::blitz_adapter::extract_multicol_props)
    else {
        // Dispatcher already matched, but be defensive.
        return tree.doc.compute_child_layout(node_id, inputs);
    };

    // 2. Container dimensions. `known_dimensions.width` from
    //    `compute_root_layout` is the **border-box** width — it already
    //    includes the multicol's own padding + border on both sides. We
    //    treat that as the node's outer width, read the prior resolved
    //    padding/border (written by blitz before the hook ran), and strip
    //    them off to get the content area the columns actually span.
    let container_w = inputs
        .known_dimensions
        .width
        .or(match inputs.available_space.width {
            AvailableSpace::Definite(w) => Some(w),
            _ => None,
        })
        .unwrap_or(0.0);

    // Resolve padding + border from the node's current style (not from
    // `unrounded_layout`, which reflects whatever width the *previous*
    // layout pass chose). This matters when the same multicol runs more
    // than once — e.g. a nested multicol whose container width differs
    // between its outer and inner Taffy passes — so that `%` / `calc()`
    // insets re-resolve against the basis in use right now.
    //
    // Basis is `inputs.parent_size.width`, matching Taffy's own
    // `compute_block_layout` (CSS resolves padding/border percentages
    // against the containing block's content width, not the element's
    // own width).
    let (pad, bdr) = {
        let style = tree.get_core_container_style(node_id);
        let raw_pad = style.padding();
        let raw_bdr = style.border();
        let basis = inputs.parent_size.width;
        let pad = raw_pad.resolve_or_zero(basis, |val, b| tree.resolve_calc_value(val, b));
        let bdr = raw_bdr.resolve_or_zero(basis, |val, b| tree.resolve_calc_value(val, b));
        (pad, bdr)
    };
    let inset_left = pad.left + bdr.left;
    let inset_right = pad.right + bdr.right;
    let inset_top = pad.top + bdr.top;
    let inset_bottom = pad.bottom + bdr.bottom;
    let content_w = (container_w - inset_left - inset_right).max(0.0);

    let gap = props.column_gap.max(0.0);
    let (n, col_w) = resolve_column_layout(content_w, props.column_count, props.column_width, gap);

    let rtl = tree.doc.get_node(usize::from(node_id)).and_then(|node| node.primary_styles())
        .is_some_and(|s| s.clone_direction() == style::computed_values::direction::T::Rtl);

    // Equal fragment widths are truncated in layout units. Keep the
    // undistributed fraction for physical placement of RTL columns.
    let ideal_stride = col_w + gap;
    let col_w = if rtl { (col_w * 64.).floor() / 64. } else { col_w };

    // 3. Measure every child at col_w via Taffy. We force
    //    `PerformLayout` here regardless of `inputs.run_mode`: even when
    //    our parent is merely sizing us (`ComputeSize`), we need real
    //    child heights to run the balance distribution — without a
    //    completed layout the per-column budget can't be decided.
    let child_inputs = taffy::tree::LayoutInput {
        run_mode: RunMode::PerformLayout,
        sizing_mode: SizingMode::InherentSize,
        axis: RequestedAxis::Both,
        known_dimensions: Size {
            width: Some(col_w),
            height: None,
        },
        parent_size: Size {
            width: Some(col_w),
            height: inputs.parent_size.height,
        },
        available_space: Size {
            width: AvailableSpace::Definite(col_w),
            height: AvailableSpace::MaxContent,
        },
        vertical_margins_are_collapsible: Line::FALSE,
    };

    // `column-span: all` children are laid out at the container's full
    // content width (border-box minus the multicol's own padding + border)
    // rather than per-column width. Otherwise identical in shape to
    // `child_inputs` so the rest of blitz's dispatch treats it the same way.
    let span_child_inputs = taffy::tree::LayoutInput {
        run_mode: RunMode::PerformLayout,
        sizing_mode: SizingMode::InherentSize,
        axis: RequestedAxis::Both,
        known_dimensions: Size {
            width: Some(content_w),
            height: None,
        },
        parent_size: Size {
            width: Some(content_w),
            height: inputs.parent_size.height,
        },
        available_space: Size {
            width: AvailableSpace::Definite(content_w),
            height: AvailableSpace::MaxContent,
        },
        vertical_margins_are_collapsible: Line::FALSE,
    };

    // 4. column-fill: balance (computed inside layout_column_group).
    //    Subtract the vertical insets from the definite height so the
    //    balance budget matches the content area — the multicol's own
    //    padding + border are added back to `cursor_y` below when we
    //    return the container's outer (border-box) height. Without this
    //    subtraction, a definite-height multicol with non-zero padding
    //    would double-count its vertical insets and grow too tall.
    let avail_h = match inputs.available_space.height {
        AvailableSpace::Definite(h) => (h - inset_top - inset_bottom).max(0.0),
        _ => f32::INFINITY,
    };

    // Resolve the container's `column-fill` once per layout. The Phase A
    // side-table (see `column_css::ColumnStyleTable`) holds the parsed
    // value; absent entries default to `Balance` per the CSS initial
    // value. `ColumnFill::Auto` switches the per-group budget from the
    // balance search to a greedy sequential fill (see
    // `layout_column_group`).
    let fill = tree
        .column_styles
        .get(&usize::from(node_id))
        .and_then(|p| p.fill)
        .unwrap_or_default();

    // The outer pass already resolved the column box against its parent.
    // A definite percentage or calc() must not be resolved again against
    // that smaller box, or its content height will also shrink the sheet.
    let fixed = tree.doc.get_node(usize::from(node_id)).is_some_and(|node| {
        let mut cursor = node;
        loop {
            let height = cursor.style.size.height;
            if height.tag() == taffy::CompactLength::LENGTH_TAG { return true; }
            if height.tag() != taffy::CompactLength::PERCENT_TAG && !height.into_raw().is_calc() {
                return false;
            }
            let Some(parent) = cursor.layout_parent.get().and_then(|p| tree.doc.get_node(p))
                else { return false };
            cursor = parent;
        }
    });
    // 4b. Case A — self-inline-root container.
    //
    //     When the multicol container itself is `is_inline_root()` (its
    //     direct children are all inline / text), Blitz shaped the
    //     paragraph against the **container's own** content width and never
    //     calls `compute_child_layout` on the container itself. The
    //     segment-walking path below would descend into the bare text-node
    //     child and produce no meaningful column distribution, leaving
    //     trailing columns empty.
    //
    //     Detect this case and dispatch to `layout_self_inline_root_container`,
    //     which clones the container's parley layout, re-breaks it at
    //     `col_w`, and fills `paragraph_splits` directly off the rebroken
    //     line heights. See `docs/plans/2026-05-03-multicol-inline-root-split.md`.
    let is_self_inline_root = tree
        .doc
        .get_node(usize::from(node_id))
        .map(|n| {
            n.flags.is_inline_root()
                && n.element_data()
                    .and_then(|e| e.inline_layout_data.as_ref())
                    .is_some()
        })
        .unwrap_or(false);
    if is_self_inline_root {
        let mut output = layout_self_inline_root_container(
            tree,
            node_id,
            container_w,
            col_w,
            gap,
            n,
            avail_h,
            fill,
            inset_left,
            inset_top,
            inset_bottom,
            fixed,
        );
        if fixed { output.size.height = avail_h + inset_top + inset_bottom; }
        return output;
    }

    // 5. Walk the segments produced by `partition_children_into_segments`
    //    and dispatch each to the appropriate layout strategy:
    //
    //    * `ColumnGroup` → `layout_column_group` at `col_w`, offset by
    //      the current cursor.
    //    * `SpanAll` → measure the child at `container_w` and place it
    //      at `(0, cursor_y)`.
    //
    //    Each segment's vertical extent accumulates into `cursor_y`. Track
    //    widths (`col_w` / `container_w`) drive the segment's placement
    //    math but are NOT forced onto the child's stored layout — we keep
    //    the measured `size.width` so replaced / shrink-to-fit / explicitly
    //    sized children are not stretched to the full track.
    let segments = partition_children_into_segments(tree.doc, usize::from(node_id));

    let mut cursor_y: f32 = 0.0;
    let mut placements: Vec<(NodeId, Point<f32>, Size<f32>)> = Vec::new();
    let mut group_geometries: Vec<ColumnGroupGeometry> = Vec::new();
    for segment in segments {
        match segment {
            Segment::ColumnGroup(children) => {
                let (group_placements, geometry) = layout_column_group(
                    tree,
                    col_w,
                    gap,
                    n,
                    avail_h,
                    fill,
                    &children,
                    cursor_y,
                    child_inputs,
                    fixed,
                );
                let seg_h = geometry
                    .col_heights
                    .iter()
                    .copied()
                    .map(crate::units::Px::to_f32)
                    .fold(0.0_f32, f32::max);
                placements.extend(group_placements);
                group_geometries.push(geometry);
                cursor_y += seg_h;
            }
            Segment::SpanAll(child_id) => {
                let output = tree.compute_child_layout(child_id, span_child_inputs);
                let location = Point {
                    x: 0.0,
                    y: cursor_y,
                };
                placements.push((child_id, location, output.size));
                cursor_y += output.size.height;
            }
        }
    }

    // Offset every placement by the multicol's own padding + border start.
    // Up to this point `(x, y)` are relative to the content box origin;
    // Taffy stores child `location` relative to the parent's border-box
    // top-left (see `compute_block_layout` in taffy — `resolved_content_box_inset.left`
    // is added to the child's location), so we shift into that frame here.
    for (_, location, size) in placements.iter_mut() {
        if rtl {
            // Resolve the physical inline end in layout units. A half-unit
            // remainder belongs to the earlier column in logical order.
            let stride = col_w + gap;
            if ideal_stride != stride && stride > 0. {
                let index = (location.x / stride).round();
                location.x += (index * (ideal_stride - stride) * 64.).round() / 64.;
            }
            location.x = content_w - location.x - size.width;
        }
        location.x += inset_left;
        location.y += inset_top;
    }

    // Shift each recorded group geometry into the same border-box frame so
    // downstream column-rule rendering (which receives `x, y` at the
    // container's border-box origin) can use `group.x_offset + col_x_math`
    // and `group.y_offset` directly without reapplying the container's padding.
    for group in group_geometries.iter_mut() {
        group.x_offset = inset_left.as_px();
        group.y_offset += inset_top.as_px();
    }

    // Stash the per-container geometry for downstream consumers. We
    // intentionally record the entry even when the container produced no
    // column groups (all `SpanAll`, or entirely empty) — the presence of the
    // key lets convert-side code distinguish "layout hook ran but found
    // nothing balanceable" from "hook never ran".
    tree.geometry.insert(
        usize::from(node_id),
        MulticolGeometry {
            groups: group_geometries,
        },
    );

    // 6. Write child positions back into Taffy's storage. Only location
    //    and size change between the nested `compute_child_layout` call
    //    and the multicol-assigned slot — padding, border, margin,
    //    scrollbar, content_size, and order all stay at the values the
    //    child's own layout pass already decided. Copy the existing
    //    Layout wholesale and overwrite just the two fields that move,
    //    so we don't accidentally collapse the child's content box into
    //    its border box (which happens if `content_size` is set to the
    //    outer `size`).
    for (child_id, location, size) in &placements {
        let mut layout = tree.doc.get_unrounded_layout(*child_id);
        layout.location = *location;
        layout.size = *size;
        tree.set_unrounded_layout(*child_id, &layout);
    }

    // Container height = stacked segment content + padding + border on
    // both axes. `container_w` already includes horizontal padding/border
    // (it came in as the border-box width).
    let container_h = (if fixed { avail_h } else { cursor_y }) + inset_top + inset_bottom;

    // 7. Container size = width × stacked segment height.
    taffy::LayoutOutput {
        size: Size {
            width: container_w,
            height: container_h,
        },
        content_size: Size {
            width: container_w,
            height: container_h,
        },
        first_baselines: Point::NONE,
        top_margin: CollapsibleMarginSet::ZERO,
        bottom_margin: CollapsibleMarginSet::ZERO,
        margins_can_collapse_through: false,
    }
}

/// Case A handler — multicol container that is itself inline-root.
///
/// The container has only inline / text content, so Blitz shaped its
/// own parley layout against `content_w` and never calls
/// `compute_child_layout` on the container. Re-breaking the layout at
/// `col_w` requires a local clone (the canonical `inline_layout_data`
/// stays untouched so the convert pass still has a copy to re-clone in
/// Task 7).
///
/// Output: a single `ColumnGroupGeometry` whose `paragraph_splits` carry
/// the per-column line ranges for the container's own NodeId. No
/// placements are written back to Taffy — `compute_root_layout` populates
/// the container's outer slot from the returned `LayoutOutput`, and the
/// container is its own paragraph (no child elements to position).
#[allow(clippy::too_many_arguments)]
fn layout_self_inline_root_container(
    tree: &mut FulgurLayoutTree<'_>,
    node_id: NodeId,
    container_w: f32,
    col_w: f32,
    gap: f32,
    n: u32,
    avail_h: f32,
    fill: crate::column_css::ColumnFill,
    inset_left: f32,
    inset_top: f32,
    inset_bottom: f32,
    fixed: bool,
) -> taffy::LayoutOutput {
    // 1. Clone the container's parley layout. Drop the doc borrow before
    //    mutating `tree.geometry` below.
    let cloned_layout = {
        let node = tree
            .doc
            .get_node(usize::from(node_id))
            .expect("Case A predicate guarantees the node exists");
        let elem = node
            .element_data()
            .expect("Case A predicate guarantees element_data");
        let text_layout = elem
            .inline_layout_data
            .as_ref()
            .expect("Case A predicate guarantees inline_layout_data");
        text_layout.layout.clone()
    };

    // 2. Re-break at `col_w` and re-align. Alignment is left-as-default
    //    (`Alignment::Start`) — this matches the layout pass's role: the
    //    rebroken clone is consumed only to read line counts and per-line
    //    heights here, so horizontal alignment within the rebroken column
    //    has no effect on the recorded `paragraph_splits`. Task 7 will
    //    re-clone the same source layout, re-break with the same `col_w`,
    //    then apply the container's own `text-align` for rendering — line
    //    break positions are deterministic given identical `max_advance`,
    //    so Task 7's indices match the ones we record here.
    let mut rebroken = cloned_layout;
    rebroken.break_all_lines(Some(col_w));
    rebroken.align(
        Some(col_w),
        parley::Alignment::default(),
        parley::AlignmentOptions::default(),
    );

    // fulgur-6q5 Fix 2: when the rebroken layout contains inline-box
    // items (inline images, inline-blocks, replaced atomic inlines),
    // `convert_multicol_paragraph_slices`'s `GlyphRun`-only materialiser
    // would silently drop them. Avoid emitting a `ParagraphSplitEntry`
    // in that case — instead record a degenerate single-column group
    // whose height matches the original (un-rebroken) parley layout, so
    // the container renders its text at full container width through
    // the standard inline-root path. This is layout-imperfect (the text
    // doesn't actually flow into the second column) but content-safe
    // (no glyph or image is dropped).
    if !parley_layout_is_glyph_run_only(&rebroken) {
        let original_h = {
            let node = tree
                .doc
                .get_node(usize::from(node_id))
                .expect("Case A predicate guarantees the node exists");
            let elem = node
                .element_data()
                .expect("Case A predicate guarantees element_data");
            let text_layout = elem
                .inline_layout_data
                .as_ref()
                .expect("Case A predicate guarantees inline_layout_data");
            crate::blitz_adapter::parley_line_heights(&text_layout.layout)
                .iter()
                .sum::<f32>()
        };
        // Single column-group covering column 0; `paragraph_splits`
        // empty so the convert pass skips this container.
        let mut col_heights: Vec<f32> = vec![0.0_f32; n as usize];
        if let Some(first) = col_heights.first_mut() {
            *first = original_h;
        }
        let geometry = ColumnGroupGeometry {
            x_offset: inset_left.as_px(),
            y_offset: inset_top.as_px(),
            col_w: col_w.as_px(),
            gap: gap.as_px(),
            n,
            col_heights: col_heights
                .iter()
                .copied()
                .map(crate::units::F32Units::as_px)
                .collect(),
            paragraph_splits: Vec::new(),
            box_slices: Vec::new(),
        };
        tree.geometry.insert(
            usize::from(node_id),
            MulticolGeometry {
                groups: vec![geometry],
            },
        );
        let container_h = (original_h + inset_top + inset_bottom).max(0.0);
        return taffy::LayoutOutput {
            size: Size {
                width: container_w,
                height: container_h,
            },
            content_size: Size {
                width: container_w,
                height: container_h,
            },
            first_baselines: Point::NONE,
            top_margin: CollapsibleMarginSet::ZERO,
            bottom_margin: CollapsibleMarginSet::ZERO,
            margins_can_collapse_through: false,
        };
    }

    // 3. Per-line heights from the rebroken clone.
    let line_heights = crate::blitz_adapter::parley_line_heights(&rebroken);
    let total_h: f32 = line_heights.iter().sum();

    // 4. Per-column budget. For Case A there is exactly one paragraph and
    //    one column group, so balance and auto resolve trivially:
    //    - `auto`  → `avail_h` (greedy fill, trailing columns empty when
    //      content fits in one).
    //    - `balance` → `ceil(total_h / n)` (single-paragraph one-shot
    //      ideal split). Clamped to `avail_h` only when finite, so the
    //      common in-test path with `avail_h = +inf` keeps the ideal
    //      split untouched. Multi-paragraph balance search is unnecessary
    //      because there is exactly one source.
    let budget = match fill {
        crate::column_css::ColumnFill::Auto => avail_h,
        crate::column_css::ColumnFill::Balance => {
            if n == 0 || total_h <= 0.0 {
                0.0
            } else {
                let ideal = (total_h / n as f32).ceil();
                if avail_h.is_finite() {
                    ideal.min(avail_h)
                } else {
                    ideal
                }
            }
        }
    };

    // 5. Slice the line heights across the `n` columns.
    let n = if fixed {
        overflow_columns(n, budget, line_heights.iter().copied())
    } else { n };
    let slices = slice_lines_by_budget(&line_heights, budget, n);

    // 6. Build per-column `ColumnLineSlice` entries. Empty slices keep
    //    `Default` placeholder values per the type contract.
    let mut col_heights: Vec<f32> = vec![0.0_f32; n as usize];
    let mut column_slices: Vec<ColumnLineSlice> = Vec::with_capacity(n as usize);
    for (col_idx, (line_range, slice_h)) in slices.iter().enumerate() {
        if line_range.is_empty() {
            column_slices.push(ColumnLineSlice::default());
            continue;
        }
        let col_x = (col_idx as f32 * (col_w + gap) * 64.).round() / 64.;
        col_heights[col_idx] = *slice_h;
        column_slices.push(ColumnLineSlice {
            line_range: line_range.clone(),
            // Slice origin in the segment-relative content-box frame —
            // `compute_multicol_layout` would normally shift this into the
            // border-box frame in the post-loop fixup; here we apply the
            // shift ourselves on the geometry below before returning.
            origin: Point {
                x: col_x.as_px(),
                y: 0.0_f32.as_px(),
            },
            size: Size {
                width: col_w.as_px(),
                height: (*slice_h).as_px(),
            },
        });
    }
    debug_assert_eq!(column_slices.len(), n as usize);

    let paragraph_splits = vec![ParagraphSplitEntry {
        source_node_id: usize::from(node_id),
        column_slices,
    }];

    // 7. Container outer height = tallest column + vertical insets. Width
    //    is already the border-box width on input. Don't write
    //    `set_unrounded_layout` for the container itself — the caller
    //    (`compute_root_layout` via `layout_multicol_subtrees`) populates
    //    the container's outer slot from the returned `LayoutOutput`.
    //    Compute `max_col_h` from the local before moving `col_heights`
    //    into the geometry struct, so we don't have to re-fetch through
    //    `tree.geometry` after insertion.
    let max_col_h = col_heights.iter().copied().fold(0.0_f32, f32::max);

    // 8. Geometry — already in the container's *border-box* frame because
    //    we set `x_offset` / `y_offset` to the resolved insets directly
    //    (mirrors the post-loop shift that the segment path applies in
    //    `compute_multicol_layout`).
    let geometry = ColumnGroupGeometry {
        x_offset: inset_left.as_px(),
        y_offset: inset_top.as_px(),
        col_w: col_w.as_px(),
        gap: gap.as_px(),
        n,
        col_heights: col_heights
            .iter()
            .copied()
            .map(crate::units::F32Units::as_px)
            .collect(),
        paragraph_splits,
        box_slices: Vec::new(),
    };

    // 9. Stash the per-container geometry under the container's own
    //    NodeId, the same key Case B uses. Task 7 looks up by the multicol
    //    container's NodeId; for Case A the container *is* the source, so
    //    `paragraph_splits[0].source_node_id == node_id`.
    tree.geometry.insert(
        usize::from(node_id),
        MulticolGeometry {
            groups: vec![geometry],
        },
    );

    let container_h = (max_col_h + inset_top + inset_bottom).max(0.0);

    taffy::LayoutOutput {
        size: Size {
            width: container_w,
            height: container_h,
        },
        content_size: Size {
            width: container_w,
            height: container_h,
        },
        first_baselines: Point::NONE,
        top_margin: CollapsibleMarginSet::ZERO,
        bottom_margin: CollapsibleMarginSet::ZERO,
        margins_can_collapse_through: false,
    }
}

// Place a single stack of grid or column-flex items after a sliced
// leading edge. Validate the full stack before changing any child.
// The children remain relative to the unbroken parent's opening origin.
fn continue_column_stack(
    tree: &mut FulgurLayoutTree<'_>, id: NodeId, first_y: f32,
    budget: f32, stride: f32, remaining: u32,
) -> Option<(u32, f32)> {
    let node = tree.doc.get_node(usize::from(id))?;
    let s = &node.style;
    let grid = s.display == taffy::Display::Grid && !node.flags.is_table_root();
    let cell = s.item_is_table && !node.flags.is_table_root();
    // Row flex wraps an anonymous line stack in a single item.
    // A box with no independent insets shares the parent's tracks.
    let wrapper = if first_y == 0. && s.display == taffy::Display::Flex
        && s.flex_direction == taffy::FlexDirection::Row
        && let Some(&[kid]) = node.layout_children.borrow().as_deref()
        && let Some(child) = tree.doc.get_node(kid)
        && child.is_anonymous() && child.style.display == taffy::Display::Block
        && !child.flags.is_inline_root() && child.unrounded_layout.location.y == 0.
        && child.unrounded_layout.padding == taffy::Rect::zero()
        && child.unrounded_layout.border == taffy::Rect::zero()
    { Some(child) } else { None };
    let flex = s.display == taffy::Display::Flex
        && (s.flex_direction == taffy::FlexDirection::Column || wrapper.is_some())
        && s.flex_wrap == taffy::FlexWrap::NoWrap;
    if !(grid || flex) || !s.size.height.is_auto() || s.overflow.y != taffy::Overflow::Visible
        || s.position == taffy::Position::Absolute {return None;}
    let l = node.unrounded_layout;
    let top = l.border.top + l.padding.top;
    // Sliced edges consume space once, on opposite ends of the stack.
    let bottom = l.border.bottom + l.padding.bottom;
    if (top <= 0. && !(flex && bottom > 0. && first_y == 0.)) || first_y + top > budget
        || tree.column_styles.get(&usize::from(id)).is_some_and(|style|
            style.clone_decoration == Some(true)
            || matches!(style.break_inside, Some(crate::draw_primitives::BreakInside::Avoid)))
    {return None;}
    let children = wrapper.unwrap_or(node).layout_children.borrow();
    let ids = children.as_deref()?;
    let mut end = top;
    let mut track = 0;
    let mut used = first_y + top;
    let mut positions = Vec::with_capacity(ids.len());
    for &child in ids {
        let kid = tree.doc.get_node(child)?;
        let part = &kid.unrounded_layout;
        let h = part.size.height;
        if part.location.y != end || h > budget || kid.style.position == taffy::Position::Absolute
        { return None; }
        let line = kid.is_anonymous() || kid.element_data().is_some_and(|e| e.name.local.as_ref()=="br");
        // A bare spacer can consume the remaining space before a break.
        // Keep painted boxes atomic unless their fragments are recorded.
        let spacer = !line && kid.children.is_empty() && used < budget
            && kid.style.display == taffy::Display::Block && !kid.flags.is_table_root()
            && kid.style.size.height.tag() == taffy::CompactLength::LENGTH_TAG
            && part.border == taffy::Rect::zero() && part.padding == taffy::Rect::zero()
            && !tree.column_styles.contains_key(&child)
            && kid.element_data().is_some_and(|e| !matches!(e.name.local.as_ref(),
                "img"|"video"|"canvas"|"input"|"svg"|"iframe"|"object"|"button"|"hr"))
            && kid.primary_styles().is_some_and(|s|
                s.clone_background_color().resolve_to_absolute(&s.clone_color()).is_transparent()
                && s.get_background().background_image.0.iter().all(|i|
                    matches!(i, style::values::computed::image::Image::None))
                && s.get_effects().box_shadow.0.is_empty());
        // The top edge alone does not separate the first anonymous
        // cell from its table. Require actual content progress there.
        if cell && track == 0 && used + h > budget && (!spacer || used >= budget) {
            return None;
        }
        if !line && !spacer && !(kid.children.is_empty() && used == budget) { return None; }
        if !spacer && used + h > budget {
            track += 1;
            if track >= remaining {return None;}
            used = 0.;
        }
        positions.push((child, track, used));
        end += h;
        used += h;
        if used > budget {
            track += 1;
            if track >= remaining { return None; }
            used -= budget;
        }
    }
    if track == 0 || end + bottom != l.size.height || used + bottom > budget { return None; }
    drop(children);
    for (child,track,y) in positions {
        let mut part = tree.doc.get_unrounded_layout(child.into());
        part.location.x += track as f32 * stride;
        part.location.y = y - first_y;
        tree.set_unrounded_layout(child.into(), &part);
    }
    Some((track,used + bottom))
}

fn let_first_line_stay(tree: &FulgurLayoutTree<'_>, id: NodeId) -> bool {
    let Some(node) = tree.doc.get_node(usize::from(id)) else { return false };
    let children = node.layout_children.borrow();
    let Some(&[first]) = children.as_deref() else { return false };
    tree.doc.get_node(first).is_some_and(|child| child.flags.is_inline_root()
        && child.style.position != taffy::Position::Absolute
        && child.element_data().and_then(|e| e.inline_layout_data.as_ref())
            .is_some_and(|t| t.layout.len() == 1))
}

fn can_start_paragraphs(tree: &FulgurLayoutTree<'_>, id: NodeId, space: f32, budget: f32) -> bool {
    let Some(node) = tree.doc.get_node(usize::from(id)) else { return false };
    let style = &node.style;
    if style.display != taffy::Display::Block || !style.size.height.is_auto()
        || !style.max_size.height.is_auto() || style.overflow.y != taffy::Overflow::Visible
        || node.flags.is_table_root() || node.flags.is_inline_root()
        || style.position == taffy::Position::Absolute
        || tree.column_styles.get(&usize::from(id)).is_some_and(|s|
            matches!(s.break_inside, Some(crate::draw_primitives::BreakInside::Avoid)))
    { return false; }
    let l = node.unrounded_layout;
    if l.border.bottom + l.padding.bottom != 0. { return false; }
    let children = node.layout_children.borrow();
    let Some(&[a,b]) = children.as_deref() else { return false };
    let (Some(a), Some(b)) = (tree.doc.get_node(a),tree.doc.get_node(b)) else { return false };
    let end = |n: &blitz_dom::Node| n.unrounded_layout.location.y + n.unrounded_layout.size.height;
    end(a) <= space && end(b) > space && b.unrounded_layout.location.y >= end(a)
        && [a,b].iter().all(|n| n.flags.is_inline_root()
            && n.style.position != taffy::Position::Absolute && n.unrounded_layout.size.height <= budget)
}

/// Minimum in border-box coordinates. Percentage minima need the
/// containing block and stay on the existing path.
fn column_minimum(height: taffy::Dimension, sizing: taffy::BoxSizing, edges: f32) -> Option<f32> {
    if height.is_auto() {return Some(edges);}
    let raw = height.into_raw();
    if raw.tag() != taffy::CompactLength::LENGTH_TAG {return None;}
    Some(if sizing == taffy::BoxSizing::ContentBox {raw.value() + edges}
         else {raw.value().max(edges)})
}

// Only the part of a positive trailing margin that fits in this
// fragment survives. Enforce the CSS minimum after truncation.
fn final_content_end(end: f32, margin: f32, capacity: f32, minimum: f32) -> f32 {
    (end + margin.min((capacity-end).max(0.))).max(minimum)
}

/// Distribute the lines or block children of a box that cannot fit in
/// a single definite-height column. Retain the parent as the containing
/// block and rebase each nested child to its own physical track.
fn fragment_column_child(
    tree: &mut FulgurLayoutTree<'_>, id: NodeId, budget: f32, stride: f32,
    start: u32, first_y: f32, cloned: bool, splits: &mut BTreeMap<usize, Vec<ColumnLineSlice>>,
    physical_columns: &mut u32, before_last_gap: &mut f32,
) -> Option<(u32, f32)> {
    let node = tree.doc.get_node(usize::from(id))?;
    let style = &node.style;
    // Blitz uses a grid proxy for one anonymous table cell. Its
    // descendants fragment as block flow, not independent grid tracks.
    let cell = style.item_is_table && !node.flags.is_table_root();
    // An empty table has no row to resume in the next column.
    if cell && node.children.is_empty() { return None; }
    if style.display == taffy::Display::Grid && !cell && !node.flags.is_table_root() {
        let items = node.layout_children.borrow().clone()?;
        if items.len() < 2 || !style.size.height.is_auto() {return None;}
        let after = node.unrounded_layout.padding.bottom + node.unrounded_layout.border.bottom;
        let mut end = 0.;
        let mut col = start;
        let mut y = 0.;
        for &item in &items {
            let kid = tree.doc.get_node(item)?;
            let l = kid.unrounded_layout;
            if (!kid.is_anonymous() && !kid.element_data().is_some_and(|e|e.name.local.as_ref()=="br"))
                || l.location.y < end || l.size.height > budget || kid.style.position == taffy::Position::Absolute {
                return None;
            }
            end = l.location.y + l.size.height;
        }
        for item in items {
            let mut l = tree.doc.get_unrounded_layout(item.into());
            if y > 0. && y + l.size.height > budget && col+1 < crate::MAX_COLUMN_COUNT {
                col += 1;
                y = 0.;
            }
            l.location.x += (col - start) as f32 * stride;
            l.location.y = y;
            y += l.size.height;
            tree.set_unrounded_layout(item.into(), &l);
        }
        return Some((col, y + after));
    }
    if style.display == taffy::Display::Flex && first_y == 0. {
        return continue_column_stack(tree,id,0.,budget,stride,crate::MAX_COLUMN_COUNT-start)
            .map(|(n,h)|(start+n,h));
    }
    if style.display != taffy::Display::Block && !cell { return None; }
    let definite = !style.size.height.is_auto(); let capped = !style.max_size.height.is_auto();
    if definite && style.overflow.y != taffy::Overflow::Visible { return None; }
    let layout = node.unrounded_layout;
    let layout_box_clips = node.style.overflow.y != taffy::Overflow::Visible;
    let top = layout.padding.top + layout.border.top;
    let bottom = layout.padding.bottom + layout.border.bottom;
    // In a fixed column, a definite block finishes its own normal-flow
    // extent even when its lines continue into a parallel overflow track.
    // A capped line box may overflow its own end. Conversely an
    // empty block can have an in-flow extent entirely from min-height.
    // In both cases fragment that extent independently of glyphs.
    let limited = !cell && !layout_box_clips && first_y == 0. &&
        ((capped && node.element_data().and_then(|e|e.inline_layout_data.as_ref())
            .is_some_and(|i| i.layout.height() + top + bottom > layout.size.height))
         || (!style.min_size.height.is_auto() && node.children.is_empty()));
    let definite_end = if (definite || limited) && layout.size.height > budget && budget > 0.
        && !node.flags.is_table_root() && node.style.position != taffy::Position::Absolute
        && tree.column_styles.get(&usize::from(id)).is_none_or(|s|
            s.clone_decoration != Some(true) &&
            !matches!(s.break_inside, Some(crate::draw_primitives::BreakInside::Avoid)))
        && node.element_data().is_some_and(|e| !matches!(e.name.local.as_ref(),
            "img"|"video"|"canvas"|"input"|"svg"|"iframe"|"object"|"button"|"hr"))
    {
        let count = (layout.size.height / budget).ceil() as u32;
        if count < 2 || count > crate::MAX_COLUMN_COUNT - start { return None; }
        let tail = layout.size.height - (count-1) as f32 * budget;
        // Physical padding is indivisible. Charge unused capacity to
        // the preceding slice, keeping the CSS block extent unchanged.
        if tail < layout.padding.bottom && bottom <= budget
            && node.element_data()?.inline_layout_data.as_ref().is_none_or(|i|
                top + i.layout.height() + bottom <= layout.size.height)
            && node.layout_children.borrow().as_deref().is_none_or(|ids| ids.iter().all(|&child|
                tree.doc.get_node(child).is_some_and(|kid|
                    top + kid.unrounded_layout.size.height + bottom <= layout.size.height)))
        {
            *before_last_gap = bottom - tail;
            Some((start + count - 1, bottom))
        } else {
            Some((start + count - 1, tail))
        }
    } else { None };
    // Cloned decorations consume space in every fragment. A soft
    // break discards the adjoining margin, never the new start inset.
    let resume = if cloned { top } else { 0. };
    let limit = if cloned { (budget - bottom).max(resume) } else { budget };
    let mut y = first_y + top;
    let mut col = start;
    let advance = |col: &mut u32, y: &mut f32, h: f32| {
        if *y > 0. && *y + h > limit && *col + 1 < crate::MAX_COLUMN_COUNT {
            *col += 1;
            *y = resume;
        }
    };
    if let Some(inline) = node.element_data()?.inline_layout_data.as_ref() {
        if !parley_layout_is_glyph_run_only(&inline.layout) { return None; }
        let lines = crate::blitz_adapter::parley_line_heights(&inline.layout);
        let single = lines.len() == 1 && !cell && !definite && !cloned
            && first_y == 0. && top + bottom > 0.
            && top <= budget && lines[0] <= budget && bottom <= budget
            && layout.size.height > budget && layout.size.height <= budget + lines[0] + bottom
            && tree.column_styles.get(&usize::from(id)).is_none_or(|s|
                !matches!(s.break_inside,Some(crate::draw_primitives::BreakInside::Avoid)));
        if lines.is_empty() || (definite_end.is_none() &&
            ((lines.len() < 2 && !single) || (definite && top + lines[0] > budget))) { return None; }
        let x = layout.padding.left + layout.border.left;
        let mut slices = Vec::<ColumnLineSlice>::new();
        let mut prev = None;
        for (i, h) in lines.into_iter().enumerate() {
            // Admit an oversized first line in an empty content area
            // rather than producing an empty cloned continuation.
            if (!cloned || y > resume) && !(limited && layout.size.height <= budget && i == 0) {
                advance(&mut col, &mut y, h);
            }
            if prev == Some(col) {
                let last = slices.last_mut().unwrap();
                last.line_range.end += 1;
                last.size.height += h.as_px();
            } else {
                slices.push(ColumnLineSlice {
                    line_range: i..i+1,
                    origin: Point { x: (col as f32 * stride + x).as_px(), y: y.as_px() },
                    size: Size { width: layout.size.width.as_px(), height: h.as_px() },
                });
                prev = Some(col);
            }
            y += h;
        }
        if definite && col == start && definite_end.is_none() { return None; }
        splits.insert(usize::from(id), slices);
        // Visible overflow fragments independently of the definite block's
        // in-flow end. The next sibling still uses the original border box.
        if limited && (definite_end.is_some() || layout.size.height <= budget) {
            // The capped block ends in normal flow, but later glyphs
            // still own physical columns. Preserve their slots without
            // moving siblings or expanding nested column contexts.
            *physical_columns = (*physical_columns).max(col+1);
            return definite_end.or(Some((start, layout.size.height)));
        }
        if definite { return definite_end; }
        if single && !style.min_size.height.is_auto() && layout.size.height > budget {
            let extent = layout.size.height.max((col-start) as f32 * budget + y + bottom);
            if extent <= 2.*budget && extent - budget >= bottom {
                return Some((start+1,extent-budget));
            }
        }
        if single && capped && let Some(maximum) = column_minimum(style.max_size.height,style.box_sizing,top+bottom)
            && maximum > budget && maximum <= 2.*budget && maximum-budget >= bottom
            && maximum < (col-start) as f32 * budget + y + bottom
        {
            return Some((start+1,maximum-budget));
        }
        if !cloned && !cell && !capped && bottom > 0. && y + bottom > budget && col > start {
            *before_last_gap = (budget - y).max(0.);
        }
    } else {
        if !definite && !cell && !cloned && !layout_box_clips && first_y == 0.
            && let Some(id) = { node.layout_children.borrow().as_deref().and_then(|v| if let &[id] = v {Some(id)} else {None}) }
            && let Some(kid) = tree.doc.get_node(id)
            && kid.style.position != taffy::Position::Absolute
            && !tree.column_styles.contains_key(&id)
        {
            let mut l = kid.unrounded_layout;
            if top == 0. && bottom > 0. && l.location.y == 0. && l.size.height <= budget
                && kid.flags.is_inline_root() && l.margin.top > 0. && l.margin.bottom >= 0.
                && let Some(min) = column_minimum(style.min_size.height,style.box_sizing,bottom)
                && min <= 2.*budget && bottom <= budget
            {
                let content = final_content_end(l.size.height,l.margin.bottom,budget,min-bottom);
                if content + bottom > budget {
                    *before_last_gap = (budget-content).max(0.);
                    return Some((start+1,bottom.max(content+bottom-budget)));
                }
            }
            if top > 0. && bottom > 0. && !style.min_size.height.is_auto() && kid.children.is_empty()
                && layout.size.height > 2.*budget && layout.size.height <= 3.*budget
                && l.location.y + l.size.height <= budget && bottom <= budget
            {
                let tail = layout.size.height - 2.*budget;
                *before_last_gap = (bottom-tail).max(0.);
                return Some((start+2,tail.max(bottom)));
            }
            if capped && top > 0. && l.location.y + l.size.height > budget && kid.flags.is_inline_root()
                && l.size.height <= budget && l.margin.top >= 0.
                && let Some(cap) = column_minimum(style.max_size.height,style.box_sizing,top+bottom)
                && cap > budget && cap <= 3.*budget && bottom <= budget
                && cap <= budget + l.size.height + l.margin.bottom + bottom
            {
                l.location.x += stride;
                l.location.y = 0.;
                let count = (cap/budget).ceil() as u32;
                let tail = cap-(count-1) as f32 * budget;
                let padding_fits = l.size.height <= cap-top-bottom && tail < layout.padding.bottom;
                tree.set_unrounded_layout(id.into(), &l);
                if padding_fits { *before_last_gap = bottom-tail; }
                return Some((start+count-1,if padding_fits {bottom} else {tail}));
            }
        }
        if definite || limited && definite_end.is_some() {
            let finish = definite_end?;
            let children = node.layout_children.borrow();
            match children.as_deref().unwrap_or(&node.children) {
                [] => {
                    if limited && !definite && finish.1 < bottom && bottom <= budget {
                        *before_last_gap = bottom - finish.1;
                        return Some((finish.0,bottom));
                    }
                    return Some(finish);
                }
                &[child] => {
                    let kid = tree.doc.get_node(child)?;
                    let mut l = kid.unrounded_layout;
                    if kid.style.position == taffy::Position::Absolute || l.size.height > budget {
                        return None;
                    }
                    if top == 0. && kid.flags.is_inline_root() && l.margin.top > 0.
                        && l.location.y == l.margin.top && l.size.height <= budget
                        && l.location.y + l.size.height > budget
                    {
                        // The first margin is discarded at a soft break.
                        l.location.y = 0.;
                        drop(children);
                        tree.set_unrounded_layout(child.into(), &l);
                    } else if kid.flags.is_inline_root() && l.location.y + l.size.height > budget {
                        l.location.x += stride;
                        l.location.y = 0.;
                        drop(children);
                        tree.set_unrounded_layout(child.into(), &l);
                    }
                    return Some(finish);
                }
                _ => return None,
            }
        }
        // A single paragraph can move after an opening decoration.
        // Keep the border-box end independent of the child continuation.
        if top > 0. && !cloned && !capped && !cell && !layout_box_clips
            && first_y == 0. && top <= budget && bottom <= budget
            && tree.column_styles.get(&usize::from(id)).is_none_or(|s|
                !matches!(s.break_inside, Some(crate::draw_primitives::BreakInside::Avoid)))
            && let Some(minimum) = column_minimum(style.min_size.height, style.box_sizing, top+bottom)
            && let Some(child) = { node.layout_children.borrow().as_deref()
                .and_then(|ids|if let &[only] = ids {Some(only)} else {None}) }
            && let Some(kid) = tree.doc.get_node(child)
            && kid.style.position != taffy::Position::Absolute
            && (kid.flags.is_inline_root() || kid.style.display == taffy::Display::Block
                && kid.children.is_empty() && !kid.is_anonymous())
            && !tree.column_styles.contains_key(&child)
            && let mut l = kid.unrounded_layout
            && l.location.y >= top && l.margin.bottom >= 0.
            && l.size.height > 0. && l.size.height <= budget
            && (layout.size.height == (l.location.y + l.size.height + l.margin.bottom + bottom).max(minimum)
                || bottom == 0. && layout.size.height == (l.location.y + l.size.height).max(minimum))
        {
            if !kid.flags.is_inline_root() && l.location.y + l.size.height > budget && bottom == 0.
                && layout.size.height <= 2.*budget && l.border == taffy::Rect::zero()
                && kid.primary_styles().is_some_and(|s|s.clone_background_color().resolve_to_absolute(&s.clone_color()).is_transparent())
            {
                return Some((start+1,layout.size.height-budget));
            }
            let moved = l.location.y + l.size.height > budget;
            let end = if moved {l.size.height} else {l.location.y + l.size.height};
            let consumed = if moved {budget} else {0.};
            let content = final_content_end(end, if bottom > 0. { l.margin.bottom } else { 0. }, budget, minimum - consumed - bottom);
            let last = start + u32::from(moved);
            // A minimum can itself extend into the next column.
            if content > budget && content + bottom <= 2. * budget && last + 1 < crate::MAX_COLUMN_COUNT {
                if moved {
                    l.location.x += stride;
                    l.location.y = 0.;
                    tree.set_unrounded_layout(child.into(), &l);
                }
                let tail = content + bottom - budget;
                if tail < bottom {
                    *before_last_gap = bottom-tail;
                }
                return Some((last+1, tail.max(bottom)));
            }
            if content <= budget && last + 1 < crate::MAX_COLUMN_COUNT {
                if moved {
                    l.location.x += stride;
                    l.location.y = 0.;
                    tree.set_unrounded_layout(child.into(), &l);
                }
                if content + bottom > budget {
                    *before_last_gap = budget - content;
                    return Some((last+1,bottom));
                }
                return Some((last,content + bottom));
            }
        }
        let ids = node.layout_children.borrow().as_ref()?.clone();
        if ids.is_empty() || (ids.len() == 1 && (style.max_size.height.is_auto() || top <= 0.)) || ids.iter().any(|&child| tree.doc.get_node(child)
            .is_none_or(|n| n.style.position == taffy::Position::Absolute ||
                n.unrounded_layout.size.height > budget)) { return None; }
        let independent = layout_box_clips || node.primary_styles().is_some_and(|s|
            s.clone_display().inside() == style::values::specified::box_::DisplayInside::FlowRoot);
        let mut natural = layout.size.height;
        let mut prev_end = top;
        let mut trailing = 0.;
        for child in ids {
            let mut l = tree.doc.get_unrounded_layout(child.into());
            let mut gap = (l.location.y - prev_end).max(0.);
            // The grid proxy adds adjoining margins. In the generated
            // cell they collapse, including in its unbroken row minimum.
            if cell && trailing > 0. && l.margin.top > 0. && gap == trailing + l.margin.top {
                let overlap = l.margin.top.min(trailing);
                gap -= overlap;
                natural -= overlap;
            }
            prev_end = l.location.y + l.size.height;
            trailing = l.margin.bottom;
            let before = col;
            advance(&mut col, &mut y, gap + l.size.height);
            if col == before && (y > 0. || independent || cell) { y += gap; }
            l.location.x += (col - start) as f32 * stride;
            l.location.y = y - first_y;
            y += l.size.height;
            tree.set_unrounded_layout(child.into(), &l);
        }
        if cell && col > start && !cloned && !capped && budget > 0. {
            // A suppressed continuation margin does not shrink the row.
            // Honor its minimum while allowing the moved lines to grow it.
            let consumed = (col - start) as f32 * budget;
            let total = natural.max(consumed + y + bottom);
            let tracks = (total / budget).ceil() as u32;
            if tracks <= crate::MAX_COLUMN_COUNT - start {
                return Some((start + tracks - 1, total - (tracks - 1) as f32 * budget));
            }
        }
        if bottom > 0. {
            y += if cloned { trailing.min((limit - y).max(0.)) } else { trailing };
        }
        // A final adjoining margin before following inline content
        // contributes to its fit, even if the last line itself fits.
        if bottom == 0. && !layout_box_clips && !capped && col > start && trailing > 0. {
            y += trailing.min((limit - y).max(0.));
        }
        if capped && col > start && !layout_box_clips {
            // Descendants may outlive the capped block in a parallel
            // flow. Return its own extent for the next sibling.
            if !cloned && first_y == 0. && layout.size.height > budget
                && layout.size.height <= 2. * budget && layout.size.height - budget >= bottom
                && tree.column_styles.get(&usize::from(id)).is_none_or(|s|
                    !matches!(s.break_inside,Some(crate::draw_primitives::BreakInside::Avoid)))
            {
                return Some((start+1,layout.size.height-budget));
            }
            return None;
        }
    }
    if bottom > 0. && !cloned { advance(&mut col, &mut y, bottom); }
    Some((col, y + bottom))
}

/// Additional columns use the original track width. Admit an oversized
/// item into an empty column once, retaining the existing allocation cap.
fn overflow_columns(n: u32, budget: f32, heights: impl Iterator<Item=f32>) -> u32 {
    let mut used = 1;
    let mut y = 0.;
    for h in heights {
        if y > 0. && y + h > budget {
            used += 1;
            if used >= crate::MAX_COLUMN_COUNT { return crate::MAX_COLUMN_COUNT; }
            y = 0.;
        }
        y += h;
    }
    n.max(used)
}

/// A balanced break can move a trailing edge or the next block to
/// the second column. Discard the adjoining margin only for the latter.
/// A candidate never mutates a descendant until placement commits.
#[derive(Clone, Copy)]
struct ColumnCut {
    id: NodeId,
    cut: f32,
    trim: f32,
    resume: Option<usize>,
}

fn balanced_tail(
    tree: &FulgurLayoutTree<'_>,
    measured: &[(NodeId, Size<f32>)],
    total: f32,
) -> Option<ColumnCut> {
    let ideal = (total * 0.5).ceil();
    let mut y = 0.;
    for &(id, size) in measured {
        let end = y + size.height;
        if end <= ideal {
            y = end;
            continue;
        }
        let node = tree.doc.get_node(usize::from(id))?;
        let clone_edges = tree.column_styles.get(&usize::from(id)).is_some_and(|s|s.clone_decoration == Some(true));
        let column_flex = node.style.display == taffy::Display::Flex
            && node.style.flex_direction == taffy::FlexDirection::Column
            && node.style.flex_wrap == taffy::FlexWrap::NoWrap
            && node.style.size.height.is_auto();
        let grid = node.style.display == taffy::Display::Grid && node.style.size.height.is_auto()
            && node.layout_children.borrow().as_deref().is_some_and(|ids|!ids.is_empty());
        // An unbreakable flow block with an adjoining start margin
        // can move intact. Its discarded margin belongs to neither line.
        if tree.column_styles.get(&usize::from(id)).is_some_and(|s| matches!(s.break_inside, Some(crate::draw_primitives::BreakInside::Avoid))) && y > 0. && total-y <= end
            && node.style.display == taffy::Display::Block
            && node.style.size.height.is_auto() && node.unrounded_layout.padding.bottom > 0.
            && node.unrounded_layout.border.top + node.unrounded_layout.padding.top == 0.
            && let Some(first) = node.layout_children.borrow().as_ref()?.first()
            && let Some(p) = tree.doc.get_node(*first)
            && p.unrounded_layout.margin.top > 0. && p.flags.is_inline_root()
        {
            return Some(ColumnCut {id,cut:y,trim:0.,resume:Some(*first)});
        }
        if (node.style.display != taffy::Display::Block && !column_flex && !grid)
            || (node.style.overflow.y != taffy::Overflow::Visible && !node.style.size.height.is_auto())
            || node.style.position == taffy::Position::Absolute
            || node.flags.is_table_root()
            || tree.column_styles.get(&usize::from(id)).is_some_and(|s|

                matches!(s.break_inside, Some(crate::draw_primitives::BreakInside::Avoid)))
        { return None; }
        if clone_edges && node.layout_children.borrow().as_deref().is_none_or(|v|!matches!(v.len(), 1 | 2)) { return None; }
        let l = node.unrounded_layout;
        let top = l.padding.top + l.border.top;
        let bottom = l.padding.bottom + l.border.bottom;
        let mut occupied = top;
        // An empty fixed block and a block with a single splittable empty
        // descendant admit the same continuous cut inside their decorations.
        if node.style.size.height.tag() == taffy::CompactLength::LENGTH_TAG
            && node.children.is_empty() && !node.is_anonymous() && !clone_edges
            && node.element_data()?.inline_layout_data.is_none()
            && node.element_data().is_some_and(|e| !matches!(e.name.local.as_ref(),
                "img"|"svg"|"video"|"input"|"canvas"|"object"|"iframe"|"button"|"hr"))
        {
            let cut = (total * 0.5 * 64.).ceil() / 64.;
            if y + top < cut && cut < end - bottom {
                return Some(ColumnCut { id,cut,trim:0.,resume:None });
            }
        }
        if let Some(inline) = node.element_data()?.inline_layout_data.as_ref() {
            if !parley_layout_is_glyph_run_only(&inline.layout) { return None; }
            // The first paragraph may have to yield its last line
            // to avoid an end decoration alone on the second column.
            if !clone_edges && !grid && !column_flex && bottom > 0.
                && node.style.size.height.is_auto() && node.style.max_size.height.is_auto()
                && inline.layout.len() > 1 && y > 0.
                && let Some(last) = inline.layout.lines().last()
            {
                let boundary = y + top + last.metrics().min_coord;
                // Preserve the measured shortage retry. The line break
                // moves back, but the first slice still fills that budget.
                let cut = (y + top + inline.layout.height()).max(total - boundary);
                if boundary > y + top && cut < end.min(total-y) {
                    return Some(ColumnCut {id,cut,trim:boundary-cut,resume:None});
                }
            }
            if let Some(line) = inline.layout.lines().last() {
                // max_coord includes snapping of the final baseline. The
                // unused fraction below that baseline is not a legal break.
                occupied += line.metrics().max_coord.max(inline.layout.height());
            }
        } else {
            let children = node.layout_children.borrow();
            let children = children.as_deref().unwrap_or(&node.children);
            // An empty flex item without decoration or content may
            // fragment through its own height at the balance line.
            let independent = grid || column_flex || node.style.overflow.y == taffy::Overflow::Hidden
                || node.primary_styles().is_some_and(|s|
                    s.clone_display().inside() == style::values::specified::box_::DisplayInside::FlowRoot);
            // With no start inset the first paragraph's margin belongs
            // outside the definite flow box. At a soft break before
            // the box it disappears. If the line fits in column one,
            // the margin consumes space without shortening the box.
            if !independent && !clone_edges && top == 0. && y > 0.
                && node.style.size.height.tag() == taffy::CompactLength::LENGTH_TAG
                && node.style.overflow.y == taffy::Overflow::Visible
                && let &[child] = children && let Some(c) = tree.doc.get_node(child)
                && c.flags.is_inline_root() && c.style.position != taffy::Position::Absolute
                && !tree.column_styles.contains_key(&child)
                && c.element_data()?.inline_layout_data.as_ref().is_some_and(|t| t.layout.len()==1)
            {
                let p = c.unrounded_layout;
                let before = p.margin.top;
                let line_end = p.location.y + p.size.height;
                if before > 0. && before == p.location.y && total - y <= end {
                    if line_end + bottom > size.height {
                        return Some(ColumnCut {id,cut:y,trim:0.,resume:Some(child)});
                    }
                    let cut = (y + line_end).max(((total + before)*32.).ceil()/64.);
                    if cut < end + before - bottom && cut <= total - y {
                        return Some(ColumnCut {id,cut,trim:-before,resume:None});
                    }
                }
            }
            if let &[child] = children
                && let Some(item) = tree.doc.get_node(child)
                && item.children.is_empty() && !item.is_anonymous()
                && item.style.position != taffy::Position::Absolute
                && item.style.display == taffy::Display::Block
                && !tree.column_styles.contains_key(&child)
                && item.unrounded_layout.location.y == top
                // The empty child's overflow may extend into bottom padding.
                // Keep its end inside the parent border edge.
                && top + item.unrounded_layout.size.height + l.border.bottom <= size.height
                && (grid || y + top < ideal || independent || clone_edges) && ideal < end - bottom
                && item.unrounded_layout.border == taffy::Rect::zero()
                && item.element_data().is_some_and(|e| !matches!(e.name.local.as_ref(),
                    "img" | "video" | "canvas" | "input" | "svg" | "iframe" | "object"))
                && item.primary_styles().is_some_and(|s|
                    s.clone_background_color().resolve_to_absolute(&s.clone_color()).is_transparent()
                    && s.get_background().background_image.0.iter().all(|i|
                        matches!(i, style::values::computed::image::Image::None))
                    && s.get_effects().box_shadow.0.is_empty())
            {
                // A leading inset can leave no room for the empty child.
                // Retry at the smallest positive shortage. Cloned edges use
                // space in both pieces but count only once in natural height.
                let raw = (total * 32.).ceil() / 64.;
                if !grid && (clone_edges || (independent && raw <= y + top))
                    && node.style.size.height.is_auto() && top > 0.
                    && size.height == top + item.unrounded_layout.size.height + bottom
                {
                    let extra = if clone_edges {top + bottom} else {0.};
                    let free = (raw - y - top - if clone_edges {bottom} else {0.}).max(0.);
                    let shortage = item.unrounded_layout.size.height - free;
                    let retry = raw + if extra > 0. {shortage.min(extra)} else {shortage};
                    if shortage > 0. && y + top < retry && retry < end
                        && retry.max(total + extra - retry) < end.min(total-y)
                        && (!clone_edges || (retry - y >= extra && end - retry >= 0.))
                    {
                        return Some(ColumnCut {id,cut:retry,trim:-extra,resume:None});
                    }
                }
                if clone_edges {return None;}
                // A continuous run through empty space has no adjoining
                // margin to trim. Blink ceilings the quotient to one
                // LayoutUnit. Compare other (atomic) breaks independently.
                let cut = raw;
                if (if grid {y} else {y+top}) < cut && cut < end - bottom {
                    return Some(ColumnCut { id, cut, trim:0., resume:None });
                }
            }
            // An anonymous line after a hard break is an independent
            // break opportunity, even with only a block-end decoration.
            if column_flex && top == 0. && bottom > 0.
                && let &[a,br,b] = children
                && tree.doc.get_node(br)?.element_data().is_some_and(|e|e.name.local.as_ref()=="br")
                && [a,b].iter().all(|&kid|tree.doc.get_node(kid).is_some_and(|n|
                    n.is_anonymous() && n.flags.is_inline_root()))
                && let boundary = y + tree.doc.get_unrounded_layout(b.into()).location.y
                && boundary.max(total-boundary) < end.min(total-y)
            {
                // The first balancing pass retains capacity through
                // the last line. Move that line to keep the end inset
                // with content, leaving the first capacity unchanged.
                let cut = end - bottom;
                return Some(ColumnCut {id,cut,trim:boundary-cut,resume:Some(b)});
            }
            // A column flex item can start on the next track after
            // the leading inset. Only move complete anonymous lines
            // when this improves on either whole-container break.
            if (column_flex || grid) && top > 0. && (bottom == 0. || column_flex) && y > 0.
                && (y + top).max(total - y - top) < end.min(total - y)
                && let Some(&first) = children.first()
                && let Some(item) = tree.doc.get_node(first)
                && item.unrounded_layout.location.y == top
                && (!grid || children.windows(2).all(|pair| {
                    let a = tree.doc.get_unrounded_layout(pair[0].into());
                    let b = tree.doc.get_unrounded_layout(pair[1].into());
                    a.location.x == b.location.x && a.location.y + a.size.height <= b.location.y
                }))
                && children.iter().all(|&id| tree.doc.get_node(id).is_some_and(|n|
                    (n.is_anonymous() && n.flags.is_inline_root()
                        || n.element_data().is_some_and(|e|e.name.local.as_ref()=="br"))
                    && n.style.position != taffy::Position::Absolute
                    && n.unrounded_layout.location.y + n.unrounded_layout.size.height <= size.height))
            {
                let cut = if bottom > 0. { (y + top).max(total-y-top) } else { y+top };
                return Some(ColumnCut { id, cut, trim:y+top-cut, resume:Some(first) });
            }
            // A break between two in-flow blocks discards the collapsed
            // adjoining margin. Commit the second origin only after
            // comparing both whole-box alternatives.
            if let &[first, second] = children
                && node.style.size.height.is_auto()
                && let (Some(a), Some(b)) = (tree.doc.get_node(first), tree.doc.get_node(second))
                && a.style.position != taffy::Position::Absolute
                && b.style.position != taffy::Position::Absolute
                && a.flags.is_inline_root() && b.flags.is_inline_root()
                && [first, second].iter().all(|c| !tree.column_styles.contains_key(c))
            {
                let a = a.unrounded_layout;
                let b = b.unrounded_layout;
                let first_end = a.location.y + a.size.height;
                if grid && (a.location.x != b.location.x || b.location.y < first_end) {return None;}
                if clone_edges {
                    let tail = top + size.height - b.location.y;
                    let cut = (y + first_end + bottom).max(total - end + tail);
                    if tail > 0. && cut < end.min(total-y) {
                        return Some(ColumnCut {id,cut,trim:end-cut-tail,resume:Some(second)});
                    }
                    return None;
                }
                // An anonymous cell lays out block siblings. The grid
                // proxy counted positive adjoining margins separately.
                // Collapse their overlap before balancing and consume
                // the remaining margin at the continuation boundary.
                if grid && node.primary_styles().is_some_and(|s|
                    s.clone_display().inside() == style::values::specified::box_::DisplayInside::Table)
                    && a.margin.bottom >= 0. && b.margin.top >= 0.
                    && b.location.y == first_end + a.margin.bottom + b.margin.top
                {
                    let overlap = a.margin.bottom.min(b.margin.top);
                    let resume_y = y + b.location.y - overlap;
                    let cut = (((total-overlap)*32.).ceil()/64.).min(resume_y);
                    if cut >= y + first_end {
                        return Some(ColumnCut {id,cut,trim:overlap,resume:Some(second)});
                    }
                    return None;
                }
                // A grid track keeps its start margin on continuation.
                if grid && b.margin.top > 0. && b.location.y - b.margin.top >= first_end {
                    let cut = y + b.location.y - b.margin.top;
                    if cut.max(total - cut) < end.min(total - y) {
                        return Some(ColumnCut { id, cut, trim:0., resume:Some(second) });
                    }
                    return None;
                }
                // The unfragmented flow sets the initial balance height.
                // Keep the portion of the adjoining margin which fits
                // before the cut and discard the rest on resumption.
                // In print a flow-root (including a clipped auto-height block)
                // can break inside the adjoining margin. Keep the balance
                // quotient in layout units until placement, before trimming.
                let target = if independent && !column_flex && !grid && b.location.y > first_end {
                    (total * 32.).ceil() / 64.
                } else { ideal };
                let cut = target.min(y + b.location.y).max(y + first_end);
                let trim = y + b.location.y - cut;
                if trim >= 0. && first_end > 0. && b.size.height > 0.
                    && b.location.y + b.size.height <= size.height
                    && cut.max(total - cut - trim) < (total - y).min(end)
                {
                    // An interrupted flex item retains the part of its
                    // non-collapsing margin beyond the track boundary.
                    let trim = if column_flex { 0. } else { trim };
                    return Some(ColumnCut { id, cut, trim, resume:Some(second) });
                }
            }
            for &child in children {
                let c = tree.doc.get_node(child)?;
                if c.style.position == taffy::Position::Absolute { return None; }
                let box_ = c.unrounded_layout;
                occupied = occupied.max(box_.location.y + box_.size.height);
            }
        }
        if clone_edges || grid {return None;}
        if top == 0. && node.style.size.height.is_auto() && node.style.min_size.height.is_auto()
            && let Some(&[id0]) = node.layout_children.borrow().as_deref()
            && let Some(item) = tree.doc.get_node(id0)
            && item.unrounded_layout.margin.top > 0. && item.unrounded_layout.location.y == 0.
            && total - y <= end
        { return Some(ColumnCut { id, cut:y, trim:0., resume:None }); }
        // Two equally tall whole-box choices may have different ink
        // extents. Move an overflowing fixed-height line stack to the
        // second column when the following content absorbs its overhang.
        // A definite box with a start inset owns its first child's
        // margin. When both whole-box breaks cost the same, keep the
        // fitting box in flow and let the nested content overflow it.
        // Direct lines can instead use the next column's free space.
        if occupied > size.height && y > 0. && total - y <= end
            && !(total - y == end && top > 0.
                && node.style.size.height.tag() == taffy::CompactLength::LENGTH_TAG
                && let_first_line_stay(tree, id))
            && (occupied <= total - y || node.element_data()?.inline_layout_data.is_some())
            && (!node.style.size.height.is_auto() || !node.style.max_size.height.is_auto())
            && node.style.overflow.y == taffy::Overflow::Visible
        {
            return Some(ColumnCut { id, cut:y, trim:0., resume:None });
        }
        if node.style.size.height.is_auto() && !column_flex && (occupied + bottom == size.height
            || node.style.min_size.height.is_auto() && occupied + bottom < size.height)
            && !node.element_data()?.inline_layout_data.as_ref().is_some_and(|t|t.layout.len()>1) { return None; }
        if occupied + bottom > size.height || y + occupied >= end { return None; }
        let cut = ideal.max(y + occupied).min(end - bottom);
        let mut trim = 0.;
        if top + bottom > 0. && !column_flex && node.style.size.height.is_auto()
            && node.style.max_size.height.is_auto()
            && let Some(minimum) = column_minimum(node.style.min_size.height, node.style.box_sizing, top+bottom)
            && let Some(&[child]) = node.layout_children.borrow().as_deref()
            && let Some(kid) = tree.doc.get_node(child)
            && kid.flags.is_inline_root() && !tree.column_styles.contains_key(&child)
            && let margin = kid.unrounded_layout.margin.bottom
            && margin > 0. && size.height == (occupied + margin + bottom).max(minimum)
        {
            let start_margin = if top == 0. { kid.unrounded_layout.margin.top.max(0.) } else { 0. };
            let content = final_content_end(occupied, margin, cut-y, minimum+start_margin-bottom);
            // Without a remaining minimum there is no reason to
            // balance at a break that would leave just the end edge.
            if content + y <= cut { return None; }
            trim = size.height - (content + bottom);
        }
        let cost = cut.max(total - cut - trim);
        // Respect both adjacent whole-box breaks. Keep an equally good
        // unsplit solution when the boundary is already balanced.
        if cut > y && cut < end && cost < (total - y).min(end) {
            return Some(ColumnCut { id, cut, trim, resume:None });
        }
        return None;
    }
    None
}

// A continuous cut can cross several tracks without a shortage retry.
// Keep the external margins out of the border box and only commit them
// if *every* break lies inside that box (no strut crosses a break).
#[derive(Clone, Copy)]
struct ContinuousRun {
    id: NodeId,
    before: f32,
    after: f32,
    capacity: f32,
    nested: Option<(usize, usize, f32, u32, ColumnBoxSlices)>,
}

fn continuous_run(
    tree: &FulgurLayoutTree<'_>,
    measured: &[(NodeId, Size<f32>)],
    n: u32,
    total: f32,
    limit: f32,
) -> Option<ContinuousRun> {
    let mut start = 0.;
    let mut run = None;
    for &(id, size) in measured {
        let key = usize::from(id);
        let node = tree.doc.get_node(key)?;
        if node.is_anonymous() && node.flags.is_inline_root() {
            start += size.height;
            continue;
        }
        let l = node.unrounded_layout;
        if run.is_some() || node.style.display != taffy::Display::Block
            || node.style.position == taffy::Position::Absolute
            || node.style.size.height.tag() != taffy::CompactLength::LENGTH_TAG
            || node.style.overflow.y != taffy::Overflow::Visible
            || node.flags.is_table_root() || node.is_anonymous()
            || tree.column_styles.contains_key(&key)
            || node.element_data()?.inline_layout_data.is_some()
            || matches!(node.element_data()?.name.local.as_ref(),
                "img"|"svg"|"video"|"input"|"canvas"|"object"|"iframe"|"button"|"hr")
        { return None; }
        let before = l.margin.top;
        let after = l.margin.bottom;
        let mut nested = None;
        let ordinary = n <= 2 && before == 0. && after == 0.;
        if ordinary && (n == 1 || node.children.len() != 1) { return None; }
        let capacity = (((total + before + after) / n as f32) * 64.).ceil() / 64.;
        let first = start + before;
        let last = first + size.height - (n-1) as f32 * capacity;
        if capacity <= 0. || capacity > limit || first < 0.
            || first + l.border.top + l.padding.top >= capacity
            || last <= l.border.bottom + l.padding.bottom || last > capacity
        { return None; }
        // A nested empty unpainted spacer does not obstruct a cut.
        if let [child] = node.children.as_slice() {
            let item = tree.doc.get_node(*child)?;
            let inner = item.unrounded_layout;
            let mut leaf = item;
            if !item.children.is_empty() {
                // The parent's track-width remeasure goes through Blitz's
                // block dispatcher. Reconstruct a nested continuous track at
                // that width, rather than using its unfragmented block height.
                let &[child_id] = item.children.as_slice() else { return None };
                let props = crate::blitz_adapter::extract_multicol_props(item)?;
                let gap = props.column_gap.max(0.);
                let (count,width) = resolve_column_layout(inner.size.width, props.column_count, props.column_width, gap);
                let styles = tree.column_styles.get(child);
                if count < 2 || width <= 0. || !item.style.size.height.is_auto()
                    || !item.style.max_size.height.is_auto() || !item.style.min_size.height.is_auto()
                    || inner.margin != taffy::Rect::zero() || inner.padding != taffy::Rect::zero()
                    || styles.is_some_and(|s| s.rule.is_some() || s.break_inside.is_some())
                { return None; }
                leaf = tree.doc.get_node(child_id)?;
                let l = leaf.unrounded_layout;
                if !leaf.children.is_empty() || !leaf.style.size.width.is_auto()
                    || leaf.style.size.height.tag() != taffy::CompactLength::LENGTH_TAG
                    || l.margin != taffy::Rect::zero() || l.padding != taffy::Rect::zero()
                    || l.border != taffy::Rect::zero() || tree.column_styles.contains_key(&child_id)
                    || leaf.style.position == taffy::Position::Absolute
                    || leaf.style.display != taffy::Display::Block
                { return None; }
                let room = capacity - first - inner.location.y;
                let h = l.size.height;
                let target = (h / count as f32 * 64.).ceil() / 64.;
                if target <= 0. || target > room { return None; }
                let budget = if matches!(styles.and_then(|s|s.fill), Some(crate::column_css::ColumnFill::Auto)) {
                    room.min(h)
                } else { target };
                let used = (h / budget).ceil() as u32;
                if used == 0 || used > count { return None; }
                nested = Some((*child,child_id,width,count,ColumnBoxSlices {
                    before_last_gap: 0.,
                    count:used, stride:width+gap, budget, first_y:0., clone_edges:false,
                    last_height:h - (used-1) as f32 * budget,
                }));
            }
            if ordinary && nested.is_none() { return None; }
            if item.is_anonymous()
                || item.style.display != taffy::Display::Block
                || item.style.position == taffy::Position::Absolute
                || (nested.is_none() && tree.column_styles.contains_key(child))
                || inner.border != taffy::Rect::zero()
                || inner.location.y + inner.size.height > size.height
                || ![item,leaf].iter().all(|n| n.element_data().is_some_and(|e|
                    !matches!(e.name.local.as_ref(),"img"|"svg"|"video"|"input"|"canvas"|"object"|"iframe"|"button"|"hr")
                    && e.inline_layout_data.is_none())
                    && n.primary_styles().is_some_and(|s|
                    s.clone_background_color().resolve_to_absolute(&s.clone_color()).is_transparent()
                    && s.get_background().background_image.0.iter().all(|i|
                        matches!(i, style::values::computed::image::Image::None))
                    && s.get_effects().box_shadow.0.is_empty()))
            { return None; }
        } else if !node.children.is_empty() { return None; }
        run = Some(ContinuousRun { id, before, after, capacity, nested });
    }
    run
}

/// Place `children` into `n` columns of `col_w`, stacking them vertically
/// starting at `y_offset`. `avail_h` is the per-column budget ceiling
/// (for balance / auto fallback); measurement happens inside via Taffy.
///
/// Returns `(placements, geometry)`:
///
/// - `placements` is the `(child, location, size)` triples written back
///   into Taffy's storage by `compute_multicol_layout`.
/// - `geometry` carries the shape this segment contributes to the
///   container's [`MulticolGeometry`]: column width, gap, column count,
///   y-offset, and per-column filled height. The segment's vertical
///   extent (what we used to return as `seg_h`) is recoverable as
///   `geometry.col_heights.iter().copied().fold(0.0, f32::max)`.
#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn layout_column_group(
    tree: &mut FulgurLayoutTree<'_>,
    col_w: f32,
    gap: f32,
    n: u32,
    avail_h: f32,
    fill: crate::column_css::ColumnFill,
    children: &[NodeId],
    y_offset: f32,
    child_inputs: taffy::tree::LayoutInput,
    fixed: bool,
) -> (Vec<(NodeId, Point<f32>, Size<f32>)>, ColumnGroupGeometry) {
    // 1. Measure
    let mut measured: Vec<(NodeId, Size<f32>)> = Vec::with_capacity(children.len());
    for &child in children {
        // A capped auto-height block can still adjoin either child's
        // margin. Carry the edges established in the unconstrained pass
        // into the track measurement before applying the content cap.
        let mut inputs = child_inputs;
        if !fixed && let Some(node) = tree.doc.get_node(usize::from(child))
            && node.style.display == taffy::Display::Block && node.style.size.height.is_auto()
            && !node.style.max_size.height.is_auto()
        {
            let l = node.unrounded_layout;
            inputs.vertical_margins_are_collapsible.start = l.margin.top > 0.
                && l.border.top + l.padding.top == 0.;
            inputs.vertical_margins_are_collapsible.end = l.margin.bottom > 0.
                && l.border.bottom + l.padding.bottom == 0.;
        }
        // Tables shrink to their intrinsic grid width. Supplying the
        // track as a known width would override both this and CSS width.
        if let Some(node) = tree.doc.get_node(usize::from(child))
            && node.style.item_is_table
        {
            inputs.known_dimensions.width = None;
            if node.style.size.width.is_auto() {
                inputs.available_space.width = AvailableSpace::MaxContent;
                let preferred = tree.compute_child_layout(child, taffy::tree::LayoutInput {
                    run_mode: RunMode::ComputeSize, ..inputs
                }).size.width;
                let used = if preferred <= col_w { preferred } else {
                    inputs.available_space.width = AvailableSpace::MinContent;
                    col_w.max(tree.compute_child_layout(child, taffy::tree::LayoutInput {
                        run_mode: RunMode::ComputeSize, ..inputs
                    }).size.width)
                };
                inputs.known_dimensions.width = Some(used);
                inputs.available_space.width = AvailableSpace::Definite(col_w);
            }
        }
        let output = tree.compute_child_layout(child, inputs);
        let mut size = output.size;
        let mut rebase = None;
        // On a fresh track a collapsed start margin is discarded.
        // The paragraph's own extent survives, even under a fixed cap.
        if fixed && let Some(node) = tree.doc.get_node(usize::from(child))
            && node.style.display == taffy::Display::Block && !node.flags.is_table_root()
            && node.style.overflow.y == taffy::Overflow::Visible
            && node.primary_styles().is_some_and(|s| s.clone_display().inside() == style::values::specified::box_::DisplayInside::Flow)
            && let l = node.unrounded_layout
            && l.border.top + l.padding.top == 0. && l.padding.bottom > 0.
            && let Some(id) = { node.layout_children.borrow().as_deref().and_then(|v| if let &[id] = v {Some(id)} else {None}) }
            && let Some(kid) = tree.doc.get_node(id)
            && kid.flags.is_inline_root() && kid.style.position != taffy::Position::Absolute
            && let mut line = kid.unrounded_layout
            && line.margin.top > 0. && line.location.y == line.margin.top
            && line.size.height <= avail_h
        {
            line.location.y = 0.;
            rebase = Some((id,line));
        }
        if !fixed && (tree.column_styles.get(&usize::from(child)).is_some_and(|s|
                matches!(s.break_inside, Some(crate::draw_primitives::BreakInside::Avoid)))
            || tree.doc.get_node(usize::from(child)).is_some_and(|n|
                n.style.min_size.height.is_auto() && n.style.max_size.height.is_auto()
                && n.layout_children.borrow().as_deref().is_some_and(|ids|ids.len()==1)
                && !n.flags.is_table_root() && !n.is_anonymous()
                && n.primary_styles().is_some_and(|s|s.clone_display().inside() == style::values::specified::box_::DisplayInside::Flow)))
            && let Some(node) = tree.doc.get_node(usize::from(child))
            && node.style.display == taffy::Display::Block && node.style.size.height.is_auto()
            && node.style.overflow.y == taffy::Overflow::Visible
            && let Some(ids) = node.layout_children.borrow().as_deref()
            && let (Some(&first), Some(&last)) = (ids.first(),ids.last())
            && let (Some(a),Some(b))=(tree.doc.get_node(first),tree.doc.get_node(last))
            && a.flags.is_inline_root() && b.flags.is_inline_root()
        {
            let l=node.unrounded_layout;
            if l.border.bottom + l.padding.bottom == 0. {
                let end = b.unrounded_layout.location.y + b.unrounded_layout.size.height;
                if size.height-end == b.unrounded_layout.margin.bottom && end>0. {size.height=end;}
            }
            if l.border.top + l.padding.top == 0. && a.unrounded_layout.location.y == a.unrounded_layout.margin.top {
                let trim = a.unrounded_layout.margin.top.max(0.).min(size.height);
                size.height -= trim;
                if first == last && trim > 0. {
                    let mut inner = a.unrounded_layout;
                    inner.location.y -= trim;
                    rebase = Some((first,inner));
                }
            }
        }
        if let Some((id,l)) = rebase { tree.set_unrounded_layout(id.into(), &l); }
        measured.push((child, size));
    }

    // 2. Budget selection — `column-fill: balance` (the default) searches
    //    for the smallest budget that fits all children in `n` columns,
    //    so the tallest column's height is minimised. `column-fill: auto`
    //    (CSS Multi-column Level 1 §6.1) instead greedily fills columns
    //    top-to-bottom up to `avail_h`, leaving trailing columns empty
    //    when content fits in fewer than `n`.
    let total_h: f32 = measured.iter().map(|(_, s)| s.height).sum();
    let continuous = if !fixed && matches!(fill, crate::column_css::ColumnFill::Balance) {
        continuous_run(tree, &measured, n, total_h, avail_h)
    } else { None };
    let split = if continuous.is_none() && !fixed && n == 2 && matches!(fill, crate::column_css::ColumnFill::Balance)
        && total_h.is_finite() && total_h > 0. && measured.len() > 1
    {
        balanced_tail(tree, &measured, total_h)
            .filter(|c| c.cut.max(total_h - c.cut - c.trim) <= avail_h)
    } else { None };
    let budget = match fill {
        crate::column_css::ColumnFill::Auto => avail_h,
        crate::column_css::ColumnFill::Balance if continuous.is_some() => continuous.unwrap().capacity,
        crate::column_css::ColumnFill::Balance if split.is_some() => {
            let c = split.unwrap();
            c.cut.max(total_h - c.cut - c.trim)
        },
        crate::column_css::ColumnFill::Balance => {
            if total_h <= 0.0 {
                0.0
            } else if total_h >= avail_h * n as f32 {
                avail_h
            } else {
                balance_budget(&measured, n, avail_h, total_h)
            }
        }
    };

    // 3. Build the distribution work list. Each measured child becomes
    //    either a single `Atomic` item (regular block / replaced / inline-
    //    root that fits within the per-column budget) or a sequence of
    //    `InlineRootSlice` items — one per non-empty column receiving lines
    //    from a sliced inline-root paragraph (Case B in
    //    `docs/plans/2026-05-03-multicol-inline-root-split.md`).
    //
    //    The pre-flight probe (commit 0c2c762) confirmed
    //    `compute_child_layout(child, known_dimensions = col_w)` already
    //    re-breaks parley to col_w during the measure step, so per-line
    //    heights read from `inline_layout_data` reflect the column-width
    //    wrap and don't need a manual `break_all_lines`.
    let n = if fixed {
        overflow_columns(n, budget, measured.iter().map(|(_,size)| size.height))
    } else { n };
    enum DistItem {
        Atomic {
            id: NodeId,
            size: Size<f32>,
        },
        InlineRootSlice {
            source_id: NodeId,
            line_range: std::ops::Range<usize>,
            size: Size<f32>,
        },
    }

    let mut items: Vec<DistItem> = Vec::with_capacity(measured.len());
    // fulgur-6q5 Fix 3: pre-slicing assumed every InlineRootSlice
    // sequence started in a fresh column (col_y = 0). When earlier
    // atomic siblings have already consumed `virt_col_y > 0` of the
    // current column, the slicer's per-column budgets no longer match
    // what the distribute loop will actually grant — the first slice
    // could be bumped to col 1, then two slices end up in the same
    // output column, and the per-column `by_col` collector clobbers
    // earlier ones. Track a virtual cursor that mirrors the distribute
    // loop's column-advance rule, and feed the slicer the accurate
    // (first_col_remainder, remaining_cols) pair.
    let mut virt_col_idx: u32 = 0;
    let mut virt_col_y: f32 = 0.0;
    for (id, size) in &measured {
        let id_u: usize = (*id).into();
        // Borrow the post-measure parley layout only for plain paragraph
        // children. The Case B materialiser reconstructs glyph runs, not
        // arbitrary block boxes, so generic inline-root blocks must remain
        // atomic to preserve padding/overflow/outline/background semantics.
        let inline_root_layout = tree
            .doc
            .get_node(id_u)
            .filter(|n| n.flags.is_inline_root())
            .and_then(|n| n.element_data())
            .filter(|e| e.name.local.as_ref() == "p")
            .and_then(|e| e.inline_layout_data.as_ref())
            .map(|tl| &tl.layout);

        match inline_root_layout {
            // fulgur-6q5 Fix 2: also gate on `parley_layout_is_glyph_run_only` —
            // splitting a paragraph that contains inline images / inline-blocks
            // would silently drop those items at convert time
            // (`shape_paragraph_glyph_runs` reconstructs `GlyphRun`s only).
            // Fall through to atomic placement instead so the paragraph
            // renders intact in column 0.
            Some(layout) if size.height > budget && parley_layout_is_glyph_run_only(layout) => {
                let line_heights = crate::blitz_adapter::parley_line_heights(layout);
                let first_remainder = (budget - virt_col_y).max(0.0);
                let remaining_cols = n.saturating_sub(virt_col_idx);
                let slices = slice_lines_with_first_col_remainder(
                    &line_heights,
                    first_remainder,
                    budget,
                    remaining_cols,
                );
                // Track the last non-empty slice's offset within
                // `slices` (= relative column index from `virt_col_idx`)
                // and its consumed height, so we can advance the virtual
                // cursor to mirror the distribute loop's actual landing
                // point for the next sibling.
                let mut last_non_empty_col_offset: Option<usize> = None;
                let mut last_non_empty_height: f32 = 0.0;
                for (offset, (line_range, slice_h)) in slices.iter().enumerate() {
                    if !line_range.is_empty() {
                        items.push(DistItem::InlineRootSlice {
                            source_id: *id,
                            line_range: line_range.clone(),
                            size: Size {
                                width: col_w,
                                height: *slice_h,
                            },
                        });
                        last_non_empty_col_offset = Some(offset);
                        last_non_empty_height = *slice_h;
                    }
                }
                match last_non_empty_col_offset {
                    Some(offset) => {
                        if offset == 0 {
                            // Landed in the same column the cursor was
                            // already in; accumulate height.
                            virt_col_y += last_non_empty_height;
                        } else {
                            // Advanced to a fresh column; restart at
                            // that slice's height.
                            virt_col_idx += offset as u32;
                            virt_col_y = last_non_empty_height;
                        }
                    }
                    None => {
                        // No non-empty slices placed (degenerate: empty
                        // inline-root). Cursor stays put.
                    }
                }
            }
            _ => {
                // Atomic — mirror the distribute loop's column-advance
                // check on the virtual cursor so subsequent slicing
                // decisions see the right "remaining" state.
                if virt_col_y > 0.0 && virt_col_idx + 1 < n && (virt_col_y + size.height > budget
                    || split.is_some_and(|c| c.id == *id && c.cut == virt_col_y && virt_col_idx == 0)) {
                    virt_col_idx += 1;
                    virt_col_y = 0.0;
                }
                items.push(DistItem::Atomic {
                    id: *id,
                    size: *size,
                });
                virt_col_y += size.height;
            }
        }
    }

    // 4. Distribute
    let mut placements: Vec<(NodeId, Point<f32>, Size<f32>)> = Vec::with_capacity(items.len());
    // Per-source accumulated slice metadata. `BTreeMap` (not `HashMap`)
    // keeps iteration order deterministic — `paragraph_splits` flows into
    // PDF byte order downstream.
    let mut placed_slices: BTreeMap<usize, Vec<ColumnLineSlice>> = BTreeMap::new();
    let mut physical_columns = n;
    let mut col_idx: u32 = 0;
    let mut col_y: f32 = 0.0;
    let mut box_slices = Vec::new();
    let limit = if fixed { crate::MAX_COLUMN_COUNT } else { n };
    for item in &items {
        let size = match item {
            DistItem::Atomic { size, .. } => *size,
            DistItem::InlineRootSlice { size, .. } => *size,
        };

        if let Some(run) = continuous
            && let DistItem::Atomic { id, .. } = item && *id == run.id
        {
            if let Some((inner,leaf,width,count,parts)) = run.nested {
                let mut l = tree.doc.get_unrounded_layout(inner.into());
                l.size.height = parts.budget;
                tree.set_unrounded_layout(inner.into(), &l);
                let mut child = tree.doc.get_unrounded_layout(leaf.into());
                child.size.width = width;
                tree.set_unrounded_layout(leaf.into(), &child);
                if let Some(group) = tree.geometry.get_mut(&inner).and_then(|g|g.groups.first_mut()) {
                    group.col_w = child.size.width.as_px();
                    group.n = count;
                    group.col_heights = vec![0_f32.as_px(); count as usize];
                    for (slot,(_,_,h)) in group.col_heights.iter_mut().zip(parts.parts()) { *slot = h.as_px(); }
                    group.box_slices = vec![(leaf,parts)];
                }
            }
            let first_y = col_y + run.before;
            let last_height = first_y + size.height - (n-1) as f32 * budget;
            placements.push((*id, Point { x: 0., y: y_offset + first_y }, size));
            if n > 1 {
                box_slices.push((usize::from(*id), ColumnBoxSlices {
                    before_last_gap: 0.,
                    clone_edges: false, count: n, stride: col_w + gap, budget, first_y, last_height,
                }));
            }
            col_idx = n-1;
            col_y = last_height + run.after;
            continue;
        }
        if let Some(ColumnCut { id:source, cut, trim, resume }) = split
            && let DistItem::Atomic { id, .. } = item
            && *id == source && col_idx == 0 && col_y < cut && col_y + size.height - trim > cut
        {
            let tail = col_y + size.height - cut - trim;
            let clone_edges = tree.column_styles.get(&usize::from(source)).is_some_and(|s|s.clone_decoration == Some(true));
            if let Some(node) = tree.doc.get_node(usize::from(source))
                && let Some(inline) = node.element_data().and_then(|e|e.inline_layout_data.as_ref())
                && inline.layout.len() > 0
            {
                let l = node.unrounded_layout;
                let x = l.border.left + l.padding.left;
                let y = col_y + l.border.top + l.padding.top;
                let lines = inline.layout.len();
                let mut parts = Vec::new();
                let mut height = inline.layout.height();
                let mut first_end = lines;
                if lines > 1 && y + height >= cut && !clone_edges
                    && let Some(last) = inline.layout.lines().last()
                    && y + last.metrics().min_coord == cut + trim
                {
                    first_end -= 1;
                    height = last.metrics().min_coord;
                }
                parts.push(ColumnLineSlice {
                    line_range: 0..first_end,
                    origin: Point { x:x.as_px(), y:y.as_px() },
                    size: Size { width:size.width.as_px(), height:height.as_px() },
                });
                if first_end < lines {
                    parts.push(ColumnLineSlice {
                        line_range:first_end..lines,
                        origin:Point {x:(col_w + gap + x).as_px(),y:0_f32.as_px()},
                        size:Size {width:size.width.as_px(),height:(inline.layout.height()-height).as_px()},
                    });
                }
                placed_slices.insert(usize::from(source), parts);
            }
            if let Some(next) = resume {
                let list = tree.doc.get_node(usize::from(source))
                    .and_then(|n|n.layout_children.borrow().clone()).unwrap_or_default();
                let outer = tree.doc.get_unrounded_layout(source);
                let shift = tree.doc.get_unrounded_layout(next.into()).location.y + col_y
                    - if clone_edges {outer.border.top + outer.padding.top}
                      else if tree.doc.get_node(usize::from(source)).is_some_and(|n|
                          n.style.display == taffy::Display::Flex) {
                          (tree.doc.get_unrounded_layout(next.into()).location.y + col_y - cut).max(0.)
                      }
                      else if tree.doc.get_node(usize::from(source)).is_some_and(|n|n.primary_styles().is_some_and(|s|s.clone_display().inside() == style::values::specified::box_::DisplayInside::Grid)) {
                          tree.doc.get_unrounded_layout(next.into()).margin.top.max(0.)
                      } else {0.};
                for id in list.into_iter().skip_while(|&id|id!=next) {
                    let mut l = tree.doc.get_unrounded_layout(id.into());
                    l.location.x += col_w + gap;
                    l.location.y -= shift;
                    tree.set_unrounded_layout(id.into(), &l);
                }
            }
            placements.push((*id, Point { x: 0., y: y_offset + col_y }, size));
            box_slices.push((usize::from(*id), ColumnBoxSlices {
                before_last_gap: 0.,
                clone_edges, count: 2, stride: col_w + gap, budget: cut, first_y: col_y, last_height: tail,
            }));
            col_idx = 1;
            col_y = tail;
            continue;
        }
        if fixed && col_y > 0. && col_y < budget && col_y + size.height > budget
            && let DistItem::Atomic { id, .. } = item
            && let Some((tracks,tail)) = continue_column_stack(
                tree, *id, col_y, budget, col_w + gap, limit - col_idx)
        {
            let stride = col_w + gap;
            placements.push((*id, Point { x: col_idx as f32 * stride, y: y_offset + col_y }, size));
            box_slices.push((usize::from(*id), ColumnBoxSlices {
                before_last_gap: 0.,
                clone_edges: false, count: tracks + 1, stride, budget, first_y: col_y, last_height: tail,
            }));
            col_idx += tracks;
            col_y = tail;
            continue;
        }
        // A definite empty flow may use the space above a column break
        // when the leading decoration fits. No text or painted descendant
        // may be stranded in the partial fragment.
        if fixed && col_y > 0. && col_y < budget && col_y + size.height > budget
            && let DistItem::Atomic { id, .. } = item
            && let Some(node) = tree.doc.get_node(usize::from(*id))
            && (node.style.size.height.tag() == taffy::CompactLength::LENGTH_TAG
                // Validate descendants below for both definite sizes and
                // minima. A plain in-flow spacer can cross the break.
                || (node.style.size.height.is_auto()
                    && node.style.min_size.height.tag() == taffy::CompactLength::LENGTH_TAG))
            && node.style.display == taffy::Display::Block && !node.flags.is_table_root()
            && node.style.overflow.y == taffy::Overflow::Visible
            && node.style.position != taffy::Position::Absolute
            && node.element_data().is_some_and(|e| e.inline_layout_data.is_none() &&
                !matches!(e.name.local.as_ref(), "img"|"video"|"canvas"|"input"|"svg"|"iframe"|"object"|"button"|"hr"))
            && tree.column_styles.get(&usize::from(*id)).is_none_or(|s|
                s.clone_decoration != Some(true) &&
                !matches!(s.break_inside, Some(crate::draw_primitives::BreakInside::Avoid)))
        {
            let l = node.unrounded_layout;
            let top = l.padding.top + l.border.top;
            let bottom = l.padding.bottom + l.border.bottom;
            let empty = match node.children.as_slice() {
                [] => true,
                &[kid] => tree.doc.get_node(kid).is_some_and(|c|
                    c.children.is_empty() && c.style.display == taffy::Display::Block
                    && c.style.position != taffy::Position::Absolute
                    && (!node.style.size.height.is_auto() || (
                        c.unrounded_layout.location.y >= top
                        && c.unrounded_layout.location.y + c.unrounded_layout.padding.top + col_y < budget
                        && c.unrounded_layout.location.y + c.unrounded_layout.size.height + bottom <= size.height
                        && !tree.column_styles.contains_key(&kid)
                        && c.style.size.height.tag() == taffy::CompactLength::LENGTH_TAG
                        && c.element_data().is_some_and(|e| !matches!(e.name.local.as_ref(),
                            "img"|"video"|"canvas"|"input"|"svg"|"iframe"|"object"|"button"|"hr"))
                    ))
                    && c.unrounded_layout.border == taffy::Rect::zero()
                    && c.unrounded_layout.size.height + top + bottom <= size.height
                    && c.primary_styles().is_some_and(|s|
                        (s.clone_background_color().resolve_to_absolute(&s.clone_color()).is_transparent()
                            || node.style.size.height.is_auto() && c.unrounded_layout.padding == taffy::Rect::zero())
                        && s.get_background().background_image.0.iter().all(|i|
                            matches!(i, style::values::computed::image::Image::None))
                        && s.get_effects().box_shadow.0.is_empty())),
                _ => false,
            };
            let count = ((col_y + size.height) / budget).ceil() as u32;
            // A sliced leading edge may occupy the whole remaining strip.
            // A descendant still needs its own legal break opportunity.
            if empty && (col_y + top < budget || (node.children.is_empty() && col_y + top == budget))
                && count > 1 && count <= limit - col_idx {
                let stride = col_w + gap;
                // A short tail cannot consume only part of the end
                // decoration. Finish the previous slice before the edge.
                let mut tail = col_y + size.height - (count - 1) as f32 * budget;
                let mut before_last_gap = 0.;
                if tail < bottom && (node.style.size.height.is_auto() || tail < l.padding.bottom) {
                    before_last_gap = bottom - tail;
                    tail = bottom;
                }
                // A solid background on a child spanning the break
                // needs its own pieces relative to the child's origin.
                if let &[kid] = node.children.as_slice()
                    && let Some(c) = tree.doc.get_node(kid)
                    && c.primary_styles().is_some_and(|s|
                        !s.clone_background_color().resolve_to_absolute(&s.clone_color()).is_transparent())
                {
                    let first_y = col_y + c.unrounded_layout.location.y;
                    let end = first_y + c.unrounded_layout.size.height;
                    let pieces = (end/budget).ceil() as u32;
                    if pieces > 1 {
                        box_slices.push((kid, ColumnBoxSlices {
                            before_last_gap: 0., clone_edges: false, count:pieces, stride, budget, first_y,
                            last_height:end - (pieces-1) as f32 * budget,
                        }));
                    }
                }
                placements.push((*id, Point { x: col_idx as f32 * stride, y: y_offset + col_y }, size));
                box_slices.push((usize::from(*id), ColumnBoxSlices {
                    before_last_gap,
                    clone_edges: false, count, stride, budget, first_y: col_y, last_height: tail,
                }));
                col_idx += count - 1;
                col_y = tail;
                continue;
            }
        }
        // Same column-advance check used for atomic children today.
        // An empty unpainted spacer can fragment through its content.
        // Keep the top and bottom decorations intact on opposite tracks.
        if fixed && col_y > 0. && col_y + size.height > budget
            && size.height <= budget && col_idx + 1 < limit
            && let DistItem::Atomic { id, .. } = item
            && let Some(node) = tree.doc.get_node(usize::from(*id))
            && let [child] = node.children.as_slice()
            && let Some(spacer) = tree.doc.get_node(*child)
            && !node.style.item_is_table
            && spacer.children.is_empty() && spacer.unrounded_layout.size.height > 0.
            && node.style.display == taffy::Display::Block
            && tree.column_styles.get(&usize::from(*id)).is_none_or(|s|
                !matches!(s.break_inside, Some(crate::draw_primitives::BreakInside::Avoid)))
        {
            let l = node.unrounded_layout;
            let clone_edges = tree.column_styles.get(&usize::from(*id))
                .is_some_and(|s|s.clone_decoration == Some(true));
            let repeated = if clone_edges { l.padding.top + l.border.top + l.padding.bottom + l.border.bottom } else { 0. };
            let tail = col_y + size.height + repeated - budget;
            if col_y + (l.padding.top + l.border.top).max(repeated) < budget && tail <= budget
                && tail >= l.padding.bottom + l.border.bottom
            {
                let stride = col_w + gap;
                placements.push((*id, Point { x: col_idx as f32 * stride, y: y_offset + col_y }, size));
                box_slices.push((usize::from(*id), ColumnBoxSlices {
                    before_last_gap: 0.,
                    clone_edges, count: 2, stride, budget, first_y: col_y, last_height: tail,
                }));
                col_idx += 1;
                col_y = tail;
                continue;
            }
        }
        // A legal break between in-flow paragraphs can use a partial
        // first column. Require a fitting first child and a second
        // that needs a continuation before committing any positions.
        let partial = fixed && col_y > 0. && col_y < budget && col_y + size.height > budget
            && col_idx + 1 < limit && matches!(item, DistItem::Atomic { id, .. } if
                can_start_paragraphs(tree, *id, budget - col_y, budget));
        let move_whole = col_idx == 0 && matches!(item, DistItem::Atomic { id, .. }
            if split.is_some_and(|c| c.id == *id && c.cut == col_y));
        if move_whole && split.is_some_and(|c| c.trim == 0.) && let Some(child) = split.and_then(|c| c.resume) {
            let mut layout = tree.doc.get_unrounded_layout(child.into());
            let shift = layout.location.y;
            layout.location.y = 0.;
            tree.set_unrounded_layout(child.into(), &layout);
            if shift > 0. && let DistItem::Atomic {id,..} = item
                && let Some(ids) = tree.doc.get_node(usize::from(*id)).and_then(|n|n.layout_children.borrow().clone())
            {
                for &kid in ids.iter().skip(1) {
                    let mut l = tree.doc.get_unrounded_layout(kid.into());
                    l.location.y -= shift;
                    tree.set_unrounded_layout(kid.into(),&l);
                }
            }
        }
        if !partial && col_y > 0.0 && (col_y + size.height > budget || move_whole) && col_idx + 1 < limit {
            col_idx += 1;
            col_y = 0.0;
        }

        let col_x = (col_idx as f32 * (col_w + gap) * 64.).round() / 64.;
        let location = Point {
            x: col_x,
            y: y_offset + col_y,
        };

        match item {
            DistItem::Atomic { id, .. } => {
                placements.push((*id, location, size));
                if fixed && (partial || size.height > budget || (col_y == 0. && tree.doc.get_node(usize::from(*id))
                    .is_some_and(|n| (!n.style.size.height.is_auto() || !n.style.max_size.height.is_auto()) && n.flags.is_inline_root())))
                {
                    let cloned = tree.column_styles.get(&usize::from(*id))
                    .is_some_and(|s| s.clone_decoration == Some(true))
                    && tree.doc.get_node(usize::from(*id)).is_some_and(|n|
                        n.style.display == taffy::Display::Block && n.style.size.height.is_auto());
                    let mut before_last_gap = 0.;
                    if let Some((last, used)) = fragment_column_child(
                        tree, *id, budget, col_w+gap, col_idx, if partial { col_y } else { 0. },
                        cloned, &mut placed_slices, &mut physical_columns, &mut before_last_gap)
                    {
                        if last > col_idx {
                            box_slices.push((usize::from(*id), ColumnBoxSlices {
                                before_last_gap,
                                clone_edges: cloned,
                                count: last - col_idx + 1, stride: col_w + gap,
                                first_y: col_y, budget, last_height: used,
                            }));
                        }
                        col_idx = last;
                        col_y = used;
                        continue;
                    }
                }
            }
            DistItem::InlineRootSlice {
                source_id,
                line_range,
                ..
            } => {
                // Only the first slice owns the Taffy `set_unrounded_layout`
                // write — that's what surrounding siblings position
                // against. Later slices feed `paragraph_splits` only.
                let id_u: usize = (*source_id).into();
                let entry = placed_slices.entry(id_u).or_default();
                if entry.is_empty() {
                    placements.push((*source_id, location, size));
                }
                entry.push(ColumnLineSlice {
                    line_range: line_range.clone(),
                    // Slice origin in the *content-box frame* — same
                    // convention used for `col_heights` (relative to
                    // `y_offset`). The container-level border-box shift
                    // applied in `compute_multicol_layout` updates these
                    // alongside the rest of the geometry.
                    origin: Point {
                        x: col_x.as_px(),
                        y: col_y.as_px(),
                    },
                    size: taffy::Size {
                        width: size.width.as_px(),
                        height: size.height.as_px(),
                    },
                });
            }
        }

        col_y += size.height;
    }

    // 5. Per-column filled heights — bottom-most placement per column,
    //    relative to y_offset. Empty columns stay at 0.0.
    //
    //    We recover each placement's column index by inverting the
    //    `col_x = col_idx * (col_w + gap)` formula from step 4. The stride
    //    `col_w + gap` is non-zero for any real multicol container (both
    //    `col_w` and `gap` are `>= 0.0`, and `col_w == 0 && gap == 0`
    //    indicates a degenerate container where the column index doesn't
    //    meaningfully differ across placements anyway). The guard below
    //    protects against a divide-by-zero; `round()` tolerates float
    //    accumulation from the multiplication in step 4.
    let n = physical_columns.max(col_idx + 1);
    let stride = col_w + gap;
    let resolve_col_idx = |x: f32| -> usize {
        if stride > 0.0 {
            let raw = (x / stride).round();
            if raw.is_finite() && raw >= 0.0 {
                (raw as u32).min(n.saturating_sub(1)) as usize
            } else {
                0
            }
        } else {
            0
        }
    };
    let mut col_heights: Vec<f32> = vec![0.0_f32; n as usize];
    for (key, loc, sz) in &placements {
        let idx = resolve_col_idx(loc.x);
        let mut bottom = (loc.y - y_offset) + sz.height;
        if idx > 0 && split.is_some_and(|c| c.id == *key && c.resume.is_none())
            && box_slices.is_empty()
            && let Some(item) = tree.doc.get_node(usize::from(*key))
            && let Some(inline) = item.element_data().and_then(|el| el.inline_layout_data.as_ref())
        {
            let l=item.unrounded_layout;
            bottom=bottom.max(loc.y-y_offset + l.border.top+l.padding.top+inline.layout.height());
        }
        if bottom > col_heights[idx] {
            col_heights[idx] = bottom;
        }
    }
    if let Some(ColumnCut { cut, trim, .. }) = split && !box_slices.is_empty() {
        col_heights[0] = cut;
        col_heights[1] = total_h - cut - trim;
    }
    if let Some(run) = continuous {
        col_heights.fill(budget);
        col_heights[n as usize - 1] = total_h + run.before + run.after - (n-1) as f32 * budget;
    }
    // Augment with later-column slices that don't appear in `placements`
    // (only the first slice of each split paragraph is written back to
    // Taffy storage).
    for slices in placed_slices.values() {
        for slice in slices.iter().skip(1) {
            let idx = resolve_col_idx(slice.origin.x.to_f32());
            let bottom = (slice.origin.y + slice.size.height).to_f32();
            if bottom > col_heights[idx] {
                col_heights[idx] = bottom;
            }
        }
    }
    // Guard against negative accumulation (should be unreachable given
    // `y_offset` is the segment's top and placements live at or below it,
    // but the clamp keeps the invariant `col_heights[i] >= 0.0` explicit).
    for h in col_heights.iter_mut() {
        if *h < 0.0 {
            *h = 0.0;
        }
    }

    // 6. Build `paragraph_splits` from the per-source slice accumulator.
    //    Each entry's `column_slices` length equals `n`, with empty
    //    `ColumnLineSlice` placeholders for unused columns so downstream
    //    consumers can index by column position without bounds juggling.
    let paragraph_splits: Vec<ParagraphSplitEntry> = placed_slices
        .into_iter()
        .map(|(source_id, mut slices)| {
            let mut by_col: Vec<Option<ColumnLineSlice>> = (0..n).map(|_| None).collect();
            for slice in slices.drain(..) {
                let idx = resolve_col_idx(slice.origin.x.to_f32());
                by_col[idx] = Some(slice);
            }
            let column_slices: Vec<ColumnLineSlice> =
                by_col.into_iter().map(|s| s.unwrap_or_default()).collect();
            debug_assert_eq!(column_slices.len(), n as usize);
            ParagraphSplitEntry {
                source_node_id: source_id,
                column_slices,
            }
        })
        .collect();

    let geometry = ColumnGroupGeometry {
        // `x_offset` / `y_offset` here are in the container's *content-box*
        // frame; `compute_multicol_layout` shifts them into the border-box
        // frame after every segment is placed (see the inset loop that runs
        // over `group_geometries` in that function).
        x_offset: 0.0_f32.as_px(),
        y_offset: y_offset.as_px(),
        col_w: col_w.as_px(),
        gap: gap.as_px(),
        n,
        col_heights: col_heights
            .iter()
            .copied()
            .map(crate::units::F32Units::as_px)
            .collect(),
        box_slices,
        paragraph_splits,
    };

    (placements, geometry)
}

/// Distribute `line_heights` (per-line total height in CSS px) across
/// `n` columns of `budget` height each.
///
/// Returns one `(line_range, slice_height)` pair per column; ranges are
/// half-open against the input slice index space.
///
/// Greedy fill semantics:
/// - Each column receives lines starting at the previous column's end.
/// - When the next line would push the column over `budget`, advance to
///   the next column.
/// - Exception: a column always receives at least one line even when
///   that line alone exceeds `budget` (CSS monolithic-line rule —
///   otherwise we loop forever and never make progress).
/// - When the column count is exhausted before all lines are placed,
///   the final column absorbs every remaining line. This violates the
///   per-column budget but never silently drops content; the caller
///   ensures the budget is `>= avail_h / n` so this branch fires only on
///   pathological inputs where the multicol container itself overflows
///   the page (handled elsewhere).
fn slice_lines_by_budget(
    line_heights: &[f32],
    budget: f32,
    n: u32,
) -> Vec<(std::ops::Range<usize>, f32)> {
    let n = n.max(1) as usize;
    let mut out = Vec::with_capacity(n);
    let mut start = 0_usize;
    for col in 0..n {
        let mut consumed = 0.0_f32;
        let mut end = start;
        let last_col = col == n - 1;
        while end < line_heights.len() {
            let h = line_heights[end];
            let line_count = end - start;
            // First line in this column always fits (monolithic-line rule).
            // Otherwise stop when adding this line would overflow,
            // unless we are the final column (absorb remainder).
            if line_count > 0 && consumed + h > budget && !last_col {
                break;
            }
            consumed += h;
            end += 1;
        }
        out.push((start..end, consumed));
        start = end;
    }
    out
}

/// fulgur-6q5 Fix 3: variant of [`slice_lines_by_budget`] that
/// distributes lines into a sequence of columns where the first column
/// has a smaller-than-`full_budget` remainder (because earlier siblings
/// already consumed part of it). The non-first columns continue to use
/// `full_budget`.
///
/// Returns one `(line_range, slice_height)` pair per *remaining* column
/// (i.e. the slice has length `remaining_cols`).
///
/// The first column's budget is `first_col_remainder`, which may be
/// zero or negative — in that case the first column produces an empty
/// range (no line forced in, since the column has no room) unless it's
/// also the only / last remaining column. All subsequent columns use
/// `full_budget`. The same monolithic-line rule (first non-skipped line
/// always fits) and "last column absorbs overflow" rule from
/// [`slice_lines_by_budget`] apply.
fn slice_lines_with_first_col_remainder(
    line_heights: &[f32],
    first_col_remainder: f32,
    full_budget: f32,
    remaining_cols: u32,
) -> Vec<(std::ops::Range<usize>, f32)> {
    let n = remaining_cols.max(1) as usize;
    let mut out = Vec::with_capacity(n);
    let mut start = 0_usize;
    for col in 0..n {
        let mut consumed = 0.0_f32;
        let mut end = start;
        let last_col = col == n - 1;
        let this_budget = if col == 0 {
            first_col_remainder.max(0.0)
        } else {
            full_budget
        };
        // First column with zero remainder: emit an empty slice so the
        // existing column carries no extra lines, and let the next
        // column take its first line at full budget. Skip this guard
        // for the last column to keep the "absorb remainder" rule.
        if this_budget <= 0.0 && !last_col {
            out.push((start..start, 0.0));
            continue;
        }
        while end < line_heights.len() {
            let h = line_heights[end];
            let line_count = end - start;
            // First line in this column always fits (monolithic-line rule).
            // Otherwise stop when adding this line would overflow,
            // unless we are the final column (absorb remainder).
            if line_count > 0 && consumed + h > this_budget && !last_col {
                break;
            }
            consumed += h;
            end += 1;
        }
        out.push((start..end, consumed));
        start = end;
    }
    out
}

/// fulgur-6q5 Fix 2: returns true when every line of `layout` contains
/// only `GlyphRun` items (no `InlineBox`).
///
/// `convert_multicol_paragraph_slices`'s materialiser
/// (`shape_paragraph_glyph_runs`) only reconstructs `GlyphRun`s when
/// turning `ParagraphSplitEntry` into `ParagraphSlice` — inline-image /
/// inline-block content would be silently dropped at slice render
/// time. Both layout-side split detectors (`layout_column_group` Case
/// B and `layout_self_inline_root_container` Case A) gate split
/// generation on this predicate so paragraphs the convert pass cannot
/// faithfully reproduce fall back to atomic placement (whole paragraph
/// in column 0). Until inline-box reconstruction lands in the convert
/// path, the fallback is a strict improvement over silent data loss.
fn parley_layout_is_glyph_run_only(layout: &parley::Layout<blitz_dom::node::TextBrush>) -> bool {
    for line in layout.lines() {
        for item in line.items() {
            match item {
                parley::PositionedLayoutItem::GlyphRun(_) => continue,
                parley::PositionedLayoutItem::InlineBox(_) => return false,
            }
        }
    }
    true
}

/// Linear search for the smallest per-column budget (starting from `total / n`
/// and growing in `avail_h / 20` increments) that fits all children in `n`
/// columns with no overflow. Bounded to ≤ 20 iterations.
fn balance_budget(measured: &[(NodeId, Size<f32>)], n: u32, avail_h: f32, total_h: f32) -> f32 {
    let ideal = (total_h / n as f32).ceil().max(1.0);
    // For two tracks the best whole-box cut is adjacent to the
    // halfway point. An unbounded available height has no usable
    // increment, so the old step search could stack everything.
    if n == 2 && measured.len() > 1 {
        let mut prefix = 0.;
        for (_, size) in measured {
            let next = prefix + size.height;
            if next >= total_h * 0.5 {
                return next.min(total_h - prefix).max(ideal).min(avail_h);
            }
            prefix = next;
        }
    }
    let step = (avail_h / 20.0).max(1.0);
    let mut budget = ideal;
    while budget <= avail_h {
        if fits_in_n_columns(measured, n, budget) {
            return budget;
        }
        budget += step;
    }
    avail_h
}

/// Greedy pack: returns true when all children fit into `n` columns of the
/// given per-column budget. Mirrors the placement loop in
/// `compute_multicol_layout` but without writing back.
fn fits_in_n_columns(measured: &[(NodeId, Size<f32>)], n: u32, budget: f32) -> bool {
    let mut col_idx: u32 = 0;
    let mut col_y: f32 = 0.0;
    for (_, size) in measured {
        if col_y > 0.0 && col_y + size.height > budget {
            if col_idx + 1 >= n {
                return false;
            }
            col_idx += 1;
            col_y = 0.0;
        }
        col_y += size.height;
    }
    true
}

/// Recursively clear Taffy's layout cache for `node_id` and all its DOM
/// descendants. Depth is bounded by `MAX_DOM_DEPTH` to match the rest of
/// the DOM-walking helpers in this module.
pub(crate) fn clear_subtree_cache(doc: &mut BaseDocument, node_id: usize) {
    clear_subtree_cache_inner(doc, node_id, 0);
}

fn clear_subtree_cache_inner(doc: &mut BaseDocument, node_id: usize, depth: usize) {
    if depth >= crate::MAX_DOM_DEPTH {
        return;
    }
    let count = if let Some(node) = doc.get_node_mut(node_id) {
        node.cache.clear();
        node.children.len()
    } else { return };
    // Cache invalidation never changes tree membership.
    for i in 0..count {
        let child_id = doc.get_node(node_id).unwrap().children[i];
        clear_subtree_cache_inner(doc, child_id, depth + 1);
    }
}

/// After a multicol subtree has been re-laid-out with a new height,
/// walk up the ancestor chain and keep the tree's geometry consistent:
///
/// - shift every sibling that comes *after* the multicol (in its
///   parent's child list) downward by the height delta
/// - grow (or shrink) each ancestor's `size.height` by the same delta
///
/// Updates both `unrounded_layout` and `final_layout` so the downstream
/// `convert.rs` reader (which goes through `final_layout`) sees the
/// corrected positions.
#[cfg(test)]
fn propagate_height_delta(doc: &mut BaseDocument, node_id: usize, delta: f32) {
    propagate_delta(doc, node_id, delta, None);
}

fn propagate_delta(doc: &mut BaseDocument, node_id: usize, delta: f32,
    mut deferred: Option<&mut (usize, BTreeMap<usize, f32>)>) {
    let mut current = node_id;
    while let Some(parent_id) = doc.get_node(current).and_then(|n| n.parent) {
        let siblings_after = if let Some((body, offsets)) = deferred.as_deref_mut()
            && parent_id == *body {
            *offsets.entry(current).or_default() += delta;
            Vec::new()
        } else {
            let Some(parent_node) = doc.get_node(parent_id) else {
                break;
            };
            let Some(idx) = parent_node.children.iter().position(|&c| c == current) else {
                break;
            };
            parent_node.children[idx + 1..].to_vec()
        };
        for sibling in siblings_after {
            if let Some(node) = doc.get_node_mut(sibling) {
                node.unrounded_layout.location.y += delta;
                let raw = node.unrounded_layout;
                let y = raw.location.y;
                if delta.fract() != 0. {
                    node.final_layout.location.y = y.round();
                    node.final_layout.size.height = (y + raw.size.height).round() - y.round();
                } else {
                    node.final_layout.location.y += delta;
                }
            }
        }
        if let Some(node) = doc.get_node_mut(parent_id) {
            node.unrounded_layout.size.height += delta;
            let raw = node.unrounded_layout;
            if delta.fract() != 0. {
                node.final_layout.size.height =
                    (raw.location.y + raw.size.height).round() - raw.location.y.round();
            } else {
                node.final_layout.size.height += delta;
            }
            // Invalidate Taffy's cached layout output for this ancestor;
            // we just mutated its size, so a later layout pass must
            // recompute rather than trust the pre-propagation entry.
            node.cache.clear();
        }
        current = parent_id;
    }
}

/// Walk the tree from the document root collecting every node id whose
/// style makes it a multicol container. Top-down order.
fn collect_multicol_node_ids(doc: &BaseDocument) -> Vec<usize> {
    fn walk(doc: &BaseDocument, id: usize, depth: usize, out: &mut Vec<usize>) {
        if depth >= crate::MAX_DOM_DEPTH {
            return;
        }
        let Some(node) = doc.get_node(id) else {
            return;
        };
        if crate::blitz_adapter::is_multicol_container(node) {
            out.push(id);
        }
        for &child in &node.children {
            walk(doc, child, depth + 1, out);
        }
    }
    let mut out = Vec::new();
    walk(doc, doc.root_element().id, 0, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn column_group_geometry_default_paragraph_splits_is_empty() {
        let g = ColumnGroupGeometry::default();
        assert!(g.paragraph_splits.is_empty());
    }

    #[test]
    fn wrapper_intercepts_multicol_during_taffy_pass() {
        // Prove the custom compute actually fires when Taffy lays out a
        // multicol subtree through our wrapper. A-1b scaffold check only.
        let html = r#"<!doctype html><html><body>
            <p>before</p>
            <div id="mc" style="column-count: 2; column-gap: 10pt;">
              <p>AAA BBB CCC DDD EEE FFF GGG HHH III JJJ KKK</p>
            </div>
            <p>after</p>
        </body></html>"#;
        let mut doc = crate::blitz_adapter::parse(html, 400.0, &[]);
        crate::blitz_adapter::resolve(&mut doc);

        let column_styles = crate::column_css::ColumnStyleTable::new();
        let mut tree = FulgurLayoutTree::new(&mut doc, &column_styles);
        let laid_out = tree.layout_multicol_subtrees();
        assert_eq!(laid_out, 1, "one multicol container expected");
    }

    #[test]
    fn wrapper_leaves_non_multicol_fixture_untouched() {
        let html = r#"<!doctype html><html><body>
            <h1>hello</h1>
            <p>world</p>
        </body></html>"#;
        let mut doc = crate::blitz_adapter::parse(html, 400.0, &[]);
        crate::blitz_adapter::resolve(&mut doc);

        let column_styles = crate::column_css::ColumnStyleTable::new();
        let mut tree = FulgurLayoutTree::new(&mut doc, &column_styles);
        let laid_out = tree.layout_multicol_subtrees();
        assert_eq!(laid_out, 0);
    }

    #[test]
    fn multicol_children_laid_out_in_columns() {
        // After the hook runs, children should be placed in multiple
        // columns. For 4 identical children at column-count=2, we expect
        // 2 children per column (roughly).
        let html = r#"<!doctype html><html><body>
            <div id="mc" style="column-count: 2; column-gap: 0;">
              <p>alpha alpha alpha alpha alpha</p>
              <p>beta beta beta beta beta</p>
              <p>gamma gamma gamma gamma gamma</p>
              <p>delta delta delta delta delta</p>
            </div>
        </body></html>"#;
        let mut doc = crate::blitz_adapter::parse(html, 400.0, &[]);
        crate::blitz_adapter::resolve(&mut doc);

        let column_styles = crate::column_css::ColumnStyleTable::new();
        let mut tree = FulgurLayoutTree::new(&mut doc, &column_styles);
        let laid_out = tree.layout_multicol_subtrees();
        assert_eq!(laid_out, 1);

        // Read back child positions from Taffy storage.
        let mc_ids = collect_multicol_node_ids(&doc);
        let mc_id = NodeId::from(mc_ids[0]);
        let child_count = doc.child_count(mc_id);
        let mut xs_by_child: Vec<f32> = Vec::new();
        for i in 0..child_count {
            let child_id = doc.get_child_id(mc_id, i);
            let layout = doc.get_unrounded_layout(child_id);
            xs_by_child.push(layout.location.x);
        }
        // At least two distinct x positions should appear (one per column).
        let mut unique_xs: Vec<f32> = xs_by_child.clone();
        unique_xs.sort_by(|a, b| a.partial_cmp(b).unwrap());
        unique_xs.dedup_by(|a, b| (*a - *b).abs() < 0.1);
        assert!(
            unique_xs.len() >= 2,
            "expected children across ≥2 column x positions, got {:?}",
            xs_by_child
        );
    }

    #[test]
    fn multicol_reports_balanced_height_not_single_column_total() {
        // Balance: total content of ~4 lines × 20pt = 80pt. At n=2, budget
        // ≈ 40pt so balanced container ≈ 40pt. We just assert the container
        // shrinks compared to the pre-hook (blitz-assigned) height.
        let html = r#"<!doctype html><html><body>
            <div id="mc" style="column-count: 2; column-gap: 0;">
              <p>alpha</p>
              <p>beta</p>
              <p>gamma</p>
              <p>delta</p>
            </div>
        </body></html>"#;
        let mut doc = crate::blitz_adapter::parse(html, 400.0, &[]);
        crate::blitz_adapter::resolve(&mut doc);

        let mc_id_raw = collect_multicol_node_ids(&doc)[0];
        let mc_node_id = NodeId::from(mc_id_raw);
        let pre_hook_height = doc.get_unrounded_layout(mc_node_id).size.height;

        let column_styles = crate::column_css::ColumnStyleTable::new();
        let mut tree = FulgurLayoutTree::new(&mut doc, &column_styles);
        tree.layout_multicol_subtrees();

        let post_hook_height = doc.get_unrounded_layout(mc_node_id).size.height;
        assert!(
            post_hook_height < pre_hook_height,
            "balanced height ({post_hook_height}) should be smaller than blitz's single-column total ({pre_hook_height})"
        );
    }

    #[test]
    fn siblings_after_multicol_get_repositioned_by_height_delta() {
        // Sanity check for the structural fix that v1 couldn't solve: the
        // "after" paragraph should sit BELOW the balanced multicol box,
        // not overlap its columns. The multicol balances shorter than
        // blitz's single-column estimate, so the delta is negative and
        // siblings move up.
        let html = r#"<!doctype html><html><body>
            <p id="before">before</p>
            <div id="mc" style="column-count: 2; column-gap: 0;">
              <p>alpha alpha alpha alpha</p>
              <p>beta beta beta beta</p>
              <p>gamma gamma gamma gamma</p>
              <p>delta delta delta delta</p>
            </div>
            <p id="after">after</p>
        </body></html>"#;
        let mut doc = crate::blitz_adapter::parse(html, 400.0, &[]);
        crate::blitz_adapter::resolve(&mut doc);

        // Find nodes by element id for readability in the assertion.
        fn find_by_id(doc: &BaseDocument, id: &str) -> Option<usize> {
            fn walk(doc: &BaseDocument, node_id: usize, target: &str) -> Option<usize> {
                let node = doc.get_node(node_id)?;
                if let Some(ed) = node.element_data() {
                    if let Some(attr_id) = ed.attrs().iter().find(|a| a.name.local.as_ref() == "id")
                    {
                        if attr_id.value.as_str() == target {
                            return Some(node_id);
                        }
                    }
                }
                for &child in &node.children {
                    if let Some(found) = walk(doc, child, target) {
                        return Some(found);
                    }
                }
                None
            }
            walk(doc, doc.root_element().id, id)
        }

        let mc_id = find_by_id(&doc, "mc").expect("multicol node");
        let after_id = find_by_id(&doc, "after").expect("after paragraph");

        let mc_y_before = doc.get_node(mc_id).unwrap().unrounded_layout.location.y;
        let mc_h_before = doc.get_node(mc_id).unwrap().unrounded_layout.size.height;
        let mc_bottom_before = mc_y_before + mc_h_before;
        let after_y_before = doc.get_node(after_id).unwrap().unrounded_layout.location.y;
        // Assert blitz stacked them in order with no overlap. CSS margins
        // can widen the gap, so just require `after` to start at or below
        // multicol's bottom.
        assert!(
            after_y_before >= mc_bottom_before - 0.5,
            "sanity: after must not overlap multicol (y={after_y_before}, mc_bottom={mc_bottom_before})"
        );

        let column_styles = crate::column_css::ColumnStyleTable::new();
        let mut tree = FulgurLayoutTree::new(&mut doc, &column_styles);
        tree.layout_multicol_subtrees();

        let mc_h_after = doc.get_node(mc_id).unwrap().unrounded_layout.size.height;
        let mc_bottom_after = doc.get_node(mc_id).unwrap().unrounded_layout.location.y + mc_h_after;
        let after_y_after = doc.get_node(after_id).unwrap().unrounded_layout.location.y;

        // After balance, the multicol is shorter and the sibling below
        // it has moved up by the same delta (propagate_height_delta).
        assert!(
            mc_h_after < mc_h_before,
            "multicol height should shrink after balance: before={mc_h_before}, after={mc_h_after}"
        );
        let delta_h = mc_h_after - mc_h_before; // negative when multicol shrinks
        let expected_after_y = after_y_before + delta_h;
        assert!(
            (after_y_after - expected_after_y).abs() < 0.5,
            "propagation: after_y expected {expected_after_y}, got {after_y_after} (mc_bottom_after={mc_bottom_after})"
        );
    }

    #[test]
    fn wrapper_intercepts_nested_multicol_from_outer_subtree() {
        // Taffy recursing through our wrapper from the OUTER multicol
        // subtree should also catch a nested multicol inside.
        let html = r#"<!doctype html><html><body>
            <div style="column-count: 2;">
              <div id="inner" style="column-count: 3;">
                <p>AAA BBB CCC DDD</p>
              </div>
            </div>
        </body></html>"#;
        let mut doc = crate::blitz_adapter::parse(html, 400.0, &[]);
        crate::blitz_adapter::resolve(&mut doc);

        let column_styles = crate::column_css::ColumnStyleTable::new();
        let mut tree = FulgurLayoutTree::new(&mut doc, &column_styles);
        let laid_out = tree.layout_multicol_subtrees();
        assert_eq!(laid_out, 2);
    }

    // ── resolve_column_layout: count only ───────────────────────────
    #[test]
    fn resolve_count_only_three_columns() {
        let (n, w) = resolve_column_layout(300.0, Some(3), None, 10.0);
        assert_eq!(n, 3);
        assert!((w - 93.333_33).abs() < 1e-3, "got {w}");
    }

    #[test]
    fn resolve_count_only_one_column_no_gap_subtraction() {
        let (n, w) = resolve_column_layout(400.0, Some(1), None, 10.0);
        assert_eq!(n, 1);
        assert_eq!(w, 400.0);
    }

    #[test]
    fn resolve_count_only_zero_clamps_to_one() {
        let (n, w) = resolve_column_layout(400.0, Some(0), None, 10.0);
        assert_eq!(n, 1);
        assert_eq!(w, 400.0);
    }

    #[test]
    fn resolve_count_only_huge_count_is_defensively_capped() {
        // An attacker-supplied `column-count` up to i32::MAX must not become
        // the used count: it multiplies retained layout metadata (col_heights,
        // per-split column_slices). It is clamped to MAX_COLUMN_COUNT; the
        // columns collapse to zero width, as they already would past capacity.
        let (n, w) = resolve_column_layout(400.0, Some(2_000_000_000), None, 10.0);
        assert_eq!(n, crate::MAX_COLUMN_COUNT);
        assert_eq!(w, 0.0);
    }

    // ── resolve_column_layout: width only ───────────────────────────
    #[test]
    fn resolve_width_only_derives_count() {
        // (400 + 10) / (180 + 10) = 2.157 → floor = 2
        let (n, w) = resolve_column_layout(400.0, None, Some(180.0), 10.0);
        assert_eq!(n, 2);
        // (400 - 10) / 2 = 195
        assert!((w - 195.0).abs() < 1e-3);
    }

    #[test]
    fn resolve_width_only_too_wide_collapses_to_one() {
        let (n, w) = resolve_column_layout(200.0, None, Some(400.0), 10.0);
        assert_eq!(n, 1);
        assert_eq!(w, 200.0);
    }

    #[test]
    fn resolve_width_only_zero_gap() {
        let (n, w) = resolve_column_layout(300.0, None, Some(100.0), 0.0);
        assert_eq!(n, 3);
        assert!((w - 100.0).abs() < 1e-3);
    }

    #[test]
    fn resolve_width_only_huge_derived_count_is_defensively_capped() {
        // A tiny `column-width` on a very wide container derives an
        // unbounded fits_count; the same MAX_COLUMN_COUNT clamp inside
        // `capped` must bound this width-derived path too, not just the
        // explicit-count path.
        let (n, _w) = resolve_column_layout(1_000_000.0, None, Some(1.0), 0.0);
        assert_eq!(n, crate::MAX_COLUMN_COUNT);
    }

    // ── resolve_column_layout: both present ─────────────────────────
    #[test]
    fn resolve_both_count_wins_when_narrower() {
        // count=2 vs width-derived-max = floor((600+10)/(100+10)) = 5 → 2 used.
        let (n, w) = resolve_column_layout(600.0, Some(2), Some(100.0), 10.0);
        assert_eq!(n, 2);
        assert!((w - 295.0).abs() < 1e-3);
    }

    #[test]
    fn resolve_both_width_cap_wins_when_count_too_high() {
        let (n, w) = resolve_column_layout(400.0, Some(10), Some(180.0), 10.0);
        assert_eq!(n, 2);
        assert!((w - 195.0).abs() < 1e-3);
    }

    // ── resolve_column_layout: edge cases ───────────────────────────
    #[test]
    fn resolve_neither_present_falls_back_to_single_column() {
        let (n, w) = resolve_column_layout(400.0, None, None, 10.0);
        assert_eq!(n, 1);
        assert_eq!(w, 400.0);
    }

    #[test]
    fn resolve_zero_content_width_never_produces_negative() {
        let (n, w) = resolve_column_layout(0.0, Some(3), None, 10.0);
        assert_eq!(n, 3);
        assert!(w >= 0.0, "column width must be clamped non-negative");
    }

    #[test]
    fn resolve_gap_exceeds_content_width_clamps_col_width_to_zero() {
        let (n, w) = resolve_column_layout(50.0, Some(3), None, 40.0);
        assert_eq!(n, 3);
        assert_eq!(w, 0.0);
    }

    #[test]
    fn resolve_width_zero_degenerates_safely() {
        // column-width: 0 would divide by gap only; guard against it.
        let (n, w) = resolve_column_layout(300.0, None, Some(0.0), 10.0);
        assert_eq!(n, 1);
        assert_eq!(w, 300.0);
    }

    // ── balance_budget / fits_in_n_columns ──────────────────────────
    fn fake_sized(n: usize, h: f32) -> Vec<(NodeId, Size<f32>)> {
        (0..n)
            .map(|i| {
                (
                    NodeId::from(i),
                    Size {
                        width: 100.0,
                        height: h,
                    },
                )
            })
            .collect()
    }

    #[test]
    fn balance_budget_converges_at_ideal_when_divisible() {
        // 4 children × 10pt = 40pt total, n=2 → ideal = 20pt budget which
        // packs exactly 2 per column.
        let children = fake_sized(4, 10.0);
        let budget = balance_budget(
            &children, 2, /* avail_h = */ 100.0, /* total_h = */ 40.0,
        );
        assert!(
            (budget - 20.0).abs() < 0.01,
            "expected budget ≈ 20, got {budget}"
        );
    }

    #[test]
    fn balance_budget_grows_when_ideal_leaves_overflow() {
        // 5 children × 10pt, n=2: ideal = 25pt. Packing at 25pt fits 2+1
        // with 2 overflow lines → balance grows.
        let children = fake_sized(5, 10.0);
        let budget = balance_budget(
            &children, 2, /* avail_h = */ 100.0, /* total_h = */ 50.0,
        );
        assert!((25.0..=100.0).contains(&budget));
        // At whatever budget balance settled on, fits_in_n_columns must be
        // true — that's the stop condition.
        assert!(fits_in_n_columns(&children, 2, budget));
    }

    #[test]
    fn balance_budget_caps_at_avail_h_when_content_overflows() {
        // 10 children × 10pt = 100pt total, n=2, avail_h=30 → cannot fit
        // in 2 × 30pt columns. Returns avail_h as the auto fallback.
        let children = fake_sized(10, 10.0);
        let budget = balance_budget(
            &children, 2, /* avail_h = */ 30.0, /* total_h = */ 100.0,
        );
        assert!((budget - 30.0).abs() < 0.01);
    }

    #[test]
    fn fits_in_n_columns_detects_overflow() {
        let children = fake_sized(6, 10.0);
        assert!(fits_in_n_columns(&children, 2, 30.0)); // 3 per col at 30pt
        assert!(!fits_in_n_columns(&children, 2, 20.0)); // 2 per col → 2 left over
    }

    // ── slice_lines_by_budget ───────────────────────────────────────
    #[test]
    fn slice_lines_by_budget_short_paragraph_one_slice() {
        // Heights [10, 10, 10] — total 30, budget 100, n=2.
        // All three lines fit in column 0; column 1 stays empty.
        let heights = [10.0_f32, 10.0, 10.0];
        let slices = slice_lines_by_budget(&heights, /*budget*/ 100.0, /*n*/ 2);
        assert_eq!(slices.len(), 2);
        assert_eq!(slices[0], (0..3, 30.0));
        assert_eq!(slices[1], (3..3, 0.0));
    }

    #[test]
    fn slice_lines_by_budget_splits_at_budget_boundary() {
        // 10 lines × 10pt = 100pt total, budget 50, n=2.
        // 5 lines per column.
        let heights = [10.0_f32; 10];
        let slices = slice_lines_by_budget(&heights, 50.0, 2);
        assert_eq!(slices.len(), 2);
        assert_eq!(slices[0], (0..5, 50.0));
        assert_eq!(slices[1], (5..10, 50.0));
    }

    #[test]
    fn slice_lines_by_budget_admits_overflow_when_one_line_exceeds_budget() {
        // The first line exceeds the budget — we must not loop forever.
        // Spec: monolithic line, allowed to overflow.
        let heights = [80.0_f32, 20.0, 20.0];
        let slices = slice_lines_by_budget(&heights, 50.0, 2);
        assert_eq!(slices[0], (0..1, 80.0));
        assert_eq!(slices[1], (1..3, 40.0));
    }

    #[test]
    fn slice_lines_by_budget_overflow_into_unavailable_columns_truncates() {
        // 5 lines × 20pt = 100pt total, budget 30pt, n=2 → only 60pt of
        // capacity. Last two lines have nowhere to go; the helper assigns
        // them to the final column (overflow allowed) so we never silently
        // drop content.
        let heights = [20.0_f32; 5];
        let slices = slice_lines_by_budget(&heights, 30.0, 2);
        assert_eq!(slices[0], (0..1, 20.0)); // 1 line fits in 30pt
        assert_eq!(slices[1].0.start, 1); // last column absorbs the rest
        assert_eq!(slices[1].0.end, 5);
    }

    #[test]
    fn slice_lines_by_budget_empty_input_returns_n_empty_slices() {
        let slices = slice_lines_by_budget(&[], 100.0, 3);
        assert_eq!(slices.len(), 3);
        for (range, h) in &slices {
            assert!(range.is_empty());
            assert_eq!(*h, 0.0);
        }
    }

    // ── slice_lines_with_first_col_remainder (fulgur-6q5 Fix 3) ──────

    #[test]
    fn slice_lines_with_remainder_full_remainder_matches_basic_slice() {
        // When the first column has a fresh budget (remainder == full
        // budget), the helper must agree with `slice_lines_by_budget`.
        let heights = [10.0_f32; 10];
        let slices_basic = slice_lines_by_budget(&heights, /*budget*/ 50.0, /*n*/ 2);
        let slices_rem = slice_lines_with_first_col_remainder(
            &heights, /*first_remainder*/ 50.0, /*full_budget*/ 50.0,
            /*remaining_cols*/ 2,
        );
        assert_eq!(slices_basic, slices_rem);
    }

    #[test]
    fn slice_lines_with_remainder_zero_first_col_is_empty() {
        // First column already full → zero remainder. The helper must
        // emit an empty col-0 slice and let col-1 pick up at full
        // budget (without forcing a line into the empty col 0).
        let heights = [10.0_f32; 5];
        let slices = slice_lines_with_first_col_remainder(
            &heights, /*first_remainder*/ 0.0, /*full_budget*/ 30.0,
            /*remaining_cols*/ 2,
        );
        assert_eq!(slices.len(), 2);
        assert_eq!(slices[0], (0..0, 0.0));
        // Last column absorbs all remaining lines.
        assert_eq!(slices[1].0, 0..5);
    }

    #[test]
    fn slice_lines_with_remainder_partial_first_col_smaller_share() {
        // First column has a smaller budget (15 vs 30). It can fit one
        // 10-line; the second line would push consumed to 20 > 15, so
        // it advances. Subsequent columns at full budget take the rest.
        let heights = [10.0_f32; 5]; // total 50
        let slices = slice_lines_with_first_col_remainder(
            &heights, /*first_remainder*/ 15.0, /*full_budget*/ 30.0,
            /*remaining_cols*/ 3,
        );
        assert_eq!(slices.len(), 3);
        assert_eq!(slices[0], (0..1, 10.0));
        assert_eq!(slices[1], (1..4, 30.0));
        assert_eq!(slices[2], (4..5, 10.0));
    }

    #[test]
    fn slice_lines_with_remainder_last_col_absorbs_overflow() {
        // 5 lines × 20pt = 100pt total. First-col remainder 20, full
        // budget 20, only 2 remaining columns — the second column must
        // still absorb the rest (overflow), never silently drop.
        let heights = [20.0_f32; 5];
        let slices = slice_lines_with_first_col_remainder(
            &heights, /*first_remainder*/ 20.0, /*full_budget*/ 20.0,
            /*remaining_cols*/ 2,
        );
        assert_eq!(slices[0], (0..1, 20.0));
        assert_eq!(slices[1].0, 1..5);
    }

    #[test]
    fn slice_lines_with_remainder_empty_input_returns_n_empty_slices() {
        let slices = slice_lines_with_first_col_remainder(&[], 50.0, 100.0, 3);
        assert_eq!(slices.len(), 3);
        for (range, h) in &slices {
            assert!(range.is_empty());
            assert_eq!(*h, 0.0);
        }
    }

    // ── propagate_height_delta: edge cases ──────────────────────────
    /// Walk a document and dump (node_id, y, height) for every node with
    /// a non-zero final_layout size. Used for delta-propagation assertions.
    fn node_layouts(doc: &BaseDocument) -> Vec<(usize, f32, f32)> {
        let mut out = Vec::new();
        fn walk(doc: &BaseDocument, id: usize, out: &mut Vec<(usize, f32, f32)>) {
            let Some(node) = doc.get_node(id) else { return };
            let sz = node.unrounded_layout.size;
            if sz.width > 0.0 || sz.height > 0.0 {
                out.push((id, node.unrounded_layout.location.y, sz.height));
            }
            for &c in &node.children {
                walk(doc, c, out);
            }
        }
        walk(doc, doc.root_element().id, &mut out);
        out
    }

    #[test]
    fn propagate_delta_zero_is_no_op() {
        let html = r#"<!doctype html><html><body>
            <p>before</p><p>after</p>
        </body></html>"#;
        let mut doc = crate::blitz_adapter::parse(html, 400.0, &[]);
        crate::blitz_adapter::resolve(&mut doc);
        let before = node_layouts(&doc);
        let root_id = doc.root_element().id;
        propagate_height_delta(&mut doc, root_id, 0.0);
        assert_eq!(node_layouts(&doc), before);
    }

    #[test]
    fn propagate_delta_stops_at_root_without_panicking() {
        // The document root has no parent → loop exits on the first
        // `.parent` lookup without mutating anything.
        let html = r#"<!doctype html><html><body><p>x</p></body></html>"#;
        let mut doc = crate::blitz_adapter::parse(html, 400.0, &[]);
        crate::blitz_adapter::resolve(&mut doc);
        let before = node_layouts(&doc);
        let root_id = doc.root_element().id;
        propagate_height_delta(&mut doc, root_id, 10.0);
        assert_eq!(node_layouts(&doc), before);
    }

    #[test]
    fn propagate_delta_leaves_earlier_siblings_alone() {
        // "before" comes BEFORE the multicol; its y must not change when
        // the multicol's height shrinks.
        let html = r#"<!doctype html><html><body>
            <p id="before">before</p>
            <div id="mc" style="column-count: 2;">
              <p>a</p><p>b</p><p>c</p><p>d</p>
            </div>
            <p id="after">after</p>
        </body></html>"#;
        let mut doc = crate::blitz_adapter::parse(html, 400.0, &[]);
        crate::blitz_adapter::resolve(&mut doc);

        let before_id = {
            let mut found = None;
            fn walk(doc: &BaseDocument, id: usize, out: &mut Option<usize>) {
                if out.is_some() {
                    return;
                }
                let Some(node) = doc.get_node(id) else { return };
                if let Some(ed) = node.element_data()
                    && ed
                        .attrs()
                        .iter()
                        .any(|a| a.name.local.as_ref() == "id" && a.value.as_str() == "before")
                {
                    *out = Some(id);
                    return;
                }
                for &c in &node.children {
                    walk(doc, c, out);
                }
            }
            walk(&doc, doc.root_element().id, &mut found);
            found.expect("before node")
        };

        let before_y_pre = doc.get_node(before_id).unwrap().unrounded_layout.location.y;

        let column_styles = crate::column_css::ColumnStyleTable::new();
        let mut tree = FulgurLayoutTree::new(&mut doc, &column_styles);
        tree.layout_multicol_subtrees();

        let before_y_post = doc.get_node(before_id).unwrap().unrounded_layout.location.y;
        assert!(
            (before_y_pre - before_y_post).abs() < 0.01,
            "earlier sibling y should not move: pre={before_y_pre}, post={before_y_post}"
        );
    }

    // ── partition_children_into_segments ────────────────────────────

    fn parse_multicol(html: &str) -> (blitz_dom::BaseDocument, usize) {
        let mut doc = crate::blitz_adapter::parse(html, 400.0, &[]);
        crate::blitz_adapter::resolve(&mut doc);
        let doc: blitz_dom::BaseDocument = doc.into();
        let mc_id = collect_multicol_node_ids(&doc)[0];
        (doc, mc_id)
    }

    #[test]
    fn partition_all_children_are_columnar() {
        let html = r#"<!doctype html><html><body>
            <div style="column-count: 2;">
              <p>a</p><p>b</p><p>c</p>
            </div>
        </body></html>"#;
        let (doc, mc_id) = parse_multicol(html);
        let segments = partition_children_into_segments(&doc, mc_id);
        assert_eq!(segments.len(), 1);
        match &segments[0] {
            Segment::ColumnGroup(ids) => assert_eq!(ids.len(), 3),
            _ => panic!("expected ColumnGroup"),
        }
    }

    #[test]
    fn partition_span_at_top() {
        let html = r#"<!doctype html><html><body>
            <div style="column-count: 2;">
              <h1 style="column-span: all;">title</h1>
              <p>a</p><p>b</p>
            </div>
        </body></html>"#;
        let (doc, mc_id) = parse_multicol(html);
        let segments = partition_children_into_segments(&doc, mc_id);
        assert_eq!(segments.len(), 2);
        assert!(matches!(&segments[0], Segment::SpanAll(_)));
        match &segments[1] {
            Segment::ColumnGroup(ids) => assert_eq!(ids.len(), 2),
            _ => panic!("expected ColumnGroup"),
        }
    }

    #[test]
    fn partition_span_in_middle() {
        let html = r#"<!doctype html><html><body>
            <div style="column-count: 2;">
              <p>a</p>
              <h1 style="column-span: all;">title</h1>
              <p>b</p>
            </div>
        </body></html>"#;
        let (doc, mc_id) = parse_multicol(html);
        let segments = partition_children_into_segments(&doc, mc_id);
        assert_eq!(segments.len(), 3);
        assert!(matches!(&segments[0], Segment::ColumnGroup(_)));
        assert!(matches!(&segments[1], Segment::SpanAll(_)));
        assert!(matches!(&segments[2], Segment::ColumnGroup(_)));
    }

    #[test]
    fn partition_span_at_end() {
        let html = r#"<!doctype html><html><body>
            <div style="column-count: 2;">
              <p>a</p><p>b</p>
              <h1 style="column-span: all;">title</h1>
            </div>
        </body></html>"#;
        let (doc, mc_id) = parse_multicol(html);
        let segments = partition_children_into_segments(&doc, mc_id);
        assert_eq!(segments.len(), 2);
        match &segments[0] {
            Segment::ColumnGroup(ids) => assert_eq!(ids.len(), 2),
            _ => panic!("expected ColumnGroup"),
        }
        assert!(matches!(&segments[1], Segment::SpanAll(_)));
    }

    #[test]
    fn partition_two_consecutive_spans() {
        let html = r#"<!doctype html><html><body>
            <div style="column-count: 2;">
              <h1 style="column-span: all;">t1</h1>
              <h2 style="column-span: all;">t2</h2>
              <p>a</p>
            </div>
        </body></html>"#;
        let (doc, mc_id) = parse_multicol(html);
        let segments = partition_children_into_segments(&doc, mc_id);
        assert_eq!(segments.len(), 3);
        assert!(matches!(&segments[0], Segment::SpanAll(_)));
        assert!(matches!(&segments[1], Segment::SpanAll(_)));
        assert!(matches!(&segments[2], Segment::ColumnGroup(_)));
    }

    #[test]
    fn partition_nested_span_is_ignored() {
        // column-span: all is evaluated only on direct children of the
        // multicol container. A <span style="column-span: all"> buried inside
        // a non-span <p> must NOT split the ColumnGroup.
        let html = r#"<!doctype html><html><body>
            <div style="column-count: 2;">
              <p>a <span style="column-span: all;">inline</span> tail</p>
              <p>b</p>
            </div>
        </body></html>"#;
        let (doc, mc_id) = parse_multicol(html);
        let segments = partition_children_into_segments(&doc, mc_id);
        assert_eq!(segments.len(), 1);
        match &segments[0] {
            Segment::ColumnGroup(ids) => assert_eq!(ids.len(), 2),
            _ => panic!("expected ColumnGroup"),
        }
    }

    #[test]
    fn partition_keeps_direct_inline_content_in_column_group() {
        // Regression for CodeRabbit review on PR #125: direct non-element
        // children (inline text + inline elements) must not be silently
        // dropped from segmentation. Pure HTML-formatting whitespace text
        // is filtered, but real content text and inline elements stay in
        // the ColumnGroup so their layout is preserved.
        let html = r#"<!doctype html><html><body><div style="column-count:2">hello <span>world</span></div></body></html>"#;
        let (doc, mc_id) = parse_multicol(html);
        let segments = partition_children_into_segments(&doc, mc_id);
        assert_eq!(segments.len(), 1);
        match &segments[0] {
            Segment::ColumnGroup(ids) => {
                assert_eq!(
                    ids.len(),
                    2,
                    "expected the 'hello ' text node AND the <span> to survive partition"
                );
            }
            _ => panic!("expected ColumnGroup"),
        }
    }

    #[test]
    fn propagate_delta_walks_multiple_ancestor_levels() {
        // Nested structure so the propagation pass has to walk through
        // multiple levels of parent containers. Both the outer wrapper
        // and the root-element should absorb the multicol's height delta.
        let html = r#"<!doctype html><html><body>
            <div id="outer">
              <div id="mc" style="column-count: 2;">
                <p>a</p><p>b</p><p>c</p><p>d</p>
              </div>
            </div>
        </body></html>"#;
        let mut doc = crate::blitz_adapter::parse(html, 400.0, &[]);
        crate::blitz_adapter::resolve(&mut doc);

        let outer_id = {
            let mut found = None;
            fn walk(doc: &BaseDocument, id: usize, out: &mut Option<usize>) {
                if out.is_some() {
                    return;
                }
                let Some(node) = doc.get_node(id) else { return };
                if let Some(ed) = node.element_data()
                    && ed
                        .attrs()
                        .iter()
                        .any(|a| a.name.local.as_ref() == "id" && a.value.as_str() == "outer")
                {
                    *out = Some(id);
                    return;
                }
                for &c in &node.children {
                    walk(doc, c, out);
                }
            }
            walk(&doc, doc.root_element().id, &mut found);
            found.expect("outer div")
        };

        let outer_h_pre = doc.get_node(outer_id).unwrap().unrounded_layout.size.height;

        let column_styles = crate::column_css::ColumnStyleTable::new();
        let mut tree = FulgurLayoutTree::new(&mut doc, &column_styles);
        tree.layout_multicol_subtrees();

        let outer_h_post = doc.get_node(outer_id).unwrap().unrounded_layout.size.height;
        assert!(
            (outer_h_pre - outer_h_post).abs() > 0.1,
            "the multicol's ancestor should have absorbed the height delta: \
             pre={outer_h_pre}, post={outer_h_post}"
        );
    }

    #[test]
    fn layout_column_group_matches_legacy_flat_balance() {
        // Baseline: a container with no column-span: all children, laid out
        // through the new `layout_column_group` helper, must produce the
        // same placements as the current compute_multicol_layout.
        let html = r#"<!doctype html><html><body>
            <div style="column-count: 2; column-gap: 0;">
              <p>alpha alpha alpha alpha</p>
              <p>beta beta beta beta</p>
              <p>gamma gamma gamma gamma</p>
              <p>delta delta delta delta</p>
            </div>
        </body></html>"#;
        let mut doc = crate::blitz_adapter::parse(html, 400.0, &[]);
        crate::blitz_adapter::resolve(&mut doc);

        let column_styles = crate::column_css::ColumnStyleTable::new();
        let mut tree = FulgurLayoutTree::new(&mut doc, &column_styles);
        tree.layout_multicol_subtrees();

        // Sanity: two distinct x positions exist after the refactor.
        let mc_id = collect_multicol_node_ids(&doc)[0];
        let mc_node_id = NodeId::from(mc_id);
        let child_count = doc.child_count(mc_node_id);
        let mut xs: Vec<f32> = (0..child_count)
            .map(|i| {
                doc.get_unrounded_layout(doc.get_child_id(mc_node_id, i))
                    .location
                    .x
            })
            .collect();
        xs.sort_by(|a, b| a.partial_cmp(b).unwrap());
        xs.dedup_by(|a, b| (*a - *b).abs() < 0.1);
        assert!(xs.len() >= 2, "expected ≥2 column x positions");
    }

    // ── segment dispatch inside compute_multicol_layout ─────────────

    /// Find the layout of a child node of the multicol container by its DOM id.
    fn layout_of_id(doc: &BaseDocument, html_id: &str) -> taffy::Layout {
        fn walk(doc: &BaseDocument, node_id: usize, target: &str) -> Option<usize> {
            let node = doc.get_node(node_id)?;
            if let Some(ed) = node.element_data()
                && ed
                    .attrs()
                    .iter()
                    .any(|a| a.name.local.as_ref() == "id" && a.value.as_str() == target)
            {
                return Some(node_id);
            }
            for &c in &node.children {
                if let Some(found) = walk(doc, c, target) {
                    return Some(found);
                }
            }
            None
        }
        let id = walk(doc, doc.root_element().id, html_id).expect("id not found");
        doc.get_unrounded_layout(NodeId::from(id))
    }

    #[test]
    fn span_all_occupies_full_container_width() {
        let html = r#"<!doctype html><html><body>
            <div id="mc" style="column-count: 2; column-gap: 0;">
              <p id="before">before</p>
              <h1 id="title" style="column-span: all;">title</h1>
              <p id="after">after</p>
            </div>
        </body></html>"#;
        let mut doc = crate::blitz_adapter::parse(html, 400.0, &[]);
        crate::blitz_adapter::resolve(&mut doc);
        let column_styles = crate::column_css::ColumnStyleTable::new();
        let mut tree = FulgurLayoutTree::new(&mut doc, &column_styles);
        tree.layout_multicol_subtrees();

        let mc_w = layout_of_id(&doc, "mc").size.width;
        let title = layout_of_id(&doc, "title");
        assert!(
            (title.size.width - mc_w).abs() < 0.5,
            "SpanAll width {} should match container width {}",
            title.size.width,
            mc_w
        );
        assert!(
            title.location.x.abs() < 0.5,
            "SpanAll should start at x=0, got {}",
            title.location.x
        );
    }

    #[test]
    fn segments_stack_vertically() {
        // segment 0 (ColumnGroup with 'before')
        // segment 1 (SpanAll 'title')
        // segment 2 (ColumnGroup with 'after')
        let html = r#"<!doctype html><html><body>
            <div id="mc" style="column-count: 2; column-gap: 0;">
              <p id="before">before</p>
              <h1 id="title" style="column-span: all;">title</h1>
              <p id="after">after</p>
            </div>
        </body></html>"#;
        let mut doc = crate::blitz_adapter::parse(html, 400.0, &[]);
        crate::blitz_adapter::resolve(&mut doc);
        let column_styles = crate::column_css::ColumnStyleTable::new();
        let mut tree = FulgurLayoutTree::new(&mut doc, &column_styles);
        tree.layout_multicol_subtrees();

        let before = layout_of_id(&doc, "before");
        let title = layout_of_id(&doc, "title");
        let after = layout_of_id(&doc, "after");

        assert!(
            title.location.y + 0.5 >= before.location.y + before.size.height,
            "title ({}) must start at or below 'before' bottom ({})",
            title.location.y,
            before.location.y + before.size.height
        );
        assert!(
            after.location.y + 0.5 >= title.location.y + title.size.height,
            "after ({}) must start at or below 'title' bottom ({})",
            after.location.y,
            title.location.y + title.size.height
        );
    }

    #[test]
    fn span_at_top_produces_one_segment_below() {
        let html = r#"<!doctype html><html><body>
            <div id="mc" style="column-count: 2; column-gap: 0;">
              <h1 id="title" style="column-span: all;">title</h1>
              <p id="a">a</p>
              <p id="b">b</p>
            </div>
        </body></html>"#;
        let mut doc = crate::blitz_adapter::parse(html, 400.0, &[]);
        crate::blitz_adapter::resolve(&mut doc);
        let column_styles = crate::column_css::ColumnStyleTable::new();
        let mut tree = FulgurLayoutTree::new(&mut doc, &column_styles);
        tree.layout_multicol_subtrees();

        let title = layout_of_id(&doc, "title");
        let a = layout_of_id(&doc, "a");
        let b = layout_of_id(&doc, "b");

        let title_bottom = title.location.y + title.size.height;
        assert!(a.location.y + 0.5 >= title_bottom);
        assert!(b.location.y + 0.5 >= title_bottom);

        assert!(
            (a.location.x - b.location.x).abs() > 0.5,
            "a.x={} b.x={} should be in different columns",
            a.location.x,
            b.location.x
        );
    }

    #[test]
    fn span_at_end_sits_below_columns() {
        let html = r#"<!doctype html><html><body>
            <div id="mc" style="column-count: 2; column-gap: 0;">
              <p id="a">a</p>
              <p id="b">b</p>
              <h1 id="title" style="column-span: all;">title</h1>
            </div>
        </body></html>"#;
        let mut doc = crate::blitz_adapter::parse(html, 400.0, &[]);
        crate::blitz_adapter::resolve(&mut doc);
        let column_styles = crate::column_css::ColumnStyleTable::new();
        let mut tree = FulgurLayoutTree::new(&mut doc, &column_styles);
        tree.layout_multicol_subtrees();

        let a = layout_of_id(&doc, "a");
        let b = layout_of_id(&doc, "b");
        let title = layout_of_id(&doc, "title");
        let col_bottom = (a.location.y + a.size.height).max(b.location.y + b.size.height);
        assert!(
            title.location.y + 0.5 >= col_bottom,
            "title ({}) must sit below column bottom ({})",
            title.location.y,
            col_bottom
        );
    }

    #[test]
    fn nested_span_does_not_break_column_layout() {
        // A descendant span with column-span: all deep inside a non-span
        // direct child must NOT create a segment break.
        let html = r#"<!doctype html><html><body>
            <div id="mc" style="column-count: 2; column-gap: 0;">
              <p id="a">a <span style="column-span: all;">inline</span> tail</p>
              <p id="b">b</p>
            </div>
        </body></html>"#;
        let mut doc = crate::blitz_adapter::parse(html, 400.0, &[]);
        crate::blitz_adapter::resolve(&mut doc);
        let column_styles = crate::column_css::ColumnStyleTable::new();
        let mut tree = FulgurLayoutTree::new(&mut doc, &column_styles);
        tree.layout_multicol_subtrees();

        let a = layout_of_id(&doc, "a");
        let b = layout_of_id(&doc, "b");
        let mc_w = layout_of_id(&doc, "mc").size.width;
        assert!(
            a.size.width < mc_w * 0.9,
            "'a' width {} looks like full container width {} — nested span leaked out",
            a.size.width,
            mc_w
        );
        assert!(
            b.size.width < mc_w * 0.9,
            "'b' width {} looks like full container width {}",
            b.size.width,
            mc_w
        );
    }

    // ── multicol container padding ──────────────────────────────────

    #[test]
    fn multicol_container_padding_offsets_children_into_content_box() {
        // Regression for fulgur-4d3g: `.mc { padding: 6px 10px }` was being
        // ignored — children landed at (0, 0) relative to the container's
        // border-box, their column tracks spanned the full border-box width,
        // and the container height was purely content-driven with no padding
        // contribution. Reference examples: examples/multicol,
        // examples/multicol-span-all.
        let html = r#"<!doctype html><html><body>
            <div id="mc" style="column-count: 2; column-gap: 0; padding: 6px 10px;">
              <p id="a">alpha alpha alpha alpha</p>
              <p id="b">beta beta beta beta</p>
            </div>
        </body></html>"#;
        let mut doc = crate::blitz_adapter::parse(html, 400.0, &[]);
        crate::blitz_adapter::resolve(&mut doc);
        let column_styles = crate::column_css::ColumnStyleTable::new();
        let mut tree = FulgurLayoutTree::new(&mut doc, &column_styles);
        tree.layout_multicol_subtrees();

        let a = layout_of_id(&doc, "a");
        let b = layout_of_id(&doc, "b");
        let mc = layout_of_id(&doc, "mc");

        // First column starts at padding-left (10px), second at 10px + col_w.
        assert!(
            (a.location.x - 10.0).abs() < 0.5,
            "first-column child.x expected ≈ 10 (padding-left), got {}",
            a.location.x
        );
        // First child also starts at padding-top (6px).
        assert!(
            (a.location.y - 6.0).abs() < 0.5,
            "first child.y expected ≈ 6 (padding-top), got {}",
            a.location.y
        );
        // Second child is in the second column — x must be strictly greater
        // than the padding edge (padding-left + col_w).
        assert!(
            b.location.x > a.location.x + 50.0,
            "second-column child should sit right of first: a.x={}, b.x={}",
            a.location.x,
            b.location.x
        );

        // Column track width: (border-box − 2 × padding-x) / columns. Derive
        // the expected value from the realised container width so body margin
        // defaults don't skew the assertion.
        let expected_col_w = (mc.size.width - 20.0) / 2.0;
        assert!(
            (a.size.width - expected_col_w).abs() < 1.0,
            "col_w expected ≈ {expected_col_w} ((mc.width {} − 2×10) / 2), got {}",
            mc.size.width,
            a.size.width
        );

        // Container height must include padding-top + padding-bottom.
        let col_bottom_in_content =
            (a.location.y + a.size.height).max(b.location.y + b.size.height);
        // Expected container height ≥ bottom-of-content + padding-bottom (6px).
        // bottom-of-content already includes padding-top because child.y did.
        assert!(
            mc.size.height >= col_bottom_in_content + 6.0 - 0.5,
            "container height {} should include padding-bottom (content bottom {} + 6)",
            mc.size.height,
            col_bottom_in_content
        );
    }

    #[test]
    fn multicol_container_border_offsets_children_and_contributes_height() {
        let html = r#"<!doctype html><html><body>
            <div id="mc" style="column-count: 2; column-gap: 0; border: 5px solid black;">
              <p id="a">alpha alpha alpha alpha</p>
              <p id="b">beta beta beta beta</p>
            </div>
        </body></html>"#;
        let mut doc = crate::blitz_adapter::parse(html, 400.0, &[]);
        crate::blitz_adapter::resolve(&mut doc);
        let column_styles = crate::column_css::ColumnStyleTable::new();
        let mut tree = FulgurLayoutTree::new(&mut doc, &column_styles);
        tree.layout_multicol_subtrees();

        let a = layout_of_id(&doc, "a");
        let b = layout_of_id(&doc, "b");
        let mc = layout_of_id(&doc, "mc");

        assert!(
            (a.location.x - 5.0).abs() < 0.5,
            "first-column child.x expected ≈ 5 (border-left), got {}",
            a.location.x
        );
        assert!(
            (a.location.y - 5.0).abs() < 0.5,
            "first child.y expected ≈ 5 (border-top), got {}",
            a.location.y
        );
        assert!(
            b.location.x > a.location.x + 50.0,
            "second-column child should sit right of first: a.x={}, b.x={}",
            a.location.x,
            b.location.x
        );
        assert!(
            (mc.border.left - 5.0).abs() < 0.5 && (mc.border.top - 5.0).abs() < 0.5,
            "container border metrics should be preserved for painting, got left={} top={}",
            mc.border.left,
            mc.border.top
        );

        let expected_col_w = (mc.size.width - 10.0) / 2.0;
        assert!(
            (a.size.width - expected_col_w).abs() < 1.0,
            "col_w expected ≈ {expected_col_w} ((mc.width {} − 2×5) / 2), got {}",
            mc.size.width,
            a.size.width
        );

        let col_bottom = (a.location.y + a.size.height).max(b.location.y + b.size.height);
        assert!(
            mc.size.height >= col_bottom + 5.0 - 0.5,
            "container height {} should include border-bottom (content bottom {} + 5)",
            mc.size.height,
            col_bottom
        );
    }

    #[test]
    fn multicol_span_all_respects_container_padding() {
        // The SpanAll branch must honour the multicol's own padding too —
        // a column-span: all heading should start at padding-left, not at
        // the border edge.
        let html = r#"<!doctype html><html><body>
            <div id="mc" style="column-count: 2; column-gap: 0; padding: 8px 10px;">
              <h1 id="title" style="column-span: all;">title</h1>
              <p id="a">a</p>
              <p id="b">b</p>
            </div>
        </body></html>"#;
        let mut doc = crate::blitz_adapter::parse(html, 400.0, &[]);
        crate::blitz_adapter::resolve(&mut doc);
        let column_styles = crate::column_css::ColumnStyleTable::new();
        let mut tree = FulgurLayoutTree::new(&mut doc, &column_styles);
        tree.layout_multicol_subtrees();

        let title = layout_of_id(&doc, "title");
        let mc_w = layout_of_id(&doc, "mc").size.width;
        assert!(
            (title.location.x - 10.0).abs() < 0.5,
            "SpanAll x expected ≈ 10 (padding-left), got {}",
            title.location.x
        );
        assert!(
            (title.location.y - 8.0).abs() < 0.5,
            "SpanAll y expected ≈ 8 (padding-top), got {}",
            title.location.y
        );
        // SpanAll width must equal content width (border-box − 2 × padding-x = 380).
        assert!(
            (title.size.width - (mc_w - 20.0)).abs() < 1.0,
            "SpanAll width {} should match content width {}",
            title.size.width,
            mc_w - 20.0
        );
    }

    #[test]
    fn multicol_percentage_padding_resolves_against_parent_width() {
        // Regression for coderabbit review on PR #129: the hook used to
        // read `unrounded_layout.padding` (resolved against whatever width
        // the previous pass happened to assign). For a multicol using
        // `%` / `calc()` padding, that value is stale whenever a later
        // pass changes the container's width — notably nested multicol
        // where the inner container runs at `col_w` of the outer, not the
        // outer's full width. Re-resolve from style against the current
        // `parent_size.width` basis.
        //
        // Zero the body margin so the containing block basis is a clean
        // 400px, then `.mc { padding: 10% }` = 40px on every side.
        let html = r#"<!doctype html><html><body style="margin:0">
            <div id="mc" style="column-count: 2; column-gap: 0; padding: 10%;">
              <p id="a">alpha</p>
              <p id="b">beta</p>
            </div>
        </body></html>"#;
        let mut doc = crate::blitz_adapter::parse(html, 400.0, &[]);
        crate::blitz_adapter::resolve(&mut doc);
        let column_styles = crate::column_css::ColumnStyleTable::new();
        let mut tree = FulgurLayoutTree::new(&mut doc, &column_styles);
        tree.layout_multicol_subtrees();

        let a = layout_of_id(&doc, "a");
        assert!(
            (a.location.x - 40.0).abs() < 1.0,
            "first-column child.x expected ≈ 40 (10% of 400px containing block), got {}",
            a.location.x
        );
        assert!(
            (a.location.y - 40.0).abs() < 1.0,
            "first child.y expected ≈ 40 (10% of 400px), got {}",
            a.location.y
        );
    }

    #[test]
    fn multicol_preserves_child_padding_on_writeback() {
        // Regression: when compute_multicol_layout wrote each child's final
        // Layout back to Taffy, it overwrote `padding` / `border` with
        // `Rect::zero()`. Children with their own padding lost it, producing
        // wrong content-inset when the renderer later read Layout.padding.
        let html = r#"<!doctype html><html><body>
            <div id="mc" style="column-count: 2; column-gap: 0;">
              <p id="a" style="padding: 5px 8px;">alpha</p>
              <p id="b">beta</p>
            </div>
        </body></html>"#;
        let mut doc = crate::blitz_adapter::parse(html, 400.0, &[]);
        crate::blitz_adapter::resolve(&mut doc);
        let column_styles = crate::column_css::ColumnStyleTable::new();
        let mut tree = FulgurLayoutTree::new(&mut doc, &column_styles);
        tree.layout_multicol_subtrees();

        let a = layout_of_id(&doc, "a");
        assert!(
            (a.padding.left - 8.0).abs() < 0.5,
            "child padding-left expected 8, got {}",
            a.padding.left
        );
        assert!(
            (a.padding.top - 5.0).abs() < 0.5,
            "child padding-top expected 5, got {}",
            a.padding.top
        );
    }

    // ── MulticolGeometry recording (Task 3) ─────────────────────────

    #[test]
    fn column_group_geometry_records_heights_matching_layout() {
        // Minimal multicol fixture: 4 roughly-equal paragraphs balanced into
        // 2 columns with no gap. The hook must record one MulticolGeometry
        // entry for the container, with one ColumnGroupGeometry describing
        // the balanced columns:
        //
        //   - groups.len() == 1 (one ColumnGroup segment, no SpanAll)
        //   - n == 2 (column-count: 2)
        //   - col_heights.len() == n
        //   - Both columns populated (balance did NOT dump all into col 0)
        //   - Per-column filled height ≈ total_h / n (within one balance step)
        let html = r#"<!doctype html><html><body>
            <div id="mc" style="column-count: 2; column-gap: 0;">
              <p>alpha alpha alpha alpha</p>
              <p>beta beta beta beta</p>
              <p>gamma gamma gamma gamma</p>
              <p>delta delta delta delta</p>
            </div>
        </body></html>"#;
        let mut doc = crate::blitz_adapter::parse(html, 400.0, &[]);
        crate::blitz_adapter::resolve(&mut doc);

        let mc_id = collect_multicol_node_ids(&doc)[0];
        let mc_node_id = NodeId::from(mc_id);

        let column_styles = crate::column_css::ColumnStyleTable::new();
        let geometry_table = run_pass(&mut doc, &column_styles);

        let mc_geom = geometry_table
            .get(&mc_id)
            .expect("multicol container should have a geometry entry");
        assert_eq!(
            mc_geom.groups.len(),
            1,
            "expected one ColumnGroup segment for this fixture, got {}",
            mc_geom.groups.len()
        );

        let group = &mc_geom.groups[0];
        assert_eq!(group.n, 2, "column-count: 2");
        assert_eq!(
            group.col_heights.len(),
            2,
            "col_heights length must equal n"
        );
        assert!(
            group.col_heights[0].to_f32() > 0.0 && group.col_heights[1].to_f32() > 0.0,
            "balance should populate both columns, got col_heights={:?}",
            group.col_heights
        );

        // The tallest column's bottom in container-local coordinates
        // (group.y_offset + tallest) should match the container's border-box
        // content bottom (container_h minus inset_bottom). Since this fixture
        // has no padding/border, y_offset == 0 and tallest == container_h.
        let tallest = group
            .col_heights
            .iter()
            .copied()
            .map(crate::units::Px::to_f32)
            .fold(0.0_f32, f32::max);
        let container_h = doc.get_unrounded_layout(mc_node_id).size.height;
        assert!(
            (group.y_offset.to_f32() + tallest - container_h).abs() < 1.0,
            "group bottom ({}) should match container height ({})",
            group.y_offset.to_f32() + tallest,
            container_h
        );
    }

    #[test]
    fn take_geometry_drains_table_and_is_idempotent() {
        // `take_geometry` must use `mem::take` semantics: the first call
        // returns the populated table, the second returns an empty one
        // (no double-counting). This is the contract Task 4's wrapper
        // relies on when the engine threads geometry into convert.
        let html = r#"<!doctype html><html><body>
            <div style="column-count: 2; column-gap: 0;">
              <p>a</p><p>b</p><p>c</p><p>d</p>
            </div>
        </body></html>"#;
        let mut doc = crate::blitz_adapter::parse(html, 400.0, &[]);
        crate::blitz_adapter::resolve(&mut doc);

        let column_styles = crate::column_css::ColumnStyleTable::new();
        let mut tree = FulgurLayoutTree::new(&mut doc, &column_styles);
        tree.layout_multicol_subtrees();

        let first = tree.take_geometry();
        assert!(
            !first.is_empty(),
            "first take should return the populated geometry"
        );
        let second = tree.take_geometry();
        assert!(
            second.is_empty(),
            "second take must be empty — no double-counting"
        );
    }

    // ── column-fill: auto (Task 5 Part A) ───────────────────────────

    #[test]
    fn column_fill_auto_leaves_later_columns_empty_when_content_fits() {
        // A single short paragraph inside a `column-count: 2; column-fill: auto`
        // container must land entirely in the first column — the second column
        // stays empty. Balance mode would split it roughly in half; auto must
        // not.
        //
        // We inject the `column-fill: auto` directive via the Phase A side-
        // table (not via inline CSS) because stylo 0.8.0 doesn't surface
        // `column-fill` for the servo engine blitz uses; that's exactly the
        // reason the side-table exists.
        //
        // The fixture text must fit in **one line at col_w**, not merely at
        // viewport width: the multicol hook re-breaks parley to col_w in
        // its measure step, and a paragraph that wraps to 2 lines there is
        // an overflow case that the inline-root split (Task 4) correctly
        // distributes across columns. Keep this single-word so this test
        // exercises the "content fits → don't split" path, not the overflow
        // branch.
        //
        // Test-coverage gap tracked at fulgur-aml4: this fixture used to
        // be `alpha alpha alpha alpha` and pinned auto-fill behaviour
        // closer to the budget boundary; after fulgur-6q5 the inline-root
        // split fired on it. fulgur-aml4 will add a separate test with a
        // bounded `avail_h` (e.g. `column-fill: auto; height: 40pt`) so
        // the auto-fill + overflow path is exercised against a non-trivial
        // budget.
        let html = r#"<!doctype html><html><body>
            <div id="mc" style="column-count: 2; column-gap: 0;">
              <p>alpha</p>
            </div>
        </body></html>"#;
        let mut doc = crate::blitz_adapter::parse(html, 400.0, &[]);
        crate::blitz_adapter::resolve(&mut doc);

        let mc_id = collect_multicol_node_ids(&doc)[0];

        let mut column_styles = crate::column_css::ColumnStyleTable::new();
        column_styles.insert(
            mc_id,
            crate::column_css::ColumnStyleProps {
                rule: None,
                fill: Some(crate::column_css::ColumnFill::Auto),
                ..Default::default()
            },
        );

        let geometry_table = run_pass(&mut doc, &column_styles);
        let mc_geom = geometry_table
            .get(&mc_id)
            .expect("multicol container should have a geometry entry");
        assert_eq!(mc_geom.groups.len(), 1);

        let group = &mc_geom.groups[0];
        assert_eq!(group.n, 2);
        assert_eq!(group.col_heights.len(), 2);
        assert!(
            group.col_heights[0].to_f32() > 0.0,
            "first column must contain the paragraph, got {:?}",
            group.col_heights
        );
        assert_eq!(
            group.col_heights[1].to_f32(),
            0.0,
            "column-fill: auto must leave the second column empty when content fits in the first, got {:?}",
            group.col_heights
        );
    }

    // ── Inline-root child split across columns (Task 4) ─────────────

    #[test]
    fn multicol_splits_single_inline_root_p_child_across_two_columns() {
        // Single <p> with enough text to force lines into both columns.
        // 200 px viewport, multicol uses column-count: 2, column-gap: 0 →
        // col_w ≈ 92 px. 30 alphas at 16px font is far more than 92 px ×
        // any sensible budget can hold in one column.
        let html = r#"<!doctype html><html><body>
            <div id="mc" style="column-count: 2; column-gap: 0;">
              <p style="font-size: 16px;">alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha</p>
            </div>
        </body></html>"#;
        let mut doc = crate::blitz_adapter::parse(html, 200.0, &[]);
        crate::blitz_adapter::resolve(&mut doc);

        let mc_id = collect_multicol_node_ids(&doc)[0];
        let column_styles = crate::column_css::ColumnStyleTable::new();
        let geometry_table = run_pass(&mut doc, &column_styles);
        let mc_geom = geometry_table
            .get(&mc_id)
            .expect("multicol container should have a geometry entry");
        assert_eq!(mc_geom.groups.len(), 1);
        let group = &mc_geom.groups[0];
        assert_eq!(group.n, 2);

        // Both columns must be filled.
        assert!(
            group.col_heights[0].to_f32() > 0.0,
            "col 0 must be filled, got {:?}",
            group.col_heights
        );
        assert!(
            group.col_heights[1].to_f32() > 0.0,
            "col 1 must be filled (the bug we're fixing), got {:?}",
            group.col_heights
        );

        // The split metadata must be populated.
        assert_eq!(
            group.paragraph_splits.len(),
            1,
            "exactly one inline-root child should have been split"
        );
        let split = &group.paragraph_splits[0];
        assert_eq!(split.column_slices.len(), 2);
        assert!(!split.column_slices[0].line_range.is_empty());
        assert!(!split.column_slices[1].line_range.is_empty());
    }

    #[test]
    fn multicol_does_not_slice_generic_inline_root_block_child() {
        // Case B paragraph slicing materialises only glyph runs. Generic
        // block inline roots may carry box semantics such as overflow,
        // padding, outlines, and backgrounds; slicing them as text would
        // bypass the normal block draw path and lose those box effects.
        let html = r#"<!doctype html><html><body>
            <div id="mc" style="columns: 2;">
              <div>Column1</div>
              <div style="overflow: hidden; padding: 2px">Column2<br>Column2 line2</div>
            </div>
        </body></html>"#;
        let mut doc = crate::blitz_adapter::parse(html, 400.0, &[]);
        crate::blitz_adapter::resolve(&mut doc);

        let mc_id = collect_multicol_node_ids(&doc)[0];
        let column_styles = crate::column_css::ColumnStyleTable::new();
        let geometry_table = run_pass(&mut doc, &column_styles);
        let mc_geom = geometry_table
            .get(&mc_id)
            .expect("multicol container should have a geometry entry");
        assert_eq!(mc_geom.groups.len(), 1);
        let group = &mc_geom.groups[0];

        assert!(
            group.paragraph_splits.is_empty(),
            "generic block children must stay on the atomic block path, got {:?}",
            group.paragraph_splits,
        );
    }

    /// fulgur-6q5 Fix 3: when an inline-root paragraph follows an atomic
    /// sibling that already consumed part of column 0, the slicer must
    /// see the reduced first-column remainder so its per-column line
    /// distribution lines up with where the distribute loop will actually
    /// place each slice. Otherwise the placement loop reroutes slices
    /// across columns and the per-column accumulator overwrites them —
    /// silently dropping lines.
    ///
    /// Regression invariant: total lines emitted across `column_slices`
    /// must equal the source parley layout's line count. Pre-fix the
    /// total would be smaller than the line count whenever the bug
    /// triggered.
    #[test]
    fn multicol_split_inline_root_after_atomic_sibling_does_not_drop_lines() {
        // Two children: a tall atomic <p> followed by a long inline-root
        // <p>. With column-count: 2 and the atomic child filling roughly
        // half of column 0, the inline-root paragraph's pre-slice must
        // start at the reduced first-column remainder (not a fresh
        // budget).
        let html = r#"<!doctype html><html><body>
            <div id="mc" style="column-count: 2; column-gap: 0;">
              <p style="height: 60px; background: #eee; margin: 0;">short</p>
              <p style="font-size: 16px; margin: 0;">alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha</p>
            </div>
        </body></html>"#;
        let mut doc = crate::blitz_adapter::parse(html, 200.0, &[]);
        crate::blitz_adapter::resolve(&mut doc);

        let mc_id = collect_multicol_node_ids(&doc)[0];
        let column_styles = crate::column_css::ColumnStyleTable::new();
        let geometry_table = run_pass(&mut doc, &column_styles);
        let mc_geom = geometry_table
            .get(&mc_id)
            .expect("multicol container should have a geometry entry");
        let group = &mc_geom.groups[0];

        // Both columns must end up with content (the long paragraph
        // straddles them after the atomic sibling fills part of col 0).
        assert!(
            group.col_heights[0].to_f32() > 0.0,
            "col 0 must be filled, got {:?}",
            group.col_heights,
        );
        assert!(
            group.col_heights[1].to_f32() > 0.0,
            "col 1 must be filled, got {:?}",
            group.col_heights,
        );

        // Exactly one paragraph_split entry (for the long inline-root).
        assert_eq!(
            group.paragraph_splits.len(),
            1,
            "expected one ParagraphSplitEntry for the long inline-root, got {}",
            group.paragraph_splits.len(),
        );
        let split = &group.paragraph_splits[0];

        // The total number of lines distributed across columns must
        // equal the source parley layout's line count. If the slicer
        // didn't track the first-column remainder, two slices would
        // collide on the same column and the BTreeMap-backed
        // `by_col[idx] = Some(...)` collector would clobber the earlier
        // one, dropping its lines.
        let source_node = doc.get_node(split.source_node_id).expect("source node");
        let elem = source_node.element_data().expect("element data");
        let text_layout = elem
            .inline_layout_data
            .as_ref()
            .expect("inline layout data");
        let parley_line_count = text_layout.layout.lines().count();
        let total_lines: usize = split.column_slices.iter().map(|s| s.line_range.len()).sum();
        assert_eq!(
            total_lines,
            parley_line_count,
            "no lines may be dropped by slice placement: \
             column_slices={:?}, parley_line_count={}",
            split
                .column_slices
                .iter()
                .map(|s| s.line_range.clone())
                .collect::<Vec<_>>(),
            parley_line_count,
        );
    }

    #[test]
    fn multicol_splits_self_inline_root_container_with_bare_text() {
        // Bare text directly inside the multicol container — the div itself
        // is inline-root, no <p> wrapper. Case A of fulgur-6q5: the
        // container's own parley layout is shaped at the container's content
        // width and Blitz does NOT call `compute_child_layout` on the
        // container itself, so re-breaking at `col_w` requires a local
        // clone+`break_all_lines` inside the multicol hook.
        let html = r#"<!doctype html><html><body>
            <div id="mc" style="column-count: 2; column-gap: 0; font-size: 16px;">alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha alpha</div>
        </body></html>"#;
        let mut doc = crate::blitz_adapter::parse(html, 200.0, &[]);
        crate::blitz_adapter::resolve(&mut doc);

        let mc_id = collect_multicol_node_ids(&doc)[0];
        let column_styles = crate::column_css::ColumnStyleTable::new();
        let geometry_table = run_pass(&mut doc, &column_styles);
        let mc_geom = geometry_table
            .get(&mc_id)
            .expect("multicol container should have a geometry entry");
        let group = &mc_geom.groups[0];
        assert!(
            group.col_heights[0].to_f32() > 0.0,
            "col 0 must be filled, got {:?}",
            group.col_heights
        );
        assert!(
            group.col_heights[1].to_f32() > 0.0,
            "self-inline-root container must spread lines across both columns, got {:?}",
            group.col_heights
        );
        assert_eq!(group.paragraph_splits.len(), 1);
        assert_eq!(group.paragraph_splits[0].source_node_id, mc_id);
    }

    #[test]
    fn multicol_self_inline_root_column_fill_auto_leaves_trailing_columns_empty() {
        // Case A + column-fill: auto → greedy fill (CSS Multi-column Level 1
        // §6.1): all lines that fit within `avail_h` go into col 0 first;
        // col 1 stays empty when col 0 absorbs everything. Exercises the
        // `ColumnFill::Auto` arm in `layout_self_inline_root_container`,
        // which uses `budget = avail_h` rather than `ceil(total_h / n)`.
        //
        // The fixture must wrap to ≥ 2 lines at `col_w` so the balance
        // branch (`budget = ceil(total_h / n)`) would distribute the lines
        // across both columns, while auto with `avail_h ≥ total_h` keeps
        // them all in col 0. We force `avail_h` large via `height: 200px`
        // on the container (Taffy passes the container's prior-layout
        // height as `available_space`); without that, `avail_h` collapses
        // to the single-line container height and auto/balance produce
        // the same `[h, h]` distribution.
        let html = r#"<!doctype html><html><body>
            <div id="mc" style="column-count: 2; column-gap: 0; font-size: 16px; height: 200px;">alpha alpha alpha alpha</div>
        </body></html>"#;
        let mut doc = crate::blitz_adapter::parse(html, 200.0, &[]);
        crate::blitz_adapter::resolve(&mut doc);

        let mc_id = collect_multicol_node_ids(&doc)[0];
        // Inject column-fill: auto via the Phase A side-table (stylo 0.8.0
        // doesn't surface `column-fill` for the servo engine blitz uses;
        // same pattern as
        // `column_fill_auto_leaves_later_columns_empty_when_content_fits`).
        let mut column_styles = crate::column_css::ColumnStyleTable::new();
        column_styles.insert(
            mc_id,
            crate::column_css::ColumnStyleProps {
                rule: None,
                fill: Some(crate::column_css::ColumnFill::Auto),
                ..Default::default()
            },
        );

        let geometry_table = run_pass(&mut doc, &column_styles);
        let mc_geom = geometry_table
            .get(&mc_id)
            .expect("multicol container should have a geometry entry");
        assert_eq!(mc_geom.groups.len(), 1);
        let group = &mc_geom.groups[0];
        assert_eq!(group.n, 2);
        assert!(
            group.col_heights[0].to_f32() > 0.0,
            "col 0 must be filled, got {:?}",
            group.col_heights
        );
        assert_eq!(
            group.col_heights[1].to_f32(),
            0.0,
            "column-fill: auto must leave col 1 empty when content fits in col 0, got {:?}",
            group.col_heights
        );
    }

    // ── convert.rs integration: MulticolRule entry emission (Task 5 Part C) ──

    #[test]
    fn convert_emits_multicol_rule_entry_when_rule_defined() {
        // End-to-end wiring probe: HTML with `column-rule` must populate a
        // `MulticolRuleEntry` in `Drawables.multicol_rules`. Drives the
        // full render pipeline (Engine → parse → column_css harvest →
        // multicol hook → convert) minus GCPM — which is irrelevant here —
        // via `build_drawables_for_testing_no_gcpm`.
        let html = r#"<!doctype html><html><head><style>
            .mc {
                column-count: 2;
                column-gap: 20pt;
                column-rule: 2pt solid red;
            }
        </style></head><body>
          <div class="mc">
            <p>alpha alpha alpha alpha</p>
            <p>beta beta beta beta</p>
            <p>gamma gamma gamma gamma</p>
            <p>delta delta delta delta</p>
          </div>
        </body></html>"#;

        let engine = crate::Engine::builder()
            .page_size(crate::config::PageSize {
                width: 400.0,
                height: 600.0,
            })
            .build();
        let drawables = engine.build_drawables_for_testing_no_gcpm(html);

        assert!(
            !drawables.multicol_rules.is_empty(),
            "convert must emit a MulticolRuleEntry when column-rule is defined"
        );
        let (_, entry) = drawables
            .multicol_rules
            .iter()
            .next()
            .expect("at least one multicol rule entry");
        assert_eq!(entry.rule.style, crate::column_css::ColumnRuleStyle::Solid);
        assert!(
            (entry.rule.width.to_f32() - 2.0).abs() < 1e-3,
            "width should be 2pt, got {}",
            entry.rule.width.to_f32()
        );
        assert_eq!(entry.rule.color, [255, 0, 0, 255]);
        assert!(
            !entry.groups.is_empty(),
            "geometry must have at least one ColumnGroup"
        );
    }

    #[test]
    fn convert_does_not_emit_multicol_rule_without_rule() {
        // Multicol container with no `column-rule` must not register a
        // `MulticolRuleEntry`. Guards against the entry leaking into every
        // multicol render.
        let html = r#"<!doctype html><html><body>
          <div style="column-count: 2; column-gap: 0;">
            <p>alpha alpha alpha alpha</p>
            <p>beta beta beta beta</p>
          </div>
        </body></html>"#;

        let engine = crate::Engine::builder()
            .page_size(crate::config::PageSize {
                width: 400.0,
                height: 600.0,
            })
            .build();
        let drawables = engine.build_drawables_for_testing_no_gcpm(html);
        assert!(
            drawables.multicol_rules.is_empty(),
            "multicol without column-rule must not produce a MulticolRuleEntry"
        );
    }

    // ── slice_lines_by_budget: untested branches ─────────────────────

    #[test]
    fn slice_lines_by_budget_n1_all_lines_go_to_single_column() {
        // When n=1, `last_col` is always true: the overflow guard
        // (`!last_col`) is never satisfied, so every line is absorbed by
        // the single column regardless of budget.
        let heights = [10.0_f32, 20.0, 30.0];
        let slices = slice_lines_by_budget(&heights, 15.0, 1);
        assert_eq!(slices.len(), 1);
        assert_eq!(slices[0], (0..3, 60.0));
    }

    #[test]
    fn slice_lines_by_budget_more_columns_than_lines_pads_empty_slices() {
        // 3 lines into 5 columns at budget=10: one line per column for
        // columns 0-2; columns 3 and 4 receive empty ranges.
        let heights = [10.0_f32, 10.0, 10.0];
        let slices = slice_lines_by_budget(&heights, 10.0, 5);
        assert_eq!(slices.len(), 5);
        assert_eq!(slices[0], (0..1, 10.0));
        assert_eq!(slices[1], (1..2, 10.0));
        assert_eq!(slices[2], (2..3, 10.0));
        assert_eq!(slices[3], (3..3, 0.0)); // empty — no more lines
        assert_eq!(slices[4], (3..3, 0.0)); // empty — no more lines
    }

    #[test]
    fn slice_lines_by_budget_zero_budget_monolithic_rule_forces_one_line_per_non_last_column() {
        // budget=0: adding any positive-height line to a non-last column
        // immediately exceeds the budget (consumed + h > 0.0 for h > 0).
        // The monolithic-line rule still forces the first line of each
        // non-last column to be placed, so each non-last column gets
        // exactly one line and the final column absorbs the remainder.
        let heights = [10.0_f32, 10.0, 10.0];
        let slices = slice_lines_by_budget(&heights, 0.0, 2);
        assert_eq!(slices.len(), 2);
        assert_eq!(slices[0], (0..1, 10.0)); // col 0: one line (monolithic rule)
        assert_eq!(slices[1], (1..3, 20.0)); // col 1 (last): absorbs the rest
    }

    // ── slice_lines_with_first_col_remainder: untested branches ──────

    #[test]
    fn slice_lines_with_remainder_remaining_cols_1_single_column_absorbs_all() {
        // remaining_cols=1 means `last_col` is always true, so the
        // "zero-budget early emit" guard (`!last_col`) is never satisfied
        // even when first_col_remainder is zero. All lines are absorbed.
        let heights = [10.0_f32; 5];
        let slices =
            slice_lines_with_first_col_remainder(&heights, 0.0, /*full_budget*/ 30.0, 1);
        assert_eq!(slices.len(), 1);
        assert_eq!(slices[0].0, 0..5, "single column must absorb all lines");
        assert_eq!(slices[0].1, 50.0);
    }

    #[test]
    fn slice_lines_with_remainder_negative_first_col_is_clamped_to_zero_and_emits_empty_slice() {
        // A negative first_col_remainder is clamped to 0.0 via `.max(0.0)`,
        // which triggers the "zero budget → emit empty slice" path for
        // non-last columns. Subsequent columns use full_budget.
        let heights = [10.0_f32; 5];
        let slices = slice_lines_with_first_col_remainder(
            &heights, -5.0, // negative → clamped to 0.0
            /*full_budget*/ 30.0, /*remaining_cols*/ 2,
        );
        assert_eq!(slices.len(), 2);
        // col 0: remainder was 0 and it's not the last col → empty slice.
        assert_eq!(slices[0], (0..0, 0.0));
        // col 1 (last): full_budget=30 absorbs all 5 lines (overflow allowed).
        assert_eq!(slices[1].0, 0..5);
    }

    // ── fits_in_n_columns: boundary and zero-height cases ────────────

    #[test]
    fn fits_in_n_columns_exact_budget_boundary_does_not_trigger_overflow() {
        // The overflow condition is `col_y + size.height > budget` (strict >).
        // When col_y + h == budget exactly, the item must stay in the current
        // column (no advance). Two items of height 10 in n=1, budget=20:
        //   • item 0: col_y=0, 0>0 false → add. col_y=10.
        //   • item 1: col_y=10, 10+10=20, 20>20 false → add. col_y=20.
        // Returns true (fits). budget=19 would return false (10+10=20>19).
        let children = fake_sized(2, 10.0);
        assert!(
            fits_in_n_columns(&children, 1, 20.0),
            "col_y + h == budget must not trigger overflow (strict >)"
        );
        assert!(
            !fits_in_n_columns(&children, 1, 19.0),
            "col_y + h > budget must overflow and spill (single column)"
        );
    }

    #[test]
    fn fits_in_n_columns_zero_height_items_never_trigger_overflow() {
        // Zero-height items leave col_y at 0.0 forever. The guard
        // `col_y > 0.0` is never satisfied, so they never advance to the
        // next column and always return true regardless of n or budget.
        let children: Vec<(NodeId, Size<f32>)> = (0..10usize)
            .map(|i| {
                (
                    NodeId::from(i),
                    Size {
                        width: 100.0,
                        height: 0.0,
                    },
                )
            })
            .collect();
        assert!(fits_in_n_columns(&children, 1, 0.0));
        assert!(fits_in_n_columns(&children, 1, 100.0));
        assert!(fits_in_n_columns(&children, 3, 0.0));
    }

    // ── resolve_column_layout: count == fits_count tie ───────────────

    #[test]
    fn resolve_column_layout_count_equals_fits_count_tie_uses_same_result_as_count_only() {
        // When `count == fits_count(width)`, `min(count, fits_count)` equals
        // count, so the result is the same as the count-only path — but the
        // `(Some(n), Some(w))` branch is taken instead of `(Some(n), None)`.
        //
        // content_w=300, gap=10, column-width=100:
        //   fits_count(100) = floor((300+10)/(100+10)) = floor(2.818…) = 2
        // column-count=2: min(2, 2) = 2 (tie). col_w = (300 − 10) / 2 = 145.
        let (n_both, w_both) = resolve_column_layout(300.0, Some(2), Some(100.0), 10.0);
        let (n_count, w_count) = resolve_column_layout(300.0, Some(2), None, 10.0);
        assert_eq!(n_both, n_count, "tie must yield same n as count-only");
        assert!(
            (w_both - w_count).abs() < 1e-3,
            "tie must yield same col_w as count-only: both={w_both}, count={w_count}"
        );
        assert_eq!(n_both, 2);
        assert!(
            (w_both - 145.0).abs() < 1e-3,
            "col_w expected 145, got {w_both}"
        );
    }

    // ── balance_budget: edge cases ───────────────────────────────────

    #[test]
    fn balance_budget_empty_children_returns_smallest_ideal() {
        // No children → `fits_in_n_columns` is vacuously true on the first
        // iteration (ideal = max(ceil(0/n), 1) = 1). Returns 1.0.
        let children: Vec<(NodeId, Size<f32>)> = vec![];
        let budget = balance_budget(&children, 2, 100.0, 0.0);
        assert!(
            (budget - 1.0).abs() < 0.01,
            "empty children: expected budget=1.0, got {budget}"
        );
    }

    #[test]
    fn balance_budget_single_item_fits_immediately_at_ideal() {
        // 1 item of height 10 in n=2: ideal = ceil(10/2) = 5.
        // `fits_in_n_columns([10], 2, 5)`:
        //   col_y=0, 0>0 false → add h=10. col_y=10. (loop ends)
        //   Returns true → budget converges at 5 on the first iteration.
        let children = fake_sized(1, 10.0);
        let budget = balance_budget(&children, 2, 100.0, 10.0);
        assert!(
            (budget - 5.0).abs() < 0.01,
            "single item: expected ideal budget=5.0, got {budget}"
        );
    }

    // ── resolve_column_layout: fits_count denom ≤ 0 branch ──────────────

    #[test]
    fn resolve_column_layout_negative_gap_clamps_fits_count_to_one() {
        // When column-gap magnitude exceeds column-width, the denominator in
        // fits_count (= w + gap) is ≤ 0. The defensive branch returns 1 to
        // avoid division-by-zero or negative counts.
        // gap=-2.0, width=1.0: denom = 1.0 + (-2.0) = -1.0 ≤ 0 → fits_count = 1.
        let (n, w) = resolve_column_layout(300.0, None, Some(1.0), -2.0);
        assert_eq!(n, 1);
        // With n=1 and gap contributing nothing, col_w = avail = 300.
        assert!((w - 300.0).abs() < 1e-3, "col_w={w}");
    }

    // ── layout_column_group: zero total_h → balance budget zero ─────────

    #[test]
    fn zero_height_children_give_zero_balance_budget() {
        // A multicol container whose block children all measure to height=0
        // drives total_h to 0.0 in layout_column_group, exercising the
        // `total_h <= 0.0 → budget = 0` Balance-mode branch (line 1071).
        let html = r#"<!doctype html><html><body>
            <div style="column-count: 2; column-gap: 0;">
              <div></div>
            </div>
        </body></html>"#;
        let mut doc = crate::blitz_adapter::parse(html, 400.0, &[]);
        crate::blitz_adapter::resolve(&mut doc);

        let column_styles = crate::column_css::ColumnStyleTable::new();
        let mut tree = FulgurLayoutTree::new(&mut doc, &column_styles);
        let laid_out = tree.layout_multicol_subtrees();
        assert_eq!(laid_out, 1);

        let geom = tree.take_geometry();
        assert_eq!(geom.len(), 1);
        let mc_geom = geom.values().next().unwrap();
        let group = &mc_geom.groups[0];
        assert_eq!(group.n, 2);
        assert!(
            group.col_heights.iter().all(|h| h.to_f32() <= 0.01),
            "zero-height children must produce near-zero column heights: {:?}",
            group.col_heights
        );
    }

    // ── parley_layout_is_glyph_run_only: InlineBox arm ──────────────────

    #[test]
    fn case_a_multicol_with_inline_block_falls_back_to_atomic_placement() {
        // A multicol container that IS an inline root (Case A) containing an
        // inline-block element (which Parley represents as an InlineBox) must
        // not be split column-by-column, since GlyphRun materialisation would
        // silently drop InlineBox content. The layout hook falls back:
        // geometry is recorded but `paragraph_splits` is empty (whole
        // paragraph stays atomic in column 0). Covers lines 847-902 and 1494.
        let html = r#"<!doctype html><html><body>
            <div style="column-count: 2; column-gap: 0;">
              text <span style="display: inline-block; width: 20px; height: 20px;"></span> more
            </div>
        </body></html>"#;
        let mut doc = crate::blitz_adapter::parse(html, 400.0, &[]);
        crate::blitz_adapter::resolve(&mut doc);

        let column_styles = crate::column_css::ColumnStyleTable::new();
        let mut tree = FulgurLayoutTree::new(&mut doc, &column_styles);
        let laid_out = tree.layout_multicol_subtrees();
        assert_eq!(laid_out, 1);

        let geom = tree.take_geometry();
        assert_eq!(
            geom.len(),
            1,
            "geometry must be recorded even on the fallback path"
        );
        let mc_geom = geom.values().next().unwrap();
        let group = &mc_geom.groups[0];
        assert!(
            group.paragraph_splits.is_empty(),
            "InlineBox fallback must not produce paragraph splits, got: {:?}",
            group.paragraph_splits
        );
    }

    // ── resolve_calc_value: CSS calc() with a percentage component ──────────

    #[test]
    fn multicol_calc_mixed_padding_triggers_resolve_calc_value() {
        // `calc(10% + 5px)` mixes a percentage and an absolute length.
        // Stylo cannot resolve it at computed time, so stylo_taffy stores it
        // as an opaque calc pointer (`CompactLength::is_calc()` == true).
        // When `compute_multicol_layout` calls `resolve_or_zero` on the
        // padding (lines 527-528 of multicol_layout.rs), the closure
        //   `|val, b| tree.resolve_calc_value(val, b)`
        // is invoked, which exercises `FulgurLayoutTree::resolve_calc_value`
        // (lines 389-391) delegating to `BaseDocument::resolve_calc_value`.
        //
        // In contrast, a pure-percentage padding (`padding: 10%`) is stored
        // as `Percent(0.1)` — `is_calc()` is false, the closure is skipped,
        // and those lines stay uncovered.
        //
        // With body margin:0 and viewport 400px the containing block is 400px
        // wide. `calc(10% + 5px)` resolves to 40 + 5 = 45px on every side.
        let html = r#"<!doctype html><html><body style="margin:0">
            <div id="mc" style="column-count: 2; column-gap: 0; padding: calc(10% + 5px);">
              <p id="a">alpha alpha alpha alpha</p>
              <p id="b">beta beta beta beta</p>
            </div>
        </body></html>"#;
        let mut doc = crate::blitz_adapter::parse(html, 400.0, &[]);
        crate::blitz_adapter::resolve(&mut doc);
        let column_styles = crate::column_css::ColumnStyleTable::new();
        let mut tree = FulgurLayoutTree::new(&mut doc, &column_styles);
        tree.layout_multicol_subtrees();

        let a = layout_of_id(&doc, "a");
        // padding-left = calc(10% + 5px) = 45px → child.x must reflect this inset.
        assert!(
            (a.location.x - 45.0).abs() < 2.0,
            "calc() padding-left expected ≈ 45, got {}",
            a.location.x
        );
        // padding-top = calc(10% + 5px) = 45px → first child.y must reflect this inset.
        assert!(
            (a.location.y - 45.0).abs() < 2.0,
            "calc() padding-top expected ≈ 45, got {}",
            a.location.y
        );
    }

    // ── resolve_column_layout: fits_count else branch ────────────────────────

    /// When `width + gap <= 0.0` the inner `fits_count` closure falls back to
    /// returning 1 rather than dividing by zero. This requires a negative gap
    /// which CSS does not produce, but the function accepts any `f32`.
    #[test]
    fn resolve_width_with_negative_gap_larger_than_width_falls_back_to_one() {
        // gap = -10.0, column-width hint = 5.0 → denom = 5 + (-10) = -5 ≤ 0 → else → 1
        let (n, w) = resolve_column_layout(200.0, None, Some(5.0), -10.0);
        assert_eq!(n, 1, "denom ≤ 0 must not produce more than one column");
        // col_w with n=1 and gap=-10: (200 - (-10)*(1-1)) / 1 = 200 → max(0) = 200
        assert!(w >= 0.0, "column width must not be negative: {w}");
    }

    // ── clear_subtree_cache_inner: depth-limit and absent-node branches ──────

    #[test]
    fn clear_subtree_cache_inner_at_max_depth_returns_immediately() {
        // When depth == MAX_DOM_DEPTH the function must bail out before
        // touching any node — exercising the `if depth >= MAX_DOM_DEPTH { return; }`
        // guard (line 1544).
        //
        // Verification strategy:
        //   1. After `resolve()`, Taffy populates every node's layout cache via
        //      `CacheTree::cache_store` — `cache.is_empty()` returns false.
        //   2. `clear_subtree_cache_inner` at `MAX_DOM_DEPTH` must be a no-op:
        //      the cache must remain non-empty afterward.
        //   3. By contrast, calling at depth=0 (the normal path) must actually
        //      clear the cache — confirming that clearing itself works and the
        //      MAX_DOM_DEPTH call was a genuine early return, not a silent no-op
        //      caused by some other reason.
        let html = r#"<!doctype html><html><body>
            <div style="column-count: 2;"><p>text</p></div>
        </body></html>"#;
        let mut doc = crate::blitz_adapter::parse(html, 400.0, &[]);
        crate::blitz_adapter::resolve(&mut doc);

        let root = doc.root_element().id;

        // Pre-condition: Taffy caches layout results during resolve().
        let pre = doc.get_node(root).is_none_or(|n| n.cache.is_empty());
        assert!(
            !pre,
            "resolve() must populate the root node cache (pre-condition for this test)"
        );

        // Depth-limit call: cache must be unchanged (still non-empty).
        clear_subtree_cache_inner(&mut doc, root, crate::MAX_DOM_DEPTH);
        let after_limit = doc.get_node(root).is_none_or(|n| n.cache.is_empty());
        assert!(
            !after_limit,
            "depth-limit guard must not clear the root node cache"
        );

        // Contrast: depth=0 must actually clear the cache.
        clear_subtree_cache_inner(&mut doc, root, 0);
        let after_zero = doc.get_node(root).is_some_and(|n| n.cache.is_empty());
        assert!(
            after_zero,
            "depth=0 must clear the root node cache (confirms clearing itself works)"
        );

        // Document remains operational.
        let column_styles = crate::column_css::ColumnStyleTable::new();
        let mut tree = FulgurLayoutTree::new(&mut doc, &column_styles);
        let laid_out = tree.layout_multicol_subtrees();
        assert_eq!(
            laid_out, 1,
            "document must remain operable after depth-limit no-op"
        );
    }

    #[test]
    fn clear_subtree_cache_inner_absent_node_returns_without_panic() {
        // When `node_id` does not exist in the document, `get_node_mut` returns
        // `None` — exercising the `else { return; }` branch (lines 1552–1553).
        // Passing a large id that is guaranteed not to be in the parsed document.
        let html = r#"<!doctype html><html><body><p>hello</p></body></html>"#;
        let mut doc = crate::blitz_adapter::parse(html, 400.0, &[]);
        crate::blitz_adapter::resolve(&mut doc);

        clear_subtree_cache_inner(&mut doc, 9_999_999, 0);
        // No panic ⇒ the absent-node guard fired correctly.
    }
}
