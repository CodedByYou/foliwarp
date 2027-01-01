//! Taffy-hooked block-level paginator (fulgur-4cbc).
//!
//! Sibling of [`crate::multicol_layout`]. The multicol module proves the
//! `LayoutPartialTree` wrapper pattern works for routing one CSS feature
//! through fulgur-owned layout while leaving the rest to `BaseDocument`;
//! this module applies the same idiom to page fragmentation.
//!
//! # Status: production-wired, observational consumer
//!
//! [`run_pass_with_break_styles`] is invoked once per render from
//! `engine.rs` after `multicol_layout::run_pass`. The production path
//! skips `taffy::compute_root_layout` and calls
//! [`fragment_pagination_root`] directly: it walks the body's direct
//! block children's existing `final_layout` — descending into Parley
//! line metrics for inline roots — and records the would-be page
//! geometry in a `PaginationGeometryTable`. Re-driving Taffy on body
//! re-stores every descendant's layout fields and introduces sub-pixel
//! floating-point drift that breaks `examples_determinism`'s byte-wise
//! PDF comparison; see [`PaginationLayoutTree::drive_taffy_root_layout`]
//! for the full root cause.
//!
//! The wrapper's `LayoutPartialTree` / `RoundTree` / `CacheTree` /
//! `TraversePartialTree` impls (which dispatch body's layout into
//! [`compute_pagination_layout`] via `taffy::compute_root_layout`) are
//! kept compile-time live as scaffolding for a future per-strip
//! constrained variant; the `taffy_driven_dispatch_matches_direct_walk`
//! test exercises them at runtime and asserts geometry parity with the
//! production direct walk.
//!
//! Today the engine drops the returned table (`let _pagination_geometry
//! = …`). Follow-up work will capture the table on `ConvertContext`
//! and wire downstream consumers (counter / string-set replacement,
//! per-page repetition redesign, …).
//!
//! # Coverage
//!
//! The wrapper is currently exercised against the body subtree only.
//! Anything nested inside body's direct children continues to use
//! Blitz's normal layout dispatch, and the fragmenter post-walks
//! `final_layout` rather than re-issuing per-strip
//! `compute_child_layout` calls. The fulgur-ik6o probe established
//! that constraining `available_space.height` does not change Taffy's
//! block-layout output — see
//! `docs/plans/2026-04-28-pagination-layout-spike.md`.
//!
//! # Features wired today
//!
//! - Block-level fragmentation against `page_height_px`
//!   ([`fragment_pagination_root`]).
//! - Inline-aware split at Parley line boundaries
//!   ([`fragment_inline_root`], reads `inline_layout_data` populated by
//!   `resolve()`).
//! - `break-before` / `break-after` / `break-inside: avoid` from the
//!   shared [`crate::column_css::ColumnStyleTable`] side-table.
//!
//! # Production extension points
//!
//! [`collect_string_set_states`] and [`implied_page_count`] are `pub`
//! for use by `render_v2` and friends. [`append_position_fixed_fragments`]
//! is wired into `engine.rs` so v2's geometry-driven dispatch can
//! repeat `position: fixed` elements on every page (`is_repeat=true`
//! on the resulting `PaginationGeometry`).

use crate::units::F32Units;
use blitz_dom::BaseDocument;
use std::collections::{BTreeMap, BTreeSet};
use style::values::specified::box_::DisplayInside;
use taffy::{
    AvailableSpace, CacheTree, LayoutPartialTree, NodeId, RoundTree, Size, TraversePartialTree,
    TraverseTree,
};

/// One placement slot recorded per (source node × page).
///
/// `x`, `y`, `width`, `height` are type-enforced CSS pixels
/// ([`crate::units::Px`]) — Taffy's native unit — and `y` is measured from
/// the page's content-box top. The convert / draw layer is responsible for
/// px→pt conversion ([`crate::units::Px::in_pt`]) before reaching Krilla.
#[derive(Clone, Debug, PartialEq)]
pub struct Fragment {
    pub page_index: u32,
    pub x: crate::units::Px,
    pub y: crate::units::Px,
    pub width: crate::units::Px,
    pub height: crate::units::Px,
}

/// Per-source-node geometry: every page on which the node has a placement.
///
/// For the block-only fragmenter the vector is normally length 1 (the node
/// fits on one page). A node taller than the page produces multiple
/// fragments — but in the current measurement-only implementation we
/// emit it as a single oversized fragment on the page where its top
/// edge lands, because we have no inline / break point information yet.
///
/// # Repeat vs. split semantics
///
/// `is_repeat = false` (default): the vector represents a *split* —
/// each fragment is one slice of the same content, so consumers
/// accumulate `frag.height` to recover where to slice paragraph lines
/// or block content.
///
/// `is_repeat = true`: the vector represents *per-page repetition* —
/// every fragment carries the full content (`width` / `height` ==
/// the full element size). Consumers must NOT slice; each fragment
/// is a complete redraw at the same coordinates. Used by
/// [`append_position_fixed_fragments`] for `position: fixed` elements
/// that repeat on every page.
#[derive(Clone, Debug)]
pub struct PaginationGeometry {
    pub fragments: Vec<Fragment>,
    /// Producers: `append_position_fixed_fragments` (`position: fixed`)
    /// and `append_repeated_header_fragments` (a repeating
    /// `table-header-group` and every descendant of its cells, which
    /// includes multicol containers — see `fulgur-naj7.12`). Consumers
    /// must treat the fragments as copies of the whole node, never as
    /// slices of it.
    pub is_repeat: bool,
    /// Unsnapped physical origin on a rebased page. The stitched
    /// position is used until fragmentation produces a new phase.
    pub local_y: f32,
    /// Fractional part lost when a resumed row ends on a painted
    /// edge. Layout units fit in the padding next to is_repeat.
    pub resume_units: i8,
    /// Origin has already been snapped including the sheet margin.
    pub physical: bool,
    /// Lines on the resumed sheet of a decorated two-fragment paragraph.
    /// Frame heights include unused space and cannot encode this boundary.
    pub trailing_lines: u8,
}

impl Default for PaginationGeometry {
    fn default() -> Self {
        // A single fragment is the common case. Never reserve four up front.
        Self { fragments: Vec::with_capacity(1), is_repeat: false, local_y: f32::NAN, physical: false, resume_units: 0, trailing_lines: 0 }
    }
}

impl PaginationGeometry {
    /// Unsplit, moved boxes can use the physical phase only when the
    /// layout coordinate snaps to this fragment. Other formatting contexts
    /// may still store a position in the stitched document here.
    pub(crate) fn moved_box(&self) -> Option<&Fragment> {
        let [f] = self.fragments.as_slice() else { return None };
        (!self.is_repeat && f.page_index > 0 && (self.physical || self.local_y.round() == f.y.to_f32())).then_some(f)
    }

    /// Whether this node's content was *split* across multiple pages —
    /// i.e. each fragment is a slice of the same content. Returns
    /// `false` when the geometry represents per-page repetition
    /// (`is_repeat == true`), because in that case every fragment
    /// carries the full content and slicers must NOT subdivide it.
    pub fn is_split(&self) -> bool {
        !self.is_repeat && self.fragments.len() > 1
    }
}

/// Side-table mapping DOM `usize` NodeIds to their pagination geometry.
///
/// `BTreeMap` for the same determinism reason as
/// [`crate::multicol_layout::MulticolGeometryTable`]: PDF byte order
/// downstream depends on iteration order.
pub type PaginationGeometryTable = BTreeMap<usize, PaginationGeometry>;

fn pending_break(geometry: &PaginationGeometryTable, id: usize, page: u32) -> bool {
    geometry.get(&id).and_then(|g| g.fragments.last()).is_some_and(|f| f.page_index < page)
}

/// Taffy tree wrapper that intercepts the pagination root through
/// `compute_child_layout` and routes it through fulgur's own
/// page-stripping logic.
///
/// `page_height_px` is the height of the page content area (after the
/// engine has subtracted page-margin / `@page` margins). The wrapper
/// borrows the `BaseDocument` for one pass and is discarded; the
/// `geometry` it accumulates is drained via [`Self::take_geometry`] so
/// callers can either thread it into `ConvertContext` or drop it for
/// observational use.
pub struct PaginationLayoutTree<'a> {
    pub(crate) doc: &'a mut BaseDocument,
    pub(crate) page_height_px: f32,
    pub(crate) geometry: PaginationGeometryTable,
    /// Cached id of the `<body>` element, if any. Used as the
    /// fragmentation root for the block-only fragmenter. `None` means the
    /// document had no body and the pass becomes a no-op.
    pub(crate) body_id: Option<usize>,
    /// fulgur-k0g0: `break-before` / `break-after` / `break-inside`
    /// per node, harvested by
    /// [`crate::blitz_adapter::extract_column_style_table`]. The table
    /// is shared with `multicol_layout`, so the pagination fragmenter
    /// does not maintain its own break-style extraction. `None` means
    /// "no break properties set anywhere", which the fragmenter treats
    /// as all-`Auto`.
    pub(crate) column_styles: Option<&'a crate::column_css::ColumnStyleTable>,
    /// fulgur-s67g Phase 2.2: `position: running()` element instances
    /// registered by [`crate::blitz_adapter::RunningElementPass`].
    /// `fragment_pagination_root` consults this store to skip running-
    /// named children — they are placed into `@page` margin boxes per
    /// page, not into the body's flow, so they must not contribute to
    /// the body cursor or page-fragment geometry. `None` (the default
    /// for unit-test entry points) means "no running mappings"; the
    /// fragmenter treats every body child as in-flow.
    pub(crate) running_store: Option<&'a crate::gcpm::running::RunningElementStore>,
    /// fulgur-uebl: per-element used page-name (CSS Page 3 §5.3),
    /// resolved from the same author-facing `page` declarations the
    /// `column_styles` table carries. The fragmenter consults this when
    /// a child is iterated: if its used page-name differs from the
    /// previously-placed sibling's, an implicit forced page break is
    /// induced before the child. `None` means the document has no
    /// `page` declarations and the fragmenter skips the comparison
    /// entirely.
    pub(crate) used_page_names: Option<crate::blitz_adapter::UsedPageNameTable>,
    // Column plans are consumed only after successful pagination.
    columns: Option<(&'a mut crate::multicol_layout::MulticolGeometryTable, &'a mut columns::PagedColumns)>,
}

/// One-shot entry: run the block-level fragmenter for `doc` against a
/// `page_height_px` page strip and return the resulting geometry table.
///
/// Intended to be called **after** `blitz_adapter::resolve()` (and after
/// `multicol_layout::run_pass` when multicol is in play) so that
/// `final_layout` reflects the post-layout positions the fragmenter
/// walks.
///
/// Calls [`fragment_pagination_root`] directly to walk body's
/// children's existing `final_layout` (populated by
/// `blitz_adapter::resolve` and `multicol_layout::run_pass`) and
/// record per-node fragments. Same direct-walk model as the production
/// entry point — see the module docs for why we skip
/// `taffy::compute_root_layout` here. The Taffy-dispatch path is
/// preserved as test-only via
/// [`PaginationLayoutTree::drive_taffy_root_layout`].
///
/// Test-only convenience for fixtures that don't need break-style
/// awareness. Production callers use [`run_pass_with_break_styles`]
/// so `break-before` / `break-after` / `break-inside` from the shared
/// `ColumnStyleTable` are honoured.
#[cfg(test)]
pub fn run_pass(doc: &mut BaseDocument, page_height_px: f32) -> PaginationGeometryTable {
    run_pass_inner(doc, page_height_px, None, None, None)
}

/// fulgur-k0g0 variant: thread the document's `break-before` /
/// `break-after` / `break-inside` side-table (harvested by
/// [`crate::blitz_adapter::extract_column_style_table`]) into the
/// fragmenter. `break-before: page` and `break-after: page` force
/// page boundaries; `break-inside: avoid` defers a child that does not
/// fit the remaining strip rather than splitting it.
pub fn run_pass_with_break_styles<'a>(
    doc: &'a mut BaseDocument,
    page_height_px: crate::units::Px,
    column_styles: &'a crate::column_css::ColumnStyleTable,
) -> PaginationGeometryTable {
    run_pass_inner(doc, page_height_px.to_f32(), Some(column_styles), None, None)
}

/// fulgur-s67g Phase 2.2 variant: extends
/// [`run_pass_with_break_styles`] with awareness of `position:
/// running()` element instances. Running children are skipped during
/// the body walk so they do not contribute to body cursor or page
/// fragments — per-page placement is handled by
/// [`collect_running_element_states`].
pub fn run_pass_with_break_and_running<'a>(
    doc: &'a mut BaseDocument,
    page_height_px: f32,
    column_styles: &'a crate::column_css::ColumnStyleTable,
    running_store: &'a crate::gcpm::running::RunningElementStore,
) -> PaginationGeometryTable {
    run_pass_inner(
        doc,
        page_height_px,
        Some(column_styles),
        Some(running_store),
        None,
    )
}

pub(crate) fn footer_group(table: &blitz_dom::Node) -> Option<usize> {
    let blitz_dom::node::SpecialElementData::TableRoot(context) =
        &table.element_data()?.special_data else { return None };
    context.footer_group
}

pub(crate) mod columns;
mod rows;

pub(crate) fn run_pass_inner<'a>(
    doc: &'a mut BaseDocument,
    page_height_px: f32,
    column_styles: Option<&'a crate::column_css::ColumnStyleTable>,
    running_store: Option<&'a crate::gcpm::running::RunningElementStore>,
    columns: Option<(&'a mut crate::multicol_layout::MulticolGeometryTable, &'a mut columns::PagedColumns)>,
) -> PaginationGeometryTable {
    let mut tree = PaginationLayoutTree::new(doc, page_height_px);
    tree.column_styles = column_styles;
    tree.running_store = running_store;
    tree.columns = columns;
    if tree.body_id.is_some() && page_height_px > 0.0 {
        // Read body's children's existing `final_layout` (populated by
        // Blitz's `resolve()` and `multicol_layout::run_pass`) and
        // produce the page-fragment geometry without re-driving Taffy.
        //
        // We deliberately *skip* `drive_taffy_root_layout` (which runs
        // `taffy::compute_root_layout` through the wrapper) on the
        // production path: re-issuing layout for body forces every
        // descendant's `compute_child_layout` to re-execute, and even
        // with cache hits the round-trip introduces sub-pixel
        // floating-point drift that breaks
        // `examples_determinism`'s byte-wise comparison against
        // committed PDFs. The wrapper's `LayoutPartialTree` /
        // `RoundTree` / `CacheTree` / `TraversePartialTree` impls
        // remain in place for tests that *do* exercise the full Taffy
        // dispatch (`drive_taffy_root_layout`) and as scaffolding for
        // a future per-strip-constrained variant where re-driving
        // layout is what actually does the pagination work.
        tree.fragment_pagination_root();
    }
    tree.take_geometry()
}

impl<'a> PaginationLayoutTree<'a> {
    pub fn new(doc: &'a mut BaseDocument, page_height_px: f32) -> Self {
        let body_id = find_body_id(doc);
        Self {
            doc,
            page_height_px,
            geometry: BTreeMap::new(),
            body_id,
            column_styles: None,
            running_store: None,
            used_page_names: None,
            columns: None,
        }
    }

    /// fulgur-uebl: lookup helper for the per-element start / end used
    /// page-names (CSS Page 3 §5.3). Returns `(start, end)` where each
    /// is `None` for the unnamed/auto page or `Some(name)` for a named
    /// page. When the document has no `page` declarations at all the
    /// table is absent; we return `(None, None)` so the comparison `==`
    /// always succeeds and no implicit breaks fire.
    fn used_page_endpoints_of(&self, node_id: usize) -> (Option<String>, Option<String>) {
        self.used_page_names
            .as_ref()
            .and_then(|t| t.get(&node_id).cloned())
            .unwrap_or((None, None))
    }

    /// Drain the accumulated per-node geometry table.
    ///
    /// Mirrors [`crate::multicol_layout::FulgurLayoutTree::take_geometry`]:
    /// uses `mem::take` so a second call returns an empty table rather than
    /// double-counting.
    pub fn take_geometry(&mut self) -> PaginationGeometryTable {
        std::mem::take(&mut self.geometry)
    }

    /// Drive `taffy::compute_root_layout(&mut self, body_id, ...)` so the
    /// wrapper's `compute_child_layout` fires on body and dispatches into
    /// [`compute_pagination_layout`].
    ///
    /// **Test-only.** Production callers (`run_pass_with_break_styles`)
    /// reach geometry via `fragment_pagination_root` directly because
    /// re-driving Taffy on body re-stores every descendant's layout
    /// fields (even on cache hits) and introduces sub-pixel
    /// floating-point drift that breaks `examples_determinism`'s
    /// byte-wise PDF comparison against committed goldens. This entry
    /// is preserved so the wrapper's `LayoutPartialTree` / `RoundTree`
    /// / `CacheTree` / `TraversePartialTree` impls keep one runtime
    /// exerciser and a future per-strip-constrained variant has a
    /// drop-in seam.
    #[cfg(test)]
    ///
    /// The available space we hand Taffy is the body's *existing* layout
    /// width and an unbounded height (`AvailableSpace::MaxContent`). We
    /// pass MaxContent rather than `page_height_px` because the
    /// fragmenter relies on the children's natural `final_layout`
    /// heights — restricting `available_space.height` here would let
    /// Taffy clip or shrink children, breaking the measurement walk.
    /// (The fulgur-ik6o spike experimented with `Definite` and
    /// established that Taffy's block layout does not consult
    /// `available_space.height` for mid-element splitting; see
    /// `docs/plans/2026-04-28-pagination-layout-spike.md`.)
    ///
    /// `compute_root_layout` resets the layout's `location` to `(0, 0)`
    /// because it treats the node as a Taffy root. Body is *not* a real
    /// root in the document tree (html is its parent), so we save and
    /// restore body's location across the call — same approach as
    /// [`crate::multicol_layout::FulgurLayoutTree::layout_multicol_subtrees`].
    fn drive_taffy_root_layout(&mut self) {
        let Some(body_id) = self.body_id else {
            return;
        };
        let nid = NodeId::from(body_id);
        let prior_unrounded = self.doc.get_unrounded_layout(nid);
        let prior_final = self
            .doc
            .get_node(body_id)
            .map(|n| n.final_layout)
            .unwrap_or_default();

        let avail = Size {
            width: AvailableSpace::Definite(prior_unrounded.size.width.max(1.0)),
            height: AvailableSpace::MaxContent,
        };
        taffy::compute_root_layout(self, nid, avail);

        // Restore body's full layout so downstream readers (convert,
        // paginate) see byte-identical state to Blitz's first pass —
        // examples_determinism would otherwise pick up sub-pixel
        // float-rep differences when `compute_root_layout` re-stores
        // the same logical values via `set_unrounded_layout` /
        // `set_final_layout`.
        if let Some(node) = self.doc.get_node_mut(body_id) {
            node.unrounded_layout = prior_unrounded;
            node.final_layout = prior_final;
        }
    }

    /// Walk the body's direct block children and record fragments.
    ///
    /// Called from `compute_pagination_layout` after Taffy dispatches
    /// body's layout through the wrapper. Returns the number of
    /// fragments emitted. `0` means either the document has no body or
    /// the body has no children — both are expected for empty
    /// documents (a single empty page is still produced downstream).
    ///
    /// Algorithm (block-only, measurement-only):
    ///
    /// 1. Look up body's `final_layout` to fix the available width and
    ///    the body-relative y origin.
    /// 2. For each direct child whose `final_layout` is non-zero:
    ///    a. Compute the child's bottom edge relative to body content.
    ///    b. If `cursor_y + child_h <= page_height_px` the child fits on
    ///    the current page; emit one fragment with `page_index` set.
    ///    c. Otherwise advance `page_index`, reset `cursor_y` to 0, then
    ///    place the child on the new page. A child taller than the
    ///    page is emitted whole (oversized fragment) — true split
    ///    requires inline / break point support that is out of scope.
    /// 3. Record `Vec<Fragment>` per source node id.
    pub fn fragment_pagination_root(&mut self) -> usize {
        // An unnamed document has identical (None, None) endpoints
        // everywhere. Leave the optional table absent so descendants
        // also bypass the otherwise redundant page-change walks.
        if self.used_page_names.is_none()
            && let Some(styles) = self.column_styles
            && styles.values().any(|style| matches!(style.page, Some(crate::column_css::PageName::Named(_))))
        {
            self.used_page_names = Some(crate::blitz_adapter::compute_used_page_names(self.doc, styles));
        }
        let Some(body_id) = self.body_id else {
            return 0;
        };
        if self.page_height_px <= 0.0 {
            return 0;
        }

        let body_layout = self
            .doc
            .get_node(body_id)
            .map(|n| n.final_layout)
            .unwrap_or_default();
        let body_w = body_layout.size.width;
        let body_x = body_layout.location.x;

        if let Some((cols, pages)) = &mut self.columns
            && let Some((_, _, count)) = columns::paginate(self.doc, &mut self.geometry,
                cols, pages, self.column_styles, body_id, 0, body_x, 0., body_layout.location.y.max(0.), self.page_height_px, true)
        {
            return count;
        }

        // A body that establishes its own inline formatting context has
        // no anonymous paragraph wrapper. Walking its children as blocks
        // charges a whole row for each image and splits inline cards.
        if let Some(body) = self.doc.get_node(body_id)
            && body.flags.is_inline_root()
            && !body.flags.has_sideways_text()
            && !crate::blitz_adapter::is_multicol_container(body)
            && let Some(text) = body.element_data().and_then(|e| e.inline_layout_data.as_ref())
            && text.layout.len() > 1
            && (!text.layout.inline_boxes().is_empty()
                || body_layout.size.height + body_layout.location.y > self.page_height_px)
        {
            // Root inline content shares the body's border box. The first
            // page consumes the top decoration, but the paragraph slicer
            // counts only line heights when locating subsequent lines.
            let first_inset = body_layout.location.y.max(0.)
                + body_layout.border.top + body_layout.padding.top;
            let metrics = collect_inline_line_metrics(body);
            let limits = paragraph_limits(self.doc, self.column_styles, body_id);
            let (_, _, count) = fragment_inline_context(
                &mut self.geometry, body_id, body_x, body_w, 0., 0, self.page_height_px,
                &metrics, false, limits, first_inset, Some((self.doc, 0)),
            );
            if count == 1 {
                record_subtree_descendants(&mut self.geometry, self.doc, body_id, 0, 0., body_x, 0);
            }
            return count;
        }

        // fulgur-s67g Phase 2.3 (counter parity follow-up): record
        // body itself as a fragment on page 0. body's own
        // counter-reset / string-set / bookmark declarations must fire
        // only on page 0 (GCPM string-set / counters §3), so they need
        // to be recorded on the first page and only there.
        //
        // Without this entry the fragmenter's geometry table excludes body
        // entirely; `collect_counter_states` /
        // `collect_string_set_states` / `collect_bookmark_entries`
        // miss body's ops (e.g. `tests/gcpm_integration::test_counter_set`,
        // where body carries `counter-reset: chapter`). The body
        // fragment sits ahead of every body-direct-child entry in
        // NodeId order (Blitz allocates ids depth-first during parse,
        // so `body` is smaller than its descendants), so per-page
        // walks pick up body's ops before descendants — matching the
        // document tree-walk order the collectors expect.
        self.geometry
            .entry(body_id)
            .or_default()
            .fragments
            .push(Fragment {
                page_index: 0,
                x: body_x.as_px(),
                y: 0.0_f32.as_px(),
                width: body_w.as_px(),
                height: body_layout.size.height.as_px(),
            });

        // Prefer body's `layout_children` — same rationale as
        // `record_subtree_descendants`. When a block container has
        // mixed block-level and inline-level children, Stylo
        // synthesizes anonymous block wrappers around the inline-
        // level siblings (CSS 2.1 §9.2.1.1). Those wrappers carry
        // their own `node_id` and Taffy layout, but they live ONLY
        // in `layout_children` — `children` still points at the
        // underlying inline elements (e.g. a body containing
        // `<label>` followed by `<fieldset>` followed by
        // `<select><option>...</option></select>` produces an
        // anonymous block wrapping the `<select>` siblings, visible
        // only in `layout_children`).
        //
        // Without this preference v2 silently drops the inline-level
        // group's paint: extract assigns the inner paragraph's
        // `node_id` to the synthesized wrapper, but the body iteration
        // walks raw `children` and never visits the wrapper, so
        // geometry has no fragment for that node_id and
        // `dispatch_fragment` skips the paragraph entirely
        // (fulgur-bq6i: examples/wasm-demo lost label / legend / option
        // text content for this exact reason).
        let mut children = self
            .doc
            .get_node(body_id)
            .map(|n| {
                let layout_borrow = n.layout_children.borrow();
                if let Some(lc) = layout_borrow.as_deref()
                    && !lc.is_empty()
                {
                    lc.to_vec()
                } else {
                    n.children.clone()
                }
            })
            .unwrap_or_default();

        let mut page_index: u32 = 0;
        let mut cursor_y: f32 = 0.0;
        let mut emitted = 0usize;
        let page_flow = self.running_store.filter(|s| s.paged_js || s.continuation_height.is_some() || !s.named_heights.is_empty());
        let mut remaining_repeat_budget = crate::MAX_SUBTREE_PAGE_FRAGMENTS;
        // Avoid a DOM walk for every in-flow child if the stylesheet
        // contains no forced breaks. Named pages are checked separately.
        let has_forced_breaks = self.column_styles.is_some_and(|styles| styles.values().any(|s|
            matches!(s.break_before, Some(crate::draw_primitives::BreakBefore::Page)) ||
            matches!(s.break_after, Some(crate::draw_primitives::BreakAfter::Page))));
        let packed = self.doc.get_node(body_id).is_some_and(|n| n.flags.has_packed_floats());
        if packed {
            // Use the same generated boxes as the float placement pass.
            // A zero-height real block can still force a break.
            while children.last().is_some_and(|&id| self.doc.get_node(id).is_some_and(|n|
                n.style.display == taffy::Display::None || (n.is_anonymous()
                && n.final_layout.size.height == 0. && n.final_layout.margin == taffy::Rect::zero()))) {
                children.pop();
            }
        }
        // Float margin boxes already share a stitched coordinate system.
        // The in-flow cursor would stack them again. Slice each box
        // independently, retaining the first page's body offset only once.
        if !has_forced_breaks && packed
            && self.running_store.is_none_or(|store| children.iter().all(|&id| store.instance_for_node(id).is_none()))
            && children.iter().all(|&id| self.doc.get_node(id).is_some_and(|n|
                n.final_layout.size.height > 0. && n.final_layout.size.height <= self.page_height_px
                && n.final_layout.location.y >= 0.))
        {
            let mut shift = 0.;
            let mut count = 0;
            for &id in &children {
                let child = self.doc.get_node(id).unwrap();
                let l = child.final_layout;
                let top = body_layout.location.y + l.location.y + shift;
                let mut page = (top / self.page_height_px).floor() as u32;
                let mut local = top - page as f32 * self.page_height_px;
                let avoid = self.column_styles.and_then(|styles| styles.get(&id))
                    .is_some_and(|s| matches!(s.break_inside,Some(crate::draw_primitives::BreakInside::Avoid)));
                let room = self.page_height_px - local;
                if local > 0. && ((avoid && l.size.height > room)
                    || (l.size.height <= room && l.size.height + l.margin.bottom > room)
                    || (l.size.height > room && child.element_data().and_then(|e|e.inline_layout_data.as_ref())
                        .and_then(|t|t.layout.lines().next()).is_some_and(|line| line.metrics().max_coord > room)))
                {
                    shift += room + l.margin.top;
                    page += 1;
                    local = l.margin.top;
                }
                if page >= crate::MAX_PAGES { break; }
                let x = body_x + l.location.x;
                let y = if page == 0 {local - body_layout.location.y} else {local};
                let first = l.size.height.min(self.page_height_px-local);
                let parts = &mut self.geometry.entry(id).or_default().fragments;
                parts.push(Fragment {page_index:page,x:x.as_px(),y:y.as_px(),
                    width:l.size.width.as_px(),height:first.as_px()});
                count += 1;
                if first < l.size.height && page+1 < crate::MAX_PAGES {
                    parts.push(Fragment {page_index:page+1,x:x.as_px(),y:0_f32.as_px(),
                        width:l.size.width.as_px(),height:(l.size.height-first).as_px()});
                    count += 1;
                }
                record_subtree_descendants(&mut self.geometry,self.doc,id,page,y,x,0);
            }
            return count;
        }
        // Tracks the bottom edge of the previously emitted in-flow child
        // in body-content-box coordinates. Used to pick up inter-child
        // gaps (collapsed margins, padding) that Blitz baked into each
        // child's `final_layout.location.y` but the cursor-only walk
        // would otherwise miss — the child margin gaps must be included
        // in body's normal-flow height (CSS 2.1 §10.6.3) so per-page
        // walks match the recorded fragment tops.
        let mut snap_origin: Option<f32> = None;
        let mut pending_forced = false;
        let mut forced_origin = None;
        let mut prev_bottom_y_in_body: f32 = 0.0;
        // fulgur-uebl: tracks the used page-name of the previously
        // placed in-flow sibling (`Some(Some(name))` named, `Some(None)`
        // auto/unnamed, `None` no previous). When the next sibling's
        // used page-name differs, we induce a forced break before it
        // (CSS Page 3 §5.3, "Using Named Pages").
        let mut prev_used_page: Option<Option<String>> = None;

        for (index, &child_id) in children.iter().enumerate() {
            let Some(child) = self.doc.get_node(child_id) else {
                continue;
            };
            // Skip pure-whitespace text nodes — same convention as
            // multicol_layout's `partition_children_into_segments`.
            if crate::blitz_adapter::is_whitespace_only_text_node(child) {
                continue;
            }
            // CSS 2.1 §10.6.4 / §9.6: out-of-flow elements
            // (`position: absolute` / `position: fixed`) do not
            // contribute to their containing block's normal-flow
            // height, so the fragmenter must not advance cursors for
            // them. Abs/fixed children are handled by separate passes
            // (`append_position_fixed_fragments` and the abs positioning
            // pipeline in `render`).
            {
                use ::style::properties::longhands::position::computed_value::T as Pos;
                let is_out_of_flow = child.primary_styles().is_some_and(|s| {
                    matches!(s.get_box().clone_position(), Pos::Absolute | Pos::Fixed)
                });
                if is_out_of_flow {
                    continue;
                }
            }
            // fulgur-s67g Phase 2.2: skip `position: running()` named
            // children from the body cursor. They are removed from
            // body flow and placed into `@page` margin boxes per page;
            // including them in the cursor would over-count height.
            //
            // Phase 3.4 follow-up (PR #296 Devin): record a zero-height
            // fragment at the cursor position before skipping so the
            // running node enters `geometry` keyed by its NodeId. The
            // fragment carries `height = 0` (cursor does not advance)
            // but `page_index` is the page on which the running
            // element's source position lands — exactly what
            // `collect_running_element_states` needs to map running
            // instances to their per-page state.
            if self
                .running_store
                .is_some_and(|s| s.instance_for_node(child_id).is_some())
            {
                if child.element_data().is_some() {
                    let layout = child.final_layout;
                    self.geometry
                        .entry(child_id)
                        .or_default()
                        .fragments
                        .push(Fragment {
                            page_index,
                            x: (body_x + layout.location.x).as_px(),
                            y: cursor_y.as_px(),
                            width: 0.0_f32.as_px(),
                            height: 0.0_f32.as_px(),
                        });
                    emitted += 1;
                }
                continue;
            }
            // A suppressed box cannot establish a named-page transition.
            // Running elements were recorded above. Keep real zero-height
            // blocks in the flow for their explicit breaks and counters.
            if child.primary_styles().is_some_and(|s| s.clone_display().is_none()) {
                continue;
            }
            let layout = child.final_layout;
            // fulgur-2m6w: defend against a non-finite Taffy height
            // (`+inf` / `NaN`). A `NaN` height slips past the
            // `child_h > page_height_px + 1.0` slice gate (NaN compares
            // false) into the normal path where `cursor_y += child_h`
            // would poison every later page advance; `+inf` would corrupt
            // `prev_bottom_y_in_body`. Treat either as zero height — the
            // node still enters geometry via the `child_h <= 0.0` branch
            // so its counter / bookmark markers survive.
            let child_h = if layout.size.height.is_finite() {
                layout.size.height
            } else {
                0.0
            };
            let child_w = if layout.size.width > 0.0 {
                layout.size.width
            } else {
                body_w
            };
            if child_h <= 0.0 {
                // Phase 2.3 fix: zero-height **element** nodes still
                // need to enter geometry so their counter /
                // string-set / bookmark markers participate in the
                // per-page metadata walks (e.g.
                // `<div class="reset" style="..."></div>` carrying a
                // `counter-set` declaration). The fragment carries
                // height 0 so it does not advance the cursor — only
                // the NodeId matters for the per-page metadata walks.
                // Whitespace-only text nodes are already filtered
                // above; running and abs/fixed elements are filtered
                // before this branch.
                //
                // fulgur-p3uf (Phase 3.1.5a): honour `break-before`
                // / `break-after` on zero-height element nodes too.
                // Bare `<img>` with no explicit dimensions and
                // pseudo-only `<div>` (rendering only `::before`
                // content) both arrive here with `child_h == 0` after
                // Blitz's intrinsic-size collapse, but their
                // `break-before: page` directive must still take
                // effect (CSS Fragmentation §3, forced breaks apply
                // regardless of the element's own height — see
                // `tests/pseudo_only_break_before.rs`). An earlier
                // fragmenter `continue`'d before reading break
                // properties at all, silently dropping the directive.
                let zero_break_props = self
                    .column_styles
                    .and_then(|t| t.get(&child_id))
                    .cloned()
                    .unwrap_or_default();
                // fulgur-uebl: floats are out of normal flow for the
                // sibling page-name comparison (CSS Page 3 / CSS 2.1
                // §9.5). Skip the comparison and the `prev_used_page`
                // update entirely for floated zero-height children;
                // they do not establish class A break points and should
                // not influence break decisions on adjacent in-flow
                // boxes.
                let zero_is_float = crate::blitz_adapter::node_is_floating(child);
                let (zero_used_start, zero_used_end) = self.used_page_endpoints_of(child_id);
                let zero_page_name_changed = !zero_is_float
                    && prev_used_page
                        .as_ref()
                        .is_some_and(|p| *p != zero_used_start);
                let zero_force_break = matches!(
                    zero_break_props.break_before,
                    Some(crate::draw_primitives::BreakBefore::Page)
                ) || zero_page_name_changed;
                if zero_force_break && cursor_y > 0.0 {
                    pending_forced = !zero_is_float && !zero_page_name_changed
                        && child.children.is_empty() && child.unrounded_layout.size.height == 0.
                        && child.unrounded_layout.margin.top == 0. && child.unrounded_layout.margin.bottom == 0.;
                    forced_origin = None;
                    page_index += 1;
                    cursor_y = 0.0;
                }
                if child.element_data().is_some() {
                    self.geometry
                        .entry(child_id)
                        .or_default()
                        .fragments
                        .push(Fragment {
                            page_index,
                            x: (body_x + layout.location.x).as_px(),
                            y: cursor_y.as_px(),
                            width: child_w.as_px(),
                            height: 0.0_f32.as_px(),
                        });
                    // Out-of-flow descendants paint even when the parent
                    // contributes no height to the flow (e.g. an image layer).
                    if layout.size.height == 0.0 && !child.children.is_empty() {
                        record_subtree_descendants(&mut self.geometry, self.doc, child_id,
                            page_index, cursor_y + (layout.location.y - prev_bottom_y_in_body).max(0.0),
                            body_x + layout.location.x, 0);
                    }
                    emitted += 1;
                }
                if !zero_is_float {
                    prev_used_page = Some(zero_used_end);
                }
                if matches!(
                    zero_break_props.break_after,
                    Some(crate::draw_primitives::BreakAfter::Page)
                ) {
                    page_index += 1;
                    cursor_y = 0.0;
                }
                continue;
            }

            // Pick up the inter-child gap in body coordinates (collapsed
            // top/bottom margins, body padding before the first child)
            // before any break / overflow logic so the cursor reflects
            // Blitz's flow positions. `max(0.0)` guards against negative
            // gaps from sibling overlap (rare with default UA styles).
            let raw = child.unrounded_layout;
            // A zero-height break marker has no fragment to anchor the
            // new sheet. Keep the next block's own margin, and discard
            // the previous sheet's fractional rounding phase.
            if pending_forced {
                pending_forced = false;
                let origin = raw.location.y - raw.margin.top;
                forced_origin = Some((page_index, origin));
                snap_origin = Some(origin);
            }
            let local_height = |origin: f32| {
                let top = raw.location.y - origin;
                (top + raw.size.height).round() - top.round()
            };
            let mut child_h = snap_origin.map(local_height).unwrap_or(child_h);
            // A stretched column item may be shorter than its visible first
            // line. In paged flow the line still consumes fragment space.
            if child.style.display == taffy::Display::Block && child.style.size.height.is_auto()
                && let Some(flex) = single_in_flow(self.doc, child)
                && flex.style.display == taffy::Display::Flex
                && flex.style.flex_direction == taffy::FlexDirection::Column
                && flex.style.size.height.is_auto() && flex.style.max_size.height.is_auto()
                && let Some(item) = single_in_flow(self.doc, flex)
                && item.style.size.height.is_auto() && !item.style.max_size.height.is_auto()
                && item.style.overflow.y == taffy::Overflow::Visible && !item.flags.has_sideways_text()
                && let Some(text) = item.element_data().and_then(|e|e.inline_layout_data.as_ref())
                && text.layout.len() == 1
            {
                child_h = child_h.max(flex.final_layout.location.y + item.final_layout.location.y
                    + item.final_layout.border.top + item.final_layout.padding.top + text.layout.height());
            }
            let this_top_in_body = layout.location.y;
            let gap = (this_top_in_body - prev_bottom_y_in_body).max(0.0);
            if let Some((sheet, origin)) = forced_origin && sheet == page_index {
                cursor_y = (raw.location.y - origin).round();
            } else {
                cursor_y += gap;
            }

            // fulgur-k0g0: read break-before / break-after / break-inside
            // for this child from the column-style side-table (shared with
            // multicol). Default `Auto` for nodes the table does not cover.
            let break_props = self
                .column_styles
                .and_then(|t| t.get(&child_id))
                .cloned()
                .unwrap_or_default();

            // fulgur-uebl: page-name change between adjacent siblings
            // induces an implicit forced break (CSS Page 3 §5.3).
            // Treated identically to an authored `break-before: page`
            // so the existing leading-break-on-fresh-page collapse
            // applies (CSS 3 Fragmentation §3). Compare the previous
            // sibling's `end` against this child's `start` — that's how
            // a page-name change buried inside a subtree (e.g.
            // `propagated-008`) surfaces to the body-level walk.
            //
            // Floats are out of normal flow (CSS 2.1 §9.5) and do not
            // establish class A break points, so they're skipped from
            // both the comparison and the `prev_used_page` update.
            let is_float = crate::blitz_adapter::node_is_floating(child);
            let (used_start, used_end) = self.used_page_endpoints_of(child_id);
            let page_name_changed =
                !is_float && prev_used_page.as_ref().is_some_and(|p| *p != used_start);

            // `break-before: page` forces a page boundary before the
            // child whenever there is in-flow content already placed on
            // the current page. A leading break-before on a fresh page
            // is a no-op (CSS 3 Fragmentation §3 collapses it).
            let explicit_break_before = matches!(
                break_props.break_before,
                Some(crate::draw_primitives::BreakBefore::Page)
            );
            let page_filling_break_child = gap > 0.0
                && child_h >= self.page_height_px * 0.9
                && gap + child_h <= self.page_height_px + 0.5;
            if (explicit_break_before || page_name_changed) && emitted > 0 && cursor_y > 0.0 {
                page_index += 1;
                cursor_y = if (explicit_break_before || page_name_changed) && cfg!(feature = "chrome-print") {
                    raw.margin.top
                } else if explicit_break_before && page_filling_break_child {
                    gap
                } else {
                    0.0
                };
            }

            let prior_flow = || children[..index].iter().rev()
                .filter_map(|&id| self.doc.get_node(id))
                .filter(|n| !crate::blitz_adapter::is_whitespace_only_text_node(n)
                    && n.style.position != taffy::Position::Absolute);
            // Only the fractional row planner consumes an unsnapped opening.
            // Recover the intervening block and collapsed margins from one
            // interval. A block moved to the sheet top loses its leading gap.
            let mut prior = prior_flow();
            if page_index > 0 && cursor_y > gap && gap > 0. && child.flags.is_table_root()
                && raw.size.height > self.page_height_px && page_flow.is_none_or(|f| !f.paged_js)
                && let Some(prev) = prior.next().filter(|n| n.flags.is_inline_root())
                && let Some(before) = prior.next()
                && child.layout_children.borrow().as_deref().is_some_and(|ids| ids.iter().any(|&id|
                    self.doc.get_node(id).is_some_and(|c| c.attr(blitz_dom::LocalName::from("rowspan")).is_some()
                        || rows::splittable(self.doc, self.column_styles, id))))
            {
                let b = before.unrounded_layout;
                let snapped = before.final_layout;
                if cursor_y == this_top_in_body - prev.final_layout.location.y {
                    cursor_y = raw.location.y - prev.unrounded_layout.location.y;
                } else {
                    cursor_y += raw.location.y - b.location.y - b.size.height
                        - (this_top_in_body - snapped.location.y - snapped.size.height);
                }
            }
            // Keep a natural-height block with the opening lines of its
            // following paragraph. Use the laid-out gap (collapsed margins)
            // and only retry when the group can fit on a fresh sheet.
            if cursor_y > 0. && !explicit_break_before && !page_name_changed
                && child.style.size.height.is_auto() && child.style.display == taffy::Display::Block
                && matches!(break_props.break_after, Some(crate::draw_primitives::BreakAfter::Avoid))
                && let Some(next) = children[index + 1..].iter().filter_map(|&id| self.doc.get_node(id))
                    .find(|n| !crate::blitz_adapter::is_whitespace_only_text_node(n)
                        && n.style.position != taffy::Position::Absolute)
                && let Some(opening) = following_opening(self.doc, self.column_styles, next.id,
                    self.page_height_px, cursor_y + (next.unrounded_layout.location.y - raw.location.y))
            {
                let group = next.unrounded_layout.location.y - raw.location.y + opening;
                let inset = if page_index == 0 { body_layout.location.y.max(0.) } else { 0. };
                if opening > 0. && group <= self.page_height_px && cursor_y + group + inset > self.page_height_px {
                    page_index += 1;
                    cursor_y = 0.;
                }
            }

            let avoid_inside = matches!(
                break_props.break_inside,
                Some(crate::draw_primitives::BreakInside::Avoid)
            );

            let paginated = self.columns.as_mut().and_then(|(cols, pages)| {
                // A multicol sibling does not turn a table into independent
                // column items. Retain the row and section break tokens.
                let mixed = !cols.is_empty() && !cols.contains_key(&child_id)
                    && child.style.display == taffy::Display::Block && !child.flags.is_table_root()
                    && child_h > self.page_height_px
                    && child.layout_children.borrow().as_deref().is_some_and(|ids|
                        ids.iter().any(|&id| self.doc.get_node(id).is_some_and(|c| c.flags.is_table_root())))
                    && columns::contains_columns(self.doc, cols, child_id);
                if mixed {
                    let (end, y) = fragment_block_subtree_inner(&mut self.geometry, self.doc, self.column_styles,
                        self.used_page_names.as_ref(), child_id, child_w, body_x + layout.location.x, page_index,
                        cursor_y, self.page_height_px, 0, None, 0., false, cursor_y > 0., page_flow,
                        Some((cols, pages)), &mut remaining_repeat_budget);
                    Some((end, y, (end - page_index + 1) as usize))
                } else {
                    let top = if gap > 0. && cursor_y > gap
                        && let Some(prev) = prior_flow().next().filter(|n| n.flags.is_inline_root())
                    {
                        let distance = raw.location.y - prev.unrounded_layout.location.y;
                        // In unbroken body flow the preceding bottom edge is
                        // already committed. Restore only the unsnapped gap.
                        // Across a break, measure from the rebased block start.
                        let consumed = if page_index == 0 {
                            prev.unrounded_layout.size.height
                        } else { prev.final_layout.size.height };
                        cursor_y - gap + (distance - consumed)
                    } else { cursor_y };
                    let inset = self.doc.get_node(body_id).map_or(0., |b| b.unrounded_layout.location.y.max(0.));
                    columns::paginate(self.doc, &mut self.geometry, cols, pages, self.column_styles,
                        child_id, page_index, body_x + layout.location.x, top, inset,
                        self.page_height_px, false)
                }
            });
            if let Some((last, end, count)) = paginated {
                page_index = last;
                cursor_y = end;
                emitted += count;
                prev_bottom_y_in_body = this_top_in_body + layout.size.height;
                prev_used_page = Some(used_end.clone());
                if matches!(break_props.break_after, Some(crate::draw_primitives::BreakAfter::Page)) {
                    page_index += 1;
                    cursor_y = 0.;
                }
                continue;
            }

            // fulgur-p55h: if the child carries a Parley inline layout,
            // probe its line metrics and split at line boundaries —
            // mirrors the v1 paragraph-pageable split path (removed in
            // PR 8j-1; see git history) but inside the Taffy hook rather
            // than post-conversion.
            //
            // fulgur-k0g0: when `break-inside: avoid` is set, fall
            // through to the block path below so the paragraph emits
            // whole instead of splitting between lines.
            let lines = child.element_data().and_then(|e| e.inline_layout_data.as_ref())
                .filter(|_| !(avoid_inside) && !crate::blitz_adapter::is_multicol_container(child));
            // Line metrics cover the content only. A decorated paragraph
            // that fits intact must keep its complete border-box advance.
            // Decide breaks using the unsnapped border box. When all lines
            // fit but the closing inset does not, Blink backs up to a line
            // break, keeping the inset with the text on the next sheet.
            let decorated = lines.filter(|t| t.layout.len() > 1
                && raw.padding.top + raw.padding.bottom + raw.border.top + raw.border.bottom > 0.
                && child.style.size.height.is_auto() && child.style.max_size.height.is_auto());
            let mut handled_box = false;
            if let Some(text) = decorated
                && !is_float && !child.flags.has_sideways_text()
                && break_props.clone_decoration != Some(true)
                && text.layout.inline_boxes().is_empty()
                && cursor_y > 0. && page_index + 1 < crate::MAX_PAGES
                && cursor_y + child_h + 1. >= self.page_height_px
            {
                let local = raw.location.y - snap_origin.unwrap_or(0.);
                let top = cursor_y + local - local.round();
                let room = self.page_height_px - top;
                let start = raw.border.top + raw.padding.top;
                let end = raw.border.bottom + raw.padding.bottom;
                let next_height = page_flow.and_then(|f| f.continuation_height).unwrap_or(self.page_height_px);
                if raw.size.height > room && raw.size.height <= next_height
                    && start + text.layout.height() + end <= raw.size.height + 1./64.
                {
                    let metrics = collect_inline_line_metrics(child);
                    let fit = metrics.partition_point(|line| start + line.1 <= room);
                    let count = metrics.len();
                    let head = if count >= 4 && fit >= 2 { fit.min(count - 2) }
                        else if fit == count && end > 0. { count - 1 }
                        else { 0 };
                    if head > 0 && count - head <= u8::MAX as usize {
                        let tail = raw.size.height - start - metrics[head].0;
                        let geom = self.geometry.entry(child_id).or_default();
                        geom.trailing_lines = (count - head) as u8;
                        let x = (body_x + layout.location.x).as_px();
                        geom.fragments.push(Fragment {
                            page_index, x, y: cursor_y.as_px(), width: child_w.as_px(),
                            height: (self.page_height_px - cursor_y).as_px(),
                        });
                        page_index += 1;
                        geom.fragments.push(Fragment {
                            page_index, x, y: 0_f32.as_px(), width: child_w.as_px(),
                            height: tail.round().as_px(),
                        });
                        cursor_y = tail.round();
                        snap_origin = Some(raw.location.y + raw.size.height - tail);
                        emitted += 2;
                        prev_bottom_y_in_body = this_top_in_body + layout.size.height;
                        prev_used_page = Some(used_end.clone());
                        if matches!(break_props.break_after, Some(crate::draw_primitives::BreakAfter::Page)) {
                            page_index += 1;
                            cursor_y = 0.;
                        }
                        continue;
                    }
                    // No legal break within this paragraph. Move the whole
                    // decorated box, including both insets, to the new sheet.
                    page_index += 1;
                    cursor_y = 0.;
                    handled_box = true;
                }
            }
            let decorated_fit = handled_box || decorated.is_some_and(|l| cursor_y + child_h <= self.page_height_px
                // A snapped box can be shorter than its fractional text + insets
                // by construction. Test logical overflow before snapping, or the
                // line-only path will drop both insets from the next sibling's y.
                && l.layout.height() + raw.padding.top + raw.padding.bottom
                    + raw.border.top + raw.border.bottom <= raw.size.height);
            if !decorated_fit && lines.is_some_and(|l| l.layout.len() > 1) {
                let line_metrics = collect_inline_line_metrics(child);
                // Prefer a legal line break to a break before the paragraph.
                let limits = paragraph_limits(self.doc, self.column_styles, child_id);
                let opening = opening_lines_height(&line_metrics, limits);
                let first_inset = body_layout.location.y.max(0.);
                if cursor_y > 0.0 && cursor_y + opening + if page_index == 0 {first_inset} else {0.} > self.page_height_px {
                    page_index += 1;
                    cursor_y = 0.0;
                }
                let para_x = layout.location.x;
                let (new_page_index, new_cursor_y, frag_count) = fragment_inline_context(
                    &mut self.geometry,
                    child_id,
                    body_x + para_x,
                    child_w,
                    cursor_y,
                    page_index,
                    self.page_height_px,
                    &line_metrics, false, limits, first_inset,
                    lines.filter(|l| !l.layout.inline_boxes().is_empty()).map(|_| (&*self.doc, 0)),
                );
                // When line layout kept the paragraph intact, register
                // its atomic inline descendants just as the block path does.
                // The paragraph painter dispatches them by page and node id.
                if frag_count == 1 && lines.is_some_and(|l| !l.layout.inline_boxes().is_empty()) {
                    record_subtree_descendants(&mut self.geometry, self.doc, child_id,
                        page_index, cursor_y, body_x + para_x, 0);
                }
                // On an intact auto-height paragraph, the snapped outer
                // edges own the advance. Summing snapped line heights
                // can drift even when none of the text fragmented.
                if frag_count == 1 && new_page_index == page_index
                    && child.style.size.height.is_auto() && child.style.max_size.height.is_auto()
                    && !is_float && !child.flags.has_sideways_text()
                    && lines.is_some_and(|l| l.layout.inline_boxes().is_empty()
                        && (l.layout.height() - raw.size.height).abs() <= 1./64.)
                {
                    cursor_y += child_h;
                    if let Some((p,origin)) = forced_origin && p == page_index {
                        self.geometry.entry(child_id).or_default().local_y = raw.location.y - origin;
                    }
                } else {
                    cursor_y = new_cursor_y;
                }
                page_index = new_page_index;
                emitted += frag_count;
                prev_bottom_y_in_body = this_top_in_body + layout.size.height;
                if !is_float {
                    prev_used_page = Some(used_end.clone());
                }
                if matches!(
                    break_props.break_after,
                    Some(crate::draw_primitives::BreakAfter::Page)
                ) {
                    page_index += 1;
                    cursor_y = 0.0;
                }
                continue;
            }

            // fulgur-g9e3.1 + fulgur-a36m + fulgur-7hf5: unified
            // recursion gate covering all three break cases —
            //   - truly oversized (`child_h > page_h_px`) caught
            //     here when `would_split_block_subtree` finds the
            //     overflowing grandchild,
            //   - in-place mid-element split (`cursor_y + child_h >
            //     page_h_px` with `child_h <= page_h_px`),
            //   - forced break declared anywhere in the subtree.
            //
            // The recursion enters from the **current** cursor (not
            // a pre-advanced 0), so an in-place split with `cursor_y
            // > 0` produces a within-child fragment on the current
            // page and a tail on the next (CSS Fragmentation §3,
            // splits at class B/C break points inside the box).
            //
            // `would_split_block_subtree` is a cheap simulator that
            // walks the DOM children once with the same gap / OOF /
            // whitespace skips `fragment_block_subtree` uses — it
            // returns `false` when the children all fit in the
            // available strip, so the in-place case where the
            // parent's CSS height exceeds children's sum (e.g. a
            // 600px div with one 30px h2) falls through to the
            // existing whole-emit path and avoids the children-sum
            // parent-height bug.
            //
            // `break-inside: avoid` is overridden when the subtree is
            // truly oversized (CSS Fragmentation §4.2 "unforced
            // break"), so we still fall through to splitting.
            //
            // fulgur-2s7p.5: the above was aspirational — nothing
            // actually consulted `avoid_inside` here, so a
            // `break-inside: avoid` block container (not itself an
            // inline root — `avoid_inside` only suppresses the
            // `line_metrics` branch above) that merely doesn't fit the
            // *remaining* strip still recursed via
            // `would_split_block_subtree`, which measures against
            // `available_strip`, not a full page. The nested walker
            // then split it at whatever gap-based break point it found
            // (e.g. the box's own non-zero top padding), leaving a
            // sliver of its background on the current page — visually
            // still "breaking inside" the box, exactly what `avoid`
            // promises not to do. Suppress the *unforced*-break
            // trigger (`would_split_block_subtree` alone) when the box
            // both wants to avoid an inside break AND fits whole on a
            // fresh page (`child_h <= page_height_px`, same +1px
            // quantization tolerance as the oversized check below) —
            // it falls through to the plain cursor-advance path further
            // down, which pushes the whole box, unsplit, to the next
            // page. A forced break or page-name change below still
            // recurses regardless: those aren't the "unforced break"
            // `avoid` concerns itself with.
            let child_node = self.doc.get_node(child_id);
            let has_splittable_children = child_node.is_some_and(|n| !n.children.is_empty());
            // fulgur-7hf5: multicol containers (`column-count > 1` /
            // `column-width: <len>`) distribute children across
            // columns; their DOM children's flow does not match the
            // visual flow `would_split_block_subtree` simulates. Skip
            // recursion for them — multicol handles its own
            // fragmentation via `multicol_layout::run_pass`, and the
            // outer fragmenter treats the multicol container as a
            // single unit for break decisions.
            //
            // fulgur-916y: multicol containers with a `column-span:
            // all` direct child get an exception — the span subtree
            // is laid out by Taffy as a full-width block flowing
            // between the column groups, so block-flow recursion via
            // `fragment_block_subtree` can split it across pages
            // when it overflows. Containers without span:all stay
            // atomic.
            let is_multicol = child_node.is_some_and(crate::blitz_adapter::is_multicol_container);
            let multicol_has_span_all = is_multicol
                && child_node.is_some_and(|n| {
                    n.children.iter().any(|&id| {
                        self.doc
                            .get_node(id)
                            .is_some_and(crate::blitz_adapter::has_column_span_all)
                    })
                });
            let available_strip = (self.page_height_px - cursor_y).max(0.0);
            // A leading block edge is not an independent break opportunity.
            // Decide if the paragraph can start before committing that edge.
            // Consult the fractional page-local top, not its paint position.
            let keep_start = cursor_y > 0. && child_h + 1. > available_strip
                && child_h <= self.page_height_px && !is_multicol && !is_float
                && raw.border.top + raw.padding.top > 0.
                && child.style.display == taffy::Display::Block
                && child.style.size.height.is_auto()
                && single_in_flow(self.doc,child).is_some_and(|para| {
                    if matches!(para.style.display, taffy::Display::Grid | taffy::Display::Flex) {
                        let y = raw.location.y - snap_origin.unwrap_or(0.);
                        let room = available_strip - (y - y.round()) - para.unrounded_layout.location.y;
                        return parallel_start(self.doc,para).is_some_and(|h| h > room);
                    }
                    if !para.flags.is_inline_root() || para.flags.has_sideways_text()
                        || para.style.display != taffy::Display::Block
                        || !para.style.size.height.is_auto()
                        || crate::blitz_adapter::node_is_floating(para)
                    { return false; }
                    let Some(text) = para.element_data().and_then(|e| e.inline_layout_data.as_ref())
                        else {return false};
                    // The entire paragraph belongs to the default orphan group.
                    // A partial prefix needs a fragment decision from the nested
                    // line breaker, including its own widow and continuation state.
                    if text.layout.len() > 2 { return false; }
                    let Some(line) = text.layout.lines().last() else {return false};
                    let l = para.unrounded_layout;
                    let y = raw.location.y - snap_origin.unwrap_or(0.);
                    let needed = l.location.y + l.padding.top + l.border.top + line.metrics().max_coord;
                    needed > available_strip - (y - y.round())
                });
            // First-sheet painting adds the body's origin. A fixed column
            // row can straddle that sheet even if its stitched box fits.
            let column_room = if page_index == 0 && body_layout.location.y > 0.
                && child_h + body_layout.location.y > available_strip
                && single_in_flow(self.doc, child).is_some_and(|n|
                    !n.style.size.height.is_auto() && crate::blitz_adapter::is_multicol_container(n))
            { (available_strip - body_layout.location.y).max(0.) } else { available_strip };
            let avoid_fits_whole_page = avoid_inside && child_h <= self.page_height_px + 1.0;
            // The preflight cursor includes the leading inset in its first
            // child offset. Reserve the trailing inset here too, so the
            // probe and the actual split both honor cloned decorations.
            let inner = self.page_height_px - raw.padding.top - raw.padding.bottom;
            let cloned_strip = break_props.clone_decoration == Some(true)
                && inner > 1.0 && (layout.padding.top > 0.0 || layout.padding.bottom > 0.0)
                && cursor_y == 0.0 && !is_multicol;
            let probe_room = if cloned_strip {
                column_room.min(inner + layout.padding.top)
            } else { column_room };
            // A collapsed margin may have used up the last strip. An
            // oversized table still needs real row breaks on the next page.
            let exhausted = cursor_y >= self.page_height_px && child_h > self.page_height_px
                && child.flags.is_table_root() && page_index + 1 < crate::MAX_PAGES;
            let needs_recursion = (cursor_y < self.page_height_px || exhausted) && has_splittable_children
                && (!is_multicol || multicol_has_span_all)
                && ((has_forced_breaks && has_forced_break_below(self.doc, child_id, self.column_styles, 0))
                    || has_page_name_change_below(
                        self.doc,
                        child_id,
                        self.used_page_names.as_ref(),
                        0,
                    )
                    || exhausted || (!avoid_fits_whole_page && !keep_start
                        && would_split_block_subtree(
                            self.column_styles,
                            self.doc,
                            child_id,
                            probe_room,
                            self.page_height_px,
                            0,
                        )));
            if needs_recursion {
                let child_x_in_body = body_x + layout.location.x;
                // For a body-level cloned wrapper with block children, paginate
                // the inner strip. Taffy's positions already include the first
                // inset, so rebase once and restore it on every fragment.
                let top = layout.padding.top;
                let bottom = layout.padding.bottom;
                let (new_page, new_cursor) = if cloned_strip {
                    let mut parts = PaginationGeometryTable::new();
                    let (end, y) = fragment_block_subtree_inner(
                        &mut parts, self.doc, self.column_styles, self.used_page_names.as_ref(),
                        child_id, child_w, child_x_in_body, page_index, 0.0, inner,
                        0, None, top, false, false,
                        page_flow.filter(|s| s.continuation_height.is_none() && s.named_heights.is_empty()), None,
                        &mut remaining_repeat_budget,
                    );
                    if end > page_index && child.style.display == taffy::Display::Flex
                        && child.style.flex_direction == taffy::FlexDirection::Column
                        && child.style.flex_wrap == taffy::FlexWrap::NoWrap
                    {
                        rebase_column(self.doc, child, &mut parts, page_index, inner, raw.padding.top, top, self.column_styles);
                    }
                    for (id, mut item) in parts {
                        for fragment in &mut item.fragments {
                            if id == child_id {
                                fragment.height = (fragment.height.to_f32() + top + bottom).as_px();
                            } else {
                                fragment.y = (fragment.y.to_f32() + top).as_px();
                            }
                        }
                        self.geometry.insert(id, item);
                    }
                    (end, y + top + bottom)
                } else {
                    fragment_block_subtree(
                        &mut self.geometry, self.doc, self.column_styles, self.used_page_names.as_ref(),
                        child_id, child_w, child_x_in_body, page_index + u32::from(exhausted),
                        if exhausted { 0. } else { cursor_y },
                        self.page_height_px, 0,
                        // A block wrapper inherits an occupied strip. Parallel
                        // rows have their own shared start and co-split state.
                        cursor_y > 0. && emitted > 0
                            && !crate::blitz_adapter::is_flex_or_grid_container_node(child),
                        page_flow, &mut remaining_repeat_budget,
                    )
                };
                if let Some((sheet, origin)) = forced_origin && sheet == page_index
                    && let Some(ids) = child.layout_children.borrow().as_deref()
                {
                    // Snap both edges in the new sheet’s coordinates.
                    // Exclude split, repeated or displaced cells. Changing
                    // the rounding origin alone can move an edge by at
                    // most one pixel.
                    let table_top = raw.location.y - origin;
                    for &id in ids {
                        let Some(cell) = self.doc.get_node(id) else { continue };
                        if cell.collapsed_borders.is_none() { continue; }
                        let Some(g) = self.geometry.get_mut(&id) else {continue};
                        let [f] = g.fragments.as_mut_slice() else {continue};
                        if f.page_index != sheet || g.is_repeat {continue;}
                        let y = table_top + cell.unrounded_layout.location.y;
                        if (f.y.to_f32() - y).abs() > 1. { continue; }
                        f.y = y.round().as_px();
                        f.height = ((y + cell.unrounded_layout.size.height).round() - y.round()).as_px();
                        g.local_y = y;
                    }
                }
                // A line break inside a row flex item reflows the
                // remaining lines from the fresh sheet origin. Rebase
                // subsequent snapping only after a real text split,
                // not for cuts through unoccupied alignment space.
                if new_page > page_index && single_in_flow(self.doc,child).is_some_and(|n|
                    crate::blitz_adapter::is_multicol_container(n)
                        && self.geometry.get(&n.id).is_some_and(|g|g.is_split()))
                {
                    snap_origin = Some(raw.location.y + raw.size.height - new_cursor);
                }
                if new_page > page_index
                    && let Some(flex) = single_in_flow(self.doc, child)
                    && flex.style.display == taffy::Display::Flex
                    && flex.style.flex_direction == taffy::FlexDirection::Row
                    && let Some(item) = single_in_flow(self.doc, flex)
                    && item.element_data().and_then(|e| e.inline_layout_data.as_ref())
                        .is_some_and(|text| text.layout.len() > 1)
                    && self.geometry.get(&item.id).is_some_and(|g| g.fragments.len() > 1)
                {
                    snap_origin = Some(raw.location.y + raw.size.height - new_cursor);
                }
                // A grid whose spanning cell crosses the cut returns
                // an integral paint extent. Carry the unsnapped remainder
                // separately for alignments in the following rows.
                if new_page>page_index && let Some(grid)=single_in_flow(self.doc,child)
                    && grid.style.display==taffy::Display::Grid
                    && let Some(items)=grid.layout_children.borrow().as_deref()
                    && let Some(g)=items.iter().filter_map(|&id|self.doc.get_node(id))
                        .filter(|n| n.flags.is_table_root()).filter_map(|n| self.geometry.get(&n.id))
                        .find(|g| g.is_split() && g.resume_units != 0
                            && g.fragments.last().is_some_and(|p|p.page_index==new_page))
                {
                    snap_origin = Some(raw.location.y + raw.size.height - new_cursor - f32::from(g.resume_units) / 64.);
                }
                let pending = new_page > page_index && new_cursor == 0.
                    && pending_break(&self.geometry, child_id, new_page);
                page_index = new_page;
                cursor_y = new_cursor;
                emitted += 1;
                prev_bottom_y_in_body = this_top_in_body + layout.size.height;
                if !is_float {
                    prev_used_page = Some(used_end.clone());
                }
                if !pending && matches!(
                    break_props.break_after,
                    Some(crate::draw_primitives::BreakAfter::Page)
                ) {
                    page_index += 1;
                    cursor_y = 0.0;
                }
                continue;
            }

            // No recursion needed — apply the existing strip-overflow
            // page advance for non-splittable / fits-fine children.
            // `break-inside: avoid` collapses to this path via
            // `avoid_inside` above (it just suppresses the inline
            // split branch; remaining-strip overflow handling is
            // identical).
            let has_transform = child
                .primary_styles()
                .is_some_and(|s| !s.get_box().transform.0.is_empty());
            // One line fits in this strip. A block with trailing empty
            // space can break there without displacing the line itself.
            let split_tail = cursor_y > 0.0
                && cursor_y + child_h > self.page_height_px
                && !has_transform
                && !is_float
                && !is_multicol
                && !avoid_inside
                && (breakable_blank(child, self.page_height_px - cursor_y)
                    || lines.is_some_and(|l| l.layout.len() == 1 && l.layout.lines().next().is_some_and(|line|
                    layout.border.top + layout.padding.top + line.metrics().max_coord
                        <= self.page_height_px - cursor_y)))
                && layout.border.bottom + layout.padding.bottom == 0.;
            // A one-line inline root cannot leave its first line
            // below the physical edge. Paint adds the body offset
            // only on the first page.
            let displaced_line = page_index == 0 && emitted > 0
                && body_layout.location.y > 0.
                && lines.is_some_and(|l| l.layout.len() == 1 && l.layout.lines().next().is_some_and(|line|
                    body_layout.location.y + cursor_y + layout.border.top + layout.padding.top
                        + line.metrics().max_coord > self.page_height_px));
            // The body offset is applied to first-sheet paint only. Reserve
            // it for indivisible in-flow boxes before committing the break.
            let displaced_atomic = avoid_inside && page_index == 0 && emitted > 0
                && !is_float && !has_transform && child_h <= self.page_height_px
                // The paint cursor is snapped. Retain the subpixel residual
                // of the in-flow endpoint when testing atomic first-page fit.
                && self.doc.get_node(body_id).map_or(0., |b| b.unrounded_layout.location.y) + cursor_y
                    + (raw.location.y - layout.location.y) + raw.size.height > self.page_height_px;
            if keep_start || displaced_line || displaced_atomic || (!split_tail && cursor_y > 0.0 && cursor_y + child_h > self.page_height_px) {
                page_index += 1;
                cursor_y = 0.0;
            }

            // Rebase the used block extent after a whole-box break.
            if cursor_y == 0. && page_index > 0 {
                snap_origin = Some(raw.location.y);
                child_h = local_height(raw.location.y);
            }
            // Phase 4 PR 5 fix: include `layout.location.x` so the
            // child's left margin / padding offset within body is
            // captured. Pre-Phase-4 the fragmenter only fed
            // `slice_for_page` which doesn't read `frag.x`, so
            // `body_x` alone happened to be enough; the new
            // geometry-driven render path now consults `frag.x` for
            // every Block / Image / Paragraph and reverts to v2
            // drawing at x=0 without this. Matches the descendant
            // fragment shape on the line below.
            let frag_x = body_x + layout.location.x;

            // fulgur-sbw2: a child whose CSS-resolved height alone
            // exceeds `page_height_px` (e.g. `<div height:300vh>`)
            // must be sliced across pages. The recursion gate above
            // returns false for this shape because the child's *own*
            // children fit the strip (the gate measures descendant
            // overflow, not the parent's intrinsic height), so we
            // would otherwise emit a single oversized fragment on the
            // current page and stop. Emit one fragment per page strip
            // with page-local y — `PaginationGeometry::is_split()`
            // flips to `true` automatically once `fragments.len() > 1`,
            // and render.rs picks the per-slice height accordingly.
            // Descendants are recorded against the *first* slice only;
            // exact mid-element pagination of nested content is still
            // future work (see `record_subtree_descendants` notes).
            //
            // Tolerance: Stylo / Taffy round CSS-resolved `<length>`
            // values to integer CSS pixels in some cases — a 220pt
            // spacer (= 293.333… px) is reported back as `child_h =
            // 294` while `page_height_px` is computed without that
            // round-trip (= 293.33334). The literal `>` then trips
            // by ~0.67 px and the spacer is wrongly sliced into two
            // pages (gcpm_snapshot tests regress: spacer + page-break
            // pair becomes 2 + 1 instead of 1 + 1 per section). One
            // CSS pixel of slack absorbs the quantization without
            // letting truly oversized content (`300vh ≈ 880 px on a
            // 293-px strip`) slip through.
            //
            // Atomic children opt out: a transformed subtree paints
            // as a single atomic box (CSS Transforms §6.1) — it must
            // never split across pages because the rotation /
            // skew / matrix is applied to a single shape, not
            // per-slice. `contain: size` is NOT excluded: a
            // `<div contain:size height:350vh>` still spans four
            // pages visually (WPT `monolithic-overflow-022-print`),
            // it's only the descendant content that's atomic.
            if split_tail || (!has_transform && child_h > self.page_height_px + 1.0) {
                let first_slice_h = (self.page_height_px - cursor_y).min(child_h);
                self.geometry
                    .entry(child_id)
                    .or_default()
                    .fragments
                    .push(Fragment {
                        page_index,
                        x: frag_x.as_px(),
                        y: cursor_y.as_px(),
                        width: child_w.as_px(),
                        height: first_slice_h.as_px(),
                    });
                record_subtree_descendants(
                    &mut self.geometry,
                    self.doc,
                    child_id,
                    page_index,
                    cursor_y,
                    frag_x,
                    0,
                );
                let mut remaining = child_h - first_slice_h;
                let mut last_slice_h = first_slice_h;
                // fulgur-ezst: a CHILDLESS block whose slicing would exceed
                // the cap is a pathological amplifier — `<div
                // style="height:99999999px">` is a web-only spacer/overflow
                // idiom that prints nothing but blank pages. Collapse it to
                // its single first slice: emit only that slice AND bound the
                // space it occupies (resume following content on the next
                // page) so the document does not balloon. Background / border
                // presence does NOT gate this — nobody authors a
                // >MAX_PAGES-tall filled band on purpose. A content-bearing
                // block, or a childless band that fits within the cap, is not
                // collapsed and takes the truncate-and-warn path below
                // unchanged.
                //
                // fulgur-c8re (security): a replaced element (`<img>` /
                // `<svg>`) is NOT special-cased out of this collapse —
                // painting or not. It only reaches this branch when it is
                // taller than `MAX_PAGES` pages (~10M px), a range no
                // legitimate single image occupies, so clipping it to one page
                // loses nothing real — even a *resolved* image, because a 1×1
                // bitmap stretched with `height:99999999px` is the same
                // amplifier as an unresolved `src`. Gating on tag name alone
                // (the removed `is_replaced_content`) let such a node amplify a
                // few bytes of HTML into ~`MAX_PAGES` blank pages (a validated
                // high-severity DoS).
                let collapse_childless = self.page_height_px > 0.0
                    && (remaining / self.page_height_px).ceil() > crate::MAX_PAGES as f32
                    && !subtree_has_rendered_content(self.doc, child_id, 0);
                if collapse_childless {
                    // fulgur-c8re (Codex P1 on PR #575): bound the OCCUPIED
                    // SPACE, not just the fragment pushes. `implied_page_count`
                    // reads the max fragment index across ALL nodes, so if the
                    // slice loop advanced `page_index` to `MAX_PAGES` a trailing
                    // in-flow sibling (`<div huge></div><p>after</p>`) would be
                    // stranded on a deep page and re-inflate the PDF to
                    // ~`MAX_PAGES` blank pages. The first slice already emitted
                    // above fills the current strip, so resume following content
                    // on the next page.
                    log::warn!(
                        "pagination: collapsed a childless block of height \
                         {child_h}px (slicing would exceed the {}-page limit) \
                         to a single page (fulgur-ezst)",
                        crate::MAX_PAGES,
                    );
                    page_index += 1;
                    cursor_y = 0.0;
                } else {
                    // fulgur-2m6w: cap the per-page-strip slicing at
                    // `MAX_PAGES`. `child_h` is attacker-controlled CSS
                    // (`height` / `vh`), so without this bound a few bytes of
                    // HTML (`<div style="height:99999999px">`) generate ~10^5
                    // fragments — and a non-finite height would never reduce
                    // `remaining`, looping forever. The `page_index` ceiling is
                    // load-bearing on its own (it stops the loop even when
                    // `remaining` is `+inf`); content past the cap is truncated.
                    while remaining > 0.0 && page_index < crate::MAX_PAGES {
                        page_index += 1;
                        last_slice_h = remaining.min(self.page_height_px);
                        self.geometry
                            .entry(child_id)
                            .or_default()
                            .fragments
                            .push(Fragment {
                                page_index,
                                x: frag_x.as_px(),
                                y: 0.0_f32.as_px(),
                                width: child_w.as_px(),
                                height: last_slice_h.as_px(),
                            });
                        remaining -= last_slice_h;
                    }
                    if remaining > 0.0 {
                        log::warn!(
                            "pagination: block height {child_h}px exceeds the \
                             {}-page limit; truncating remaining content to \
                             bound rendering (fulgur-2m6w)",
                            crate::MAX_PAGES,
                        );
                    }
                    cursor_y = if child_h - first_slice_h > 0.0 {
                        last_slice_h
                    } else {
                        cursor_y + first_slice_h
                    };
                }
                emitted += 1;
                prev_bottom_y_in_body = this_top_in_body + layout.size.height;
                if !is_float {
                    prev_used_page = Some(used_end.clone());
                }
                if matches!(
                    break_props.break_after,
                    Some(crate::draw_primitives::BreakAfter::Page)
                ) {
                    page_index += 1;
                    cursor_y = 0.0;
                }
                continue;
            }

            let frag = Fragment {
                page_index,
                x: frag_x.as_px(),
                y: cursor_y.as_px(),
                width: child_w.as_px(),
                height: child_h.as_px(),
            };
            let placement = self.geometry.entry(child_id).or_default();
            if let Some(origin) = snap_origin && (decorated.is_some() || forced_origin.is_some_and(|(p,_)|p==page_index)) && placement.fragments.is_empty() {
                placement.local_y = raw.location.y - origin;
            }
            placement.fragments.push(frag);

            // fulgur-s67g Phase 2.5: descend into the child's subtree
            // and record per-node fragments for every visible
            // descendant. The collect_*_states walks expect coverage of
            // nested DOM elements so bookmark / counter / string-set
            // markers attached e.g. to an `h2` inside a wrapper `<div>`
            // appear in geometry too.
            //
            // The descendant fragments live on the same page as
            // their ancestor — exact mid-element split inside a
            // body child is still future work. Y / width / height
            // come from the descendant's `final_layout` and are
            // mainly informational; the collectors that consume
            // this geometry today read only `page_index`.
            record_subtree_at_origin(
                &mut self.geometry,
                self.doc,
                child_id,
                page_index,
                cursor_y,
                frag_x,
                0,
                snap_origin.map(|origin| raw.location.y - origin), None,
            );

            cursor_y += child_h;
            emitted += 1;
            prev_bottom_y_in_body = this_top_in_body + layout.size.height;
            if !is_float {
                prev_used_page = Some(used_end.clone());
            }

            // `break-after: page` forces a page boundary after the
            // child. A trailing break on the last in-flow child does
            // emit an empty trailing page in CSS, but the fragmenter's
            // observable signal (page_count) treats this as "advance
            // cursor"; the next iteration's emit-or-skip handles
            // whether the page is materialised.
            if matches!(
                break_props.break_after,
                Some(crate::draw_primitives::BreakAfter::Page)
            ) {
                page_index += 1;
                cursor_y = 0.0;
            }
        }

        emitted
    }
}

/// fulgur-ezst: true if `parent_id`'s subtree renders any VISIBLE box (a
/// descendant with positive area — both width and height > 0). Used to
/// classify a pathologically tall block as "childless" (collapsible): the
/// collapse is safe only when nothing visible would be lost.
///
/// Walks children like `record_subtree_descendants` (the `layout_children`
/// preference, short-circuiting on the first hit), but the emptiness test
/// differs deliberately: a descendant with zero AREA (EITHER dimension
/// <= 0) paints nothing, so it does not count as content — instead we
/// recurse into it, because with `overflow: visible` a zero-height /
/// zero-width box can still host visible descendants that overflow it.
/// (This is why the test is `||`, not `&&`: an empty block child lays out
/// width>0 / height==0, and `&&` would wrongly count it as content and
/// disable the collapse — a trivial DoS bypass,
/// `<div style="height:99999999px"><div></div></div>`; Codex P2 on PR #553.)
/// `record_subtree_descendants` still *records* such zero-area boxes (their
/// node ids may carry counters / ids), which is a separate question from
/// "does this paint anything". Conservative on depth: a subtree deeper than
/// `MAX_DOM_DEPTH` reads as no content, matching `record_subtree_descendants`
/// (which also stops recording there, so such content renders blank anyway).
fn subtree_has_rendered_content(doc: &BaseDocument, parent_id: usize, depth: usize) -> bool {
    if depth >= crate::MAX_DOM_DEPTH {
        return false;
    }
    let Some(parent) = doc.get_node(parent_id) else {
        return false;
    };
    let layout_children_borrow = parent.layout_children.borrow();
    let walk_children: &[usize] = layout_children_borrow
        .as_deref()
        .filter(|v| !v.is_empty())
        .unwrap_or(&parent.children);
    for &child_id in walk_children {
        let Some(child) = doc.get_node(child_id) else {
            continue;
        };
        let layout = child.final_layout;
        // `visibility: hidden` / `collapse` occupies layout space but paints
        // nothing (conversion skips its paint), so it does not count as
        // content — a `<div style="visibility:hidden">` must not defeat the
        // collapse (Codex P2 on PR #553).
        let invisible = {
            use style::properties::longhands::visibility::computed_value::T as Visibility;
            child
                .primary_styles()
                .is_some_and(|s| s.clone_visibility() != Visibility::Visible)
        };
        if invisible || layout.size.height <= 0.0 || layout.size.width <= 0.0 {
            // An invisible or zero-area box paints nothing itself, but may
            // host visible descendants — overflowing it (overflow: visible)
            // or flipping `visibility` back to `visible` — so recurse.
            if subtree_has_rendered_content(doc, child_id, depth + 1) {
                return true;
            }
            continue;
        }
        return true;
    }
    false
}

/// fulgur-s67g Phase 2.5: recursively record fragments for every
/// visible descendant of a body-direct child, attaching them to the
/// same `page_index` as the ancestor.
///
/// `parent_page_y` is the parent's body-relative y position on the
/// current page strip; `parent_x_in_body` is the parent's x position
/// (already pre-resolved against `body_x`). For each descendant, the
/// recorded fragment uses absolute body-relative coordinates
/// computed by adding the descendant's `final_layout.location` to
/// the parent's frame.
///
/// Skips zero-size descendants and bails at
/// [`crate::MAX_DOM_DEPTH`] to keep recursion bounded against
/// adversarial input.
///
/// Mid-element split inside a body child (a deeply nested element
/// crossing the page boundary that the parent itself did not split
/// at) is **not** modelled here — descendants land on the same page
/// as their ancestor. Closing this "block-level only" gap requires the
/// full per-strip layout pass that future fragmenter work will
/// introduce.
fn record_subtree_descendants(
    geometry: &mut PaginationGeometryTable,
    doc: &BaseDocument,
    parent_id: usize,
    page_index: u32,
    parent_page_y: f32,
    parent_x_in_body: f32,
    depth: usize,
) {
    record_subtree_at_origin(geometry, doc, parent_id, page_index, parent_page_y,
        parent_x_in_body, depth, None, None);
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn record_subtree_at_origin(
    geometry: &mut PaginationGeometryTable,
    doc: &BaseDocument,
    parent_id: usize,
    page_index: u32,
    parent_page_y: f32,
    parent_x_in_body: f32,
    depth: usize,
    raw_parent_y: Option<f32>,
    strip_inset: Option<f32>,
) {
    if depth >= crate::MAX_DOM_DEPTH {
        return;
    }
    let Some(parent) = doc.get_node(parent_id) else {
        return;
    };
    // Prefer Blitz's `layout_children` over the raw DOM `children` when
    // it's been computed: when a block container has mixed
    // block-level and inline-level children, Stylo synthesizes
    // anonymous block wrappers around inline-level siblings (CSS 2.1
    // §9.2.1.1). Those wrappers are real `Node` instances with their
    // own `node_id` and Taffy layout, but they live ONLY in
    // `layout_children` — the original `children` list still points
    // at the underlying inline elements (e.g. a `<span
    // display:inline-block>`).
    //
    // Without this preference v2 silently drops the inline-level
    // span: extract assigns the inner paragraph's `node_id` to the
    // anonymous wrapper (because Blitz's `is_inline_root()` flag sits
    // on the wrapper), but the fragmenter — walking `children` —
    // never visits the wrapper, so geometry has no fragment for that
    // node_id and `dispatch_fragment` skips the paragraph entirely.
    // (fulgur-bq6i: review_card_inline_block.html lost its
    // "OK Approved" rounded badge for this exact reason.)
    let layout_children_borrow = parent.layout_children.borrow();
    let walk_children: &[usize] = layout_children_borrow
        .as_deref()
        .filter(|v| !v.is_empty())
        .unwrap_or(&parent.children);
    for &child_id in walk_children {
        let Some(child) = doc.get_node(child_id) else {
            continue;
        };
        let layout = child.final_layout;
        // A fragment may have a different fractional origin from the
        // stitched layout. Snap the two image edges in that coordinate
        // system, preserving true overflow beyond the parent's bottom.
        let local_top = raw_parent_y.map(|top| top + child.unrounded_layout.location.y);
        let h = if strip_inset.is_some() && let Some(y) = local_top {
            let raw = child.unrounded_layout.size.height;
            let h = (y + raw).round() - y.round();
            if h == 0. && raw > 4./64. { 1. } else { h }
        } else if let Some(y) = local_top && child.unrounded_layout.size.height.fract() != 0.
            && crate::blitz_adapter::is_multicol_container(child) {
            (y + child.unrounded_layout.size.height).round() - y.round()
        } else if let Some(y) = local_top
            && child.style.position != taffy::Position::Absolute
            && child.element_data().is_some_and(|e| e.name.local.as_ref() == "img"
                && e.attr(blitz_dom::LocalName::from("src")).is_none())
        {
            (y + child.unrounded_layout.size.height).round() - y.round()
        } else { layout.size.height };
        let w = layout.size.width;
        // Phase 4 PR 5: zero-size containers (`<tbody>`, `<tr>`,
        // anonymous boxes) carry no paint payload but DO host visible
        // descendants (e.g. table cells) that v2 needs in geometry.
        // Skipping them entirely leaves cells out of `geometry`; the
        // dispatcher then never finds the cell node_ids and v2 emits
        // a blank table. Recurse without recording when h/w are
        // both zero so the descendant cells still register.
        if h <= 0.0 && w <= 0.0 {
            record_subtree_at_origin(
                geometry,
                doc,
                child_id,
                page_index,
                parent_page_y + layout.location.y,
                parent_x_in_body + layout.location.x,
                depth + 1, local_top, strip_inset,
            );
            continue;
        }
        let child_x = parent_x_in_body + layout.location.x;
        // A fragmentainer resets the rounding origin. Relative positions
        // inside a multicolumn context inherit that physical phase.
        let child_y = if let (Some(inset), Some(top)) = (strip_inset, local_top) { top.round() - inset } else if let (Some(top),Some(base)) = (local_top,raw_parent_y)
            && child.unrounded_layout.location.y.fract() != 0.
            && crate::blitz_adapter::is_multicol_container(parent)
            && child.style.position != taffy::Position::Absolute
        {
            parent_page_y + (top.round()-base.round())
        } else { parent_page_y + layout.location.y };
        let entry = geometry.entry(child_id).or_default();
        if let Some(top) = local_top && entry.fragments.is_empty() { entry.local_y = top; }
        entry.fragments.push(Fragment {
                page_index,
                x: child_x.as_px(),
                y: child_y.as_px(),
                width: w.as_px(),
                height: h.as_px(),
            });
        record_subtree_at_origin(
            geometry,
            doc,
            child_id,
            page_index,
            child_y,
            child_x,
            depth + 1, local_top, strip_inset,
        );
    }
}

/// Validate a common cut before emitting fragments. A nested table
/// can move the cut up to its last complete line, in which case all
/// other crossing cells must be checked again. Exhausting the search
/// budget returns control to the existing recursive walker.
fn table_cut(
    doc: &BaseDocument,
    parent: &blitz_dom::Node,
    cut: f32,
    styles: Option<&crate::column_css::ColumnStyleTable>,
    depth: usize,
) -> Option<f32> {
    let mut budget = 4096;
    let result = table_cut_inner(doc,parent,cut,styles,depth,&mut budget);
    if depth == 0 || cut <= 0. { return result; }
    let cells = parent.layout_children.borrow();
    let ids = cells.as_deref()?;
    let layout = |id:&usize|doc.get_node(*id).map(|n|n.final_layout);
    let at = ids.iter().filter_map(layout).map(|l|l.location.y)
        .filter(|&y| y <= cut).max_by(f32::total_cmp)?;
    if result.is_some_and(|c|c != at) { return result; }
    let prior_end = ids.iter().filter_map(layout).map(|l|l.location.y+l.size.height)
        .filter(|&y|y<=at).max_by(f32::total_cmp);
    if prior_end.is_some()
        && ids.iter().filter_map(layout).any(|l|l.location.y < at && l.location.y+l.size.height > at)
        && ids.iter().any(|&id|doc.get_node(id).is_some_and(|n|n.final_layout.location.y == at
            && n.layout_children.borrow().as_deref().is_some_and(|children|children.iter().any(|&id|
                doc.get_node(id).is_some_and(|n|n.flags.is_table_root())))))
    {
        return table_cut_inner(doc,parent,at,styles,depth+1,&mut budget);
    }
    result
}

fn grid_table_tail(doc: &BaseDocument, table: &blitz_dom::Node, room: f32) -> bool {
    table.layout_parent.get().and_then(|id|doc.get_node(id)).is_some_and(|n|
        n.style.display == taffy::Display::Grid && !n.flags.is_table_root())
        && table.layout_children.borrow().as_deref().is_some_and(|ids| !ids.is_empty()
            && ids.iter().all(|&id| doc.get_node(id).is_some_and(|c| {
                let l = c.final_layout;
                l.location.y + l.size.height <= room
            })))
}

// In separate-border auto tables a last gap can be clipped if
// every cell has finished and no trailing decoration remains.
fn auto_table_gap(doc: &BaseDocument, table: &blitz_dom::Node, room: f32) -> bool {
    let l = table.final_layout;
    if !table.style.size.height.is_auto() || l.border.bottom + l.padding.bottom != 0.
        || room >= l.size.height || room <= 0. { return false; }
    let Some(style) = table.primary_styles() else {return false;};
    let spacing = style.clone_border_spacing().0.height.px();
    spacing > 0. && room >= l.size.height-spacing
        && table.layout_children.borrow().as_deref().is_some_and(|ids| !ids.is_empty()
            && ids.iter().all(|&id|doc.get_node(id).is_some_and(|c|c.collapsed_borders.is_none()
                && c.final_layout.location.y + c.final_layout.size.height <= room)))
}

fn table_cut_inner(
    doc: &BaseDocument,
    parent: &blitz_dom::Node,
    cut: f32,
    styles: Option<&crate::column_css::ColumnStyleTable>,
    depth: usize,
    budget: &mut usize,
) -> Option<f32> {
    if depth >= crate::MAX_DOM_DEPTH { return None; }
    // Try the last whole row boundary when a nested cell cannot
    // split where the parent requested. Revalidate spanning cells.
    let cells = parent.layout_children.borrow();
    let ids = cells.as_deref()?;
    if depth > 0 && ids.iter().filter_map(|&i|doc.get_node(i)).any(|n| {
            let l = n.final_layout;
            let room = cut - l.location.y;
            room > 0. && room < l.size.height &&
                n.element_data().and_then(|e|e.inline_layout_data.as_ref()).is_some_and(|t|
                    t.layout.len() < 4 && l.padding.top + l.border.top + t.layout.height()
                        + l.padding.bottom + l.border.bottom > room)
        })
        && let Some(boundary) = ids.iter()
            .filter_map(|&i|doc.get_node(i)).map(|n|n.final_layout.location.y)
            .filter(|&y|y>0. && y<cut).max_by(f32::total_cmp)
        && ids.iter()
            .filter_map(|&i|doc.get_node(i)).any(|n|n.final_layout.location.y < boundary)
    {
        return table_cut_inner(doc,parent,boundary,styles,depth+1,budget);
    }
    let mut cut = cut;
    for _ in 0..8 {
        let previous = cut;
        if cut <= 0. || cut >= parent.final_layout.size.height { return None; }
        let mut crossing = false;
        let mut boundary = false;
        for &id in ids {
            *budget = budget.checked_sub(1)?;
            let cell = doc.get_node(id)?;
            let l = cell.final_layout;
            let room = cut - l.location.y;
            if room == 0. { boundary = true; }
            if room <= 0. || room >= l.size.height { continue; }
            crossing = true;
            let mut ancestor = Some(id);
            for _ in 0..3 {
                let Some(key) = ancestor else { break };
                if key == parent.id { break; }
                if let Some(s) = styles.and_then(|map| map.get(&key))
                    && matches!(s.break_inside, Some(crate::draw_primitives::BreakInside::Avoid))
                { return None; }
                ancestor = doc.get_node(key).and_then(|n|n.parent);
            }
            if cell.primary_styles().is_some_and(|s| !s.get_box().transform.0.is_empty()) {
                return None;
            }
            let inset = l.padding.top + l.border.top;
            if l.padding.bottom + l.border.bottom > l.size.height - room { return None; }
            let mut last = 0.0;
            if let Some(inline) = cell.element_data().and_then(|e|e.inline_layout_data.as_ref()) {
                if let Some(line) = inline.layout.lines().last() {
                    last = line.metrics().max_coord;
                }
                // Replaced content can fit while its baseline strut
                // extends past the row boundary.
                let box_fits = inline.layout.len() == 1 && inline.layout.inline_boxes().len()==1
                    && cell.children.len() == 1 && doc.get_node(cell.children[0]).is_some_and(|img|
                        img.element_data().is_some_and(|e|e.name.local.as_ref()=="img")
                        && img.final_layout.size.height > 0. && inset + img.final_layout.size.height <= room);
                if inset + last > room && !box_fits {
                    let count = inline.layout.len();
                    if count < 4 || !inline.layout.inline_boxes().is_empty() { return None; }
                    let keep = inline.layout.lines().take_while(|l| inset + l.metrics().max_coord <= room)
                        .count().min(count - 2);
                    if keep < 2 { return None; }
                    let at = inline.layout.lines().nth(keep - 1)?.metrics().max_coord;
                    // The existing paragraph slicer consumes complete lines.
                    // Reject a cut where the inset would consume another line.
                    if inset + at >= inline.layout.lines().nth(keep)?.metrics().max_coord { return None; }
                    cut = cut.min(l.location.y + inset + at);
                }
            } else if !cell.children.is_empty() {
                let children = cell.layout_children.borrow();
                let [child] = children.as_deref().unwrap_or(&cell.children) else { return None };
                let nested = doc.get_node(*child)?;
                if !nested.flags.is_table_root() || nested.children.iter().any(|&id|
                    doc.get_node(id).and_then(|n| n.element_data()).is_some_and(|e| e.name.local.as_ref()=="thead"))
                    || styles.and_then(|s|s.get(child)).is_some_and(|s|
                        matches!(s.break_inside, Some(crate::draw_primitives::BreakInside::Avoid)))
                { return None; }
                let offset = nested.final_layout.location.y;
                if room < offset + nested.final_layout.size.height {
                    let remaining = room - offset;
                    let inner = table_cut_inner(doc, nested, remaining, styles, depth + 1, budget)?;
                    // A nested flow crossing later rows of a spanning cell
                    // can break before the host row ends. Keep its line cut
                    // local. The nested fragmenter replays the same request.
                    let spans_next = inner < remaining && ids.iter().any(|&other| {
                        doc.get_node(other).is_some_and(|row| {
                            let y = row.final_layout.location.y;
                            y > cut && y < l.location.y + l.size.height
                        })
                    });
                    if !spans_next { cut = cut.min(l.location.y + offset + inner); }
                }
            }
        }
        if cut == previous {
            // A boundary before the first row is not a legal break.
            // A stretched grid track, however, can continue beyond
            // the last occupied row through its remaining spacing.
            let whole = depth > 0 && boundary && ids.iter().any(|&id|doc.get_node(id)
                .is_some_and(|c| c.final_layout.location.y < cut));
            return (crossing || whole || grid_table_tail(doc,parent,cut) || auto_table_gap(doc,parent,cut)).then_some(cut);
        }
    }
    None
}

// Progress across a cut can differ from the space a following sibling
// must advance. A finished box with overflowing content has no further
// normal-flow extent, even when another page must be produced.
struct ParallelCut {
    normal: f32,
    child: f32,
    extent: f32,
    consumed: f32,
    at_end: bool,
}

impl ParallelCut {
    fn new(used: f32, content: f32, room: f32, visible: bool) -> Self {
        let normal = used.min(room);
        let extent = if visible {content} else {content.min(used)};
        let at_end = used <= room;
        let consumed = if at_end && extent > room {room} else {normal};
        Self {normal, child: extent.min(room), extent, consumed, at_end}
    }
}

// A definite child with all its lines before the cut can continue its
// background independently. Decline nested breaks and decorated edges.
fn parallel_tail<'a>(doc: &'a BaseDocument, parent: &blitz_dom::Node, room: f32,
    page: f32, styles: Option<&crate::column_css::ColumnStyleTable>) -> Option<(&'a blitz_dom::Node, ParallelCut)> {
    let l = parent.final_layout;
    if parent.style.max_size.height.is_auto() || !parent.style.size.height.is_auto()
        || !matches!(parent.style.display, taffy::Display::Block | taffy::Display::Grid)
        || parent.flags.is_table_root() || parent.flags.has_sideways_text()
        || room <= 0. || l.size.height <= 0. || l.size.height > room + page
        || l.border != taffy::Rect::zero() || l.padding != taffy::Rect::zero()
        || styles.is_some_and(|s|s.contains_key(&parent.id))
    {return None;}
    let item = single_in_flow(doc,parent)?;
    if [parent,item].iter().any(|n| n.primary_styles().is_some_and(|s| !s.get_box().transform.0.is_empty())) {
        return None;
    }
    let c = item.final_layout;
    if c.location.y != 0. || c.size.height <= room.max(l.size.height)
        || c.size.height > room + page || c.padding != taffy::Rect::zero()
        || c.border != taffy::Rect::zero() || item.flags.has_sideways_text()
        || item.style.size.height.tag() != taffy::CompactLength::LENGTH_TAG
        || crate::blitz_adapter::node_is_floating(item)
        || styles.is_some_and(|s|s.contains_key(&item.id))
    {return None;}
    let text = item.element_data()?.inline_layout_data.as_ref()?;
    let visible = parent.style.overflow.y == taffy::Overflow::Visible;
    let cut = ParallelCut::new(l.size.height,c.size.height,room,visible);
    if cut.extent <= room || !text.layout.inline_boxes().is_empty()
        || text.layout.height() > cut.child {return None;}
    Some((item,cut))
}

// An out-of-flow descendant that fits before the cut leaves the rest
// of the definite flex box available for fragmentation.
fn positioned_flex_gap(doc: &blitz_dom::BaseDocument, parent: &blitz_dom::Node, cut: f32) -> bool {
    if parent.style.display != taffy::Display::Flex || parent.style.size.height.is_auto()
        || cut <= 0. || parent.flags.is_table_root() { return false; }
    parent.layout_children.borrow().as_deref().is_some_and(|ids| !ids.is_empty()
        && ids.iter().all(|id| doc.get_node(*id).is_some_and(|n| {
            let l = n.final_layout;
            n.style.position == taffy::Position::Absolute
                && l.location.y >= 0. && l.location.y + l.size.height <= cut
                && n.primary_styles().is_some_and(|s| s.get_box().clone_position() ==
                    ::style::properties::longhands::position::computed_value::T::Absolute)
        })))
}

#[allow(clippy::too_many_arguments)]
fn slice_parallel_boxes(geometry: &mut PaginationGeometryTable, doc: &BaseDocument,
    parent_id:usize, page_in:u32, parent_x_in_body:f32, cursor_in:f32, parent_w:f32,
    height:f32, cut:f32, image_tail:Option<(usize,f32)>) {
        let mut slice = |id: usize, x: f32, y: f32, w: f32, h: f32| {
            let end = y + h;
            let parts = &mut geometry.entry(id).or_default().fragments;
            if y < cut {
                parts.push(Fragment { page_index: page_in, x: x.as_px(),
                    y: (cursor_in + y).as_px(), width: w.as_px(), height: (end.min(cut)-y).as_px() });
            }
            if end > cut {
                parts.push(Fragment { page_index: page_in + 1, x: x.as_px(),
                    y: (y-cut).max(0.).as_px(), width: w.as_px(), height: (end-y.max(cut)).as_px() });
            }
        };
        slice(parent_id, parent_x_in_body, 0., parent_w, height);
        let children = doc.get_node(parent_id).unwrap().layout_children.borrow();
        let ids = children.as_deref().unwrap_or_default();
        for &id in ids {
            let l = doc.get_node(id).unwrap().final_layout;
            let h = image_tail.filter(|(image, _)| *image == id)
                .map_or(l.size.height, |(_,h)| h.min(cut - l.location.y));
            slice(id, parent_x_in_body + l.location.x, l.location.y, l.size.width, h);
        }
}

// Empty, fragmentable grid items can split in parallel. The grid's
// remaining block-size is independent of the last occupied row.
fn splittable_grid(doc:&BaseDocument, grid:&blitz_dom::Node,
    styles:Option<&crate::column_css::ColumnStyleTable>) -> bool {
    grid.style.display == taffy::Display::Grid && !grid.flags.is_table_root()
        && grid.layout_children.borrow().as_deref().is_some_and(|ids| !ids.is_empty()
        && ids.iter().all(|&id|doc.get_node(id).is_some_and(|item|
            item.style.position != taffy::Position::Absolute
            && item.children.is_empty() && item.style.display == taffy::Display::Block
            && !styles.and_then(|map| map.get(&id)).is_some_and(|s| matches!(s.break_inside, Some(crate::draw_primitives::BreakInside::Avoid)))
            && item.layout_children.borrow().as_deref().is_none_or(|items| items.is_empty())
        )))
}

fn single_in_flow<'a>(doc: &'a BaseDocument, n: &blitz_dom::Node) -> Option<&'a blitz_dom::Node> {
    let ids = n.layout_children.borrow();
    let [id] = ids.as_deref()? else { return None };
    doc.get_node(*id).filter(|item| item.style.position != taffy::Position::Absolute)
}

// A wrapper's initial decoration belongs with the first occupied row.
// Measure parallel item offsets in the unfragmented row. One line or
// a replaced child must fit, but an empty stretch tail can fragment.
// Restrict this preflight to one auto-height track with a shared start,
// or a single baseline-aligned flex line. Other layouts keep their
// normal break search, including forced/page-name changes.
fn parallel_start(doc: &BaseDocument, row: &blitz_dom::Node) -> Option<f32> {
    let grid = row.style.display == taffy::Display::Grid;
    if row.flags.is_table_root() || row.style.aspect_ratio.is_some()
        || !row.style.size.height.is_auto() || !row.style.max_size.height.is_auto()
        || (!grid && (row.style.align_items != Some(taffy::AlignItems::Baseline)
            || row.style.flex_wrap != taffy::FlexWrap::NoWrap
            || !matches!(row.style.flex_direction,taffy::FlexDirection::Row | taffy::FlexDirection::RowReverse)))
    { return None; }
    let ids = row.layout_children.borrow();
    let mut needed = 0f32;
    let origin = row.unrounded_layout.border.top + row.unrounded_layout.padding.top;
    for &id in ids.as_deref()? {
        let item = doc.get_node(id)?;
        if item.style.position == taffy::Position::Absolute {continue;}
        let l = item.unrounded_layout;
        if grid && l.location.y != origin || item.flags.has_sideways_text() { return None; }
        let end = if let Some(t) = item.element_data()?.inline_layout_data.as_ref() {
            if t.layout.len()!=1 {return None;}
            let line = t.layout.lines().next()?;
            // A percentage-height inline image can extend into the
            // line descent on the definite pass. Only the occupied
            // portion of the row contributes to this break decision.
            let end = l.border.top + l.padding.top + line.metrics().max_coord;
            if !t.layout.inline_boxes().is_empty() { end.min(l.size.height) } else { end }
        } else if let Some(image) = single_in_flow(doc,item)
            && image.element_data().is_some_and(|e| e.name.local.as_ref()=="img")
        {
            image.unrounded_layout.location.y + image.unrounded_layout.size.height
        } else { continue };
        needed = needed.max(l.location.y + end);
    }
    (needed>0. && needed<=row.unrounded_layout.size.height).then_some(needed)
}

// A block with no content can still have a positive used height. Its
// empty space is breakable, unlike the intrinsic content of a replaced box.
fn breakable_blank(node: &blitz_dom::Node, room: f32) -> bool {
    let l = node.final_layout;
    room > 0. && l.size.height > room
        && node.children.is_empty() && !node.is_anonymous()
        && cfg!(feature = "chrome-print")
        && node.style.display == taffy::Display::Block
        && node.style.size.height.tag() == taffy::CompactLength::LENGTH_TAG
        && !node.flags.is_table_root() && !node.flags.has_sideways_text()
        && l.border.top + l.padding.top <= room
        && l.border.bottom + l.padding.bottom == 0.
        // The shadow painter still consumes a single unsliced box.
        && node.primary_styles().is_some_and(|s| s.get_effects().box_shadow.0.is_empty())
        && node.element_data().is_some_and(|e| !matches!(e.name.local.as_ref(),
            "img" | "svg" | "canvas" | "input" | "video" | "object" | "iframe" |
            "embed" | "textarea" | "select" | "button" | "audio" | "hr"))
}

// Replaced content is indivisible. The empty part of its grid area is
// still consumed across sheets, even if Taffy stretched the item to fit.
fn image_floor(node: &blitz_dom::Node) -> Option<f32> {
    let e = node.element_data()?;
    if e.name.local.as_ref() != "img" { return None; }
    let height = node.style.size.height;
    let content = if height.tag() == taffy::CompactLength::LENGTH_TAG {
        height.value()
    } else if height.is_auto() {
        crate::blitz_adapter::get_attr(e, "height")?.trim().parse::<u32>().ok()? as f32
    } else { return None; };
    Some(content.min(node.unrounded_layout.size.height))
}

/// fulgur-7hf5 (Phase 3.1.5c): pre-flight check for the recursion
/// gate — true if walking `parent_id`'s direct children would cross
/// a page boundary at `available_h`.
///
/// Cheaper-than-real `fragment_block_subtree` simulator: same gap /
/// OOF / whitespace skips, but no fragment emission. Returns `true`
/// on the first overflow detected. Lets the caller decide "should I
/// recurse here?" without paying the cost of recursion when recursion
/// would not actually split — distinguishing "recurse and split"
/// (within-child) from "push child whole / emit whole" (at-index or
/// no split).
///
/// `available_h` is the strip height left below the parent's entry
/// cursor on the current page. `page_h_px` lets the simulator detect
/// grandchildren taller than a full page (which would themselves
/// recurse and therefore split, regardless of `available_h`).
fn would_split_block_subtree(
    styles: Option<&crate::column_css::ColumnStyleTable>,
    doc: &BaseDocument,
    parent_id: usize,
    available_h: f32,
    page_h_px: f32,
    depth: usize,
) -> bool {
    if depth >= crate::MAX_DOM_DEPTH {
        return false;
    }
    let Some(parent) = doc.get_node(parent_id) else {
        return false;
    };
    // A sideways paragraph advances across columns. A sheet with
    // insufficient height cannot start its grid, even through a wrapper.
    if parent.final_layout.size.height > available_h && parent.final_layout.size.height <= page_h_px {
        if positioned_flex_gap(doc, parent, available_h) { return true; }
        let single_child = |n: &blitz_dom::Node| {
            let ids = n.layout_children.borrow();
            match ids.as_deref() { Some([id]) => doc.get_node(*id), _ => None }
        };
        if let Some(mc) = single_child(parent)
            && crate::blitz_adapter::is_multicol_container(mc)
            && let Some(&first) = mc.layout_children.borrow().as_deref().and_then(|ids|ids.first())
            && let Some(line) = doc.get_node(first)
            && line.is_anonymous() && line.flags.is_inline_root()
            && line.final_layout.size.height + mc.final_layout.location.y > available_h
        { return false; }
        // Keep a wrapper's leading border with the table when the
        // first row can't start in this strip. Respect legal interior
        // cuts and let the caller handle forced or named page breaks.
        if parent.style.display == taffy::Display::Block
            && parent.final_layout.border.top > 0.
            && let Some(first) = single_child(parent)
            && first.final_layout.location.y == parent.final_layout.border.top
            && let Some(table) = {
                // Walk only sole, in-flow children that add no block extent.
                // A real inset or an independent formatting context is a
                // separate break opportunity and terminates the search.
                let mut current = first;
                for _ in depth..crate::MAX_DOM_DEPTH {
                    if current.flags.is_table_root() || current.style.display != taffy::Display::Block
                        || current.style.position == taffy::Position::Absolute
                        || !current.style.size.height.is_auto()
                        || crate::blitz_adapter::node_is_floating(current)
                        || crate::blitz_adapter::is_multicol_container(current)
                        || styles.is_some_and(|t|t.contains_key(&current.id))
                    { break; }
                    let Some(inner) = single_child(current) else { break; };
                    if inner.unrounded_layout.location.y != 0.
                        || inner.unrounded_layout.size.height != current.unrounded_layout.size.height
                    { break; }
                    current = inner;
                }
                current.flags.is_table_root().then_some(current)
            }
            && table.style.position != taffy::Position::Absolute
            && let remaining = available_h - first.final_layout.location.y
            && table.layout_children.borrow().as_deref().is_some_and(|ids|
                !ids.is_empty() && ids.iter().filter_map(|&id| doc.get_node(id))
                    .all(|cell| {
                        let l = cell.final_layout;
                        // A nested block starting in a later row has no
                        // break opportunity in the current fragment.
                        (l.location.y >= remaining || cell.children.is_empty() || cell.flags.is_inline_root())
                            && l.location.y + l.size.height > remaining
                    }))
            && (remaining <= 0. || table_cut(doc, table, remaining, styles, depth + 1).is_none())
        { return false; }
        if parent.style.display == taffy::Display::Block
            && let Some(flex) = single_child(parent)
            && flex.style.display == taffy::Display::Flex
            && let Some(item) = single_child(flex)
            && item.style.position != taffy::Position::Absolute
            && let room = available_h - flex.final_layout.location.y - item.final_layout.location.y
            && (item.element_data().and_then(|e|e.inline_layout_data.as_ref())
                    .is_some_and(|text| text.layout.len() == 1 && text.layout.height() > room)
                || (item.element_data().is_some_and(|e| e.name.local.as_ref() == "img")
                    && item.final_layout.size.height > room)
                // A lone grid track may fragment below its content, but
                // a replaced first item cannot start in a shorter strip.
                // Recover the fractional start before snapping the border.
                || (item.style.display == taffy::Display::Grid && !item.flags.is_table_root()
                    && single_child(item).is_some_and(|image| image.style.position != taffy::Position::Absolute
                    && ![flex,item,image].iter().any(|n| styles.is_some_and(|t|t.get(&n.id)
                        .is_some_and(|s|s.break_before.is_some() || s.break_after.is_some() || s.page.is_some())))
                    && image_floor(image).is_some_and(|h| {
                        let start = parent.unrounded_layout.location.y - parent.final_layout.location.y
                            + flex.unrounded_layout.location.y + item.unrounded_layout.location.y
                            + image.unrounded_layout.location.y;
                        start + h > available_h
                    }))))
        { return false; }
        let grid = match parent.style.display {
            taffy::Display::Block => single_child(parent).map(|n| (n,n.final_layout.location.y)),
            taffy::Display::Grid => Some((parent,0.)),
            _ => None,
        };
        if let Some((grid, offset)) = grid
            && grid.style.display == taffy::Display::Grid && !grid.flags.is_table_root()
            && let Some(item) = single_child(grid)
            && (item.flags.has_sideways_text()
                || item.final_layout.location.y == 0. && item.element_data().and_then(|e| e.inline_layout_data.as_ref())
                    .is_some_and(|t| t.layout.len() == 1
                        && offset + item.final_layout.location.y + item.final_layout.border.top
                            + item.final_layout.padding.top + t.layout.height() > available_h))
            && offset + item.final_layout.location.y + item.final_layout.size.height > available_h
        { return false; }
    }
    // The last occupied grid track can end before the ratio box.
    // Empty alignment space can span the cut too.
    if available_h > 0. && parent.final_layout.size.height > available_h
        && parent.final_layout.size.height <= page_h_px && parent.style.aspect_ratio.is_some()
        && matches!(parent.style.display, taffy::Display::Grid | taffy::Display::Flex)
    { return true; }
    // An inline formatting context with one line is atomic when it
    // fits on an empty page. Descending into an inline-block here
    // can detach its contents from the line that paints it.
    if parent.final_layout.size.height <= page_h_px
        && parent.element_data().and_then(|e| e.inline_layout_data.as_ref())
            .is_some_and(|t| t.layout.len() == 1 && !t.layout.inline_boxes().is_empty())
    { return false; }
    // Table cells are flattened into layout children. Siblings in a row
    // share the same vertical space, so summing them can invent a break.
    // If even the first row cannot start here, move its opening spacing
    // with the table when it fits a fresh page. Forced breaks are checked
    // separately by the caller.
    if parent.final_layout.size.height <= page_h_px
        && parent.primary_styles().is_some_and(|s|
            s.clone_display().inside() == ::style::values::specified::box_::DisplayInside::Table)
    {
        if parent.final_layout.size.height <= available_h { return false; }
        // A single row group with avoid moves together if it fits a page.
        if let Some(styles) = styles
            && parent.children.len() == 1
            && styles.get(&parent.children[0]).is_some_and(|s|
                matches!(s.break_inside, Some(crate::draw_primitives::BreakInside::Avoid)))
        { return false; }
        if grid_table_tail(doc,parent,available_h) || auto_table_gap(doc,parent,available_h) {return true;}
        let first_end = parent.layout_children.borrow().as_deref().unwrap_or(&[]).iter()
            .filter_map(|&id| doc.get_node(id))
            .map(|cell|cell.final_layout)
            .filter(|l|l.size.height>0.)
            .map(|l|l.location.y+l.size.height)
            .fold(f32::INFINITY,f32::min);
        if first_end > available_h { return table_cut(doc, parent, available_h, styles, depth).is_some(); }
    }
    let mut cursor: f32 = 0.0;
    let mut prev_bottom: f32 = 0.0;
    // fulgur-yb27: walk `layout_children` so anonymous block wrappers
    // Stylo synthesizes around inline-level siblings (CSS 2.1
    // §9.2.1.1) participate in the cumulative-overflow simulation.
    // Mirrors the `fragment_block_subtree` walker switch above —
    // without this, a block whose tail anon block wrapper would
    // overflow is missed by the preflight, the recursion gate
    // returns false, and the parent falls back to a single
    // oversize fragment.
    let layout_children_borrow = parent.layout_children.borrow();
    let walk_children = layout_children_borrow.as_deref()
        .filter(|v| !v.is_empty()).unwrap_or(&parent.children);
    for &child_id in walk_children {
        let Some(child) = doc.get_node(child_id) else {
            continue;
        };
        if crate::blitz_adapter::is_whitespace_only_text_node(child) {
            continue;
        }
        {
            use ::style::properties::longhands::position::computed_value::T as Pos;
            let is_oof = child.primary_styles().is_some_and(|s| {
                matches!(s.get_box().clone_position(), Pos::Absolute | Pos::Fixed)
            });
            if is_oof {
                continue;
            }
        }
        let layout = child.final_layout;
        let h = layout.size.height;
        if h <= 0.0 {
            continue;
        }
        let this_top = layout.location.y;
        let gap = (this_top - prev_bottom).max(0.0);
        cursor += gap;
        if !child.style.max_size.height.is_auto()
            && parallel_tail(doc,child,available_h-cursor,page_h_px,styles).is_some()
        { return true; }
        if cursor + h > available_h {
            return true;
        }
        if h > page_h_px {
            // Grandchild itself oversized → would recurse → would
            // split, regardless of `available_h` budget.
            return true;
        }
        cursor += h;
        prev_bottom = this_top + h;
    }
    false
}

/// fulgur-a36m (Phase 3.1.5b): true if any descendant of `node_id`
/// declares `break-before: page` or `break-after: page` in
/// `column_styles`. Walks the entire DOM subtree, bails at
/// [`crate::MAX_DOM_DEPTH`].
///
/// Detects forced page breaks anywhere below `node_id`, working on
/// Blitz nodes via the column-style side-table. Used by
/// `fragment_pagination_root` and `fragment_block_subtree` to decide
/// whether a body-direct (or nested) child needs to be entered for
/// break recursion even when it fits the current page strip whole.
/// True when the header band can be recorded once and cloned onto every
/// continuation page.
///
/// [`record_band_template`] snapshots the band's coordinates directly rather
/// than running it through the fragmenter, so a forced break or a page-name
/// change inside a header cell has nothing to act on and is silently dropped
/// (fulgur-naj7.7: `break-after: page` on a `<div>` inside a `<th>` rendered
/// one page where two are required). A band that fragments is also not a band
/// — "repeat this strip on each page" and "this strip itself spans pages" are
/// contradictory requests.
///
/// Rather than drop the author's break, decline to repeat: the caller falls
/// through to [`fragment_block_subtree_inner`], which honours breaks normally.
/// The table then paginates without a repeated header.
fn header_band_is_repeatable(
    doc: &BaseDocument,
    header: &RepeatingTableHeader,
    column_styles: Option<&crate::column_css::ColumnStyleTable>,
    used_page_names: Option<&crate::blitz_adapter::UsedPageNameTable>,
    depth: usize,
) -> bool {
    for &cell_id in &header.header_cell_ids {
        // The break may sit on the header cell itself as well as below it.
        if let Some(props) = column_styles.and_then(|t| t.get(&cell_id))
            && (matches!(
                props.break_before,
                Some(crate::draw_primitives::BreakBefore::Page)
            ) || matches!(
                props.break_after,
                Some(crate::draw_primitives::BreakAfter::Page)
            ))
        {
            return false;
        }
        if has_forced_break_below(doc, cell_id, column_styles, depth)
            || has_page_name_change_below(doc, cell_id, used_page_names, depth)
        {
            return false;
        }
    }
    true
}

fn has_forced_break_below(
    doc: &BaseDocument,
    node_id: usize,
    column_styles: Option<&crate::column_css::ColumnStyleTable>,
    depth: usize,
) -> bool {
    if depth >= crate::MAX_DOM_DEPTH || column_styles.is_none_or(|styles| styles.is_empty()) {
        return false;
    }
    let Some(node) = doc.get_node(node_id) else {
        return false;
    };
    for &child_id in &node.children {
        // A break declared inside an out-of-flow subtree is never honoured —
        // the fragmenter skips absolute / fixed / floated children entirely —
        // so it is not evidence that this subtree fragments. Counting it made
        // `header_band_is_repeatable` decline a perfectly repeatable header
        // over a declaration with no effect.
        // A leaf text node cannot carry CSS break declarations.
        if doc.get_node(child_id).is_some_and(|child| {
            child.is_text_node() || crate::blitz_adapter::is_out_of_flow_node(child)
        }) {
            continue;
        }
        if let Some(props) = column_styles.and_then(|t| t.get(&child_id))
            && (matches!(
                props.break_before,
                Some(crate::draw_primitives::BreakBefore::Page)
            ) || matches!(
                props.break_after,
                Some(crate::draw_primitives::BreakAfter::Page)
            ))
        {
            return true;
        }
        if has_forced_break_below(doc, child_id, column_styles, depth + 1) {
            return true;
        }
    }
    false
}

/// fulgur-uebl: true if any sibling pair inside `node_id`'s subtree
/// has different used page-names. Used as a recursion gate so that
/// `fragment_block_subtree` is entered for subtrees that fit the page
/// strip but contain implicit page-name forced breaks (CSS Page 3
/// §5.3). Walking the whole subtree is acceptable here — the
/// `column_styles` / `used_page_names` tables are sparse, and the bail
/// at [`crate::MAX_DOM_DEPTH`] matches `has_forced_break_below`.
fn has_page_name_change_below(
    doc: &BaseDocument,
    node_id: usize,
    used_page_names: Option<&crate::blitz_adapter::UsedPageNameTable>,
    depth: usize,
) -> bool {
    if depth >= crate::MAX_DOM_DEPTH {
        return false;
    }
    let Some(table) = used_page_names else {
        return false;
    };
    let Some(node) = doc.get_node(node_id) else {
        return false;
    };
    // Atomic inline containers (`inline-block`, `inline-flex`, etc.)
    // are fully opaque: their internal block flow does not paginate
    // independently from the parent line box. Skip the entire subtree
    // so the recursion gate doesn't fire on them.
    if crate::blitz_adapter::is_atomic_inline_container_node(node) {
        return false;
    }
    // Orthogonal-flow nodes (writing-mode different from their own
    // parent) are also atomic from the outer flow's perspective (CSS
    // Writing Modes 4 §9). Even when called directly with the
    // orthogonal node as the target, treat its subtree as opaque so
    // the recursion gate doesn't trigger a `fragment_block_subtree`
    // entry that would interact with Taffy's orthogonal-flow sizing
    // and produce layout drift not present in the whole-emit baseline.
    if let Some(gp_id) = node.parent
        && let Some(gp) = doc.get_node(gp_id)
        && crate::blitz_adapter::is_orthogonal_to_parent(gp, node)
    {
        return false;
    }
    // Column flex items participate in sequential block fragmentation.
    let suppress_direct_compare = crate::blitz_adapter::is_flex_or_grid_container_node(node)
        && !(node.style.display == taffy::Display::Flex
            && node.style.flex_direction == taffy::FlexDirection::Column);
    let mut prev_used: Option<Option<String>> = None;
    for &child_id in &node.children {
        let Some(child) = doc.get_node(child_id) else {
            continue;
        };
        // Skip whitespace-only text and out-of-flow children — same
        // filters as the fragmenter loop, so the predicate matches
        // exactly what `fragment_block_subtree` would compare.
        if crate::blitz_adapter::is_whitespace_only_text_node(child) {
            continue;
        }
        if child.element_data().is_none() {
            continue;
        }
        // Orthogonal-to-this-node child: fully atomic from this node's
        // perspective (CSS Writing Modes 4 §9). Skip the entire
        // subtree — no comparison, no recursion.
        if crate::blitz_adapter::is_orthogonal_to_parent(node, child) {
            continue;
        }
        {
            use ::style::properties::longhands::position::computed_value::T as Pos;
            let is_out_of_flow = child.primary_styles().is_some_and(|s| {
                matches!(s.get_box().clone_position(), Pos::Absolute | Pos::Fixed)
            });
            if is_out_of_flow {
                continue;
            }
        }
        // Floats are out of normal flow (CSS 2.1 §9.5) — match
        // `fragment_pagination_root` / `fragment_block_subtree` which
        // skip them from `prev_used_page` comparisons. Without this,
        // a float-only page-name change would force recursion through
        // a subtree the real comparison would treat as unchanged.
        if crate::blitz_adapter::node_is_floating(child) {
            continue;
        }
        let (child_start, child_end) = table.get(&child_id).cloned().unwrap_or((None, None));
        if !suppress_direct_compare && prev_used.as_ref().is_some_and(|p| *p != child_start) {
            return true;
        }
        if !suppress_direct_compare {
            prev_used = Some(child_end);
        }
        // Always recurse: even when direct sibling comparison is
        // suppressed (flex / grid container), descendants in their
        // own BFC may still trigger an internal page-name break.
        if has_page_name_change_below(doc, child_id, used_page_names, depth + 1) {
            return true;
        }
    }
    false
}

/// fulgur-g9e3.1: split a block element across pages by walking its DOM
/// children and emitting per-page fragments for both the block itself
/// and its children.
///
/// For each in-flow child, if it does not fit in the remaining strip,
/// advance the page boundary and continue placing on a fresh strip.
/// Children with their own DOM children that are taller than a full page
/// recurse so the split walks all the way down to where overflow actually
/// resolves.
///
/// Per-page parent fragments capture the height consumed by children on
/// each page (`cursor - page_start_y`). The downstream collectors
/// (`collect_string_set_states` / `collect_counter_states` /
/// `collect_bookmark_entries`) consume the per-page snapshots produced
/// here.
///
/// fulgur-a36m (Phase 3.1.5b): also honours `break-before: page` /
/// `break-after: page` on direct children, and recurses into children
/// whose subtrees declare a forced break (`has_forced_break_below`)
/// so deeper nested breaks land on the right page.
///
/// In-place mid-element split (`cursor_y + child_h > page_h` with
/// `child_h <= page_h` and a CSS-set parent height that diverges from
/// children sum) still falls back to the pre-3.1 push-to-next-page
/// behaviour — that's `fulgur-7hf5` (Phase 3.1.5c).
///
/// Skips OOF / whitespace-text children, same convention as
/// `fragment_pagination_root`. Bails at [`crate::MAX_DOM_DEPTH`] —
/// any nodes below that depth go unrecorded (matches
/// `record_subtree_descendants`).
///
/// ## Known gaps deferred to `fulgur-a9qf` (Phase 3.1.5)
///
/// `fragment_block_subtree` originally did **not** mirror
/// `fragment_pagination_root` in three respects (notes §5a / §5b / §5c).
/// §5b is now fixed (fulgur-2s7p.1); §5a and §5c remain open, tracked on
/// `fulgur-a9qf` so they close alongside in-place mid-element split:
///
/// - **Nested `position: running()` markers are not skipped here.** The
///   helper has no access to `running_store`, so a running marker that
///   sits inside an oversized subtree is treated as in-flow and
///   over-advances `cursor_y`. Body-level filtering is intact; only the
///   recursion path is affected.
/// - ~~Nested inline roots are not split at line edges.~~ **Fixed by
///   fulgur-2s7p.1**: a tall `<p>` (multi-line inline root) nested inside
///   an oversized ancestor now calls `collect_inline_line_metrics` /
///   `fragment_inline_root` from this walker's own per-child loop, the
///   same as the body-level walker does — this was the root cause of a
///   P0 silent-content-loss bug (a first in-flow child whose own content
///   overflowed the remaining strip was emitted as one oversized
///   fragment instead of continuing onto the next page). Caveat found
///   while fixing this: `padding-top` / `padding-bottom` on the `<p>`
///   itself is not accounted for in the overflow decision (this
///   function's per-child loop reasons from `collect_inline_line_metrics`,
///   which is padding-blind) — confirmed this gap is pre-existing and
///   equally present in the unmodified body-level walker (not introduced
///   here, not fixed here); matches the `padding-top` on inline roots
///   Gotcha in `CLAUDE.md`. Prefer `margin-top` / `margin-bottom` on a
///   splittable paragraph until that's addressed.
/// - **Multi-page recursive traversal does not emit per-page parent
///   fragments for intermediate pages.** When the recursive call
///   advances more than one page, only the first and last page get a
///   parent-`parent_id` fragment via the pre-recursion overflow close
///   and the trailing close at the end of this function. Counter /
///   string-set / bookmark ops attached to `parent_id` itself would
///   then miss the intermediate pages — the existing tests attach ops
///   to leaf children, so this stays masked until 3.1.5.
/// - **The oversized-single-child re-slice loop is not mirrored here.**
///   `fragment_pagination_root` has a dedicated path (its `has_transform`
///   / `child_h > page_height_px` branch) that repeatedly slices a
///   *childless* (or otherwise non-recursible, e.g. `contain: size`)
///   block taller than one page into one fragment per page strip. This
///   walker has no equivalent — such a child only gets split if
///   `needs_recursion` finds splittable grandchildren below it, so a
///   nested `contain: size` ancestor wrapping a plain oversized `<div>`
///   (no further in-flow content to recurse into) still renders as one
///   fragment (WPT `monolithic-overflow-026-print`, unaffected by
///   fulgur-2s7p.1 — that fix only added nested inline-root line
///   splitting, a different code path from this one).
///
/// Returns `(final_page_index, final_cursor_y)`: the page and y where
/// the parent's last child finished. The caller resumes its outer
/// cursor from these values.
/// Row-level state for grid/flex parallel-sibling co-split (fulgur-ysms).
///
/// Saved once at the first cell of each row; subsequent cells in the same
/// row restore from `start_*` so their recursion begins at the same
/// (page, cursor) as the first cell did. After all cells in the row are
/// processed the outer cursor advances to `max_end_*`.
struct RowState {
    start_page: u32,
    start_cursor_y: f32,
    start_page_start_y: f32,
    start_page_taffy_origin: f32,
    start_initial_page_occupied: bool,
    started_on_occupied_strip: bool,
    max_end_page: u32,
    max_end_cursor_y: f32,
    /// Taffy `location.y` of the first cell in this row (reserved for future use).
    row_top: f32,
    /// Max `location.y + height` seen across cells in this row.
    row_bottom: f32,
    /// Pages for which a parent fragment has already been emitted this row,
    /// to avoid duplicate entries when multiple cells cross the same boundary.
    emitted_parent_pages: BTreeSet<u32>,
    /// True when at least one cell in this row has crossed a page boundary via
    /// recursion. Only in this case do subsequent same-row cells need the full
    /// state-restore (co-split); non-recursion page advances are already handled
    /// by the existing `origin_pending_same_row` mechanism.
    crossed_by_recursion: bool,
}

#[derive(Debug)]
pub(crate) struct RepeatingTableHeader {
    table_id: usize,
    pub(crate) header_cell_ids: Vec<usize>,
    pub(crate) body_cell_ids: Vec<usize>,
    pub(crate) body_origin_px: f32,
    pub(crate) band_height_px: f32,
    /// Smallest leading fragmentable unit of the first body row. The band
    /// alone fitting is not enough to start the table on a page — if not even
    /// this clears the band, the page carries only a repeated header.
    first_body_lead_px: f32,
}

// Each cut references a contiguous range in the already measured body.
// The starting row carries both the stitched origin and its page-local offset.
struct BodyCut {
    start: usize,
    origin: f32,
    top: f32,
    end: f32,
}

impl RepeatingTableHeader {
    pub(crate) fn trailing_edge(&self, doc: &BaseDocument) -> f32 {
        let Some(table) = doc.get_node(self.table_id) else {
            return 0.;
        };
        let Some((bottom, half)) = self
            .body_cell_ids
            .iter()
            .filter_map(|&id| {
                let cell = doc.get_node(id)?;
                let width = cell.collapsed_borders.as_ref()?[2].0;
                Some((
                    cell.final_layout.location.y + cell.final_layout.size.height,
                    width * 0.5,
                ))
            })
            .max_by(|a, b| a.0.total_cmp(&b.0))
        else {
            return 0.;
        };
        let gap = table.final_layout.size.height - bottom;
        if gap > 0. && gap <= half.ceil() {
            gap
        } else {
            0.
        }
    }

    // Plan in source order with one live row. Delay publication until the
    // final cell passes validation: a late span or forced break must be
    // able to send the whole table through the general fragmenter.
    fn body_cuts(
        &self,
        doc: &BaseDocument,
        styles: Option<&crate::column_css::ColumnStyleTable>,
        top: f32,
        room: f32,
        next_room: f32,
    ) -> Option<Vec<BodyCut>> {
        if !(room > 0. && next_room > 0. && top >= 0. && top < room) {
            return None;
        }
        let mut cuts = Vec::new();
        let mut cut = BodyCut {
            start: 0,
            origin: self.body_origin_px,
            top,
            end: top,
        };
        let mut row = None;
        let mut bottom = self.body_origin_px;
        let mut capacity = room;
        for (i, &id) in self.body_cell_ids.iter().enumerate() {
            let cell = doc.get_node(id)?;
            let l = &cell.final_layout;
            let y = l.location.y;
            let h = l.size.height;
            if !cell.flags.is_inline_root()
                || cell.flags.has_sideways_text()
                || cell.style.position == taffy::Position::Absolute
                || styles.is_some_and(|s| s.contains_key(&id))
                || !(l.size.width > 0. && h >= 1. && h <= capacity)
                || !matches!(cell.children.as_slice(), [text] if doc.get_node(*text)?.is_text_node())
                || cell
                    .layout_children
                    .borrow()
                    .as_deref()
                    .is_some_and(|v| !v.is_empty())
                || cell
                    .element_data()?
                    .inline_layout_data
                    .as_ref()?
                    .layout
                    .len()
                    != 1
                || cell.attr(blitz_dom::LocalName::from("rowspan")).is_some()
                || cell.attr(blitz_dom::LocalName::from("colspan")).is_some()
            {
                return None;
            }
            if row.is_some_and(|(id, _, _)| Some(id) == cell.parent) {
                if row != Some((cell.parent?, y, h)) {
                    return None;
                }
                continue;
            }
            let parent = doc.get_node(cell.parent?)?;
            if y != bottom
                || parent.primary_styles()?.clone_display().inside() != DisplayInside::TableRow
            {
                return None;
            }
            row = Some((cell.parent?, y, h));
            bottom = y + h;
            let local = cut.top + (y - cut.origin);
            if local + h > capacity {
                if i == cut.start || h > next_room {
                    return None;
                }
                cuts.push(cut);
                cut = BodyCut {
                    start: i,
                    origin: y,
                    top: 0.,
                    end: h,
                };
                capacity = next_room;
            } else {
                cut.end = local + h;
            }
        }
        if cuts.is_empty() {
            return None;
        }
        cuts.push(cut);
        Some(cuts)
    }

    // Publish each complete page directly into its final geometry. The
    // header still uses the normal repeat budget and preserves source IDs.
    #[allow(clippy::too_many_arguments)]
    fn emit_body_pages(
        &self,
        doc: &BaseDocument,
        geometry: &mut PaginationGeometryTable,
        template: &PaginationGeometryTable,
        cuts: &[BodyCut],
        first: u32,
        x: f32,
        width: f32,
        remaining: &mut usize,
    ) -> (u32, f32) {
        let mut pages = Vec::with_capacity(cuts.len());
        let mut end = 0.;
        for (index, cut) in cuts.iter().enumerate() {
            let page = first + index as u32;
            pages.push((page, cut.top));
            let limit = cuts
                .get(index + 1)
                .map_or(self.body_cell_ids.len(), |next| next.start);
            for &id in &self.body_cell_ids[cut.start..limit] {
                let l = doc.get_node(id).unwrap().final_layout;
                let y = cut.top + (l.location.y - cut.origin);
                geometry.entry(id).or_default().fragments.push(Fragment {
                    page_index: page,
                    x: (x + l.location.x).as_px(),
                    y: (y + self.band_height_px).as_px(),
                    width: l.size.width.as_px(),
                    height: l.size.height.as_px(),
                });
            }
            let edge = if index + 1 == cuts.len() {
                self.trailing_edge(doc)
            } else {
                0.
            };
            geometry
                .entry(self.table_id)
                .or_default()
                .fragments
                .push(Fragment {
                    page_index: page,
                    x: x.as_px(),
                    y: cut.top.as_px(),
                    width: width.as_px(),
                    height: ((cut.end - cut.top) + self.band_height_px + edge).as_px(),
                });
            end = cut.end + self.band_height_px + edge;
        }
        append_repeated_header_fragments(geometry, template, &pages, cuts[0].top, remaining);
        (pages.last().unwrap().0, end)
    }
}

fn collect_repeating_table_cells(
    doc: &BaseDocument,
    node_id: usize,
    in_header: bool,
    depth: usize,
    header_claimed: &mut bool,
    header_cell_ids: &mut Vec<usize>,
    body_cell_ids: &mut Vec<usize>,
) {
    if depth >= crate::MAX_DOM_DEPTH {
        return;
    }
    let Some(node) = doc.get_node(node_id) else {
        return;
    };
    let Some(display) = node.primary_styles().map(|s| s.clone_display().inside()) else {
        return;
    };
    let next_in_header = match display {
        // css-tables-3: "If a table owns multiple `display: table-header-group`
        // boxes, only the first is treated as a header; the others are treated
        // as if they had `display: table-row-group`."
        //
        // Promoting every header group made the band span from the table's top
        // down to the *last* one, so a header group placed after a `tbody`
        // produced a band taller than the rows above it and blew the page box
        // (fulgur-naj7.5). Children are visited in document order, so the first
        // group to reach this arm is the one the spec designates.
        DisplayInside::TableHeaderGroup => {
            if *header_claimed {
                false
            } else {
                *header_claimed = true;
                true
            }
        }
        DisplayInside::TableRowGroup
        | DisplayInside::TableFooterGroup
        | DisplayInside::TableRow
        | DisplayInside::Contents => in_header,
        DisplayInside::TableCell => {
            if in_header {
                header_cell_ids.push(node_id);
            } else {
                body_cell_ids.push(node_id);
            }
            return;
        }
        DisplayInside::Table => return,
        _ => return,
    };
    for &child_id in &node.children {
        collect_repeating_table_cells(
            doc,
            child_id,
            next_in_header,
            depth + 1,
            header_claimed,
            header_cell_ids,
            body_cell_ids,
        );
    }
}

pub(crate) fn repeating_table_header(
    doc: &BaseDocument,
    table_id: usize,
    child_depth: usize,
) -> Option<RepeatingTableHeader> {
    if child_depth >= crate::MAX_DOM_DEPTH {
        return None;
    }
    let table = doc.get_node(table_id)?;
    let display = table.primary_styles().map(|s| s.clone_display().inside())?;
    if display != DisplayInside::Table {
        return None;
    }

    let mut header_cell_ids = Vec::new();
    let mut body_cell_ids = Vec::new();
    // Threaded across siblings so only the first `table-header-group` in
    // document order becomes the header — see `collect_repeating_table_cells`.
    let mut header_claimed = false;
    let footer = footer_group(table);
    for child_id in table.children.iter().copied().filter(|&id| Some(id) != footer).chain(footer) {
        collect_repeating_table_cells(
            doc,
            child_id,
            false,
            child_depth,
            &mut header_claimed,
            &mut header_cell_ids,
            &mut body_cell_ids,
        );
    }
    if body_cell_ids.is_empty() || (header_cell_ids.is_empty() && footer.is_none()) {
        return None;
    }

    let header_top_px = header_cell_ids
        .iter()
        .filter_map(|&id| doc.get_node(id).map(|n| n.final_layout.location.y))
        .reduce(f32::min).unwrap_or(0.);
    let header_bottom_px = header_cell_ids
        .iter()
        .filter_map(|&id| {
            doc.get_node(id)
                .map(|n| n.final_layout.location.y + n.final_layout.size.height)
        })
        .reduce(f32::max).unwrap_or(0.);
    let body_origin_px = body_cell_ids
        .iter()
        .filter_map(|&id| doc.get_node(id).map(|n| n.final_layout.location.y))
        .reduce(f32::min)?;
    if !header_top_px.is_finite() || !header_bottom_px.is_finite() || !body_origin_px.is_finite() {
        return None;
    }

    // `band_height_px` below measures the strip from the table's top edge down
    // to where the body starts, which is only the header's own box when the
    // header actually sits at the top of the table.
    //
    // CSS 2.1 §17.5.1 says a `table-header-group` is "always displayed before
    // all other rows and row groups" regardless of its source position, but
    // that reordering happens in layout and the upstream engine does not
    // implement it — a header group written after a `tbody` keeps its
    // in-flow offset here. Reserving a band that spans the rows above it
    // then produces a fragment taller than the page box (fulgur-naj7.5:
    // measured [(0, h=120), (1, h=100), (2, h=100)] on a 100px page).
    //
    // Since fulgur consumes layout rather than producing it, it cannot honour
    // the reordering on its own. Decline to repeat instead of emitting broken
    // geometry; the table still paginates, just without a repeated header.
    if header_top_px > body_origin_px {
        return None;
    }

    let band_height_px = header_bottom_px.max(body_origin_px);
    if band_height_px <= 0.0 && !header_cell_ids.is_empty() {
        return None;
    }

    // Cells sharing the body's top edge form the first body row. What has to
    // clear the band is not the whole row but its smallest leading
    // fragmentable unit — a cell whose content splits can put its first block
    // on this page and carry the rest over, which is useful output rather than
    // an orphaned header. Take each first-row cell's leading child (its own
    // box when it has no children) and keep the smallest: if even that does
    // not fit, no body content can land here.
    let first_body_lead_px = body_cell_ids
        .iter()
        .filter_map(|&id| doc.get_node(id))
        .filter(|cell| (cell.final_layout.location.y - body_origin_px).abs() < 0.5)
        .map(|cell| {
            // Count real boxes, not raw children. Blitz keeps whitespace-only
            // text nodes between formatted elements, so indented markup gives
            // `[ws, div, ws, div, ws]` — testing `children.len()` there passes
            // the multi-child branch and then measures the leading whitespace
            // node at height 0, which silently defeated the orphan check on
            // any normally-formatted document.
            let boxes: Vec<_> = cell
                .children
                .iter()
                .filter_map(|&child| doc.get_node(child))
                .filter(|child| {
                    // Same filters the body fragmenter applies: whitespace
                    // formatting nodes carry no content, and out-of-flow boxes
                    // do not hold the row open, so neither can be the leading
                    // unit that has to fit under the band.
                    !crate::blitz_adapter::is_whitespace_only_text_node(child)
                        && !crate::blitz_adapter::is_out_of_flow_node(child)
                        && child.final_layout.size.height > 0.0
                })
                .collect();

            // Only a cell with several boxes has a leading unit smaller than
            // itself: the first can stay on this page while the rest move on.
            // A cell holding one box — or bare text, which Blitz wraps in a
            // single anonymous box — places all or nothing, and its height is
            // usually set on the cell anyway (fulgur-naj7.6: a text-only
            // `td { height: 30px }` otherwise measured one ~16px line).
            let Some(lead) = boxes.first().filter(|_| boxes.len() >= 2) else {
                return cell.final_layout.size.height;
            };

            // The leading unit's *bottom*, not its height: padding-top and any
            // gap above it also have to fit before the row places content.
            lead.final_layout.location.y + lead.final_layout.size.height
        })
        .reduce(f32::min)
        .unwrap_or(0.0);

    Some(RepeatingTableHeader {
        table_id,
        header_cell_ids,
        body_cell_ids,
        body_origin_px,
        band_height_px,
        first_body_lead_px,
    })
}

#[allow(clippy::too_many_arguments)]
fn fragment_block_subtree(
    geometry: &mut PaginationGeometryTable,
    doc: &BaseDocument,
    column_styles: Option<&crate::column_css::ColumnStyleTable>,
    used_page_names: Option<&crate::blitz_adapter::UsedPageNameTable>,
    parent_id: usize,
    parent_w: f32,
    parent_x_in_body: f32,
    page_in: u32,
    cursor_in: f32,
    page_height_px: f32,
    depth: usize,
    initial_page_occupied: bool,
    page_flow: Option<&crate::gcpm::running::RunningElementStore>,
    remaining_repeat_budget: &mut usize,
) -> (u32, f32) {
    // Do not strand a top caption when its repeated bands alone need
    // more room. Only move an intact opening that fits on a fresh page.
    let (page_in, cursor_in, initial_page_occupied) = if cursor_in > 0.
        && page_in + 1 < crate::MAX_PAGES && depth + 2 < crate::MAX_DOM_DEPTH
        && let Some(wrapper) = doc.get_node(parent_id)
        && wrapper.flags.contains(blitz_dom::node::NodeFlags::CAPTION_WRAPPER)
        && let [_, table_id] = wrapper.children.as_slice()
        && let Some(table) = doc.get_node(*table_id)
        && table.flags.is_table_root()
        && let Some(header) = repeating_table_header(doc, *table_id, depth + 2)
        && header_band_is_repeatable(doc, &header, column_styles, used_page_names, depth + 2)
        && let Some(footer) = repeating_footer(doc, &header, column_styles, page_height_px)
        && let opening = table.final_layout.location.y + header.band_height_px + footer.reserve
        && opening <= page_height_px && cursor_in + opening > page_height_px
    {
        (page_in + 1, 0., false)
    } else {
        (page_in, cursor_in, initial_page_occupied)
    };
    if depth < crate::MAX_DOM_DEPTH
        && let Some(header) = repeating_table_header(doc, parent_id, depth + 1)
        && (!header.header_cell_ids.is_empty() || repeating_footer(doc, &header, column_styles, page_height_px).is_some())
        && header_band_is_repeatable(doc, &header, column_styles, used_page_names, depth + 1)
    {
        return fragment_repeating_table(
            geometry,
            doc,
            column_styles,
            used_page_names,
            &header,
            parent_w,
            parent_x_in_body,
            page_in,
            cursor_in,
            page_height_px,
            depth,
            initial_page_occupied,
            page_flow, remaining_repeat_budget,
        );
    }
    fragment_block_subtree_inner(
        geometry,
        doc,
        column_styles,
        used_page_names,
        parent_id,
        parent_w,
        parent_x_in_body,
        page_in,
        cursor_in,
        page_height_px,
        depth,
        None,
        0.0,
        false,
        initial_page_occupied,
        page_flow, None, remaining_repeat_budget,
    )
}

fn fragmented_descendant_page_extent(
    geometry: &PaginationGeometryTable,
    doc: &BaseDocument,
    node_id: usize,
    page_index: u32,
    page_start_y: f32,
    depth: usize,
) -> f32 {
    if depth >= crate::MAX_DOM_DEPTH {
        return 0.0;
    }
    let Some(node) = doc.get_node(node_id) else {
        return 0.0;
    };
    let layout_children = node.layout_children.borrow();
    let children = layout_children
        .as_deref()
        .filter(|children| !children.is_empty())
        .unwrap_or(&node.children);
    children.iter().fold(0.0_f32, |extent, &child_id| {
        let child_extent = geometry
            .get(&child_id)
            .into_iter()
            .flat_map(|entry| &entry.fragments)
            .filter(|fragment| fragment.page_index == page_index)
            .map(|fragment| fragment.y.to_f32() + fragment.height.to_f32() - page_start_y)
            .fold(0.0_f32, f32::max);
        extent
            .max(child_extent)
            .max(fragmented_descendant_page_extent(
                geometry,
                doc,
                child_id,
                page_index,
                page_start_y,
                depth + 1,
            ))
    })
}

// Chrome 159 table_layout_algorithm.cc:1150-1185. In the repeated
// header path, reserve a short final footer group before breaking body rows.
// Keep the original order for ordinary groups and oversized footers.
pub(crate) struct FooterBand<'a> {
    pub(crate) body: &'a [usize],
    pub(crate) cells: &'a [usize],
    origin: f32,
    pub(crate) reserve: f32,
}

pub(crate) fn repeating_footer<'a>(
    doc: &BaseDocument,
    header: &'a RepeatingTableHeader,
    styles: Option<&crate::column_css::ColumnStyleTable>,
    page_height: f32,
) -> Option<FooterBand<'a>> {
    let table = doc.get_node(header.table_id)?;
    let group = footer_group(table)?;
    // UA print styles give tfoot break-inside: avoid. Other groups
    // require an explicit avoid, and an author can reset either to auto.
    match styles
        .and_then(|s| s.get(&group))
        .and_then(|p| p.break_inside)
    {
        Some(crate::draw_primitives::BreakInside::Auto) => return None,
        None if doc.get_node(group)?.element_data()?.name.local.as_ref() != "tfoot" => return None,
        _ => {}
    }
    let ids = &header.body_cell_ids;
    let count = ids
        .iter()
        .rev()
        .take_while(|&&id| {
            doc.get_node(id)
                .and_then(|c| c.parent)
                .and_then(|row| doc.get_node(row))
                .is_some_and(|row| row.parent == Some(group))
        })
        .count();
    if count == 0 || count == ids.len() {
        return None;
    }
    let (body, cells) = ids.split_at(ids.len() - count);
    // A prescribed row height can continue as empty space below its last
    // line. Until row continuation tokens carry that remainder, reserve a
    // repeating footer only for naturally sized body rows.
    for &id in body {
        let cell = doc.get_node(id)?;
        let row = doc.get_node(cell.parent?)?;
        if !cell.style.size.height.is_auto() || !row.style.size.height.is_auto() {
            return None;
        }
    }
    let mut top = f32::INFINITY;
    let mut bottom = 0f32;
    for &id in cells {
        let l = doc.get_node(id)?.final_layout;
        top = top.min(l.location.y);
        bottom = bottom.max(l.location.y + l.size.height);
    }
    let height = bottom - top;
    let reserve = table.final_layout.size.height - top;
    if height <= 0.
        || height > page_height * 0.25
        || reserve < height
        || reserve + header.band_height_px >= page_height
    {
        return None;
    }
    Some(FooterBand {
        body,
        cells,
        origin: top,
        reserve,
    })
}

fn record_band_template(
    geometry: &mut PaginationGeometryTable,
    doc: &BaseDocument,
    cells: &[usize],
    page_index: u32,
    table_x: f32,
    table_y: f32,
    depth: usize,
) {
    for &cell_id in cells {
        let Some(cell) = doc.get_node(cell_id) else {
            continue;
        };
        let layout = cell.final_layout;
        let cell_x = table_x + layout.location.x;
        let cell_y = table_y + layout.location.y;
        geometry
            .entry(cell_id)
            .or_default()
            .fragments
            .push(Fragment {
                page_index,
                x: cell_x.as_px(),
                y: cell_y.as_px(),
                width: layout.size.width.as_px(),
                height: layout.size.height.as_px(),
            });
        record_subtree_descendants(
            geometry,
            doc,
            cell_id,
            page_index,
            cell_y,
            cell_x,
            depth + 1,
        );
    }
}

pub(crate) fn append_repeated_header_fragments(
    geometry: &mut PaginationGeometryTable,
    template: &PaginationGeometryTable,
    table_pages: &[(u32, f32)],
    first_table_top: f32,
    remaining_repeat_budget: &mut usize,
) {
    let repeats = table_pages.len() > 1;
    for (&node_id, source) in template {
        let target = geometry.entry(node_id).or_default();
        target.is_repeat |= source.is_repeat || repeats;
        target.fragments.extend(source.fragments.iter().cloned());
    }
    if !repeats {
        return;
    }

    let fragments_per_header = template.values().map(|g| g.fragments.len()).sum::<usize>();
    for &(page_index, table_top) in &table_pages[1..] {
        if *remaining_repeat_budget < fragments_per_header {
            log::warn!(
                "repeating table header fragment budget exhausted; skipping remaining pages"
            );
            return;
        }
        for (&node_id, source) in template {
            let target = geometry.entry(node_id).or_default();
            target
                .fragments
                .extend(source.fragments.iter().map(|fragment| {
                    let mut repeated = fragment.clone();
                    repeated.page_index = page_index;
                    repeated.y = (table_top + fragment.y.to_f32() - first_table_top).as_px();
                    repeated
                }));
        }
        *remaining_repeat_budget -= fragments_per_header;
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn enclosing_repeat_band(doc: &BaseDocument, id: usize) -> Option<&blitz_dom::Node> {
    let table = doc.get_node(id)?;
    let group = doc.get_node(table.parent?)?;
    crate::blitz_adapter::get_attr(group.element_data()?, "data-repeat-container")?;
    let band = group.children.iter().filter_map(|&n| doc.get_node(n))
        .find(|n| n.final_layout.size.height > 0.)?;
    if band.id == id {return None;}
    crate::blitz_adapter::get_attr(band.element_data()?, "data-repeat-element")?;
    Some(band)
}

fn fragment_repeating_table(
    geometry: &mut PaginationGeometryTable,
    doc: &BaseDocument,
    column_styles: Option<&crate::column_css::ColumnStyleTable>,
    used_page_names: Option<&crate::blitz_adapter::UsedPageNameTable>,
    header: &RepeatingTableHeader,
    parent_w: f32,
    parent_x_in_body: f32,
    page_in: u32,
    cursor_in: f32,
    page_height_px: f32,
    depth: usize,
    initial_page_occupied: bool,
    page_flow: Option<&crate::gcpm::running::RunningElementStore>,
    remaining_repeat_budget: &mut usize,
) -> (u32, f32) {
    if header.band_height_px >= page_height_px {
        log::warn!(
            "repeating table header band ({:.2}px) is not smaller than the page ({page_height_px:.2}px); using whole-table fallback",
            header.band_height_px
        );
        return fragment_block_subtree_inner(
            geometry,
            doc,
            column_styles,
            used_page_names,
            header.table_id,
            parent_w,
            parent_x_in_body,
            page_in,
            cursor_in,
            page_height_px,
            depth,
            None,
            0.0,
            false,
            initial_page_occupied,
            page_flow, None, remaining_repeat_budget,
        );
    }

    // Starting the table requires room for the band and a legal row
    // opening. Testing the band alone produced a page holding nothing but a
    // repeated header, with every body row pushed to the next page
    // (fulgur-naj7.6: measured table = [(0, y=60, h=20), (1, y=0, h=80)] with
    // both rows on page 1). An orphaned header row is never useful output, and
    // css-tables-3 likewise bounds repetition to cases where it does not eat
    // the page.
    let footer = repeating_footer(doc, header, column_styles, page_height_px);
    let footer_height = footer.as_ref().map_or(0., |f| f.reserve);
    let body_top = header.body_cell_ids.first().and_then(|&id| doc.get_node(id))
        .map_or(header.band_height_px, |cell| cell.unrounded_layout.location.y);
    let first_row_reserve = header.band_height_px + header.first_body_lead_px + footer_height;
    let band_overflows = cursor_in + header.band_height_px > page_height_px;
    let avoid_opening = cursor_in > 0. && !header.header_cell_ids.is_empty()
        && header.body_cell_ids.first().is_some_and(|&id| rows::avoids_break(doc, column_styles, id))
        && header.body_cell_ids.iter().filter_map(|&id| doc.get_node(id))
            .take_while(|c| (c.unrounded_layout.location.y - body_top).abs() < 1./128.)
            .any(|c| cursor_in + body_top + c.unrounded_layout.size.height + footer_height > page_height_px);
    let orphaned_header = avoid_opening || !header.header_cell_ids.is_empty() && !band_overflows
        && cursor_in + first_row_reserve > page_height_px && {
            let space = page_height_px - body_top - footer_height;
            let required = rows::first_row_opening(doc, column_styles, &header.body_cell_ids, space, space - cursor_in)
                .unwrap_or(header.first_body_lead_px);
            required <= space && cursor_in + required > space
        };
    let (first_page, first_table_top) = if band_overflows || orphaned_header {
        (page_in + 1, 0.0)
    } else {
        (page_in, cursor_in)
    };
    // With a top caption already on this page, Chrome may commit the
    // table's repeated groups before the first body row fits. Keep the
    // body cursor independent so it starts below the next header.
    let opening = orphaned_header && footer.is_some()
        && cursor_in + header.band_height_px + footer_height <= page_height_px
        && doc.get_node(header.table_id).and_then(|t| t.parent)
            .and_then(|id| doc.get_node(id)).is_some_and(|p| {
                p.flags.contains(blitz_dom::node::NodeFlags::CAPTION_WRAPPER)
                    && p.children.last() == Some(&header.table_id)
                    && p.children.first().and_then(|&id| doc.get_node(id))
                        .is_some_and(|c| c.final_layout.size.height > 0.)
            });
    let (band_page, band_top) = if opening { (page_in, cursor_in) }
        else { (first_page, first_table_top) };
    let mut header_template = PaginationGeometryTable::new();
    record_band_template(
        &mut header_template,
        doc,
        &header.header_cell_ids,
        band_page,
        parent_x_in_body,
        band_top,
        depth,
    );

    // A caption and the repeated bands may occupy the cover on
    // their own. The first body row then uses the next sheet's capacity.
    let next_height = page_flow.filter(|flow| !flow.paged_js && flow.named_heights.is_empty())
        .and_then(|flow| flow.continuation_height).unwrap_or(page_height_px);
    let capacity = |page| if page == 0 { page_height_px } else { next_height };
    // The row planner uses fractional tracks. Charge matching section
    // extents once, including the outer half of each collapsed border.
    // Caption wrappers and the general snapped path own their own offsets.
    let fractional = !doc.get_node(header.table_id).and_then(|t| t.parent)
        .and_then(|id| doc.get_node(id)).is_some_and(|p|
            p.flags.contains(blitz_dom::node::NodeFlags::CAPTION_WRAPPER))
        && (header.header_cell_ids.is_empty() || header.body_cell_ids.iter().any(|&id|
            doc.get_node(id).is_some_and(|c| c.attr(blitz_dom::LocalName::from("rowspan")).is_some() || rows::splittable(doc, column_styles, id))));
    let bands = if fractional {
        let base = footer.as_ref().and_then(|f| {
            let table = doc.get_node(header.table_id)?;
            let first = doc.get_node(*f.cells.first()?)?;
            Some(table.unrounded_layout.size.height - first.unrounded_layout.location.y)
        }).unwrap_or(0.);
        body_top + base
    } else {
        header.band_height_px + footer_height
    };
    let body_page_height = capacity(first_page) - bands;
    // A continued table can be inside a separate repeating section.
    // The first sheet already includes the section in normal flow.
    let outside = page_flow.filter(|f|f.paged_js)
        .and_then(|_|enclosing_repeat_band(doc,header.table_id))
        .filter(|n|n.final_layout.size.height + first_row_reserve <= page_height_px);
    let reserve = outside.map_or(0.,|n| n.final_layout.size.height);
    // When an avoided body row resumes below a repeated header,
    // the leading outer border spacing belongs to the first sheet.
    // Use the same offset for capacity, band paint and sibling position.
    let resume_gap = if fractional && header.header_cell_ids.first()
        .and_then(|&id| doc.get_node(id)).is_some_and(|c| c.collapsed_borders.is_none())
    {
        doc.get_node(header.table_id).and_then(|t| t.primary_styles())
            .map_or(0., |style| style.clone_border_spacing().0.height.px())
    } else { 0. };
    let shift = |page| if page > first_page { resume_gap } else { 0. };
    let next_body_height = next_height - bands - reserve + resume_gap
        + if header.header_cell_ids.is_empty() && fractional { body_top } else { 0. };
    if footer.is_none() && outside.is_none() && !opening
        && depth < crate::MAX_DOM_DEPTH
        && page_flow.is_none_or(|f| !f.paged_js && f.named_heights.is_empty())
        && let Some(cuts) = header.body_cuts(doc, column_styles, first_table_top, body_page_height, next_body_height)
        && cuts.len() <= crate::MAX_PAGES.saturating_sub(first_page) as usize
    {
        return header.emit_body_pages(doc, geometry, &header_template, &cuts, first_page,
            parent_x_in_body, parent_w, remaining_repeat_budget);
    }
    let mut body_geometry = PaginationGeometryTable::new();
    let (body_end_page, body_end_cursor) = fragment_block_subtree_inner(
        &mut body_geometry,
        doc,
        column_styles,
        used_page_names,
        header.table_id,
        parent_w,
        parent_x_in_body,
        first_page,
        first_table_top,
        body_page_height,
        depth,
        Some((footer.as_ref().map_or(header.body_cell_ids.as_slice(), |f| f.body), next_body_height)),
        header.body_origin_px,
        true,
        first_table_top > 0.0,
        page_flow, None, remaining_repeat_budget,
    );

    // Pages that actually carry body content. A forced break after the last
    // body block advances the fragmenter and closes the table with a
    // zero-height fragment on the following page; adding the band to that would
    // promote it into a real page holding nothing but a cloned header, and
    // shift everything after the table down by the phantom band.
    let body_content_pages: std::collections::BTreeSet<u32> = body_geometry
        .iter()
        .filter(|(node_id, _)| **node_id != header.table_id)
        .flat_map(|(_, geom)| {
            // Distinguish a box placed on this page from the empty
            // continuation the fragmenter opens to close a node that started
            // earlier. A zero-height fragment counts as content only when the
            // node has nothing on an earlier page — then it was placed here
            // and can still paint (border, background, box-shadow). Node
            // identity is the wrong axis for this: cells and their wrappers
            // both produce continuations, and both can also be genuinely
            // placed zero-height boxes.
            let first_page = geom
                .fragments
                .iter()
                .map(|fragment| fragment.page_index)
                .min();
            geom.fragments
                .iter()
                .filter(move |fragment| {
                    fragment.height > crate::units::Px::ZERO
                        || Some(fragment.page_index) == first_page
                })
                .map(|fragment| fragment.page_index)
        })
        .collect();

    // A fragment ends at the last cell's border centre. Carry the
    // table's remaining snapped outer edge through to its next sibling.
    let trailing_edge = if footer.is_none() && body_end_page > first_page {
        if fractional {
            header.body_cell_ids.last().and_then(|&id| doc.get_node(id))
                .and_then(|c| c.collapsed_borders.as_ref())
                .map_or_else(|| resume_gap, |edges| edges[2].0 * 0.5)
        } else {
            header.trailing_edge(doc)
        }
    } else {
        0.
    };
    let mut footer_pages = Vec::new();
    let mut table_pages = BTreeMap::<u32, f32>::new();
    for (&node_id, source) in &mut body_geometry {
        source.fragments.sort_by_key(|fragment| fragment.page_index);
        if node_id == header.table_id {
            // Keep a zero-height slice only where body content shares the page
            // (the occupied-strip case); drop it when the table has nothing
            // left to show there.
            source.fragments.retain(|fragment| {
                fragment.height > crate::units::Px::ZERO
                    || body_content_pages.contains(&fragment.page_index)
            });
            for fragment in &mut source.fragments {
                let tail = if fragment.page_index == body_end_page { trailing_edge } else { 0.0 };
                fragment.height = (fragment.height.to_f32() + header.band_height_px + tail
                    - shift(fragment.page_index)).as_px();
                if fragment.page_index > first_page { fragment.y += reserve.as_px(); }
                let table_top = fragment.y.to_f32();
                if footer.is_some() {
                    // Blink clamps the normal footer position to the
                    // fragmentainer end if body content overflows.
                    let natural = table_top + fragment.height.to_f32();
                    let top = if fragment.page_index == body_end_page { natural }
                        else { natural.min(capacity(fragment.page_index) - footer_height) };
                    fragment.height = (top + footer_height - table_top).as_px();
                    footer_pages.push((fragment.page_index, top));
                }
                table_pages
                    .entry(fragment.page_index)
                    .and_modify(|top| *top = top.min(table_top))
                    .or_insert(table_top);
            }
        } else {
            // Drop the continuations that live only on pages the table just
            // gave up. `draw_block_inner_paint` paints a zero-height fragment
            // of a split block at its full `layout_size`, so a styled cell or
            // wrapper left behind would still show — at the offset of a header
            // that is no longer there, possibly over the following sibling.
            source
                .fragments
                .retain(|fragment| body_content_pages.contains(&fragment.page_index));
            for fragment in &mut source.fragments {
                let extra = if fragment.page_index > first_page { reserve - resume_gap } else { 0. };
                fragment.y = (fragment.y.to_f32() + header.band_height_px + extra).as_px();
            }
        }
        // Only fragments and repetition cross this boundary. Phase and
        // resume metadata belong to the parent pagination pass.
        source.local_y = f32::NAN;
        source.physical = false;
        source.resume_units = 0;
    }
    // Keep the larger tree in place. In particular, a long table near the
    // start of a document already owns the final fragment buffers.
    let prefix_is_smaller = geometry.len() < body_geometry.len();
    if prefix_is_smaller {
        std::mem::swap(geometry, &mut body_geometry);
    }
    for (id, mut incoming) in body_geometry {
        use std::collections::btree_map::Entry;
        match geometry.entry(id) {
            Entry::Vacant(slot) => { slot.insert(incoming); }
            Entry::Occupied(mut slot) => {
                let prefix = slot.get_mut();
                if prefix_is_smaller {
                    std::mem::swap(prefix, &mut incoming);
                }
                prefix.is_repeat |= incoming.is_repeat;
                prefix.fragments.extend(incoming.fragments);
            }
        }
    }

    table_pages.entry(first_page).or_insert_with(|| {
        geometry
            .entry(header.table_id)
            .or_default()
            .fragments
            .insert(
                0,
                Fragment {
                    page_index: first_page,
                    x: parent_x_in_body.as_px(),
                    y: first_table_top.as_px(),
                    width: parent_w.as_px(),
                    height: header.band_height_px.as_px(),
                },
            );
        first_table_top
    });
    if opening {
        geometry.entry(header.table_id).or_default().fragments.insert(0, Fragment {
            page_index: band_page,
            x: parent_x_in_body.as_px(),
            y: band_top.as_px(),
            width: parent_w.as_px(),
            height: (header.band_height_px + footer_height).as_px(),
        });
        table_pages.insert(band_page, band_top);
        footer_pages.insert(0, (band_page, band_top + header.band_height_px));
    }
    let table_pages = table_pages.into_iter()
        .map(|(page, y)| (page, y - shift(page))).collect::<Vec<_>>();
    append_repeated_header_fragments(
        geometry,
        &header_template,
        &table_pages,
        band_top,
        remaining_repeat_budget,
    );

    // The band only occupies space on pages that kept a table fragment. A
    // trailing forced break can leave the end page with none (see the `retain`
    // above), and adding the band here would push the table's next sibling down
    // by a header that was never drawn.
    if let Some(f) = footer
        && let Some(&(index, top)) = footer_pages.first()
    {
        let mut template = PaginationGeometryTable::new();
        record_band_template(&mut template, doc, f.cells, index, parent_x_in_body, top - f.origin, depth);
        append_repeated_header_fragments(geometry, &template, &footer_pages, top, remaining_repeat_budget);
    }
    if let Some(band) = outside {
        let mut template = PaginationGeometryTable::new();
        let table_x = doc.get_node(header.table_id).unwrap().final_layout.location.x;
        let x = parent_x_in_body - table_x + band.final_layout.location.x;
        template.entry(band.id).or_default().fragments.push(Fragment {
            page_index:first_page, x:x.as_px(), y:0f32.as_px(),
            width:band.final_layout.size.width.as_px(),height:reserve.as_px(),
        });
        record_subtree_descendants(&mut template,doc,band.id,first_page,0.,x,depth+1);
        for &(index,_) in &table_pages {
            if index<=first_page || *remaining_repeat_budget < template.len() {continue;}
            *remaining_repeat_budget -= template.len();
            for (&node,src) in &template {
                let record = geometry.entry(node).or_default();
                record.is_repeat = true;
                for frag in &src.fragments {
                    let mut copy = frag.clone();
                    copy.page_index = index;
                    record.fragments.push(copy);
                }
            }
        }
    }
    let end_page_carries_band = table_pages.iter().any(|&(page, _)| page == body_end_page);
    let end_cursor = if end_page_carries_band {
        body_end_cursor + bands + trailing_edge + if body_end_page > first_page { reserve - resume_gap } else { 0. }
    } else {
        body_end_cursor
    };
    (body_end_page, end_cursor)
}

#[allow(clippy::too_many_arguments)]
fn fragment_block_subtree_inner(
    geometry: &mut PaginationGeometryTable,
    doc: &BaseDocument,
    column_styles: Option<&crate::column_css::ColumnStyleTable>,
    used_page_names: Option<&crate::blitz_adapter::UsedPageNameTable>,
    parent_id: usize,
    parent_w: f32,
    parent_x_in_body: f32,
    page_in: u32,
    cursor_in: f32,
    page_height_px: f32,
    depth: usize,
    children_override: Option<(&[usize], f32)>,
    initial_taffy_origin: f32,
    co_split_rows: bool,
    mut initial_page_occupied: bool,
    page_flow: Option<&crate::gcpm::running::RunningElementStore>,
    mut nested_columns: Option<(&mut crate::multicol_layout::MulticolGeometryTable, &mut columns::PagedColumns)>,
    remaining_repeat_budget: &mut usize,
) -> (u32, f32) {
    if depth >= crate::MAX_DOM_DEPTH {
        // Bailed: emit a single whole-fragment for the parent at its
        // entry coordinates so geometry still has an entry for it.
        let h = doc
            .get_node(parent_id)
            .map(|n| n.final_layout.size.height)
            .unwrap_or(0.0);
        geometry
            .entry(parent_id)
            .or_default()
            .fragments
            .push(Fragment {
                page_index: page_in,
                x: parent_x_in_body.as_px(),
                y: cursor_in.as_px(),
                width: parent_w.as_px(),
                height: h.as_px(),
            });
        return (page_in, cursor_in + h);
    }
    let Some(parent) = doc.get_node(parent_id) else {
        return (page_in, cursor_in);
    };

    // Share the same checked band reservation for breaking and placement.
    let continuation_height = match children_override {
        Some((_, height)) => (height > 0. && height != page_height_px).then_some(height),
        None => page_flow.and_then(|f|f.continuation_height),
    };
    let page_height_px = page_flow.and_then(|flow| {
        if flow.named_heights.is_empty() {return None;}
        let crate::column_css::PageName::Named(name) =
            column_styles?.get(&parent_id)?.page.as_ref()? else {return None};
        flow.named_heights.get(name).copied()
    }).unwrap_or(page_height_px);
    if children_override.is_none() && page_in + 1 < crate::MAX_PAGES
        && let Some((item,cut)) = parallel_tail(doc,parent,page_height_px-cursor_in,page_height_px,column_styles)
    {
        let l = item.final_layout;
        let mut emit = |id, x: f32, width: f32, first: f32, tail: f32| {
            let parts = &mut geometry.entry(id).or_default().fragments;
            parts.push(Fragment {page_index:page_in, x:x.as_px(), y:cursor_in.as_px(),
                width:width.as_px(), height:first.as_px()});
            if tail > 0. {
                parts.push(Fragment {page_index:page_in+1, x:x.as_px(), y:0_f32.as_px(),
                    width:width.as_px(), height:tail.as_px()});
            }
        };
        let remaining = (parent.final_layout.size.height - cut.consumed).max(0.);
        emit(parent_id,parent_x_in_body,parent_w,cut.normal,remaining);
        emit(item.id,parent_x_in_body+l.location.x,l.size.width,cut.child,cut.extent-cut.child);
        return if cut.at_end {(page_in,cursor_in+cut.normal)} else {(page_in+1,remaining)};
    }
    // A definite wrapper can reach block-end on this sheet while its
    // visible overflow continues. Only the grid owns that continuation.
    if children_override.is_none() && !parent.style.size.height.is_auto()
        && parent.style.display == taffy::Display::Block && !clips_overflow(parent)
        && let Some(grid) = single_in_flow(doc,parent)
        && let l = grid.final_layout
        && let room = page_height_px - cursor_in - if page_in == 0 {body_origin_in_px(doc).1} else {0.}
        && parent.final_layout.size.height <= room && l.location.y < room
        && l.location.y + l.size.height > room && l.size.height <= page_height_px
        && page_in + 1 < crate::MAX_PAGES && splittable_grid(doc,grid,column_styles)
        && !column_styles.and_then(|map|map.get(&grid.id)).is_some_and(|s|
            matches!(s.break_inside,Some(crate::draw_primitives::BreakInside::Avoid)))
        && !has_forced_break_below(doc,parent_id,column_styles,depth)
        && !has_page_name_change_below(doc,parent_id,used_page_names,depth)
    {
        let h = parent.final_layout.size.height;
        geometry.entry(parent_id).or_default().fragments.push(Fragment {
            page_index:page_in,x:parent_x_in_body.as_px(),y:cursor_in.as_px(),width:parent_w.as_px(),height:h.as_px()
        });
        let top=cursor_in+l.location.y;
        let x=parent_x_in_body+l.location.x;
        let cut=room-l.location.y;
        slice_parallel_boxes(geometry,doc,grid.id,page_in,x,top,l.size.width,l.size.height,cut,None);
        return (page_in,cursor_in+h);
    }
    // Preserve grid alignment space when a sheet ends in an empty
    // track or a gap. Cuts through items need normal fragmentation.
    let ratio_grid = parent.style.aspect_ratio.is_some() && parent.style.display == taffy::Display::Grid;
    // A single flex or grid item can span a sheet boundary through the
    // empty tail of a ratio-sized cell. Keep its occupied line intact.
    let tail = if matches!(parent.style.display, taffy::Display::Grid | taffy::Display::Flex) && !parent.flags.is_table_root()
        && !ratio_grid && parent.final_layout.size.height + cursor_in > page_height_px
    {
        let children = parent.layout_children.borrow();
        children.as_deref().and_then(|ids| match ids {
            [id] => doc.get_node(*id),
            _ => None,
        }).is_some_and(|item| {
            let l = item.final_layout;
            ((parent.style.display == taffy::Display::Grid || item.style.size.height.tag() == taffy::CompactLength::PERCENT_TAG)
                && item.style.aspect_ratio.is_some()
                || parent.style.aspect_ratio.is_some() && matches!(parent.style.flex_direction,
                    taffy::FlexDirection::Row | taffy::FlexDirection::RowReverse))
                && item.style.position != taffy::Position::Absolute
                && item.element_data().and_then(|e| e.inline_layout_data.as_ref()).is_some_and(|text|
                    !item.flags.has_sideways_text() && text.layout.len() > 0 && text.layout.inline_boxes().is_empty()
                    && l.location.y + l.border.top + l.padding.top + text.layout.height() <= page_height_px - cursor_in)
        })
    } else { false };
    // Physical cuts operate on the first-page remainder.
    // Continuations already begin in page-local coordinates.
    let first_inset = if page_in == 0 { body_origin_in_px(doc).1.max(0.) } else { 0. };
    let inset = if parent.flags.is_table_root() || ratio_grid
        || (parent.style.display==taffy::Display::Grid && !parent.style.size.height.is_auto()
            && cursor_in + parent.final_layout.size.height > page_height_px && splittable_grid(doc,parent,column_styles))
        || (depth == 0 && single_in_flow(doc, parent).is_some_and(|n|
            !n.style.size.height.is_auto() && crate::blitz_adapter::is_multicol_container(n)))
    {
        first_inset
    } else { 0. };
    // Row coordinates are relative to the body. Only the opening capacity
    // loses its collapsed top margin. Continuations start at the page edge.
    // The body origin and table top are snapped independently for paint.
    // Restore their joint layout position only for an unrebased first sheet.
    let mut table_top = cursor_in;
    if page_in == 0 && depth == 0 && parent.flags.is_table_root()
        && cursor_in == parent.final_layout.location.y && cursor_in > 0.
        && let Some(body) = parent.layout_parent.get().and_then(|id|doc.get_node(id))
    {
        table_top = parent.unrounded_layout.location.y
            + body.unrounded_layout.location.y.max(0.) - inset;
    }
    if parent.flags.is_table_root() && cursor_in + parent.final_layout.size.height > page_height_px - inset
        && let cells = parent.layout_children.borrow()
        && let walk_children = children_override.map(|(ids, _)| ids)
            .or_else(|| cells.as_deref().filter(|ids| !ids.is_empty())).unwrap_or(&parent.children)
        && (parent.final_layout.size.height > page_height_px || children_override.is_some()
            || rows::parallel_lines(doc, walk_children))
        && let Some(end) = rows::paginate(doc, geometry, column_styles, parent_id, walk_children,
            parent_x_in_body, parent_w, page_in, table_top, initial_taffy_origin, page_height_px - inset,
            continuation_height.unwrap_or(page_height_px))
    {
        return end;
    }
    let cut = page_height_px - cursor_in - inset;
    let height = parent.final_layout.size.height;
    if children_override.is_none() && height > cut && cut > 0. && height <= page_height_px
        && page_in + 1 < crate::MAX_PAGES && parent.style.display == taffy::Display::Block
        && let Some(mc) = single_in_flow(doc,parent)
        && crate::blitz_adapter::is_multicol_container(mc)
        && let Some([first, rest @ ..]) = mc.layout_children.borrow().as_deref()
        && !rest.is_empty()
        && let Some(line) = doc.get_node(*first)
        && line.is_anonymous() && line.flags.is_inline_root()
        && line.final_layout.location.y == 0.
        && let lead = line.final_layout.size.height
        && lead > 0. && lead + mc.final_layout.location.y <= cut
        && mc.final_layout.size.height > lead
        && !column_styles.and_then(|t|t.get(&mc.id)).is_some_and(|s|matches!(s.break_inside,Some(crate::draw_primitives::BreakInside::Avoid)))
        && !has_forced_break_below(doc, parent_id, column_styles, depth)
        && !has_page_name_change_below(doc, parent_id, used_page_names, depth)
    {
        let start = mc.final_layout.location.y;
        let fixed = !mc.style.size.height.is_auto();
        let used = if fixed { cut - start } else { lead };
        let resume = mc.final_layout.size.height - used;
        let x = parent_x_in_body + mc.final_layout.location.x;
        let mut push = |id, page_index, x:f32, y:f32, w:f32,h:f32| {
            geometry.entry(id).or_default().fragments.push(Fragment {
                page_index,x:x.as_px(),y:y.as_px(),width:w.as_px(),height:h.as_px()
            });
        };
        push(parent_id,page_in,parent_x_in_body,cursor_in,parent_w,start+used);
        push(parent_id,page_in+1,parent_x_in_body,0.,parent_w,height-start-used);
        push(mc.id,page_in,x,cursor_in+start,mc.final_layout.size.width,used);
        push(mc.id,page_in+1,x,0.,mc.final_layout.size.width,resume);
        push(*first,page_in,x+line.final_layout.location.x,cursor_in+start,line.final_layout.size.width,lead);
        record_subtree_descendants(geometry,doc,*first,page_in,cursor_in+start,x+line.final_layout.location.x,depth+2);
        // An outer break starts a fresh row. When the first unstarted
        // block has already been placed at a later column by the inner
        // pass, preserve relative track distances from that block.
        // A definite box can fit beside the lead in the outer slice.
        // Compare the border box, not its descendants' ink overflow.
        // Leave the next unstarted column at the new row's inline start.
        let mut pending = rest;
        if !fixed && let [head, following @ ..] = rest && !following.is_empty()
            && let Some(block) = doc.get_node(*head)
            && block.children.is_empty() && block.style.display == taffy::Display::Block
            && block.style.position != taffy::Position::Absolute
            && let l = block.final_layout
            && l.location.y == lead && l.size.height <= used
            && l.size.height == l.padding.top + l.padding.bottom && l.size.height > 0.
            && let Some(next) = doc.get_node(following[0])
            && next.final_layout.location.x > l.location.x && next.final_layout.location.y == 0.
        {
            // An empty decorated block fits beside the lead in the
            // preceding row. The next column starts a fresh row.
            geometry.entry(*head).or_default().fragments.push(Fragment {page_index:page_in,
                x:(x+next.final_layout.location.x).as_px(),y:(cursor_in+start).as_px(),
                width:l.size.width.as_px(),height:l.size.height.as_px()});
            pending = following;
        }
        if fixed && let [head, following @ ..] = rest && !following.is_empty()
            && let Some(block) = doc.get_node(*head)
            && !block.style.size.height.is_auto() && block.style.display == taffy::Display::Block
            && block.style.position != taffy::Position::Absolute
            && let l = block.final_layout
            && l.location.y == 0. && l.location.x > line.final_layout.location.x
            && l.size.height <= used
            && doc.get_node(following[0]).is_some_and(|n|
                n.final_layout.location.x > l.location.x && n.final_layout.location.y == 0.)
        {
            geometry.entry(*head).or_default().fragments.push(Fragment {page_index:page_in,
                x:(x+l.location.x).as_px(),y:(cursor_in+start).as_px(),width:l.size.width.as_px(),height:l.size.height.as_px()});
            record_subtree_descendants(geometry,doc,*head,page_in,cursor_in+start,x+l.location.x,depth+2);
            pending = following;
        }
        let row_offset = if pending.len() < rest.len() {
            doc.get_node(pending[0]).unwrap().final_layout.location.x - line.final_layout.location.x
        } else if fixed && let Some(next) = doc.get_node(rest[0])
            && next.style.size.height.is_auto() && next.style.position != taffy::Position::Absolute
            && next.final_layout.location.y == 0.
            && next.final_layout.location.x > line.final_layout.location.x
            && lead + next.final_layout.border.top + next.final_layout.padding.top > used
        { next.final_layout.location.x - line.final_layout.location.x } else { 0. };
        for &id in pending {
            let l = doc.get_node(id).unwrap().final_layout;
            let y = if l.location.x == line.final_layout.location.x { (l.location.y-lead).max(0.) } else { l.location.y };
            // A definite border box that cannot fit in the previous
            // outer slice starts on the new row. Its first line may
            // itself need a fresh column after the start decoration.
            if fixed && id == rest[0] && l.size.height > used
                && l.location.y == 0. && l.location.x > line.final_layout.location.x
                && l.border.top + l.padding.top >= resume
                && let Some(block) = doc.get_node(id)
                && !block.style.size.height.is_auto() && block.style.display == taffy::Display::Block
                && let Some(item) = single_in_flow(doc, block)
                && item.flags.is_inline_root() && item.final_layout.size.height > resume
            {
                let left = x + line.final_layout.location.x;
                geometry.entry(id).or_default().fragments.push(Fragment {page_index:page_in+1,
                    x:left.as_px(),y:0_f32.as_px(),width:l.size.width.as_px(),height:l.size.height.as_px()});
                let pos = x + l.location.x + item.final_layout.location.x;
                geometry.entry(item.id).or_default().fragments.push(Fragment {page_index:page_in+1,
                    x:pos.as_px(),y:0_f32.as_px(),width:item.final_layout.size.width.as_px(),
                    height:item.final_layout.size.height.as_px()});
                record_subtree_descendants(geometry,doc,item.id,page_in+1,0.,pos,depth+3);
                continue;
            }
            geometry.entry(id).or_default().fragments.push(Fragment {page_index:page_in+1,
                x:(x + l.location.x - row_offset).as_px(),y:y.as_px(),width:l.size.width.as_px(),height:l.size.height.as_px()});
            record_subtree_descendants(geometry,doc,id,page_in+1,y,x + l.location.x - row_offset,depth+2);
            // A block placed on a later column was already rebased by
            // the balancer. Its offset is relative to the old first slice.
            if l.location.y > y && let Some(block) = doc.get_node(id) {
                for &key in block.layout_children.borrow().as_deref().unwrap_or_default() {
                    if let Some(item) = doc.get_node(key)
                        && item.final_layout.location.y == -l.location.y
                        && item.final_layout.location.x >= l.size.width
                        && let Some(f) = geometry.get_mut(&key).and_then(|g|g.fragments.last_mut()) {
                        f.y = 0_f32.as_px();
                    }
                }
            }
        }
        return (page_in+1,height-start-used);
    }
    // Keep the image on the first sheet when it fits. Only the unused
    // portion of the track continues. Never slice or repeat the image.
    let image_tail = if height > cut && cut > 0. && !ratio_grid
        && parent.style.display == taffy::Display::Grid && !parent.flags.is_table_root()
        && let Some(item) = single_in_flow(doc, parent)
        && let Some(h) = image_floor(item)
        && item.unrounded_layout.location.y + h <= cut
        && item.final_layout.location.y >= 0.
        && item.final_layout.location.y + item.final_layout.size.height > cut
        && item.final_layout.padding == taffy::Rect::zero()
        && item.final_layout.border == taffy::Rect::zero()
    { Some((item.id, h)) } else { None };
    let shared_cut = || {
        if image_tail.is_some() { return Some(cut); }
        if tail && cut > 0. {
            if parent.style.display != taffy::Display::Flex || parent.style.aspect_ratio.is_none() {return Some(cut);}
            let id = parent.layout_children.borrow().as_deref()?[0];
            let l = doc.get_node(id)?.final_layout;
            return Some(cut.min(l.location.y + l.size.height - l.padding.bottom - l.border.bottom));
        }
        if positioned_flex_gap(doc, parent, cut) { return Some(cut); }
        if cut > 0. && height > cut && !parent.style.size.height.is_auto()
            && splittable_grid(doc,parent,column_styles) {return Some(cut);}
        if ratio_grid && cut > 0. {
            let children = parent.layout_children.borrow();
            let ids = children.as_deref()?;
            return ids.iter().all(|&id| doc.get_node(id).is_some_and(|item| {
                let l = item.final_layout;
                item.style.position != taffy::Position::Absolute
                    && (l.location.y >= cut || l.location.y + l.size.height <= cut)
            })).then_some(cut);
        }
        if parent.primary_styles().is_some_and(|s| s.clone_display().inside()
            == ::style::values::specified::box_::DisplayInside::Table)
        { table_cut(doc, parent, cut, column_styles, depth) } else { None }
    };
    if children_override.is_none() && height > cut && height <= page_height_px
        && page_in + 1 < crate::MAX_PAGES
        && let Some(cut) = shared_cut()
        && !has_forced_break_below(doc, parent_id, column_styles, depth)
        && !has_page_name_change_below(doc, parent_id, used_page_names, depth)
    {
        // A stretched grid or flex track still owns its cross extent.
        // In an auto block only the fitting part of the last gap is used.
        let trim_gap = parent.flags.is_table_root() && auto_table_gap(doc,parent,cut)
            && !parent.layout_parent.get().and_then(|id|doc.get_node(id)).is_some_and(|n|
                matches!(n.style.display,taffy::Display::Flex | taffy::Display::Grid)
                && matches!(parent.style.align_self.or(n.style.align_items),None | Some(taffy::AlignItems::Stretch)));
        let height = if trim_gap {cut} else {height};
        // Slice all columns against the same cut, including spanning cells.
        // Original y offsets retain inter-row and trailing border spacing.
        slice_parallel_boxes(geometry,doc,parent_id,page_in,parent_x_in_body,cursor_in,parent_w,height,cut,image_tail);
        let children = parent.layout_children.borrow();
        let ids = children.as_deref().unwrap_or_default();
        // A table stretched across a grid track is measured again
        // with the unused part of the first fragment included. Distribute
        // it over the auto rows while keeping the grid's own flow end.
        let mut row_shift = 0.;
        if parent.flags.is_table_root() && parent.style.size.height.is_auto()
            && let Some(grid) = parent.layout_parent.get().and_then(|i|doc.get_node(i))
            && grid.style.display == taffy::Display::Grid && !grid.flags.is_table_root()
            && matches!(parent.style.align_self.or(grid.style.align_items),None | Some(taffy::AlignItems::Stretch))
            && let Some(last) = ids.iter().filter_map(|&id|doc.get_node(id)).find(|n|n.final_layout.location.y==cut)
            && let Some(first) = ids.iter().filter_map(|&id|doc.get_node(id)).find(|n|n.final_layout.location.y < cut
                && n.final_layout.location.y + n.final_layout.size.height <= cut)
            && ids.iter().all(|&id|doc.get_node(id).is_some_and(|n|n.style.size.height.is_auto()
                && (n.final_layout.location.y == first.final_layout.location.y || n.final_layout.location.y == cut)))
            && let a = first.unrounded_layout.size.height
            && let b = last.unrounded_layout.size.height
            && a > 0. && b > 0.
        {
            let origin = last.unrounded_layout.location.y;
            let spacing = (origin - first.unrounded_layout.location.y - a).max(0.);
            let extra = page_height_px - cursor_in - inset - origin + spacing;
            if extra > 0. {
                let growth = extra - (extra * a * 64. / (a+b)).floor()/64.;
                row_shift = spacing + (growth * 0.5 + origin - cut).round();
                let extension = spacing + growth.round();
                if let Some(piece) = geometry.get_mut(&parent_id).and_then(|g|g.fragments.last_mut()) {
                    piece.height += extension.as_px();
                }
                for &id in ids {
                    if let Some(piece) = geometry.get_mut(&id).and_then(|g|g.fragments.last_mut())
                        && piece.page_index == page_in+1
                    {
                        if doc.get_node(id).unwrap().final_layout.location.y >= cut {
                            piece.y += spacing.as_px();
                            piece.height += if spacing == 0. { growth } else { growth.round() }.as_px();
                        } else {
                            // Shared collapsed edges end at the extended row.
                            // A separate cell retains its own continuation.
                            piece.height += (if spacing == 0. {extension} else {spacing}).as_px();
                        }
                    }
                }
            }
        }
        for &id in ids {
            let l = doc.get_node(id).unwrap().final_layout;
            let next = l.location.y >= cut;
            if !next && l.location.y + l.size.height > cut
                && let Some(cell) = doc.get_node(id)
                && let Some(&nested_id) = cell.layout_children.borrow().as_deref().unwrap_or(&cell.children).first()
                && let Some(nested) = doc.get_node(nested_id)
                && nested.flags.is_table_root()
                && l.location.y + nested.final_layout.location.y + nested.final_layout.size.height > cut
            {
                let nl = nested.final_layout;
                fragment_block_subtree(geometry, doc, column_styles, used_page_names, nested_id,
                    nl.size.width, parent_x_in_body + l.location.x + nl.location.x,
                    page_in, cursor_in + l.location.y + nl.location.y,
                    cursor_in + cut + inset, depth + 1, true, None, remaining_repeat_budget);
                continue;
            }
            record_subtree_descendants(geometry, doc, id, page_in + u32::from(next),
                if next { l.location.y - cut + row_shift } else { cursor_in + l.location.y },
                parent_x_in_body + l.location.x, depth+1);
        }
        if trim_gap {return (page_in,cursor_in+cut);}
        let mut resume = height - cut;
        if parent.flags.is_table_root() && depth > 0
            && ids.iter().filter_map(|&i|doc.get_node(i)).any(|n|n.final_layout.location.y < cut
                && n.final_layout.location.y + n.final_layout.size.height > cut)
            && let Some(first) = ids.iter().filter_map(|&i|doc.get_node(i)).find(|n|n.final_layout.location.y == cut)
        {
            let prev = ids.iter().filter_map(|&i|doc.get_node(i)).map(|n|n.final_layout.location.y + n.final_layout.size.height)
                .filter(|&y|y<=cut).max_by(f32::total_cmp);
            if let Some(end) = prev {
                let remainder = height - first.unrounded_layout.location.y;
                resume = remainder.round() + (cut-end);
                if let Some(g)=geometry.get_mut(&parent_id) {
                    g.resume_units = ((remainder - remainder.round()) * 64.).round() as i8;
                }
            }
        }
        // A stretched table returning as the only item on a flex line
        // participates in the second cross-size pass. The space consumed
        // on the first sheet includes the unused strip after the break.
        // Limit this fast path to auto, span-free rows and one whole
        // remaining row. Other row constraints need a new sizing pass.
        if cut < page_height_px - cursor_in && children_override.is_none()
            && parent.flags.is_table_root() && cut > 0.
            && parent.style.size.height.is_auto()
            && let Some(flex) = parent.layout_parent.get().and_then(|id|doc.get_node(id))
            && flex.style.display == taffy::Display::Flex
            && matches!(flex.style.flex_direction,taffy::FlexDirection::Row | taffy::FlexDirection::RowReverse)
            && matches!(parent.style.align_self.or(flex.style.align_items), None | Some(taffy::AlignItems::Stretch))
            && single_in_flow(doc,flex).is_some_and(|n|n.id == parent.id)
            && let Some(style) = parent.primary_styles()
            && let spacing = style.clone_border_spacing().0.height.px()
            && spacing > 0. && parent.final_layout.border == taffy::Rect::zero()
            && let Some(last) = ids.last().and_then(|&id|doc.get_node(id))
            && let row_height = last.final_layout.size.height
            && cut + row_height + spacing == height
            && ids.iter().all(|&id|doc.get_node(id).is_some_and(|n|
                n.flags.is_inline_root() && n.collapsed_borders.is_none()
                && n.style.size.height.is_auto() && n.final_layout.size.height == row_height
                && n.final_layout.location.y <= cut
                && geometry.get(&id).is_some_and(|g|g.fragments.len()==1)))
        {
            let count = (height-spacing)/(row_height+spacing);
            let extra = page_height_px - cursor_in - inset - cut;
            if count > 1. && count.fract() == 0. && extra > 0. {
                let share = (extra * 64. / count).floor() / 64.;
                let growth = extra - share * (count - 1.);
                for &id in ids {
                    if let Some(g) = geometry.get_mut(&id)
                        && let [cell] = g.fragments.as_mut_slice()
                        && cell.page_index == page_in+1
                    {
                        cell.height = (row_height + growth).as_px();
                    }
                }
                resume += growth.round();
                if let Some(g) = geometry.get_mut(&parent_id) && let Some(piece) = g.fragments.last_mut() {
                    piece.height = resume.as_px();
                }
            }
        }

        return (page_in + 1, resume);
    }
    let mut page_index = page_in;
    let mut cursor_y = cursor_in;
    // Y on `page_index` where the parent's current-page fragment
    // starts. We close one parent fragment and start a new one each
    // time we cross a page boundary.
    let mut page_start_y = cursor_in;
    // fulgur-kv0r: parent-relative y of the first in-flow child on
    // the current page strip. Taffy's `layout.location.y` is in the
    // parent's full coordinate system (same value across page
    // splits); each child's page-local y becomes
    // `page_start_y + (this_top_in_parent - page_taffy_origin)`,
    // which gives:
    // - block siblings: sequential placement (same as cursor-advance)
    // - grid / flex parallel siblings: same y (Taffy reports same
    //   `location.y` for cards in the same row, so the offset
    //   collapses to the row's first y).
    let mut page_taffy_origin = initial_taffy_origin;
    // Retain the fractional end of a split child for later column sets.
    // Using the next sibling as origin erases its collapsed margin.
    let mut continuation_origin = None;
    // A forced break drops the preceding strut, but retains the
    // incoming block's own start margin in Chromium compatibility mode.
    let mut forced_after = false;
    let mut origin_pending_target_y: Option<f32> = None;
    let mut origin_pending_same_row: Option<(f32, f32, f32)> = None;
    // fulgur-uebl: tracks the previous in-flow sibling's used page-name
    // for implicit forced-break detection; see `fragment_pagination_root`
    // for the rationale and the outer-Option semantics.
    let mut prev_used_page: Option<Option<String>> = None;
    let mut row_state: Option<RowState> = None;
    // fulgur-uebl: flex / grid containers establish a flex/grid
    // formatting context where children are not class A break points
    // (CSS Fragmentation 3 §3.2). The `page` property doesn't apply to
    // flex / grid items, so we suppress the implicit-forced-break
    // comparison among them. Atomic inline containers (`inline-block`,
    // `inline-flex`, `inline-grid`) are similarly opaque from a
    // pagination perspective — their internal block flow does not
    // paginate independently, so sibling comparison among their
    // children would just produce spurious breaks. Orthogonal-flow
    // containers (writing-mode different from their own parent) are
    // also treated atomically per CSS Writing Modes 4 §9. Inner
    // block-level descendants in their own BFC still get the
    // comparison via deeper recursion.
    let parent_is_orthogonal = parent
        .parent
        .and_then(|gp_id| doc.get_node(gp_id))
        .is_some_and(|gp| crate::blitz_adapter::is_orthogonal_to_parent(gp, parent));
    let allow_same_row_rebase =
        co_split_rows || crate::blitz_adapter::is_flex_or_grid_container_node(parent);
    let suppress_page_check = (allow_same_row_rebase
        && !(parent.style.display == taffy::Display::Flex
            && parent.style.flex_direction == taffy::FlexDirection::Column))
        || crate::blitz_adapter::is_atomic_inline_container_node(parent)
        || parent_is_orthogonal;

    // fulgur-yb27: prefer `layout_children` over raw `children` —
    // same rationale as `record_subtree_descendants` and
    // `fragment_pagination_root`. When a block container has mixed
    // block-level and inline-level children, Stylo synthesizes
    // anonymous block wrappers around the inline-level siblings (CSS
    // 2.1 §9.2.1.1). Those wrappers carry their own Taffy layout and
    // `node_id`, but they live ONLY in `layout_children`. Walking
    // raw `children` would re-visit the underlying inline runs
    // without their Taffy layout (so they'd land at the parent's
    // origin instead of after their predecessor block) and skip the
    // per-anon-block break decision the body-level walker honours
    // since fulgur-bq6i.
    //
    // Cross-page recursion correctness depends on fulgur-oc51's
    // parent-fragment push above — flipping this walk to
    // `layout_children` without that fix would lose the parent's
    // pre-recursion-page fragment in mo-006/008 (flex/grid + tall
    // monolithic + trailing inline text).
    let layout_children = parent.layout_children.borrow();
    let walk_children = children_override.map(|(cells,_)|cells)
        .or_else(|| layout_children.as_deref().filter(|v| !v.is_empty()))
        .unwrap_or(&parent.children);
    let repeat = parent.element_data()
        .filter(|_| page_flow.is_some_and(|f|f.paged_js))
        .filter(|el| crate::blitz_adapter::get_attr(el, "data-repeat-container").is_some())
        .filter(|_| !parent.flags.is_table_root() && children_override.is_none())
        .and_then(|_| walk_children.iter().filter_map(|&id| doc.get_node(id))
            .find(|n| n.final_layout.size.height > 0.))
        .filter(|n| n.element_data().is_some_and(|el| crate::blitz_adapter::get_attr(el, "data-repeat-element").is_some()));
    for (pos, &child_id) in walk_children.iter().enumerate() {
        let page_height_px = if page_index > 0 && (children_override.is_none() || page_index > page_in) { continuation_height.unwrap_or(page_height_px) } else { page_height_px };
        let Some(child) = doc.get_node(child_id) else {
            continue;
        };
        // Whitespace-only text — same skip as `fragment_pagination_root`.
        if crate::blitz_adapter::is_whitespace_only_text_node(child) {
            continue;
        }
        // CSS 2.1 §10.6.4: out-of-flow children do not contribute to
        // their containing block's normal-flow height.
        {
            use ::style::properties::longhands::position::computed_value::T as Pos;
            let is_out_of_flow = child.primary_styles().is_some_and(|s| {
                matches!(s.get_box().clone_position(), Pos::Absolute | Pos::Fixed)
            });
            if is_out_of_flow {
                continue;
            }
        }
        let layout = child.final_layout;
        // fulgur-2m6w: same non-finite guard as `fragment_pagination_root`.
        // A nested child with a non-finite Taffy height (`+inf` / `NaN`, or
        // an `f32::MAX` height that overflows to `+inf` after one
        // `cursor_y += child_h`) would otherwise poison `cursor_y` /
        // `page_start_y` for the parent and every following sibling. Treat
        // it as zero height so it falls into the `child_h <= 0.0` branch.
        let child_h = if layout.size.height.is_finite() {
            layout.size.height
        } else {
            0.0
        };
        let child_w = if layout.size.width > 0.0 {
            layout.size.width
        } else {
            parent_w
        };

        // fulgur-a36m: read break-* props for this child once. Both
        // the zero-height and non-zero paths honour them.
        let break_props = column_styles
            .and_then(|t| t.get(&child_id))
            .cloned()
            .unwrap_or_default();
        // fulgur-uebl: detect page-name change against the previous
        // in-flow sibling and treat it as an implicit forced break.
        // Compare prev's `end` against this child's `start`. Floats are
        // out of normal flow (CSS 2.1 §9.5) and skipped here too.
        let is_float = crate::blitz_adapter::node_is_floating(child);
        let (used_start, used_end) = used_page_names
            .and_then(|t| t.get(&child_id).cloned())
            .unwrap_or((None, None));
        let page_name_changed = !suppress_page_check
            && !is_float
            && prev_used_page.as_ref().is_some_and(|p| *p != used_start);
        let break_before_page = matches!(
            break_props.break_before,
            Some(crate::draw_primitives::BreakBefore::Page)
        ) || page_name_changed;
        let break_after_page = matches!(
            break_props.break_after,
            Some(crate::draw_primitives::BreakAfter::Page)
        );

        // Compute Taffy parent-relative top early — both the zero-
        // height path below and the non-zero path further down use
        // it (and break-before / break-after rebases the
        // `page_taffy_origin` against it on page advance).
        let this_top_in_parent = layout.location.y;

        // fulgur-ysms: row-level co-split for flex/grid containers.
        // Must run BEFORE origin_pending_target_y is consumed so that
        // restoring page_taffy_origin is consistent.
        // Once a row exceeds a whole sheet, all its cells must start
        // from the same break token regardless of their source order.
        if allow_same_row_rebase || (parent.flags.is_table_root()
            && (child_h > page_height_px || row_state.is_some())) {
            let same_row = row_state
                .as_ref()
                .map(|rs| if parent.flags.is_table_root() {
                    // A rowspan crosses other row starts. Its bottom is not
                    // a same-row test, even on the general recursive path.
                    this_top_in_parent == rs.row_top
                } else {
                    this_top_in_parent < rs.row_bottom - 0.5
                });
            match same_row {
                Some(true) => {
                    let rs = row_state.as_ref().unwrap();
                    if rs.crossed_by_recursion {
                        // Co-split: a previous cell in this row crossed a page
                        // boundary via recursion. Restore to the row-start state
                        // so this cell's recursion begins at the same (page,
                        // cursor) — both cells will independently fragment and
                        // their results are merged via max_end_*.
                        //
                        // Also clear origin_pending_* set by the previous cell's
                        // recursion: the restored page_taffy_origin is the one
                        // that puts THIS cell at the correct row-start y, and the
                        // previous cell's pending origin would incorrectly shift
                        // page_taffy_origin again.
                        page_index = rs.start_page;
                        cursor_y = rs.start_cursor_y;
                        page_start_y = rs.start_page_start_y;
                        page_taffy_origin = rs.start_page_taffy_origin;
                        initial_page_occupied = rs.start_initial_page_occupied;
                        origin_pending_target_y = None;
                        origin_pending_same_row = None;
                    }
                    // If crossed_by_recursion is false (e.g., a previous cell
                    // crossed via the non-recursion strip-overflow path), the
                    // existing origin_pending_same_row mechanism already handles
                    // correct placement — no additional restore is needed.
                }
                Some(false) => {
                    // New row: advance outer cursor to the max end reached
                    // across all cells in the previous row.
                    let rs = row_state.take().unwrap();
                    page_index = rs.max_end_page;
                    cursor_y = rs.max_end_cursor_y;
                    if rs.max_end_page > rs.start_page {
                        page_start_y = 0.0;
                        // A repeated group has already placed its first resumed
                        // row. Keep the separation to the next row on this sheet.
                        let gap = if repeat.is_some() {
                            (this_top_in_parent - rs.row_bottom).max(0.)
                        } else { 0. };
                        origin_pending_target_y = Some(rs.max_end_cursor_y + gap);
                        origin_pending_same_row = None;
                    } else {
                        page_start_y = rs.start_page_start_y;
                    }
                }
                None => {}
            }
            if row_state.is_none() {
                // First cell in a new row: snapshot current state.
                row_state = Some(RowState {
                    start_page: page_index,
                    start_cursor_y: cursor_y,
                    start_page_start_y: page_start_y,
                    start_page_taffy_origin: page_taffy_origin,
                    start_initial_page_occupied: initial_page_occupied,
                    started_on_occupied_strip: initial_page_occupied,
                    max_end_page: page_index,
                    max_end_cursor_y: cursor_y,
                    row_top: this_top_in_parent,
                    row_bottom: this_top_in_parent + child_h,
                    emitted_parent_pages: BTreeSet::new(),
                    crossed_by_recursion: false,
                });
            } else if let Some(ref mut rs) = row_state {
                rs.row_bottom = rs.row_bottom.max(this_top_in_parent + child_h);
            }
        }

        let forced_start = if (forced_after || break_before_page) && (!allow_same_row_rebase || page_name_changed)
            && !is_float && cfg!(feature = "chrome-print")
        { child.unrounded_layout.margin.top } else { 0. };
        let after_break = std::mem::take(&mut forced_after);
        if let Some(mut target_y) = origin_pending_target_y.take() {
            if after_break { target_y += forced_start; }
            if let Some((row_top, row_bottom, same_row_y)) = origin_pending_same_row.take()
                && this_top_in_parent < row_bottom - 0.5
            {
                target_y = same_row_y + (this_top_in_parent - row_top);
            }
            page_taffy_origin = this_top_in_parent - (target_y - page_start_y);
        }

        if child_h <= 0.0 {
            // Phase 2.3 fix: zero-height **element** nodes still
            // need to enter geometry so their counter / string-set
            // / bookmark markers participate in the parity walks.
            //
            // Zero-height children skip the inter-child gap (matching
            // `fragment_pagination_root`'s zero-height branch where
            // `continue` happens before the gap calc), so break-before
            // can fire here without first folding gap into cursor_y.
            if break_before_page && cursor_y > page_start_y {
                geometry
                    .entry(parent_id)
                    .or_default()
                    .fragments
                    .push(Fragment {
                        page_index,
                        x: parent_x_in_body.as_px(),
                        y: page_start_y.as_px(),
                        width: parent_w.as_px(),
                        height: (cursor_y - page_start_y).as_px(),
                    });
                page_index += 1;
                cursor_y = 0.0;
                page_start_y = 0.0;
                // Zero-height break-before: this child IS the first
                // on the new page — apply origin rebase eagerly.
                page_taffy_origin = this_top_in_parent;
                (origin_pending_target_y, origin_pending_same_row) = (None, None);
            }
            if child.element_data().is_some() {
                geometry
                    .entry(child_id)
                    .or_default()
                    .fragments
                    .push(Fragment {
                        page_index,
                        x: (parent_x_in_body + layout.location.x).as_px(),
                        y: cursor_y.as_px(),
                        width: child_w.as_px(),
                        height: 0.0_f32.as_px(),
                    });
            }
            if layout.size.height == 0.0 && !child.children.is_empty() {
                record_subtree_descendants(geometry, doc, child_id, page_index,
                    cursor_y, parent_x_in_body + layout.location.x, depth + 1);
            }
            // Honour `break-after: page` for zero-height elements
            // too — same fulgur-p3uf (Phase 3.1.5a) fix as
            // `fragment_pagination_root`'s zero-height branch.
            if break_after_page {
                geometry
                    .entry(parent_id)
                    .or_default()
                    .fragments
                    .push(Fragment {
                        page_index,
                        x: parent_x_in_body.as_px(),
                        y: page_start_y.as_px(),
                        width: parent_w.as_px(),
                        height: (cursor_y - page_start_y).as_px(),
                    });
                page_index += 1;
                cursor_y = 0.0;
                page_start_y = 0.0;
                // Zero-height break-after: NEXT child is the first
                // on the new page — defer origin rebase.
                forced_after = true;
                (origin_pending_target_y, origin_pending_same_row) = (Some(page_start_y), None);
            }
            if !is_float {
                prev_used_page = Some(used_end.clone());
            }
            continue;
        }

        // fulgur-kv0r: place the child at its Taffy-reported parent-
        // relative y, offset by the parent's start on the current
        // page (`page_start_y`) and rebased against
        // `page_taffy_origin` so the first child on each page strip
        // lands at `page_start_y` regardless of its absolute parent
        // y. For grid / flex parallel siblings (same `location.y`),
        // this places them at the same page-local y; for sequential
        // block flow, it matches Taffy's stacked positions exactly.
        let mut child_page_y = page_start_y + (this_top_in_parent - page_taffy_origin);
        // Update the cursor only when the child's bottom advances
        // past it. For block flow this matches cursor advancing by
        // `gap + child_h`; for grid parallel siblings the cursor
        // tracks the row's max bottom (so break-before / overflow
        // checks see the full row height).
        cursor_y = cursor_y.max(child_page_y);

        // Honour `break-before: page`. Leading collapse: only fires
        // when some content has already been placed on this page —
        // gated by `cursor_y > page_start_y` (mirrors body-level's
        // `cursor_y > 0.0` since body's implicit page_start is 0).
        if break_before_page && !after_break && cursor_y > page_start_y {
            geometry
                .entry(parent_id)
                .or_default()
                .fragments
                .push(Fragment {
                    page_index,
                    x: parent_x_in_body.as_px(),
                    y: page_start_y.as_px(),
                    width: parent_w.as_px(),
                    height: (cursor_y - page_start_y).as_px(),
                });
            page_index += 1;
            cursor_y = 0.0;
            page_start_y = 0.0;
            page_taffy_origin = this_top_in_parent - forced_start;
            child_page_y = forced_start;
        }

        // (Strip-overflow page cut moved below the recursion gate as
        // part of fulgur-7hf5 — see the `if cursor_y > page_start_y
        // && cursor_y + child_h > page_height_px` block after the
        // gate. The gate must run from the **current** cursor so an
        // in-place split produces a `WithinChild`-shaped result on
        // the current strip, not a pre-advanced fresh page.)

        let child_x_in_body = parent_x_in_body + layout.location.x;

        // fulgur-2s7p.1: nested inline-root line split. Mirrors
        // `fragment_pagination_root`'s body-direct branch (its
        // `line_metrics.len() > 1` block) — until this fix, only a
        // body-direct paragraph was split at line boundaries here. A
        // nested multi-line inline root (a `<p>` wrapped in one or more
        // `<div>`s, reached only once this walker has already recursed
        // at least once) fell through to the block-child gate below,
        // which can only push the *whole* child to the next page or
        // emit it as one oversized fragment — neither is correct when
        // the child is itself splittable at line boundaries. This is
        // the known gap flagged in this function's own doc comment
        // ("nested inline roots are not split at line edges",
        // fulgur-a9qf §5b) and the root cause of the P0 silent content
        // loss in fulgur-2s7p.1 (a first in-flow child whose own
        // content overflows the remaining strip never gets a chance to
        // fragment, because `child_page_y > page_start_y` is false for
        // it and `would_split_block_subtree` only sees zero-height text
        // nodes as this node's DOM children).
        let avoid_inside = matches!(
            break_props.break_inside,
            Some(crate::draw_primitives::BreakInside::Avoid)
        );
        // A transformed subtree paints as a single atomic box (CSS
        // Transforms §6.1) — same exclusion as the oversized-child
        // atomic path (`has_transform` above in
        // `fragment_pagination_root`). Without this, a nested
        // multi-line `<p style="transform:...">` would be split into
        // independently rendered per-page fragments and the rotation
        // / skew / matrix would apply to each slice separately instead
        // of the whole box, changing the painted result. Before this
        // branch existed, such a child fell through to the oversized-
        // child / recursion path below, which already treats it as
        // atomic — this keeps that behaviour.
        let has_transform = child
            .primary_styles()
            .is_some_and(|s| !s.get_box().transform.0.is_empty());
        let lines = child.element_data().and_then(|e| e.inline_layout_data.as_ref())
            .filter(|_| !(child.flags.has_sideways_text() || avoid_inside || has_transform) && !crate::blitz_adapter::is_multicol_container(child));
        if lines.is_some_and(|l| l.layout.len() > 1) {
            let line_metrics = collect_inline_line_metrics(child);
            // Split-before fallback (CSS Fragmentation §4.2, class A
            // break point): if the paragraph doesn't fit the remaining
            // strip but something is already on this page, push to a
            // fresh page before splitting — mirrors body-direct's same
            // pre-check. When this container's first in-flow child is
            // itself this paragraph (`cursor_y == page_start_y`, the
            // fulgur-2s7p.1 repro shape), this is skipped and the split
            // begins right where the container currently sits.
            let para_total_h = line_metrics
                .last()
                .map(|l| l.1 - line_metrics[0].0)
                .unwrap_or(child_h);
            // codex P1: `entry_page_index` is captured *before* the
            // split-before advance below, so `new_page_index >
            // entry_page_index` (checked further down) is true whenever
            // this child crossed a page boundary at all — whether from
            // split-before alone (paragraph fits whole on the fresh
            // page, so `fragment_inline_root` itself never advances
            // past `pre_split_page`) or from `fragment_inline_root`
            // splitting further. Using `pre_split_page` there instead
            // would miss the split-before-only case, since `pre_split_page`
            // is captured *after* that advance.
            let entry_page_index = page_index;
            // codex P1: compare against `child_page_y` (this child's
            // own row-local start), not `cursor_y` — for a later
            // grid/flex row cell, `cursor_y` is the previous cell's row
            // bottom, which can overflow the page even when this cell
            // would fit fine at its own row-local y. The leading
            // `cursor_y > page_start_y` guard is kept as-is: it answers
            // "is there real content already on this page" (the
            // fulgur-2s7p.1 first-child exemption), which `cursor_y`
            // correctly proxies for regardless of row position.
            let limits = paragraph_limits(doc, column_styles, child_id);
            let group = opening_lines_height(&line_metrics, limits);
            let available_height = if page_index == 0 { page_height_px - first_inset } else { page_height_px };
            let first_overflows = initial_page_occupied && page_index == page_in
                && child_page_y > 0. && group <= page_height_px && child_page_y + group > available_height
                && page_index + 1 < crate::MAX_PAGES && !parent.flags.is_table_root()
                && child.style.aspect_ratio.is_some() && parent.style.display == taffy::Display::Grid;
            // A normal-flow paragraph in a column flex container can consume
            // the current strip when its opening lines fit. Keep row siblings
            // on their existing parallel-flow path.
            let column_paragraph = parent.style.display == taffy::Display::Flex
                && parent.style.flex_direction == taffy::FlexDirection::Column
                && child.style.size.height.is_auto()
                && child.style.max_size.height.is_auto();
            let tall_cell = parent.flags.is_table_root() && child_h > page_height_px;
            let start_inset = if tall_cell { layout.padding.top + layout.border.top } else { 0. };
            let required = if tall_cell {
                group + start_inset
            } else if column_paragraph || (parent.style.display == taffy::Display::Block
                && !parent.flags.is_table_root() && child.style.size.height.is_auto()
                && child.style.max_size.height.is_auto())
            {
                group
            } else {
                para_total_h
            };
            if (cursor_y > page_start_y || first_overflows) && child_page_y + required > available_height {
                // Do not reserve the parent page for a fragment we abandon.
                let should_emit = !(first_overflows && cursor_y <= page_start_y)
                    && row_state.as_mut()
                        .map(|rs| rs.emitted_parent_pages.insert(page_index))
                        .unwrap_or(true);
                if should_emit {
                    geometry
                        .entry(parent_id)
                        .or_default()
                        .fragments
                        .push(Fragment {
                            page_index,
                            x: parent_x_in_body.as_px(),
                            y: page_start_y.as_px(),
                            width: parent_w.as_px(),
                            // Only widen to the full page strip when we're
                            // actually inside a grid/flex row
                            // (`row_state.is_some()`, gated the same way
                            // `should_emit` above is): a later same-row
                            // sibling cell can restore this same page
                            // (`origin_pending_same_row`) and paint past
                            // `cursor_y`, so the parent fragment must
                            // already cover the whole strip to avoid a gap
                            // under that restored content. Outside a row
                            // context (plain block flow — the common case,
                            // e.g. a `break-inside:avoid` block pushed to a
                            // fresh page) there is no such later sibling, so
                            // stretching to the full remaining page height
                            // is wrong: it paints the parent's background
                            // far past its actual content and pushes
                            // whatever comes after it onto a spurious extra
                            // page (confirmed regression in
                            // examples/break-inside via PR #741).
                            height: if row_state.is_some() {
                                (page_height_px - page_start_y).max(0.0).as_px()
                            } else {
                                (cursor_y - page_start_y).as_px()
                            },
                        });
                }
                page_index += 1;
                page_start_y = 0.0;
                // codex P1 (fulgur-2s7p.1 follow-up): this child is
                // the first in-flow child on the new page strip —
                // rebase `page_taffy_origin` to its own top, mirroring
                // `break_before_page`'s rebase above. Without this,
                // `new_page_index == pre_split_page` below can't tell
                // this split-before advance happened, so the
                // same-row / origin-pending bookkeeping is skipped and
                // the next sibling computes `child_page_y` from the
                // stale pre-advance origin.
                page_taffy_origin = this_top_in_parent;
                child_page_y = 0.0;
            }
            let pre_split_page = page_index;
            // codex P1: start from `child_page_y` (this child's own
            // rebased page-local y), not the parent's running
            // `cursor_y` — for block flow the two are equal, but for
            // grid / flex parallel siblings `cursor_y` still holds the
            // previous sibling's row bottom while `child_page_y` is
            // this cell's row-local start (fulgur-u0p0, mirrored from
            // the recursion branch below).
            let (new_page_index, new_cursor_y, _emitted) = fragment_inline_context(
                geometry,
                child_id,
                child_x_in_body,
                child_w,
                child_page_y + start_inset,
                page_index,
                page_height_px,
                &line_metrics,
                parent.style.display == taffy::Display::Flex && !column_paragraph, limits, first_inset,
                lines.filter(|l| !l.layout.inline_boxes().is_empty()).map(|_| (doc, depth + 1)),
            );
            // The line cursor starts at the content edge only on the first
            // fragment. The cell frame itself starts at the row edge.
            if tall_cell && let Some(f) = geometry.get_mut(&child_id).and_then(|g|g.fragments.first_mut()) {
                f.y = child_page_y.as_px();
            }
            let new_cursor_y = if tall_cell {
                new_cursor_y + layout.padding.bottom + layout.border.bottom
            } else { new_cursor_y };
            if _emitted == 1 && lines.is_some_and(|l| !l.layout.inline_boxes().is_empty()) {
                record_subtree_descendants(geometry, doc, child_id, page_index,
                    child_page_y, child_x_in_body, depth + 1);
            }
            // A percentage-height item in a ratio grid retains the
            // track's physical remainder. Its ink can overflow that box.
            let new_cursor_y = if new_page_index == pre_split_page + 1
                && parent.style.display == taffy::Display::Grid && parent.style.aspect_ratio.is_some()
                && child.style.size.height.into_raw().tag() == taffy::CompactLength::PERCENT_TAG
            { (child_page_y + child_h - page_height_px).max(0.) } else { new_cursor_y };
            // Same shape as the recursion branch's fulgur-oc51 fix
            // below: without a parent fragment per page the split
            // crossed, the parent's own background / border would
            // disappear from every page but the last.
            if new_page_index > pre_split_page {
                let first_height = (page_height_px - page_start_y).max(0.0);
                if first_height > 0.0 {
                    let should_emit = row_state
                        .as_mut()
                        .map(|rs| rs.emitted_parent_pages.insert(pre_split_page))
                        .unwrap_or(true);
                    if should_emit {
                        geometry
                            .entry(parent_id)
                            .or_default()
                            .fragments
                            .push(Fragment {
                                page_index: pre_split_page,
                                x: parent_x_in_body.as_px(),
                                y: page_start_y.as_px(),
                                width: parent_w.as_px(),
                                height: first_height.as_px(),
                            });
                    }
                }
                for p in (pre_split_page + 1)..new_page_index {
                    let should_emit = row_state
                        .as_mut()
                        .map(|rs| rs.emitted_parent_pages.insert(p))
                        .unwrap_or(true);
                    if should_emit {
                        geometry
                            .entry(parent_id)
                            .or_default()
                            .fragments
                            .push(Fragment {
                                page_index: p,
                                x: parent_x_in_body.as_px(),
                                y: 0.0_f32.as_px(),
                                width: parent_w.as_px(),
                                height: page_height_px.as_px(),
                            });
                    }
                }
                page_start_y = 0.0;
                origin_pending_target_y = Some(new_cursor_y);
                if nested_columns.is_some() && !allow_same_row_rebase && !is_float && parent.style.display == taffy::Display::Block {
                    let raw = child.unrounded_layout;
                    continuation_origin = Some((new_page_index, raw.location.y + raw.size.height - new_cursor_y));
                }
            }
            // CodeRabbit + codex P1: mirror the recursion branch's
            // same-row co-split bookkeeping (fulgur-ysms). Gated on
            // `entry_page_index` (captured before split-before), not
            // `pre_split_page`, so a split-before-only crossing (the
            // paragraph fits whole on the fresh page, so
            // `fragment_inline_root` never advances past
            // `pre_split_page`) still marks the row as crossed. Without
            // this, a multi-line `<p>` that is a grid/flex row's item
            // and crosses a page boundary — via either path — leaves
            // `origin_pending_same_row` unset and `row_state`'s
            // `crossed_by_recursion` false, so the row's *next*
            // parallel item doesn't restore to the row-start state — it
            // gets placed after this paragraph's last fragment instead
            // of beside it, and the earlier-page row content is lost
            // for that sibling.
            if new_page_index > entry_page_index {
                let row_top = this_top_in_parent;
                let row_bottom = row_top + child_h;
                origin_pending_same_row =
                    allow_same_row_rebase.then_some((row_top, row_bottom, 0.0));
                if let Some(ref mut rs) = row_state {
                    rs.crossed_by_recursion = true;
                }
            }
            page_index = new_page_index;
            // codex P2: mirror the recursion branch's fulgur-u0p0
            // cursor handling — when `fragment_inline_root` stayed on
            // the same page (`new_page_index == pre_split_page`) AND
            // we're inside a grid/flex row (`row_state.is_some()`),
            // keep the larger of the parent's existing `cursor_y` (a
            // previous parallel row cell's bottom) and this split's own
            // `new_cursor_y`, rather than unconditionally shrinking to
            // `new_cursor_y`. Otherwise a shorter same-page paragraph
            // cell followed by `break-after: page` would close the
            // parent's fragment at this cell's bottom instead of the
            // row's true (taller) extent.
            //
            // Outside a row context, `cursor_y` at this point is NOT a
            // "previous parallel cell's bottom" to preserve — when the
            // split-before pre-check above fired, `cursor_y` still
            // holds its *stale pre-advance* value (the position before
            // the fresh-page rebase), since that block resets
            // `page_start_y` / `page_taffy_origin` / `child_page_y` but
            // deliberately leaves `cursor_y` untouched (only the
            // grid/flex-row path needs it preserved across the
            // rebase). Taking `.max()` against that stale value here
            // wrongly keeps it instead of adopting `new_cursor_y`,
            // stretching this parent's own trailing-close fragment
            // (`cursor_y - page_start_y`) to nearly a full page even
            // though the paragraph itself was short (confirmed
            // regression in examples/break-inside: a `break-inside:
            // avoid` callout with non-zero top padding — a real class-C
            // break point — split-before-pushed to a fresh page, then
            // had its short paragraph's actual end (`new_cursor_y`)
            // discarded in favor of the pre-push cursor).
            //
            // CodeRabbit: `row_state.is_some()` alone isn't enough —
            // it's also true for the *first* cell of a brand-new
            // grid/flex row. If split-before fires for that cell
            // (`pre_split_page > entry_page_index`), `cursor_y` still
            // holds the *previous row's* bottom on the *old* page, not
            // a same-page previous-cell bottom — `.max()` against it is
            // just as stale as the no-row case above. Only preserve /
            // max when split-before did **not** advance the page
            // (`pre_split_page == entry_page_index`), i.e. this is
            // genuinely a later cell still being placed on the row's
            // already-current page.
            cursor_y = if new_page_index == pre_split_page {
                if row_state.is_some() && pre_split_page == entry_page_index {
                    cursor_y.max(new_cursor_y)
                } else {
                    new_cursor_y
                }
            } else {
                new_cursor_y
            };
            initial_page_occupied = false;
            if !is_float {
                prev_used_page = Some(used_end.clone());
            }
            if break_after_page {
                geometry
                    .entry(parent_id)
                    .or_default()
                    .fragments
                    .push(Fragment {
                        page_index,
                        x: parent_x_in_body.as_px(),
                        y: page_start_y.as_px(),
                        width: parent_w.as_px(),
                        height: (cursor_y - page_start_y).as_px(),
                    });
                page_index += 1;
                cursor_y = 0.0;
                page_start_y = 0.0;
                forced_after = true;
                (origin_pending_target_y, origin_pending_same_row) = (Some(page_start_y), None);
            }
            if let Some(ref mut rs) = row_state {
                if page_index > rs.max_end_page
                    || (page_index == rs.max_end_page && cursor_y > rs.max_end_cursor_y)
                {
                    rs.max_end_page = page_index;
                    rs.max_end_cursor_y = cursor_y;
                }
            }
            continue;
        }

        // fulgur-7hf5 (Phase 3.1.5c): unified recursion gate matching
        // `fragment_pagination_root`'s body-direct branch — recurse
        // whenever the child's subtree would split (in-place,
        // truly-oversized, or forced-break-below). The recursion
        // enters from the current cursor so an in-place split
        // produces a `WithinChild`-shaped result on the current page
        // strip and a tail on the next.
        //
        // `would_split_block_subtree` returns `false` when all the
        // child's grandchildren fit the available strip — protects
        // against the "parent CSS height > children sum" case where
        // recursion would emit a parent fragment shorter than
        // expected.
        let available_strip = (page_height_px - cursor_y).max(0.0);
        // fulgur-7hf5: see body-direct branch — multicol containers
        // are atomic from the fragmenter's perspective.
        let is_multicol = crate::blitz_adapter::is_multicol_container(child);
        // fulgur-2s7p.5: mirrors the body-direct branch's
        // `avoid_fits_whole_page` guard — a nested `break-inside:
        // avoid` block container that fits whole on a fresh page must
        // not be recursed into just because it doesn't fit the
        // *remaining* strip (`would_split_block_subtree` measures
        // against `available_strip`, not a full page), or the split-
        // before branch above leaves a sliver of its background behind
        // on the current page instead of moving the whole box.
        let avoid_fits_whole_page = avoid_inside && child_h <= page_height_px + 1.0;
        let room = page_height_px - child_page_y;
        let split_blank = child_h > room && room > 0. && child_page_y >= 0.
            && !allow_same_row_rebase && !is_float && !is_multicol && !has_transform
            && !avoid_fits_whole_page && parent.style.display == taffy::Display::Block
            && page_height_px > 0. && page_index + 1 < crate::MAX_PAGES
            && child_h - room <= page_height_px * (crate::MAX_PAGES - page_index - 1) as f32
            && breakable_blank(child, room);
        let needs_recursion = !child.children.is_empty()
            && !child.flags.has_sideways_text()
            && !is_multicol
            && (has_forced_break_below(doc, child_id, column_styles, 0)
                || has_page_name_change_below(doc, child_id, used_page_names, 0)
                || (!avoid_fits_whole_page
                    && would_split_block_subtree(
                        column_styles,
                        doc,
                        child_id,
                        available_strip,
                        page_height_px,
                        0,
                    )));
        let column_end = nested_columns.as_mut().and_then(|(cols, pages)| {
            if child.flags.is_table_root() { return None; }
            let child_page_y = continuation_origin.filter(|(page,_)| *page==page_index && !break_before_page)
                .map_or(child_page_y, |(_,origin)|child.unrounded_layout.location.y-origin);
            columns::paginate(doc, geometry, cols, pages, column_styles, child_id,
                page_index, child_x_in_body, child_page_y, first_inset, page_height_px, false)
        });
        if needs_recursion || split_blank || column_end.is_some() {
            let occupied_before_recursion = initial_page_occupied;
            let row_started_on_occupied_strip = row_state
                .as_ref()
                .is_some_and(|rs| rs.started_on_occupied_strip && rs.start_page == page_index);
            let pre_recursion_page = page_index;
            let pre_recursion_cursor_y = cursor_y;
            // fulgur-u0p0: enter recursion from `child_page_y` (the rebased
            // page-local y of THIS child) instead of the parent's running
            // `cursor_y`. For block flow, `child_page_y == cursor_y` after
            // the cursor_y update above, so this is a no-op. For grid / flex
            // parallel siblings (same Taffy `location.y` as a previous
            // sibling on this page), `cursor_y` still holds the previous
            // sibling's bottom — passing it would stack the parallel cell
            // below the previous one instead of beside it. Using
            // `child_page_y` keeps each cell's recursion strip aligned to
            // the row's y on the current page.
            let (np, nc) = if let Some((sheet, end, _)) = column_end {
                (sheet,end)
            } else if split_blank {
                let mut remaining = child_h;
                let mut page = page_index;
                let mut y = child_page_y;
                let slices = &mut geometry.entry(child_id).or_default().fragments;
                loop {
                    let used = remaining.min(page_height_px - y);
                    slices.push(Fragment { page_index: page, x: child_x_in_body.as_px(),
                        y: y.as_px(), width: child_w.as_px(), height: used.as_px() });
                    if used >= remaining || page + 1 >= crate::MAX_PAGES {
                        break (page, y + used);
                    }
                    remaining -= used;
                    page += 1;
                    y = 0.;
                }
            } else {
                fragment_block_subtree(geometry, doc, column_styles, used_page_names,
                    child_id, child_w, child_x_in_body, page_index, child_page_y,
                    page_height_px, depth + 1, initial_page_occupied, page_flow, remaining_repeat_budget)
            };
            let occupied_page_extent = if occupied_before_recursion || row_started_on_occupied_strip
            {
                // A grid gap may contain no descendants on the first
                // sheet. Its committed physical slice still occupies space.
                let grid_extent = if np > pre_recursion_page
                    && ((child.style.display == taffy::Display::Grid && child.style.aspect_ratio.is_some())
                        || (child.style.display == taffy::Display::Flex
                            && child.layout_children.borrow().as_deref().is_some_and(|ids| ids.len() == 1
                                && doc.get_node(ids[0]).is_some_and(|n| n.style.aspect_ratio.is_some()
                                    && n.style.size.height.tag() == taffy::CompactLength::PERCENT_TAG)))) {
                    geometry.get(&child_id).and_then(|g| g.fragments.iter()
                        .find(|f| f.page_index == pre_recursion_page && f.y.to_f32() < page_height_px))
                        .map_or(0., |f| f.y.to_f32() + f.height.to_f32() - page_start_y)
                } else { 0. };
                grid_extent.max(fragmented_descendant_page_extent(
                    geometry,
                    doc,
                    child_id,
                    pre_recursion_page,
                    page_start_y,
                    depth + 1,
                )).max(0.0)
            } else {
                0.0
            };
            // `start_initial_page_occupied` records whether the page was
            // already occupied when the ROW began, and every cell of that row
            // restores from it (see the `allow_same_row_rebase` branch). It is
            // a per-row constant, so a child consuming the strip must not
            // clear it: doing so left the row's second and later cells
            // believing they started on an empty page, skipping the
            // occupied-strip page-break check and painting past the page
            // bottom (fulgur-naj7.3: measured right-tall = [(0, y=80, h=30)],
            // bottom 110 on a 100px page, while the row's left cell had
            // already moved to page 1).
            initial_page_occupied = false;
            page_index = np;
            // fulgur-u0p0: when the recursion stayed on the same page,
            // keep the larger of the parent's existing `cursor_y` (row max
            // bottom from a previous parallel sibling) and the recursion's
            // returned `nc`. When the recursion crossed pages, the previous
            // page's `cursor_y` is stale — adopt `nc` directly.
            cursor_y = if np == pre_recursion_page {
                cursor_y.max(nc)
            } else {
                nc
            };
            // If the recursion crossed a boundary, the parent's
            // current-page fragment must restart at y=0 on the new
            // page. Defensive `nc < page_start_y` guards against
            // backward cursor returns (impossible in normal flow).
            if page_index != pre_recursion_page || nc < page_start_y {
                // fulgur-oc51: emit parent fragments for every
                // page span the recursion crossed. Without this,
                // only the trailing close at the end of this
                // function emits a parent fragment (on the *last*
                // page), so the parent's background / borders
                // disappear from the previous and intermediate
                // pages. Pre-recursion overflow close (no-
                // recursion branch, line ~1713) covers the
                // analogous case for non-recursive children, but
                // there is no equivalent push when the page
                // advance happens *inside* the recursion.
                //
                // The parent's content extended to the page
                // bottom on every previous page (otherwise the
                // recursion would not have advanced past that
                // page), so the previous-page fragment spans
                // `[page_start_y, page_height_px]` and any
                // intermediate page is a full strip.
                if page_index > pre_recursion_page {
                    // Match the no-recursion strip-overflow shape
                    // (line ~1713): the parent fragment's height is
                    // its accumulated logical content on the
                    // previous page, treated as if the splitting
                    // child had been laid out in full (without
                    // fragmentation). The renderer clips the
                    // overflow visually. Using the visible page
                    // strip (`page_height_px - page_start_y`)
                    // instead would stop short of the page's
                    // margin-area paint that adjacent passing tests
                    // (mo-006/008) expect.
                    let prev_height = if occupied_before_recursion || row_started_on_occupied_strip
                    {
                        if is_float { occupied_page_extent.max(child_page_y - page_start_y) }
                        else { occupied_page_extent }
                    } else {
                        let logical_height =
                            (pre_recursion_cursor_y + child_h - page_start_y).max(0.0);
                        logical_height.max((page_height_px - page_start_y).max(0.0))
                    };
                    if prev_height > 0.0 {
                        let should_emit = row_state
                            .as_mut()
                            .map(|rs| rs.emitted_parent_pages.insert(pre_recursion_page))
                            .unwrap_or(true);
                        if should_emit {
                            geometry
                                .entry(parent_id)
                                .or_default()
                                .fragments
                                .push(Fragment {
                                    page_index: pre_recursion_page,
                                    x: parent_x_in_body.as_px(),
                                    y: page_start_y.as_px(),
                                    width: parent_w.as_px(),
                                    height: prev_height.as_px(),
                                });
                        } else if let Some(fragment) = geometry
                            .entry(parent_id)
                            .or_default()
                            .fragments
                            .iter_mut()
                            .find(|fragment| fragment.page_index == pre_recursion_page)
                        {
                            fragment.height = fragment.height.to_f32().max(prev_height).as_px();
                        }
                    }
                    for p in (pre_recursion_page + 1)..page_index {
                        let should_emit = row_state
                            .as_mut()
                            .map(|rs| rs.emitted_parent_pages.insert(p))
                            .unwrap_or(true);
                        if should_emit {
                            geometry
                                .entry(parent_id)
                                .or_default()
                                .fragments
                                .push(Fragment {
                                    page_index: p,
                                    x: parent_x_in_body.as_px(),
                                    y: 0.0_f32.as_px(),
                                    width: parent_w.as_px(),
                                    height: page_height_px.as_px(),
                                });
                        }
                    }
                }
                page_start_y = 0.0;
                let row_top = this_top_in_parent;
                let row_bottom = row_top + child_h;
                // A split inside an in-flow child ends at its continuation
                // cursor. Anchor the old border end there, so the next block
                // retains the signed gap already collapsed by block layout.
                // A break between siblings still uses the fresh-page path.
                if !allow_same_row_rebase && !is_float && cursor_y > 0.
                    && parent.style.display == taffy::Display::Block
                {
                    page_taffy_origin = row_bottom - cursor_y;
                    let raw = child.unrounded_layout;
                    continuation_origin = Some((page_index,raw.location.y + raw.size.height - cursor_y));
                    origin_pending_target_y = None;
                } else {
                    origin_pending_target_y = Some(cursor_y);
                }
                origin_pending_same_row =
                    allow_same_row_rebase.then_some((row_top, row_bottom, 0.0));
                // fulgur-ysms: mark that this row had a recursion-driven page
                // cross so subsequent same-row cells know to co-split.
                if let Some(ref mut rs) = row_state {
                    rs.crossed_by_recursion = true;
                }
            }

            // An inner trailing break may have advanced the cursor without
            // placing a fragment there. Propagate that break once through
            // the enclosing blocks, even if they also request a break.
            if np > pre_recursion_page && nc == 0. && !allow_same_row_rebase
                && pending_break(geometry, child_id, np)
            {
                forced_after = true;
            } else if break_after_page {
                geometry
                    .entry(parent_id)
                    .or_default()
                    .fragments
                    .push(Fragment {
                        page_index,
                        x: parent_x_in_body.as_px(),
                        y: page_start_y.as_px(),
                        width: parent_w.as_px(),
                        height: (cursor_y - page_start_y).as_px(),
                    });
                page_index += 1;
                cursor_y = 0.0;
                page_start_y = 0.0;
                forced_after = true;
                (origin_pending_target_y, origin_pending_same_row) = (Some(page_start_y), None);
            }
            if !is_float {
                prev_used_page = Some(used_end.clone());
            }
            if let Some(ref mut rs) = row_state {
                if page_index > rs.max_end_page
                    || (page_index == rs.max_end_page && cursor_y > rs.max_end_cursor_y)
                {
                    rs.max_end_page = page_index;
                    rs.max_end_cursor_y = cursor_y;
                }
            }
            continue;
        }

        // No recursion — apply the strip-overflow page cut for
        // children that don't split (non-splittable, or splittable
        // but all grandchildren fit the available strip — the
        // parent-CSS-height-vs-children-sum case stays here).
        // Use `child_page_y + child_h` (the actual placement bottom)
        // rather than `cursor_y + child_h` so a parallel sibling
        // returning to a smaller page-local y is checked correctly.
        // A short label shares its sibling's stretched row height. Its
        // break requirement is its own content, independent of that height.
        let child_h = if parent.flags.is_table_root() && child_h > page_height_px
            && let Some(text) = lines.filter(|t| t.layout.len() == 1)
        {
            layout.padding.top + layout.border.top + text.layout.height() + layout.padding.bottom + layout.border.bottom
        } else if parent.style.display == taffy::Display::Grid && !parent.flags.is_table_root()
            && child.style.size.height.is_auto() && child_page_y + child_h > page_height_px
            && row_state.as_ref().is_some_and(|rs|rs.crossed_by_recursion)
            && let Some(text) = lines.filter(|t|t.layout.len()==1 && t.layout.inline_boxes().is_empty())
            && layout.padding.top + layout.padding.bottom + layout.border.top + layout.border.bottom == 0.
            && child_page_y + text.layout.height() <= page_height_px
        { text.layout.height() } else { child_h };
        // A completed item may still have an empty stretched tail.
        // Preserve both physical slices. The peer already accounted for
        // the row's continued height, including any line-break expansion.
        if child_h > room && room > 0. && child_page_y >= 0.
            && parent.style.display == taffy::Display::Flex
            && parent.style.flex_wrap == taffy::FlexWrap::NoWrap
            && parent.style.size.height.is_auto() && parent.style.max_size.height.is_auto()
            && child.style.max_size.height.is_auto() && child.style.min_size.height.is_auto()
            && !child.style.margin.top.is_auto() && !child.style.margin.bottom.is_auto()
            && child_h + layout.margin.top + layout.margin.bottom == height
            && matches!(parent.style.flex_direction, taffy::FlexDirection::Row | taffy::FlexDirection::RowReverse)
            && let Some(rs) = row_state.as_ref()
            && rs.crossed_by_recursion && rs.max_end_page == page_index + 1
            && child.style.display == taffy::Display::Block && child.style.size.height.is_auto()
            && matches!(child.style.align_self.or(parent.style.align_items), None | Some(taffy::AlignItems::Stretch))
            && !avoid_inside && !is_multicol && !is_float && !has_transform
            && !break_after_page && !break_before_page && !child.flags.has_sideways_text()
            && layout.border == taffy::Rect::zero() && layout.padding.top + layout.padding.bottom == 0.
            && layout.margin.bottom >= 0. && layout.margin.top >= 0.
            && let Some(item) = single_in_flow(doc,child)
            && !item.style.size.height.into_raw().uses_percentage()
            && item.final_layout.location.y + item.final_layout.size.height <= room
            && rs.max_end_cursor_y > layout.margin.bottom
        {
            let parts = &mut geometry.entry(child_id).or_default().fragments;
            let x = child_x_in_body.as_px();
            let width = child_w.as_px();
            parts.push(Fragment { page_index, x, width, y: child_page_y.as_px(), height: room.as_px() });
            parts.push(Fragment { page_index: rs.max_end_page, x, width, y: 0_f32.as_px(),
                height: (rs.max_end_cursor_y - layout.margin.bottom).as_px() });
            record_subtree_descendants(geometry, doc, child_id, page_index, child_page_y,
                child_x_in_body, depth + 1);
            prev_used_page = Some(used_end.clone());
            continue;
        }
        let displaced_table = child_page_y > 0. && child_h <= page_height_px &&
            child.primary_styles().is_some_and(|s| s.clone_display().inside() ==
                ::style::values::specified::box_::DisplayInside::Table);
        // A preferred break before a column item can keep it with the
        // next row or opening lines. Do not move the pair if the opening
        // group cannot fit even on an empty page.
        let keep_block = parent.style.display == taffy::Display::Block
            && child.style.size.height.is_auto()
            && break_props.break_after == Some(crate::draw_primitives::BreakAfter::Avoid)
            && walk_children.get(pos + 1).and_then(|&id| doc.get_node(id)).is_some_and(|next| {
                let Some(opening) = following_opening(doc, column_styles, next.id, page_height_px,
                    child_page_y + (next.unrounded_layout.location.y - child.unrounded_layout.location.y)) else { return false };
                let group = next.unrounded_layout.location.y - child.unrounded_layout.location.y + opening;
                group <= page_height_px && child_page_y + group > page_height_px
            });
        let keep_next = break_props.break_after == Some(crate::draw_primitives::BreakAfter::Avoid)
            && parent.style.display == taffy::Display::Flex
            && parent.style.flex_direction == taffy::FlexDirection::Column
            && parent.style.flex_wrap == taffy::FlexWrap::NoWrap
            && walk_children.get(pos + 1).and_then(|&id| doc.get_node(id)).is_some_and(|next| {
                if next.style.position == taffy::Position::Absolute { return false; }
                let start = next.unrounded_layout.location.y - child.unrounded_layout.location.y;
                if child_page_y + start + next.unrounded_layout.size.height <= page_height_px
                    || start >= page_height_px { return false; }
                let next_break = column_styles.and_then(|t| t.get(&next.id));
                if next_break.is_some_and(|s| s.break_before == Some(crate::draw_primitives::BreakBefore::Page)) {
                    return false;
                }
                let atomic = next_break.is_some_and(|s|s.break_inside == Some(crate::draw_primitives::BreakInside::Avoid));
                let first = if atomic {
                    next.unrounded_layout.size.height
                } else if next.flags.is_table_root() {
                    next.layout_children.borrow().as_deref().unwrap_or_default().iter()
                        .filter_map(|&id|doc.get_node(id))
                        .map(|n|n.unrounded_layout.location.y+n.unrounded_layout.size.height)
                        .fold(next.unrounded_layout.size.height, f32::min)
                } else if let Some(text) = next.element_data().and_then(|e|e.inline_layout_data.as_deref())
                    && text.layout.len() >= 4
                {
                    let layout = &next.unrounded_layout;
                    layout.padding.top + layout.border.top
                        + text.layout.lines().take(2).map(|l|l.metrics().line_height).sum::<f32>()
                } else { next.unrounded_layout.size.height };
                start + first <= page_height_px && child_page_y + start + first > page_height_px
            });
        if (child_page_y > page_start_y || displaced_table || (initial_page_occupied && page_index == page_in))
            && (keep_block || keep_next || child_page_y + child_h > page_height_px)
        {
            let should_emit = row_state
                .as_mut()
                .map(|rs| rs.emitted_parent_pages.insert(page_index))
                .unwrap_or(true);
            if should_emit {
                geometry
                    .entry(parent_id)
                    .or_default()
                    .fragments
                    .push(Fragment {
                        page_index,
                        x: parent_x_in_body.as_px(),
                        y: page_start_y.as_px(),
                        width: parent_w.as_px(),
                        height: (if is_float { child_page_y } else { cursor_y } - page_start_y).as_px(),
                    });
            }
            // A cut inside the grid's block-start inset consumes only
            // the part that fit. Rebase all tracks against that cut.
            let inset = parent.final_layout.padding.top + parent.final_layout.border.top;
            let carry = if page_index == page_in && children_override.is_none()
                && parent.style.display == taffy::Display::Grid && !parent.flags.is_table_root()
                && inset > 0. && this_top_in_parent == inset
            { (page_start_y + inset - page_height_px).clamp(0.,inset) } else { 0. };
            page_index += 1;
            cursor_y = 0.0;
            page_start_y = 0.0;
            // A continued group paints its leading band before the
            // first resumed atomic child. The band consumes real room.
            let mut start = carry;
            if let Some(band) = repeat.filter(|h| h.id != child_id) {
                let height = band.final_layout.size.height;
                let available = continuation_height.unwrap_or(page_height_px);
                // Preserve the measured separation of the title and its
                // first item. The repeat and the resumed item must both fit.
                let gap = walk_children.iter().filter_map(|&id| doc.get_node(id))
                    .find(|n| n.id != band.id && n.final_layout.size.height > 0.)
                    .map_or(0., |n| (n.final_layout.location.y - band.final_layout.location.y - height).max(0.));
                if start + height + gap + child_h <= available && *remaining_repeat_budget > 0 {
                    let mut copy = PaginationGeometryTable::new();
                    let left = parent_x_in_body + band.final_layout.location.x;
                    copy.entry(band.id).or_default().fragments.push(Fragment {
                        page_index, x: left.as_px(), y: start.as_px(),
                        width: band.final_layout.size.width.as_px(), height: height.as_px(),
                    });
                    record_subtree_descendants(&mut copy,doc,band.id,page_index,start,left,depth+1);
                    if copy.len() <= *remaining_repeat_budget {
                        *remaining_repeat_budget -= copy.len();
                        for (id, item) in copy {
                            let g = geometry.entry(id).or_default();
                            g.is_repeat = true;
                            g.fragments.extend(item.fragments);
                        }
                        start += height + gap;
                    }
                }
            }
            page_taffy_origin = this_top_in_parent - start;
            child_page_y = start;
        }
        initial_page_occupied = false;

        // Child fits the strip (or is an atomic oversized leaf that
        // simply overflows below the page bottom — with a single
        // in-flow child there is no valid interior split point, so
        // the leaf emits whole). Emit its fragment and recurse into
        // descendants on the same page.
        geometry
            .entry(child_id)
            .or_default()
            .fragments
            .push(Fragment {
                page_index,
                x: child_x_in_body.as_px(),
                y: child_page_y.as_px(),
                width: child_w.as_px(),
                height: child_h.as_px(),
            });
        // A cloned wrapper paginates its inner strip. Its descendants
        // need a physical (unsnapped) origin but a strip-relative paint
        // edge, just like place_column_item. The outer loop restores the
        // snapped padding once. Ordinary flow keeps its existing basis.
        let cloned_strip = (break_before_page || after_break) && page_index > page_in
            && depth == 0 && children_override.is_none()
            && column_styles.and_then(|t| t.get(&parent_id))
                .is_some_and(|style| style.clone_decoration == Some(true))
            && initial_taffy_origin == parent.final_layout.padding.top;
        record_subtree_at_origin(
            geometry, doc, child_id, page_index, child_page_y,
            child_x_in_body, depth + 1,
            cloned_strip.then_some(parent.unrounded_layout.padding.top + child_page_y),
            cloned_strip.then_some(initial_taffy_origin),
        );
        // Track the lowest point reached on this page so the
        // overflow / break-before checks above see the full row's
        // bottom for grid / flex parents (parallel siblings update
        // `cursor_y` to `max(cursor_y, child_page_y + child_h)` —
        // the per-row max bottom).
        cursor_y = cursor_y.max(child_page_y + child_h);

        // Honour `break-after: page` after the child fragment lands
        // (and the descendant walk records same-page entries).
        if break_after_page {
            geometry
                .entry(parent_id)
                .or_default()
                .fragments
                .push(Fragment {
                    page_index,
                    x: parent_x_in_body.as_px(),
                    y: page_start_y.as_px(),
                    width: parent_w.as_px(),
                    height: (cursor_y - page_start_y).as_px(),
                });
            page_index += 1;
            cursor_y = 0.0;
            page_start_y = 0.0;
            forced_after = true;
                (origin_pending_target_y, origin_pending_same_row) = (Some(page_start_y), None);
        }
        if !is_float {
            prev_used_page = Some(used_end.clone());
        }
        if let Some(ref mut rs) = row_state {
            if page_index > rs.max_end_page
                || (page_index == rs.max_end_page && cursor_y > rs.max_end_cursor_y)
            {
                rs.max_end_page = page_index;
                rs.max_end_cursor_y = cursor_y;
            }
        }
    }

    // fulgur-ysms: finalize any open row — advance to the max end state
    // reached across all parallel sibling cells.
    if let Some(rs) = row_state.take() {
        page_index = rs.max_end_page;
        cursor_y = rs.max_end_cursor_y;
        if rs.max_end_page > rs.start_page {
            page_start_y = 0.0;
        }
    }

    // At a whole-row break the cell cursor runs from border centre
    // to border centre. Include the outer halves of the two collapsed
    // edges in the continuation's block size. Shared cuts through cells
    // and repeated headers have their own physical extent.
    if page_index > page_in && children_override.is_none() && parent.flags.is_table_root()
        && cursor_y > page_start_y && page_taffy_origin > 0.
        && page_taffy_origin + cursor_y - page_start_y == height
        && let Some(first) = walk_children.iter().filter_map(|&id| doc.get_node(id))
            .find(|cell| cell.final_layout.location.y == page_taffy_origin)
        && let Some(edges) = first.collapsed_borders.as_ref()
        && edges[0].0 > 0.
    {
        let start = first.unrounded_layout.location.y - edges[0].0 * 0.5;
        cursor_y = cursor_y.max(page_start_y + (parent.unrounded_layout.size.height - start).round());
    }

    // At a break in separate border spacing the following row
    // resumes at the sheet origin. Its final outer spacing still
    // belongs to the table even if the previous gap was discarded.
    if page_index > page_in && children_override.is_none() && parent.flags.is_table_root()
        && page_taffy_origin > 0. && cursor_y > page_start_y
        && let Some(style) = parent.primary_styles()
        && walk_children.iter().all(|&id| doc.get_node(id).is_some_and(|c| c.collapsed_borders.is_none()))
    {
        let gap = height - (page_taffy_origin + cursor_y - page_start_y);
        if gap > 0. && gap == style.clone_border_spacing().0.height.px() {
            cursor_y += gap;
        }
    }

    // The child cursor excludes the parent's trailing decorations. When
    // the child resumed, the rebase maps the continuous block end onto
    // the final sheet, including the inner (non-collapsing) end margin.
    // Never add the outer sibling gap here.
    let end_inset = parent.final_layout.padding.bottom + parent.final_layout.border.bottom;
    if page_index > page_in && children_override.is_none()
        && ((!allow_same_row_rebase && parent.style.display == taffy::Display::Block)
            || (parent.style.display == taffy::Display::Grid
                && height - page_taffy_origin == cursor_y - page_start_y + end_inset))
        && parent.style.size.height.is_auto()
        && !parent.flags.is_table_root() && end_inset > 0.
        && (page_taffy_origin > 0. || parent.style.display == taffy::Display::Grid) && cursor_y > page_start_y
    {
        let end = page_start_y + (height - page_taffy_origin);
        if end > cursor_y && end <= page_height_px {
            cursor_y = end;
        }
    }

    // A forced break closes a fragment immediately, but only following
    // content can open the next one. Pass the cursor back to the caller
    // without manufacturing a zero-height continuation for the wrapper.
    if forced_after && cursor_y == 0. {
        return (page_index, cursor_y);
    }

    // Close the parent's fragment for the final page span. Always
    // emit at least one fragment so the parent is represented in
    // geometry — `collect_counter_states` and friends look up nodes
    // by id, and a missing entry would silently bypass the parity
    // gate via the early `counter_ops_by_node ⊄ geometry` check in
    // `render.rs`. Height may be 0 when every child was skipped
    // (whitespace / OOF / running) — that's intentional and
    // matches `fragment_pagination_root`'s zero-height-element path.
    geometry
        .entry(parent_id)
        .or_default()
        .fragments
        .push(Fragment {
            page_index,
            x: parent_x_in_body.as_px(),
            y: page_start_y.as_px(),
            width: parent_w.as_px(),
            height: (cursor_y - page_start_y).as_px(),
        });

    (page_index, cursor_y)
}

/// fulgur-p55h: read per-line `(min_coord, max_coord)` pairs from a
/// node's Parley `inline_layout_data`, if any.
///
/// `min_coord` is the line's top-most Y in the paragraph's local
/// coordinate system; `max_coord` is its bottom-most Y. Both are in
/// CSS pixels and accumulate top-to-bottom across the line vector.
/// Returns an empty vec for non-inline-root nodes (block / text /
/// element with no inline children) so callers can branch on
/// `metrics.len() > 1` to decide between line-aware and block paths.
fn collect_inline_line_metrics(node: &blitz_dom::Node) -> Vec<(f32, f32)> {
    let Some(elem) = node.element_data() else {
        return Vec::new();
    };
    let Some(text_layout) = elem.inline_layout_data.as_deref() else {
        return Vec::new();
    };
    // Selection rectangles round each baseline and may be taller than
    // the line. Slice fractional text at the same logical boundaries
    // that paragraph_lines_for_page consumes, before any paint snapping.
    let layout = &text_layout.layout;
    if fractional_text_lines(node)
        // A negative half-leading expands Parley's selection bounds on
        // either side. Only logical line advances consume fragment space,
        // regardless of whether the paragraph has an anonymous wrapper.
        || (!node.flags.has_sideways_text()
            && layout.inline_boxes().iter().all(|b| b.width == 0. && b.height == 0.)
            && layout.lines().any(|l| l.metrics().leading < 0.))
    {
        let mut top = 0_f64;
        return layout.lines().map(|line| {
            let start = top;
            top += f64::from(line.metrics().line_height);
            (start as f32, top as f32)
        }).collect();
    }
    text_layout
        .layout
        .lines()
        .map(|line| {
            let m = line.metrics();
            (m.min_coord, m.max_coord)
        })
        .collect()
}

// These two properties inherit independently through the DOM, even when
// an ancestor does not establish its own formatting context.
fn paragraph_limits(doc: &BaseDocument, styles: Option<&crate::column_css::ColumnStyleTable>,
    id: usize) -> (usize, usize) {
    let Some(styles) = styles.filter(|t| !t.is_empty()) else { return (2, 2) };
    let (mut orphans, mut widows) = (None, None);
    let mut current = Some(id);
    while let Some(node) = current {
        if let Some(style) = styles.get(&node) {
            orphans = orphans.or(style.orphans);
            widows = widows.or(style.widows);
            if orphans.is_some() && widows.is_some() { break; }
        }
        current = doc.get_node(node).and_then(|n| n.parent);
    }
    (orphans.unwrap_or(2), widows.unwrap_or(2))
}

fn following_opening(doc: &BaseDocument, styles: Option<&crate::column_css::ColumnStyleTable>, id: usize, height: f32, y: f32) -> Option<f32> {
    let next = doc.get_node(id)?;
    if next.style.position == taffy::Position::Absolute || styles.and_then(|t|t.get(&id)).is_some_and(|s|s.break_before == Some(crate::draw_primitives::BreakBefore::Page)) {
        return None;
    }
    if next.flags.is_inline_root() {
        let limits = paragraph_limits(doc, styles, id);
        let lines = collect_inline_line_metrics(next);
        return Some(opening_lines_height(&lines, limits));
    }
    if next.flags.is_table_root() {
        let header = repeating_table_header(doc, id, 1)?;
        let ids = &header.body_cell_ids;
        let top = doc.get_node(*ids.first()?)?.unrounded_layout.location.y;
        return Some(top + rows::first_row_opening(doc, styles, ids, height - top, height - top - y).unwrap_or(header.first_body_lead_px));
    }
    None
}

fn opening_lines_height(lines: &[(f32, f32)], (orphans, _): (usize, usize)) -> f32 {
    if lines.is_empty() { return 0.0; }
    let count = orphans.min(lines.len());
    lines[count - 1].1 - lines[0].0
}

/// fulgur-p55h: split a multi-line inline root across page boundaries
/// at line edges, append one Fragment per page span to the geometry
/// table, and return the updated `(page_index, cursor_y, fragments_emitted)`.
///
/// Walks lines, tracks the first line of the current fragment in
/// `fragment_start_idx`, and splits when the cumulative height in
/// paragraph-local coords would push the bottom past
/// `page_height_px - paragraph_top_in_body`.
///
/// Reserve the inherited orphan limit before starting a paragraph.
/// When possible, back up from the overflow line to leave enough widows.
/// If the two constraints conflict, retain the opening lines first.
/// A fresh page always makes progress even if the limits exceed its capacity.
///
/// Edge case: if the very first line on a fresh page is taller than
/// the page strip, the line is emitted as an oversized fragment (no
/// further mid-line split) — same fallback as the block branch.
#[allow(clippy::too_many_arguments)]
#[cfg(test)]
fn fragment_inline_root(
    geometry: &mut PaginationGeometryTable,
    child_id: usize,
    paragraph_x: f32,
    width: f32,
    initial_cursor_y: f32,
    initial_page_index: u32,
    page_height_px: f32,
    line_metrics: &[(f32, f32)],
) -> (u32, f32, usize) {
    fragment_inline_context(geometry, child_id, paragraph_x, width, initial_cursor_y,
        initial_page_index, page_height_px, line_metrics, false, (2, 2), 0., None)
}

// An atomic inline and its subtree travel with the line that owns it.
// Record the actual break ranges, including widow/orphan backtracking.
// The paragraph painter shifts the whole subtree to the inline baseline.
fn record_inline_atoms(
    geometry: &mut PaginationGeometryTable,
    doc: &BaseDocument,
    paragraph: usize,
    fragment: &Fragment,
    range: std::ops::Range<usize>,
    line_top: f32,
    depth: usize,
) {
    if depth >= crate::MAX_DOM_DEPTH { return; }
    let Some(text) = doc.get_node(paragraph).and_then(|n| n.element_data())
        .and_then(|e| e.inline_layout_data.as_deref()) else { return };
    for index in range {
        let Some(line) = text.layout.get(index) else { continue };
        for item in line.items() {
            let parley::PositionedLayoutItem::InlineBox(atom) = item else { continue };
            let id = atom.id as usize;
            let Some(node) = doc.get_node(id) else { continue };
            let layout = node.final_layout;
            let x = fragment.x.to_f32() + layout.location.x;
            let y = fragment.y.to_f32() + (layout.location.y - line_top);
            geometry.entry(id).or_default().fragments.push(Fragment {
                page_index: fragment.page_index, x: x.as_px(), y: y.as_px(),
                width: layout.size.width.as_px(), height: layout.size.height.as_px(),
            });
            record_subtree_descendants(geometry, doc, id, fragment.page_index, y, x, depth + 1);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn fragment_inline_context(
    geometry: &mut PaginationGeometryTable,
    child_id: usize,
    paragraph_x: f32,
    width: f32,
    initial_cursor_y: f32,
    initial_page_index: u32,
    page_height_px: f32,
    line_metrics: &[(f32, f32)],
    parallel_flex: bool,
    (orphans, widows): (usize, usize),
    first_inset: f32,
    atoms: Option<(&BaseDocument, usize)>,
) -> (u32, f32, usize) {
    if line_metrics.is_empty() {
        return (initial_page_index, initial_cursor_y, 0);
    }

    let mut page_index = initial_page_index;
    let mut paragraph_top_in_body = initial_cursor_y;
    let mut fragment_start_idx: usize = 0;
    let mut emitted = 0usize;
    let total_lines = line_metrics.len();

    for (i, &(_line_top_local, line_bottom_local)) in line_metrics.iter().enumerate() {
        let frag_top_local = line_metrics[fragment_start_idx].0;
        let projected_bottom_in_body = paragraph_top_in_body + (line_bottom_local - frag_top_local);

        let capacity = if page_index == 0 { page_height_px - first_inset } else { page_height_px };
        if projected_bottom_in_body > capacity && i > fragment_start_idx {
            // Back up the last legal break when the final fragment
            // would otherwise contain just one line. A parallel flex
            // item may continue independently of its siblings.
            // Blink prioritizes the opening lines when both constraints
            // cannot hold. On a fresh page, relax them to guarantee progress.
            let minimum = if fragment_start_idx == 0 { orphans } else { orphans.max(widows) };
            let i = if parallel_flex { i } else {
                i.min(total_lines.saturating_sub(widows).max(fragment_start_idx + minimum))
            };
            // codex P1: also refuse to split once the next fragment
            // would land on `MAX_PAGES` — the same bound the oversized-
            // block re-slice loop and the absolute-positioning path
            // enforce. Without this, an attacker-controlled narrow
            // `word-break: break-all` paragraph with pathologically
            // many lines has no cap here (unlike those other paths),
            // and `page_index` — which feeds `implied_page_count`,
            // driving per-page allocation and rendering — can grow
            // unbounded with the line count instead of being clamped.
            let would_exceed_max_pages = page_index + 1 >= crate::MAX_PAGES;
            if would_exceed_max_pages { break; }
            // Normal-flow callers preflight the opening group. Keep it
            // together for other callers that supplied a partial strip.
            if !parallel_flex && paragraph_top_in_body > 0. && i - fragment_start_idx < minimum {
                continue;
            }

            // Lines [fragment_start_idx, i) fit on the current page.
            // Emit them as one fragment, advance to the next page, and
            // start the next fragment at line i.
            let prev_line_bottom = line_metrics[i - 1].1;
            let frag_h = prev_line_bottom - frag_top_local;
            let frag = Fragment {
                page_index,
                x: paragraph_x.as_px(),
                y: paragraph_top_in_body.as_px(),
                width: width.as_px(),
                height: frag_h.as_px(),
            };
            if let Some((doc, depth)) = atoms {
                record_inline_atoms(geometry, doc, child_id, &frag,
                    fragment_start_idx..i, frag_top_local, depth);
            }
            geometry.entry(child_id).or_default().fragments.push(frag);
            emitted += 1;

            page_index += 1;
            paragraph_top_in_body = 0.0;
            fragment_start_idx = i;
        }
    }

    // Final fragment covers lines [fragment_start_idx, end).
    let frag_top_local = line_metrics[fragment_start_idx].0;
    let last_bottom_local = line_metrics.last().expect("non-empty checked above").1;
    let frag_h = last_bottom_local - frag_top_local;
    let frag = Fragment {
        page_index,
        x: paragraph_x.as_px(),
        y: paragraph_top_in_body.as_px(),
        width: width.as_px(),
        height: frag_h.as_px(),
    };
    if emitted > 0 && let Some((doc, depth)) = atoms {
        record_inline_atoms(geometry, doc, child_id, &frag,
            fragment_start_idx..total_lines, frag_top_local, depth);
    }
    geometry.entry(child_id).or_default().fragments.push(frag);
    emitted += 1;

    let cursor_y = paragraph_top_in_body + frag_h;
    (page_index, cursor_y, emitted)
}

/// Per-page state for a named string emitted by `string-set:`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StringSetPageState {
    /// Value at start of page (carried from previous page's `last`).
    pub start: Option<String>,
    /// First value set on this page.
    pub first: Option<String>,
    /// Last value set on this page.
    pub last: Option<String>,
}

/// Per-page state for running element instances of a given name.
#[derive(Debug, Clone, Default)]
pub struct PageRunningState {
    /// Instance IDs of running elements whose source position falls on
    /// this page, in source order.
    pub instance_ids: Vec<usize>,
}

/// fulgur-6tco: walk the geometry table page-by-page to thread
/// `string-set` state across pages.
///
/// For each page index 0..max_page:
///
/// 1. Initialise per-name `start` from the previous page's `last`
///    (the carry).
/// 2. For each node id whose **first** fragment lands on this page,
///    apply its `(name, value)` markers in NodeId order — records
///    `first` (only set once per page per name) and updates `last`
///    plus the carry for subsequent pages.
///
/// Markers fire only on a node's first appearance: when an inline
/// root spans two pages, its second-page fragment does **not** re-
/// emit the marker.
///
/// Source-order assumption: `geometry` is a `BTreeMap<usize, ..>` so
/// iteration is by ascending NodeId. For body's direct children that
/// matches DOM source order, since Blitz allocates ids sequentially
/// during parse. Nested string-set declarations (markers attached to
/// a `<span>` inside a `<p>`) are not in the fragmenter's geometry
/// table today and so are silently dropped — same scope limitation as
/// `fragment_pagination_root` itself.
pub fn collect_string_set_states(
    geometry: &PaginationGeometryTable,
    string_set_by_node: &BTreeMap<usize, Vec<(String, String)>>,
) -> Vec<BTreeMap<String, StringSetPageState>> {
    let max_page = geometry
        .values()
        .flat_map(|g| g.fragments.iter())
        .map(|f| f.page_index)
        .max()
        .map(|m| m + 1)
        .unwrap_or(1);

    // For each page, the list of nodes whose first fragment lands
    // there, in NodeId (≈ source) order.
    let mut nodes_per_page: Vec<Vec<usize>> = vec![Vec::new(); max_page as usize];
    for (&node_id, geom) in geometry {
        if let Some(first_frag) = geom.fragments.first()
            && (first_frag.page_index as usize) < nodes_per_page.len()
        {
            nodes_per_page[first_frag.page_index as usize].push(node_id);
        }
    }

    let mut result: Vec<BTreeMap<String, StringSetPageState>> =
        Vec::with_capacity(nodes_per_page.len());
    let mut carry: BTreeMap<String, String> = BTreeMap::new();

    for nodes in &nodes_per_page {
        let mut page_state: BTreeMap<String, StringSetPageState> = BTreeMap::new();
        for (name, value) in &carry {
            page_state.entry(name.clone()).or_default().start = Some(value.clone());
        }
        for node_id in nodes {
            let Some(entries) = string_set_by_node.get(node_id) else {
                continue;
            };
            for (name, value) in entries {
                let state = page_state.entry(name.clone()).or_default();
                if state.first.is_none() {
                    state.first = Some(value.clone());
                }
                state.last = Some(value.clone());
                carry.insert(name.clone(), value.clone());
            }
        }
        result.push(page_state);
    }

    result
}

/// Walk the geometry table page-by-page and emit the running element
/// instances whose first fragment lands on each page.
///
/// Each `instance_id` is adopted only once — on the page where its
/// node's first fragment lands. This matches the source-order policy
/// the margin-box renderer uses with `resolve_element_policy` to pick
/// the right instance for `first` / `last` / `first-except`.
pub fn collect_running_element_states(
    geometry: &PaginationGeometryTable,
    running_store: &crate::gcpm::running::RunningElementStore,
) -> Vec<BTreeMap<String, PageRunningState>> {
    let max_page = geometry
        .values()
        .flat_map(|g| g.fragments.iter())
        .map(|f| f.page_index)
        .max()
        .map(|m| m + 1)
        .unwrap_or(1);

    let mut result: Vec<BTreeMap<String, PageRunningState>> =
        vec![BTreeMap::new(); max_page as usize];

    for (&node_id, geom) in geometry {
        let Some(first_frag) = geom.fragments.first() else {
            continue;
        };
        let page_idx = first_frag.page_index as usize;
        if page_idx >= result.len() {
            continue;
        }
        let Some(instance_id) = running_store.instance_for_node(node_id) else {
            continue;
        };
        let Some(name) = running_store.name_of(instance_id) else {
            continue;
        };
        result[page_idx]
            .entry(name.to_string())
            .or_default()
            .instance_ids
            .push(instance_id);
    }

    result
}

/// fulgur-s67g Phase 2.3: walk the geometry table page-by-page and
/// replay counter operations in document order, returning the
/// cumulative counter snapshot at the end of each page.
///
/// Same source-order assumption as
/// [`collect_string_set_states`]: the per-node counter ops are
/// applied in the order they appear in the body's children list,
/// approximated by `BTreeMap<NodeId, _>` iteration. Nested counter
/// declarations on descendants of body's direct children are not in
/// the fragmenter's geometry today and are silently dropped — same
/// scope limitation as `fragment_pagination_root` itself.
///
/// These are document counter values, which `@page` margin boxes do not
/// read: they resolve only `page` / `pages` and every other name to 0
/// (see `gcpm::counter::resolve_margin_box_counter`).
pub fn collect_counter_states(
    geometry: &PaginationGeometryTable,
    counter_ops_by_node: &BTreeMap<usize, Vec<crate::gcpm::CounterOp>>,
) -> Vec<BTreeMap<String, i32>> {
    use crate::gcpm::CounterOp;
    use crate::gcpm::counter::CounterState;

    let max_page = geometry
        .values()
        .flat_map(|g| g.fragments.iter())
        .map(|f| f.page_index)
        .max()
        .map(|m| m + 1)
        .unwrap_or(1);

    // For each page, the list of nodes whose first fragment lands
    // there, in NodeId (≈ source) order.
    let mut nodes_per_page: Vec<Vec<usize>> = vec![Vec::new(); max_page as usize];
    for (&node_id, geom) in geometry {
        if let Some(first_frag) = geom.fragments.first()
            && (first_frag.page_index as usize) < nodes_per_page.len()
        {
            nodes_per_page[first_frag.page_index as usize].push(node_id);
        }
    }

    let mut state = CounterState::new();
    let mut result: Vec<BTreeMap<String, i32>> = Vec::with_capacity(nodes_per_page.len());

    for nodes in &nodes_per_page {
        for node_id in nodes {
            let Some(ops) = counter_ops_by_node.get(node_id) else {
                continue;
            };
            for op in ops {
                match op {
                    CounterOp::Reset { name, value } => state.reset(name, *value),
                    CounterOp::Increment { name, value } => state.increment(name, *value),
                    CounterOp::Set { name, value } => state.set(name, *value),
                }
            }
        }
        result.push(state.snapshot());
    }

    result
}

/// fulgur-jkl5: enumerate `position: fixed` elements and emit one
/// fragment per page so downstream rendering can repeat them on every
/// page (Chrome-compatible behaviour for paged media — see WPT
/// fixedpos-* family).
///
/// fulgur-rpvu: wired into the v2 production path. v2's
/// `dispatch_fragment` loop iterates `Fragment`s per (node_id, page),
/// so emitting one Fragment per page for each `position: fixed`
/// element produces the expected per-page repetition naturally. The
/// resulting `PaginationGeometry.is_repeat` is set to `true` so
/// consumers know each fragment carries the *full* content rather
/// than a slice (paragraph-line / block-height slicing must be
/// suppressed for repeat fragments). Both fixed-element paths
/// (v1 and v2) produce equivalent output.
///
/// `total_pages` is the document's resolved page count, typically
/// computed from `PaginationGeometryTable`'s max `page_index + 1` after
/// `run_pass*` has run. `0` is normalised to `1` so even an empty
/// document gets a valid fragment for any fixed element on it.
///
/// The fragment's `(x, y, width, height)` come from each fixed
/// element's existing `final_layout` — same coordinate frame the
/// non-paginated convert path already uses. **This function relies on
/// `blitz_adapter::relayout_position_fixed` (added in fulgur-tbxs,
/// branch `feat/fixedpos-viewport-cb`) having run beforehand** so
/// that `final_layout` reflects viewport-CB resolution rather than
/// the inherited (often wrong) abs-position layout. The fragmenter branch
/// does not yet include `relayout_position_fixed`; once both land on
/// `main` this function picks up the corrected positions automatically.
///
/// The emitted fragments are appended to `geometry` (typically the
/// table returned by `run_pass`) so a single side-table carries both
/// the body-fragmentation geometry and the fixed-element repetition.
/// Convert-side consumers (`convert::positioned.rs`) iterate the
/// node's `Vec<Fragment>` to place one copy of the element per page.
pub fn append_position_fixed_fragments(
    geometry: &mut PaginationGeometryTable,
    doc: &BaseDocument,
    total_pages: u32,
    viewport_w_px: f32,
    viewport_h_px: f32,
) {
    use ::style::properties::longhands::position::computed_value::T as Pos;

    let pages = total_pages.max(1);
    let body_offset_xy = body_origin_in_px(doc);
    let mut fixed_ids: Vec<usize> = Vec::new();
    let root_id = doc.root_element().id;
    walk_for_position_fixed(doc, root_id, &mut fixed_ids, 0);

    // Aggregate budget across all fixed roots and their descendants: each
    // node emits one fragment per page, so the retained total is
    // O((roots + descendants) × pages). `pages` is bounded by MAX_PAGES, but
    // the node axis is not — cap the total to keep the pass bounded on
    // untrusted input (`crate::MAX_SUBTREE_PAGE_FRAGMENTS`).
    let mut emitted: usize = 0;

    for id in fixed_ids {
        let Some(node) = doc.get_node(id) else {
            continue;
        };
        // Re-check style here even though `walk_for_position_fixed`
        // already filtered — guards against nodes whose style was
        // mutated between the walk and this read (defensive only,
        // single-threaded code path).
        let is_fixed = node
            .primary_styles()
            .is_some_and(|s| matches!(s.get_box().clone_position(), Pos::Fixed));
        if !is_fixed {
            continue;
        }
        let layout = node.final_layout;
        let (w, h) = (layout.size.width, layout.size.height);
        // fulgur-a8m5: Taffy's `compute_root_layout` (used by
        // `relayout_position_fixed`) does not resolve `bottom` / `right`
        // insets when the absolute element is the root of a layout
        // subtree — it places the element at (0, 0) regardless. The
        // CSS 2.1 §9.4 viewport CB needs explicit inset resolution
        // here, otherwise WPT fixedpos-001/002/008 render `bottom: 0`
        // fixed elements at the top of every page.
        let (resolved_x, resolved_y) =
            resolve_viewport_cb_location(node, w, h, viewport_w_px, viewport_h_px)
                .unwrap_or((layout.location.x, layout.location.y));
        // Render adds `body_offset_pt.y` to every fragment's y to
        // account for the html→body offset (collapsed margins from
        // in-flow body-direct children, etc.). Fixed elements are
        // viewport-anchored, not body-anchored, so subtract that
        // offset here so the dispatch path produces a viewport-
        // relative y in PDF coordinates. Without this compensation,
        // documents that mix in-flow content with `position: fixed`
        // (WPT fixedpos-008) shift the fixed text by the in-flow
        // div's margin-top.
        let (x, y) = (resolved_x - body_offset_xy.0, resolved_y - body_offset_xy.1);

        let entry = geometry.entry(id).or_default();
        // Replace any prior placements (e.g. if the fixed element was
        // also walked by `fragment_pagination_root` and emitted as a
        // single fragment). Per-page repetition is the canonical
        // representation for fixed content.
        entry.fragments.clear();
        entry.is_repeat = true;
        for page_index in 0..pages {
            if emitted >= crate::MAX_SUBTREE_PAGE_FRAGMENTS {
                break;
            }
            entry.fragments.push(Fragment {
                page_index,
                x: x.as_px(),
                y: y.as_px(),
                width: w.as_px(),
                height: h.as_px(),
            });
            emitted += 1;
        }

        // fulgur-4m16: emit per-page repeated fragments for every
        // in-flow descendant of the fixed root. v2 dispatch is
        // geometry-driven and reads fragments per `node_id`, so a
        // fixed root with a sized block-element child (e.g. WPT
        // fixedpos-009 `<div style="position:fixed; bottom:0; right:0">
        // <div class="pencil" style="width:36px; height:36px;
        // background:black; mask-image:..."></div></div>`) needs an
        // entry for the pencil child or v2 never reaches it. The
        // existing root-only fragment carries inline text rendering
        // (fixedpos-001 / 008 ref pattern) but not block descendants.
        // Always walk the subtree (even once the budget is spent): the walk
        // clears every descendant's entry, which is required because this
        // fixed pass runs a second time after the absolute pass and must not
        // leave stale fragments from the first pass behind (Codex review). The
        // per-node push is itself bounded by the `emitted` budget.
        record_fixed_subtree_descendants(geometry, doc, id, (x, y), pages, &mut emitted);
    }

    // Don't allocate empty entries for nodes without fragments.
    geometry.retain(|_, geom| !geom.fragments.is_empty());
}

/// fulgur-4m16: walk every in-flow descendant of a `position: fixed`
/// root and emit one fragment per page (`is_repeat = true`) at the
/// descendant's offset within the fixed subtree, anchored to the
/// root's already-resolved viewport-CB position.
///
/// Mirrors [`record_subtree_fragments_at_offset`] (used by
/// `append_position_absolute_body_direct_fragments`) except:
///   - fragments repeat on every page instead of landing on a single
///     y-derived page,
///   - the caller passes the root's body-relative stored (x, y) so we
///     don't re-resolve viewport-CB here (the root's `final_layout`
///     can lack end-side inset resolution — see fulgur-a8m5),
///   - body-offset compensation already happened on the caller's `(x, y)`,
///     so descendants just add their subtree offset on top.
///
/// Skips out-of-flow descendants (handled by their own pass) and
/// whitespace-only text nodes (matches fragmenter behavior).
fn record_fixed_subtree_descendants(
    geometry: &mut PaginationGeometryTable,
    doc: &BaseDocument,
    fixed_root_id: usize,
    root_stored_xy: (f32, f32),
    pages: u32,
    emitted: &mut usize,
) {
    use ::style::properties::longhands::position::computed_value::T as Pos;

    #[allow(clippy::too_many_arguments)]
    fn walk(
        geometry: &mut PaginationGeometryTable,
        doc: &BaseDocument,
        node_id: usize,
        offset_in_subtree: (f32, f32),
        root_stored_xy: (f32, f32),
        pages: u32,
        depth: usize,
        emitted: &mut usize,
    ) {
        if depth >= crate::MAX_DOM_DEPTH {
            return;
        }
        let Some(node) = doc.get_node(node_id) else {
            return;
        };
        let stored_x = root_stored_xy.0 + offset_in_subtree.0;
        let stored_y = root_stored_xy.1 + offset_in_subtree.1;
        let w = node.final_layout.size.width;
        let h = node.final_layout.size.height;

        let entry = geometry.entry(node_id).or_default();
        entry.fragments.clear();
        entry.is_repeat = true;
        // Per-page repeat fragments, bounded by the aggregate `emitted` budget
        // (the hard cap on O(descendants × pages)). Use `break`, not `return`,
        // and do not skip zero-area nodes: the walk must visit and clear every
        // descendant (the fixed pass runs twice — before and after the absolute
        // pass — so a later node can hold stale fragments from the first pass),
        // and a zero-size wrapper's fragment can still scope a visible child via
        // transform / opacity dispatch, which reads the wrapper's geometry
        // (Codex review).
        for page_index in 0..pages.max(1) {
            if *emitted >= crate::MAX_SUBTREE_PAGE_FRAGMENTS {
                break;
            }
            entry.fragments.push(Fragment {
                page_index,
                x: stored_x.as_px(),
                y: stored_y.as_px(),
                width: w.as_px(),
                height: h.as_px(),
            });
            *emitted += 1;
        }

        let children: Vec<usize> = {
            let layout_borrow = node.layout_children.borrow();
            if let Some(lc) = layout_borrow.as_deref()
                && !lc.is_empty()
            {
                lc.to_vec()
            } else {
                node.children.clone()
            }
        };
        for child_id in children {
            let Some(child) = doc.get_node(child_id) else {
                continue;
            };
            let is_oof = child.primary_styles().is_some_and(|s| {
                matches!(s.get_box().clone_position(), Pos::Absolute | Pos::Fixed)
            });
            if is_oof {
                continue;
            }
            if crate::blitz_adapter::is_whitespace_only_text_node(child) {
                continue;
            }
            let child_offset = (
                offset_in_subtree.0 + child.final_layout.location.x,
                offset_in_subtree.1 + child.final_layout.location.y,
            );
            walk(
                geometry,
                doc,
                child_id,
                child_offset,
                root_stored_xy,
                pages,
                depth + 1,
                emitted,
            );
        }
    }

    let Some(root) = doc.get_node(fixed_root_id) else {
        return;
    };
    let children: Vec<usize> = {
        let layout_borrow = root.layout_children.borrow();
        if let Some(lc) = layout_borrow.as_deref()
            && !lc.is_empty()
        {
            lc.to_vec()
        } else {
            root.children.clone()
        }
    };
    for child_id in children {
        let Some(child) = doc.get_node(child_id) else {
            continue;
        };
        let is_oof = child
            .primary_styles()
            .is_some_and(|s| matches!(s.get_box().clone_position(), Pos::Absolute | Pos::Fixed));
        if is_oof {
            continue;
        }
        if crate::blitz_adapter::is_whitespace_only_text_node(child) {
            continue;
        }
        let child_offset = (child.final_layout.location.x, child.final_layout.location.y);
        walk(
            geometry,
            doc,
            child_id,
            child_offset,
            root_stored_xy,
            pages,
            1,
            emitted,
        );
    }
}

/// fulgur-a8m5: emit a Fragment for every body-direct
/// `position: absolute` element whose effective containing block falls
/// back to the viewport (when body's box collapses to zero because all
/// of its children are out-of-flow — see CSS 2.1 §10.1.5 and the
/// matching `viewport_size_px` body-zero fallback in
/// `convert::positioned::resolve_cb_for_absolute`).
///
/// `fragment_pagination_root` skips out-of-flow children unconditionally,
/// so without this pass `<body><div style="position:absolute; bottom:0">…</div></body>`
/// never reaches `pagination_geometry` and the v2 dispatch loop drops
/// the element entirely (WPT `fixedpos-00{1,2,8}` ref-side breakage).
///
/// Each visited in-flow node emits fragments for every page intersected
/// by its resolved y range; off-page elements (e.g. `bottom: -100vh` in
/// a single-page document) are dropped because no page can paint them.
pub fn append_position_absolute_body_direct_fragments(
    geometry: &mut PaginationGeometryTable,
    doc: &BaseDocument,
    total_pages: u32,
    viewport_w_px: f32,
    viewport_h_px: f32,
    running_store: Option<&crate::gcpm::running::RunningElementStore>,
) {
    use ::style::properties::longhands::position::computed_value::T as Pos;

    let pages = total_pages.max(1);
    let body_id = match find_body_id(doc) {
        Some(id) => id,
        None => return,
    };
    let body = match doc.get_node(body_id) {
        Some(n) => n,
        None => return,
    };
    // Per CSS 2.1 §10.1.5, the containing block for `position: absolute`
    // children of `<body>` (a static-position element) falls through to
    // the initial containing block (the viewport) regardless of body's
    // own size. The fragmenter unconditionally skips out-of-flow
    // children (`fragment_pagination_root` `continue` for `Pos::Absolute`),
    // so this pass runs for every body-direct abs — not just when body
    // collapses to zero.
    let body_offset_xy = body_origin_in_px(doc);

    // Aggregate budget across all body-direct absolute subtrees: each node is
    // recorded once per intersected page, so many page-spanning absolutes are
    // O(nodes × pages). Cap the retained total (shared with the fixed pass via
    // `crate::MAX_SUBTREE_PAGE_FRAGMENTS`).
    let mut emitted: usize = 0;

    let body_children = body.children.clone();
    let body_has_in_flow_content = body_children.iter().any(|&child_id| {
        let Some(child) = doc.get_node(child_id) else {
            return false;
        };
        if crate::blitz_adapter::is_whitespace_only_text_node(child) {
            return false;
        }
        if running_store.is_some_and(|s| s.instance_for_node(child_id).is_some()) {
            return false;
        }
        !is_out_of_flow_positioned(child) && !crate::blitz_adapter::node_is_floating(child)
    });
    for child_id in body_children {
        let Some(child) = doc.get_node(child_id) else {
            continue;
        };
        let is_abs_only = child
            .primary_styles()
            .is_some_and(|s| matches!(s.get_box().clone_position(), Pos::Absolute));
        if !is_abs_only {
            continue;
        }
        let layout = child.final_layout;
        let (w, h) = (layout.size.width, layout.size.height);
        let (resolved_x, resolved_y) =
            resolve_viewport_cb_location(child, w, h, viewport_w_px, viewport_h_px)
                .unwrap_or((layout.location.x, layout.location.y));
        let page_stride_px = if uses_bottom_without_top(child) {
            viewport_h_px.round()
        } else {
            viewport_h_px
        };

        // Walk the subtree and emit fragments for every page each
        // in-flow node intersects (block, paragraph, anonymous wrapper).
        // Without this the dispatch loop drops descendants whose node_id
        // is not the root abs id (anonymous block wrappers around mixed
        // text/element content — fixedpos-002 / fixedpos-008 ref-side
        // pattern). Out-of-flow descendants are skipped because they
        // are handled by their own pass. The render path adds
        // `body_offset_pt` to every emitted fragment's y, so we pass
        // the body offset down and let the walker subtract it from the
        // stored y while keeping page assignment based on the un-
        // compensated viewport-anchored y.
        record_subtree_fragments_at_offset(
            geometry,
            doc,
            child_id,
            (resolved_x, resolved_y),
            body_offset_xy,
            viewport_h_px,
            page_stride_px,
            pages,
            !body_has_in_flow_content,
            &mut emitted,
        );
    }

    geometry.retain(|_, geom| !geom.fragments.is_empty());
}

/// Walk a body-direct out-of-flow subtree and emit Fragments on every
/// intersected page for each in-flow node (the subtree root + every
/// block / paragraph / anonymous wrapper inside it). Each fragment's
/// body-relative location = the subtree root's resolved viewport-CB
/// location plus the node's accumulated `final_layout.location` offset
/// from that root.
///
/// Skips out-of-flow descendants (their own pass handles them) and
/// whitespace-only text nodes (mirrors `fragment_pagination_root`).
#[allow(clippy::too_many_arguments)]
fn record_subtree_fragments_at_offset(
    geometry: &mut PaginationGeometryTable,
    doc: &BaseDocument,
    subtree_root_id: usize,
    root_xy_for_paging: (f32, f32),
    body_offset: (f32, f32),
    page_h_px: f32,
    page_stride_px: f32,
    total_pages: u32,
    may_extend_pages: bool,
    emitted: &mut usize,
) {
    #[allow(clippy::too_many_arguments)]
    fn walk(
        geometry: &mut PaginationGeometryTable,
        doc: &BaseDocument,
        node_id: usize,
        offset_in_subtree: (f32, f32),
        root_xy_for_paging: (f32, f32),
        body_offset: (f32, f32),
        page_h_px: f32,
        page_stride_px: f32,
        total_pages: u32,
        may_extend_pages: bool,
        // fulgur-xa9q: true once we are at or below an overflow-clipping
        // ancestor (`clips_overflow`: any non-`visible` overflow). Inside such
        // a subtree the "START beyond budget extends" exception is suppressed
        // for descendants, so clipped overflow cannot generate pages
        // (page-background-003 cat box, which is `overflow:clip`). `contain:
        // size` alone is NOT a clip and does not set this boundary.
        containment_boundary: bool,
        // Subtree-offset and border-box size of the nearest positioned
        // ancestor of `node_id` — the containing block that `node_id`'s
        // out-of-flow children resolve their explicit insets against (CSS
        // 2.1 §10.1.4). The body-direct abs at the subtree root is itself
        // positioned, so it overrides these on the first frame.
        cb_anchor: (f32, f32),
        cb_size: (f32, f32),
        paint_shift: (f32, f32),
        depth: usize,
        emitted: &mut usize,
    ) {
        if depth >= crate::MAX_DOM_DEPTH {
            return;
        }
        let Some(node) = doc.get_node(node_id) else {
            return;
        };
        // Prefer `layout_children` so anonymous block wrappers Stylo
        // synthesizes around mixed inline/block content are visited
        // (CSS 2.1 §9.2.1.1 — see `fragment_pagination_root` for the
        // same idiom).
        let children: Vec<usize> = {
            let layout_borrow = node.layout_children.borrow();
            if let Some(lc) = layout_borrow.as_deref()
                && !lc.is_empty()
            {
                lc.to_vec()
            } else {
                node.children.clone()
            }
        };
        // The containing block for THIS node's out-of-flow children is
        // `node` itself when `node` is positioned (non-static), otherwise the
        // inherited nearest-positioned ancestor (`cb_anchor`/`cb_size`). A
        // `position: static` element does not establish a CB, so an abs child
        // beneath it anchors to the same ancestor its static parent does.
        //
        // The CB is the positioned ancestor's *padding box* (CSS 2.1
        // §10.1.4): the anchor backs in by its top/left border and the size
        // drops both borders. `offset_in_subtree` is `node`'s border-box
        // origin, so add the border to reach the padding edge.
        let node_positioned = {
            use ::style::properties::longhands::position::computed_value::T as Pos;
            node.primary_styles()
                .is_some_and(|s| !matches!(s.get_box().clone_position(), Pos::Static))
        };
        let (child_cb_anchor, child_cb_size) = if node_positioned {
            let border = node.final_layout.border;
            (
                (
                    offset_in_subtree.0 + border.left,
                    offset_in_subtree.1 + border.top,
                ),
                (
                    node.final_layout.size.width - border.left - border.right,
                    node.final_layout.size.height - border.top - border.bottom,
                ),
            )
        } else {
            (cb_anchor, cb_size)
        };
        // Page assignment is based on the un-compensated viewport-CB
        // resolved position (the actual paint location). Storage is
        // body-relative because the dispatch path adds `body_offset_pt`
        // back at draw time.
        let final_y_for_paging = root_xy_for_paging.1 + offset_in_subtree.1;
        let stored_x = root_xy_for_paging.0 + offset_in_subtree.0 - body_offset.0;
        let w = node.final_layout.size.width;
        let h = node.final_layout.size.height;
        let is_size_contained = has_contain_size(node);
        let monolithic_adjust: f32 = children
            .iter()
            .filter_map(|child_id| doc.get_node(*child_id))
            .filter(|child| !is_out_of_flow_positioned(child) && has_contain_size(child))
            .map(|child| (child.final_layout.size.height - page_h_px).max(0.0))
            .sum();
        let h_for_paging = (h - monolithic_adjust).max(0.0);
        let mut descendant_total_pages = total_pages;

        if final_y_for_paging.is_finite()
            && h.is_finite()
            && h_for_paging.is_finite()
            && page_h_px > 0.0
            // A transform on a zero-height containing block still paints
            // its absolutely positioned children under that transform.
            && (h_for_paging > 0.0 || (h == 0.0 && !children.is_empty()
                && node.primary_styles().is_some_and(|s| !s.get_box().transform.0.is_empty())))
        {
            // Stylo computes `Nvh` against the viewport snapshot taken
            // at parse time, which can differ from `page_h_px` by a
            // sub-px amount (the @page resolution uses the resolved
            // content area; Stylo's computed `100vh` rounds elsewhere).
            // Without tolerance, `top: 100vh` on a 1-page render
            // becomes `final_y = 971.0` against `page_h_px = 971.34`,
            // which floor()s to page 0 and renders the off-page text
            // on page 1 (WPT fixedpos-008 ref-side). Snap final_y
            // toward integer multiples of page_h before paging.
            let start_ratio = final_y_for_paging / page_h_px;
            let start_round = start_ratio.round();
            // fulgur-xa9q: the Stylo `Nvh` sub-px residual vs `page_h_px` scales
            // with the `vh` MULTIPLE summed into `final_y_for_paging` — Stylo's
            // per-`vh`-unit rounding error is multiplied by the vh count, so a
            // `top:400vh` lands ~1.35px short of `4*page_h` and a `top:500vh`
            // further, regardless of nesting depth. A flat `1e-3` tolerance
            // misses this and mis-pages the element onto the page boundary so
            // its line splits and clips (fixedpos-005 "fifth", fixedpos-008
            // page 6). Scale the tolerance by the rounded page (≈ the vh
            // multiple), capped at 1% of the page (~half a line) so extreme
            // page counts cannot grow the window unbounded. NOTE: depth-scaling
            // was tried and regresses fixedpos-008 — the residual tracks the vh
            // multiple, not nesting depth (Codex review on PR #498).
            let snap_tol = (1e-3 * start_round.abs().max(1.0)).min(0.01);
            let start_is_snapped = (start_ratio - start_round).abs() < snap_tol;
            let snapped_start_ratio = if start_is_snapped {
                start_round
            } else {
                start_ratio
            };
            let bottom_y_for_paging = final_y_for_paging + h_for_paging;
            let bottom_ratio = bottom_y_for_paging / page_h_px;
            let mut last_page_f =
                if bottom_y_for_paging.is_infinite() && bottom_y_for_paging.is_sign_positive() {
                    total_pages.saturating_sub(1) as f32
                } else if (bottom_ratio - bottom_ratio.round()).abs() < 1e-6 {
                    bottom_ratio.round() - 1.0
                } else {
                    bottom_ratio.floor()
                };
            let first_page_f = snapped_start_ratio.floor().max(0.0);
            if is_size_contained {
                last_page_f = first_page_f;
            }
            // fulgur-xa9q: the start snap can advance `first_page_f` onto the
            // next page while `last_page_f` still floors from the UNSNAPPED
            // bottom; for a box shorter than the corrected residual that would
            // make `first_page_f > last_page_f` and drop the fragment entirely
            // (Codex review). A box must appear on at least its (snapped) start
            // page, so never let the last page precede the first.
            last_page_f = last_page_f.max(first_page_f);
            // fulgur-xa9q: an abs whose START is at/beyond the existing in-flow
            // page budget extends the page count even with in-flow content
            // present (Chrome-compatible) — UNLESS it sits inside a containment
            // /clip boundary, where overflow is invisible and must not paginate.
            // A tall abs anchored WITHIN the budget stays clamped (it has an
            // in-budget page to clip onto) so short-flow layouts do not grow.
            let node_may_extend =
                may_extend_pages || (first_page_f >= total_pages as f32 && !containment_boundary);
            if first_page_f.is_finite()
                && last_page_f.is_finite()
                && first_page_f <= last_page_f
                && (node_may_extend || first_page_f < total_pages as f32)
            {
                // fulgur-2m6w: clamp the emitted page index to `MAX_PAGES`,
                // but ONLY on the page-EXTENSION path. `first_page_f` /
                // `last_page_f` derive from the abs element's viewport-CB
                // resolved Y, which is attacker-controlled CSS
                // (`position:absolute; top:99999999px`). When the element
                // extends the page count (`node_may_extend`) an unclamped
                // value lands at page ~10^5, `descendant_total_pages`
                // propagates that to `implied_page_count`, and `render_v2`
                // allocates + renders every intervening page — the same
                // small-input DoS the body-direct slice cap blocks. This
                // `walk` runs for the abs root AND nested abs descendants,
                // so one clamp bounds both.
                //
                // The NON-extending branch is already bounded by
                // `total_pages` (the in-flow page count, itself capped /
                // input-proportional), so it must stay UNCLAMPED: clamping
                // `first_page` while `last_page` keeps `min(.., total_pages-1)`
                // would emit a spurious fragment run from `MAX_PAGES` through
                // the real (in-budget) page when `total_pages > MAX_PAGES`
                // from many ordinary in-flow pages (Codex review on PR #501).
                let (first_page, last_page) = if node_may_extend {
                    (
                        (first_page_f as u32).min(crate::MAX_PAGES),
                        (last_page_f as u32).min(crate::MAX_PAGES),
                    )
                } else {
                    (
                        first_page_f as u32,
                        (last_page_f as u32).min(total_pages.saturating_sub(1)),
                    )
                };
                // fulgur-xa9q: page ASSIGNMENT snaps the start ratio to the page
                // grid (`first_page_f` via `snapped_start_ratio`), but the stored
                // Y must use the SAME snapped origin. Otherwise a `top: 100vh`
                // abs lands ~1px off the in-flow fragmenter's exact page-top
                // placement (the Stylo `100vh` vs `page_h_px` sub-px residual),
                // producing the fixedpos-005/006/008 page-2 pixel diff once the
                // page count matches. Snap only the paging origin, and only for
                // top-anchored subtrees (`page_stride_px == page_h_px`); the
                // bottom-only repeat idiom uses a rounded stride and must keep
                // its raw origin.
                let paging_origin_y = if page_stride_px == page_h_px && start_is_snapped {
                    snapped_start_ratio * page_h_px
                } else {
                    final_y_for_paging
                };
                let entry = geometry.entry(node_id).or_default();
                entry.fragments.clear();
                entry.is_repeat = false;
                for page_index in first_page..=last_page {
                    // Aggregate budget: each node emits one fragment per
                    // intersected page, so a subtree of many page-spanning
                    // absolutes is O(nodes × pages). Stop past the cap
                    // (`crate::MAX_SUBTREE_PAGE_FRAGMENTS`) — shared with the
                    // fixed pass. Use `break`, not `return`: the walk must keep
                    // visiting (and clearing) the rest of the subtree so no
                    // stale fragments survive from an earlier pass (Codex
                    // review).
                    if *emitted >= crate::MAX_SUBTREE_PAGE_FRAGMENTS {
                        break;
                    }
                    let is_monolithic_continuation =
                        monolithic_adjust > 0.0 && page_index > first_page;
                    let stored_y = if is_monolithic_continuation {
                        -body_offset.1
                    } else {
                        paging_origin_y - (page_index as f32) * page_stride_px - body_offset.1
                    };
                    let stored_h = if is_monolithic_continuation {
                        let consumed = (page_index - first_page) as f32 * page_h_px;
                        (h_for_paging - consumed).clamp(0.0, page_h_px)
                    } else {
                        h
                    };
                    // Explicit insets re-resolved above bypass Taffy's snapped
                    // location. Snap the final paint origin in page space,
                    // leaving the fractional containing block for descendants.
                    let (stored_x, stored_y) = if is_out_of_flow_positioned(node) {
                        ((stored_x + body_offset.0 + paint_shift.0 + 0.5).floor() - body_offset.0,
                         (stored_y + body_offset.1 + paint_shift.1 + 0.5).floor() - body_offset.1)
                    } else {
                        (stored_x, stored_y)
                    };
                    entry.fragments.push(Fragment {
                        page_index,
                        x: stored_x.as_px(),
                        y: stored_y.as_px(),
                        width: w.as_px(),
                        height: stored_h.as_px(),
                    });
                    *emitted += 1;
                }
                descendant_total_pages = descendant_total_pages.max(last_page.saturating_add(1));
            }
        }

        let paint_shift = if !children.is_empty() && node.starts_local_grid() {
            let snap = |v: f32, delta: f32| (v + delta + 0.5).floor() - v;
            (snap(stored_x + body_offset.0, paint_shift.0), snap(final_y_for_paging, paint_shift.1))
        } else {
            paint_shift
        };
        let mut monolithic_y_adjust = 0.0;
        for child_id in children {
            let Some(child) = doc.get_node(child_id) else {
                continue;
            };
            // Out-of-flow descendants:
            //   - `position: fixed` is a repeat element handled by
            //     `append_position_fixed_fragments`; skip it here so it
            //     does not contribute to extent (it would otherwise be
            //     double-counted).
            //   - `position: absolute` (fulgur-puml #1): a nested abs's
            //     height/offset must still drive the page count. Resolve
            //     its location against ITS containing block (the nearest
            //     positioned ancestor = the current `node`'s box) via
            //     `resolve_viewport_cb_location`, fold that CB-relative
            //     (x, y) into the accumulated `offset_in_subtree`, and
            //     recurse. `root_xy_for_paging` stays the body-direct
            //     abs root anchor; viewport-relative (`vh`) insets are
            //     CB-independent, so the CB dims only affect percentage
            //     insets.
            {
                use ::style::properties::longhands::position::computed_value::T as Pos;
                match child.primary_styles().map(|s| s.get_box().clone_position()) {
                    // Fixed is handled by its own pass; skip here.
                    Some(Pos::Fixed) => continue,
                    Some(Pos::Absolute) => {
                        let (child_w, child_h) = (
                            child.final_layout.size.width,
                            child.final_layout.size.height,
                        );
                        // Resolve against the nearest positioned ancestor's
                        // padding box (`child_cb_*`), NOT the immediate DOM
                        // parent — a `position: static` parent does not
                        // establish a CB (CSS 2.1 §10.1.4).
                        let (rel_x, rel_y) = resolve_viewport_cb_location(
                            child,
                            child_w,
                            child_h,
                            child_cb_size.0,
                            child_cb_size.1,
                        )
                        .unwrap_or((child.final_layout.location.x, child.final_layout.location.y));
                        // Per-axis anchor: an explicit inset is relative to the
                        // CB origin (`child_cb_anchor`); an `auto` inset keeps
                        // the static position, i.e. the flow offset relative to
                        // the immediate parent (`offset_in_subtree`). For a
                        // directly-nested abs the immediate parent IS the
                        // positioned ancestor, so both bases coincide and this
                        // is a no-op; they diverge only across a static
                        // intermediate.
                        let (explicit_x, explicit_y) = explicit_inset_axes(child);
                        let base_x = if explicit_x {
                            child_cb_anchor.0
                        } else {
                            offset_in_subtree.0
                        };
                        let base_y = if explicit_y {
                            child_cb_anchor.1
                        } else {
                            offset_in_subtree.1
                        };
                        let nested_offset = (base_x + rel_x, base_y + rel_y);
                        walk(
                            geometry,
                            doc,
                            child_id,
                            nested_offset,
                            root_xy_for_paging,
                            body_offset,
                            page_h_px,
                            page_stride_px,
                            descendant_total_pages,
                            may_extend_pages,
                            containment_boundary || clips_overflow(node),
                            child_cb_anchor,
                            child_cb_size,
                            paint_shift,
                            depth + 1,
                            emitted,
                        );
                        continue;
                    }
                    // In-flow (or unstyled): fall through to the normal path below.
                    _ => {}
                }
            }
            // Skip whitespace-only text (matches fragmenter).
            if crate::blitz_adapter::is_whitespace_only_text_node(child) {
                continue;
            }
            let child_offset = (
                offset_in_subtree.0 + child.final_layout.location.x,
                offset_in_subtree.1 + child.final_layout.location.y - monolithic_y_adjust,
            );
            walk(
                geometry,
                doc,
                child_id,
                child_offset,
                root_xy_for_paging,
                body_offset,
                page_h_px,
                page_stride_px,
                descendant_total_pages,
                may_extend_pages,
                containment_boundary || clips_overflow(node),
                child_cb_anchor,
                child_cb_size,
                paint_shift,
                depth + 1,
                emitted,
            );
            if has_contain_size(child) {
                monolithic_y_adjust += (child.final_layout.size.height - page_h_px).max(0.0);
            }
        }
    }

    walk(
        geometry,
        doc,
        subtree_root_id,
        (0.0, 0.0),
        root_xy_for_paging,
        body_offset,
        page_h_px,
        page_stride_px,
        total_pages,
        may_extend_pages,
        // fulgur-xa9q: the subtree root starts outside any containment boundary.
        false,
        // Initial CB: the subtree root is the body-direct abs (positioned),
        // so it overrides these on the first frame — seed with the root's own
        // anchor/size for correctness if that ever changes.
        (0.0, 0.0),
        (0.0, 0.0),
        (0.0, 0.0),
        0,
        emitted,
    );
}

/// Which axes of an out-of-flow element carry an explicit (length /
/// percentage) inset, as `(x, y)`. An explicit inset is resolved against the
/// containing block; an `auto` inset falls back to the static (flow) position.
/// Mirrors the per-axis idiom in [`resolve_viewport_cb_location`].
fn explicit_inset_axes(node: &blitz_dom::Node) -> (bool, bool) {
    use ::style::values::generics::position::GenericInset;

    fn is_length_percentage(inset: &::style::values::computed::position::Inset) -> bool {
        matches!(inset, GenericInset::LengthPercentage(_))
    }

    let Some(styles) = node.primary_styles() else {
        return (false, false);
    };
    let pos = styles.get_position();
    (
        is_length_percentage(&pos.left) || is_length_percentage(&pos.right),
        is_length_percentage(&pos.top) || is_length_percentage(&pos.bottom),
    )
}

fn is_out_of_flow_positioned(node: &blitz_dom::Node) -> bool {
    use ::style::properties::longhands::position::computed_value::T as Pos;

    node.primary_styles()
        .is_some_and(|s| matches!(s.get_box().clone_position(), Pos::Absolute | Pos::Fixed))
}

fn has_contain_size(node: &blitz_dom::Node) -> bool {
    node.primary_styles().is_some_and(|s| {
        s.get_box()
            .clone_contain()
            .contains(::style::values::computed::box_::Contain::SIZE)
    })
}

/// Whether `node` establishes a clip context that hides its overflowing
/// descendants from painting — used as the page-extension boundary
/// (fulgur-xa9q): a descendant whose paint overflow is clipped here cannot
/// generate pages even when it lands past the in-flow budget.
///
/// Two conditions, both required:
///   1. `overflow` is not `visible` on some axis (`hidden`/`clip`/`scroll`/
///      `auto` all clip; mirrors `convert::style::overflow`).
///   2. the box actually establishes a clip context — a block-level box or an
///      atomic inline / BFC root. A non-replaced `display: inline` box ignores
///      `overflow` and the renderer pushes no clip scope for it, so an inline
///      wrapper like `<span style="overflow:hidden">` must NOT act as a
///      boundary (Codex review on PR #498).
///
/// NOTE: `contain: size` is deliberately NOT treated as a clip — it sizes the
/// box without its contents but leaves overflow visible, so a
/// `contain:size; overflow:visible` box must still let descendants extend.
fn clips_overflow(node: &blitz_dom::Node) -> bool {
    use ::style::values::computed::Overflow as Ov;
    use ::style::values::specified::box_::{DisplayInside, DisplayOutside};
    node.primary_styles().is_some_and(|s| {
        let clips = s.clone_overflow_x() != Ov::Visible || s.clone_overflow_y() != Ov::Visible;
        if !clips {
            return false;
        }
        let display = s.clone_display();
        display.outside() == DisplayOutside::Block || display.inside() != DisplayInside::Flow
    })
}

/// CSS-px (x, y) of `<body>`'s top-left in its containing block (html).
/// Mirrors `convert::extract_body_offset_pt` but stays in CSS px so
/// pagination_layout doesn't need to round-trip through pt. The render
/// path adds `drawables.body_offset_pt` to every fragment's y when
/// dispatching, so viewport-anchored fragments must subtract this
/// offset to keep the dispatched y page-relative.
fn body_origin_in_px(doc: &BaseDocument) -> (f32, f32) {
    let Some(body_id) = find_body_id(doc) else {
        return (0.0, 0.0);
    };
    let Some(body) = doc.get_node(body_id) else {
        return (0.0, 0.0);
    };
    (body.final_layout.location.x, body.final_layout.location.y)
}

/// Resolve a viewport-CB-anchored absolute/fixed element's CSS px
/// (x, y) using its computed `top` / `left` / `right` / `bottom`
/// insets. Mirrors CSS 2.1 §10.3.7 / §10.6.4 over-constrained
/// resolution: start-side (top / left) wins when both sides are set,
/// end-side (bottom / right) only fires when the start-side is `auto`.
///
/// Returns `None` when no inset is set on either axis (caller should
/// keep Taffy's `final_layout.location` as the static-position
/// fallback).
fn resolve_viewport_cb_location(
    node: &blitz_dom::Node,
    el_w_px: f32,
    el_h_px: f32,
    cb_w_px: f32,
    cb_h_px: f32,
) -> Option<(f32, f32)> {
    use ::style::values::computed::Length;
    use ::style::values::generics::position::GenericInset;

    fn resolve(inset: &::style::values::computed::position::Inset, basis_px: f32) -> Option<f32> {
        match inset {
            GenericInset::LengthPercentage(lp) => Some(lp.resolve(Length::new(basis_px)).px()),
            _ => None,
        }
    }

    let styles = node.primary_styles()?;
    let pos = styles.get_position();
    let left = resolve(&pos.left, cb_w_px);
    let top = resolve(&pos.top, cb_h_px);
    let right = resolve(&pos.right, cb_w_px);
    let bottom = resolve(&pos.bottom, cb_h_px);
    if left.is_none() && top.is_none() && right.is_none() && bottom.is_none() {
        return None;
    }
    // Per-axis resolution: when both insets on an axis are `auto`, fall
    // back to Taffy's static position (`final_layout.location`). Caller
    // unwraps the returned tuple against that fallback, so we surface
    // only the axes that have an explicit inset.
    // End-side (right / bottom) anchoring positions the element's *margin
    // box* edge against the CB edge, so the border-box origin must back off
    // by the used end-side margin (CSS 2.1 §10.3.7 / §10.6.4). Taffy resolves
    // these into `final_layout.margin`; without subtracting them an abs with
    // `bottom:0; margin-bottom:2em` collapses onto `bottom:0`. This is a
    // distinct end-side-margin bug from nested-abs pagination — see the
    // `abs_bottom_margin_offsets_above_sibling` regression test. NOTE: this
    // helper resolves `position: fixed` elements too (all three callers), so
    // the margin term corrects fixed end-anchoring as well as abs. The margin
    // is subtracted unrounded between the two rounded terms; fixedpos-004's
    // pixel-exact reftest is the validator for this rounding choice.
    let margin = node.final_layout.margin;
    let x = if let Some(l) = left {
        l
    } else if let Some(r) = right {
        // To mirror Taffy's internal end-side layout, collapse viewport
        // edge before subtracting element width.
        (cb_w_px - r).round() - margin.right - el_w_px.round()
    } else {
        node.final_layout.location.x
    };
    let y = if let Some(t) = top {
        t
    } else if let Some(b) = bottom {
        // Same order as the in-tree flow for `bottom: 0` style anchors:
        // first round viewport location, then subtract rounded element
        // height. This keeps fixed/abs reference paths aligned to one
        // px boundary when cb height / element size are sub-pixel.
        (cb_h_px - b).round() - margin.bottom - el_h_px.round()
    } else {
        node.final_layout.location.y
    };
    Some((x, y))
}

fn uses_bottom_without_top(node: &blitz_dom::Node) -> bool {
    use ::style::values::generics::position::GenericInset;

    fn is_length_percentage(inset: &::style::values::computed::position::Inset) -> bool {
        matches!(inset, GenericInset::LengthPercentage(_))
    }

    let Some(styles) = node.primary_styles() else {
        return false;
    };
    let pos = styles.get_position();
    !is_length_percentage(&pos.top) && is_length_percentage(&pos.bottom)
}

/// Recursive walker that collects every node id whose computed
/// `position` is `fixed`. Mirrors the helper of the same shape in
/// `blitz_adapter::relayout_position_fixed`. Visits raw `node.children`
/// rather than `layout_children` because the latter may be invalidated
/// by the time this runs, and pseudo-elements (`::before` / `::after`)
/// live in `node.before` / `node.after` outside the children vec.
///
/// Used by [`append_position_fixed_fragments`].
fn walk_for_position_fixed(doc: &BaseDocument, node_id: usize, out: &mut Vec<usize>, depth: usize) {
    use ::style::properties::longhands::position::computed_value::T as Pos;

    if depth >= crate::MAX_DOM_DEPTH {
        return;
    }
    let Some(node) = doc.get_node(node_id) else {
        return;
    };
    let is_fixed = node
        .primary_styles()
        .is_some_and(|s| matches!(s.get_box().clone_position(), Pos::Fixed));
    if is_fixed {
        out.push(node_id);
    }
    for &child_id in &node.children {
        walk_for_position_fixed(doc, child_id, out, depth + 1);
    }
    // Pseudo-elements: a `::before { position: fixed }` would
    // otherwise be missed by the children-only walk. The `before` /
    // `after` slots live directly on `Node`, not on `ElementData`.
    if let Some(pseudo_id) = node.before {
        walk_for_position_fixed(doc, pseudo_id, out, depth + 1);
    }
    if let Some(pseudo_id) = node.after {
        walk_for_position_fixed(doc, pseudo_id, out, depth + 1);
    }
}

/// fulgur-jkl5: total page count implied by a geometry table.
///
/// Returns `max(page_index) + 1` if the table has any fragments, else
/// `1` (at least one page is always implied).
pub fn implied_page_count(geometry: &PaginationGeometryTable) -> u32 {
    geometry
        .values()
        .flat_map(|g| g.fragments.iter())
        .map(|f| f.page_index)
        .max()
        .map(|m| m + 1)
        .unwrap_or(1)
}

/// Locate the `<body>` element id by walking the html root's children.
///
/// Prefers the first child whose tag name is `body`. Falls back to
/// `None` when the document has no `<body>` (e.g. fragments parsed
/// outside a normal document context). Spec-pure HTML5 parsing always
/// synthesizes a `<body>`, but tests and library callers can pass
/// arbitrary fragments so we do not rely on its presence.
fn find_body_id(doc: &BaseDocument) -> Option<usize> {
    let root_id = doc.root_element().id;
    let root = doc.get_node(root_id)?;
    for child_id in &root.children {
        let Some(child) = doc.get_node(*child_id) else {
            continue;
        };
        if let Some(elem) = child.element_data()
            && elem.name.local.as_ref() == "body"
        {
            return Some(*child_id);
        }
    }
    None
}

// ── Trait delegation to BaseDocument (mirrors multicol_layout) ────────────
//
// These trait impls are not exercised by the current measurement-only
// `fragment_pagination_root` walk — they are scaffolding for the next
// iteration that will call `taffy::compute_root_layout(self, body_id, ...)`
// to drive the fragmenter through Taffy's normal dispatch. Keeping the
// shapes here so the upgrade is a localized change.

impl TraversePartialTree for PaginationLayoutTree<'_> {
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

impl TraverseTree for PaginationLayoutTree<'_> {}

impl CacheTree for PaginationLayoutTree<'_> {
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

impl LayoutPartialTree for PaginationLayoutTree<'_> {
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
        if Some(usize::from(node_id)) == self.body_id {
            return compute_pagination_layout(self, node_id, inputs);
        }
        // Everything else delegates to BaseDocument's normal dispatch.
        self.doc.compute_child_layout(node_id, inputs)
    }
}

impl RoundTree for PaginationLayoutTree<'_> {
    fn get_unrounded_layout(&self, node_id: NodeId) -> taffy::Layout {
        self.doc.get_unrounded_layout(node_id)
    }

    fn set_final_layout(&mut self, node_id: NodeId, layout: &taffy::Layout) {
        self.doc.set_final_layout(node_id, layout);
    }
}

/// Custom layout dispatch for the body (the fragmenter's fragmentation root).
///
/// Mirrors the structure of [`crate::multicol_layout::compute_multicol_layout`]:
/// the wrapper's `compute_child_layout` fires for body, delegates the
/// real layout to `BaseDocument` (so children's `final_layout` is
/// populated correctly), then post-walks body's direct children and
/// records fragments in the geometry side-table.
///
/// In the next iteration this is where per-strip available_space
/// constraint and child-by-child re-layout will live. For the current
/// fragmenter it's a thin shim that proves the dispatch path works.
fn compute_pagination_layout(
    tree: &mut PaginationLayoutTree<'_>,
    body_id: NodeId,
    inputs: taffy::tree::LayoutInput,
) -> taffy::LayoutOutput {
    // Delegate the actual layout work to BaseDocument so children get
    // their normal natural sizes. The output is body's full natural
    // height — that height is what `convert::dom_to_drawables` already
    // expects to read from `final_layout`.
    let output = tree.doc.compute_child_layout(body_id, inputs);

    // Now post-walk to populate the geometry side-table. We can't reuse
    // `fragment_pagination_root` directly because it returns a fragment
    // count; the dispatch path doesn't need that, so we inline the same
    // walk and discard the count.
    let _emitted = tree.fragment_pagination_root();

    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blitz_adapter;
    use std::ops::DerefMut;
    use std::sync::Arc;

    /// Parse helper for the fragmenter's tests.
    ///
    /// We deliberately don't accept a viewport height: `blitz_adapter::parse`
    /// uses a hardcoded viewport_h internally, and the fragmenter's strip slicing
    /// is driven by the `page_height_px` argument to `run_pass` rather than
    /// by the viewport. The fixtures pass viewport_w only.
    fn parse(html: &str, viewport_w: f32) -> blitz_html::HtmlDocument {
        let fonts: Vec<Arc<Vec<u8>>> = Vec::new();
        let mut doc = blitz_adapter::parse(html, viewport_w, &fonts);
        blitz_adapter::resolve(&mut doc);
        doc
    }

    #[test]
    fn empty_document_emits_only_body_fragment() {
        let mut doc = parse("<html><body></body></html>", 600.0);
        let table = run_pass(&mut doc, 800.0);
        // Phase 2.3 fix: body itself is now recorded so its own
        // counter / string-set / bookmark ops are visible to the
        // parity walks. Empty body → just the body fragment.
        assert_eq!(table.len(), 1, "expected only body fragment, got {table:?}");
    }

    #[test]
    fn html_only_input_still_paginates_synthesized_body() {
        // html5ever synthesizes `<body>` for any HTML input, so
        // `find_body_id` always succeeds in the parse pipeline. The
        // synthesized body has no children — the geometry table
        // still contains the body fragment itself (Phase 2.3 fix)
        // but no child entries.
        let mut doc = parse("<html></html>", 600.0);
        let tree = PaginationLayoutTree::new(&mut doc, 800.0);
        assert!(tree.body_id.is_some(), "html5ever should synthesize a body");
        let table = run_pass(&mut doc, 800.0);
        assert_eq!(table.len(), 1, "expected only body fragment, got {table:?}");
    }

    /// fulgur-s67g Phase 2.5: nested descendants must be recorded
    /// in the geometry table on the same page as their ancestor, so
    /// bookmark / counter / string-set markers attached to deeply
    /// nested DOM elements participate in parity assertions.
    #[test]
    fn nested_descendants_inherit_parent_page() {
        let html = r#"
            <html><body>
              <div style="height: 600px">
                <h2 style="height: 30px">Section 1</h2>
              </div>
              <div style="height: 600px">
                <h2 style="height: 30px">Section 2</h2>
              </div>
            </body></html>
        "#;
        let mut doc = parse(html, 600.0);
        let table = run_pass(&mut doc, 800.0);

        // Two outer divs split across two pages (600 + 600 > 800),
        // each carrying a nested h2. Geometry should contain both
        // outer divs AND both inner h2s — four entries total — with
        // the h2 sharing its parent's page_index.
        assert!(
            table.len() >= 4,
            "expected at least 4 entries (2 divs + 2 h2s), got {}",
            table.len(),
        );
        let h2_pages: Vec<u32> = table
            .values()
            .filter(|g| {
                g.fragments
                    .iter()
                    .any(|f| (f.height.to_f32() - 30.0).abs() < 0.5)
            })
            .map(|g| g.fragments[0].page_index)
            .collect();
        assert_eq!(h2_pages.len(), 2, "expected 2 h2 entries, got {h2_pages:?}");
        // Pages of the h2s should match those of their containing divs:
        // first div on page 0 → first h2 on page 0; second div on page
        // 1 → second h2 on page 1.
        assert_eq!(h2_pages, vec![0, 1]);
    }

    /// fulgur-2map.5: directly exercise `fragment_block_subtree`'s
    /// `depth >= MAX_DOM_DEPTH` guard (pagination_layout.rs ~1539-1557).
    ///
    /// The guard is the FIRST statement of the function, so calling it
    /// with `depth = crate::MAX_DOM_DEPTH` trips the bail immediately —
    /// no deep HTML and no big-stack thread required (the prior
    /// render_smoke coverage needed a 600-deep `<div>` chain plus a
    /// 256 MB stack just to recurse far enough to reach this arm). This
    /// also tracks the constant itself: if `MAX_DOM_DEPTH` ever changes,
    /// the test still enters the guard at exactly the limit.
    #[test]
    fn fragment_block_subtree_at_depth_limit_bails_with_whole_fragment() {
        let doc = parse(
            r#"<html><body style="margin:0"><div id="d" style="height:50px"></div></body></html>"#,
            600.0,
        );
        let parent_id = find_by_id(&doc, "d").expect("div#d should exist");
        // The bail copies this node's laid-out height into the fragment.
        let node_h = doc
            .get_node(parent_id)
            .expect("div node")
            .final_layout
            .size
            .height;
        assert!(
            (node_h - 50.0).abs() < 1.0,
            "div should lay out ~50px tall, got {node_h}"
        );

        let mut geom = PaginationGeometryTable::new();
        let mut remaining_repeat_budget = crate::MAX_SUBTREE_PAGE_FRAGMENTS;
        let (page_out, cursor_out) = fragment_block_subtree(
            &mut geom,
            &doc, // &BaseDocument via deref coercion
            None, // column_styles
            None, // used_page_names
            parent_id,
            600.0,                // parent_w
            0.0,                  // parent_x_in_body
            0,                    // page_in
            0.0,                  // cursor_in
            800.0,                // page_height_px
            crate::MAX_DOM_DEPTH, // depth → trips the guard immediately
            false,
            None, &mut remaining_repeat_budget,
        );

        // The bail pushes exactly ONE whole fragment for parent_id at its
        // entry coordinates, then returns (page_in, cursor_in + height).
        let entry = geom
            .get(&parent_id)
            .expect("bail must emit a geometry entry for parent_id");
        // Hot-path-bind `.len()` so the assert message doesn't introduce a
        // failure-only region that codecov marks uncovered (see the P1c
        // assert-arg artifact note in CLAUDE.md / units migration memory).
        let n_frags = entry.fragments.len();
        assert_eq!(
            n_frags, 1,
            "bail emits a single whole fragment, got {n_frags}"
        );
        let frag = &entry.fragments[0];
        assert_eq!(frag.page_index, 0, "fragment stays on the entry page");
        let fx = frag.x.to_f32();
        assert_eq!(fx, 0.0, "fragment x == parent_x_in_body, got {fx}");
        let fy = frag.y.to_f32();
        assert_eq!(fy, 0.0, "fragment y == cursor_in, got {fy}");
        let fw = frag.width.to_f32();
        assert_eq!(fw, 600.0, "fragment width == parent_w, got {fw}");
        let fh = frag.height.to_f32();
        assert!(
            (fh - node_h).abs() < 1.0,
            "fragment height == node layout height: {fh} vs {node_h}"
        );

        assert_eq!(page_out, 0, "bail returns the entry page unchanged");
        assert!(
            (cursor_out - node_h).abs() < 1.0,
            "cursor advances by the node height: {cursor_out} vs {node_h}"
        );
        assert_eq!(remaining_repeat_budget, crate::MAX_SUBTREE_PAGE_FRAGMENTS);
    }

    #[test]
    fn table_at_depth_limit_uses_whole_fragment_fallback() {
        let doc = parse(
            r#"
                <html><head><style>
                  html, body { margin: 0; padding: 0; }
                  table { margin: 0; border-spacing: 0; }
                  th, td { box-sizing: border-box; height: 20px; padding: 0; }
                </style></head><body>
                  <table id="t">
                    <thead><tr><th id="h">Header</th></tr></thead>
                    <tbody><tr><td>Body</td></tr></tbody>
                  </table>
                </body></html>
            "#,
            200.0,
        );
        let table_id = find_by_id(&doc, "t").unwrap();
        let header_id = find_by_id(&doc, "h").unwrap();
        let table_height = doc.get_node(table_id).unwrap().final_layout.size.height;
        let mut geometry = PaginationGeometryTable::new();
        let mut remaining_repeat_budget = crate::MAX_SUBTREE_PAGE_FRAGMENTS;

        let (page_out, cursor_out) = fragment_block_subtree(
            &mut geometry,
            &doc,
            None,
            None,
            table_id,
            200.0,
            0.0,
            0,
            0.0,
            100.0,
            crate::MAX_DOM_DEPTH,
            false,
            None, &mut remaining_repeat_budget,
        );

        assert_eq!(page_out, 0);
        assert!((cursor_out - table_height).abs() < 0.5);
        assert_eq!(geometry[&table_id].fragments.len(), 1);
        assert!(!geometry.contains_key(&header_id));
        assert_eq!(remaining_repeat_budget, crate::MAX_SUBTREE_PAGE_FRAGMENTS);
    }

    #[test]
    fn three_short_blocks_fit_one_page() {
        // Each block is 200px tall; page is 800px → all three fit on
        // page 0.
        let html = r#"
            <html><body>
              <div style="height: 200px"></div>
              <div style="height: 200px"></div>
              <div style="height: 200px"></div>
            </body></html>
        "#;
        let mut doc = parse(html, 600.0);
        let table = run_pass(&mut doc, 800.0);
        // Phase 2.3 fix: body itself is recorded too, so total = 4
        // (body + 3 child divs). All on page 0.
        assert_eq!(table.len(), 4, "expected 4 entries, got {}", table.len());
        for (id, geom) in &table {
            assert_eq!(
                geom.fragments.len(),
                1,
                "node {id} should have a single fragment"
            );
            assert_eq!(geom.fragments[0].page_index, 0);
        }
    }

    #[test]
    fn oversize_block_run_breaks_to_next_page() {
        // Block 1 is 600px, block 2 is 400px. Page strip is 800px.
        // Block 1 fits on page 0 (cursor 0 → 600). Block 2 starts at
        // y=600, would end at y=1000 > 800 → break to page 1.
        let html = r#"
            <html><body>
              <div style="height: 600px"></div>
              <div style="height: 400px"></div>
            </body></html>
        "#;
        let mut doc = parse(html, 600.0);
        let table = run_pass(&mut doc, 800.0);
        // Phase 2.3 fix: body + 2 children = 3 entries.
        // Body fragment is page 0; children are 0, 1.
        assert_eq!(table.len(), 3);
        let pages: Vec<u32> = table.values().map(|g| g.fragments[0].page_index).collect();
        assert_eq!(
            pages,
            vec![0, 0, 1],
            "body page 0, first child page 0, second child page 1, got {pages:?}"
        );
    }

    /// Find the first element node carrying `id="<id>"`.
    fn find_by_id(doc: &blitz_dom::BaseDocument, id: &str) -> Option<usize> {
        fn walk(doc: &blitz_dom::BaseDocument, node_id: usize, target: &str) -> Option<usize> {
            let node = doc.get_node(node_id)?;
            if let Some(ed) = node.element_data()
                && let Some(attr_id) = ed.attrs().iter().find(|a| a.name.local.as_ref() == "id")
                && attr_id.value.as_str() == target
            {
                return Some(node_id);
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

    /// css-tables-3: "If a table owns multiple `display: table-header-group`
    /// boxes, only the first is treated as a header; the others are treated as
    /// if they had `display: table-row-group`."
    ///
    /// Supersedes `repeating_table_metadata_uses_computed_display_and_full_band`
    /// (PR #710), which asserted that `tbody.repeat` — the *second* header
    /// group here — also contributed a header cell.
    #[test]
    fn repeating_table_metadata_uses_only_the_first_header_group() {
        let doc = parse(
            r#"
                <html><head><style>
                  html, body { margin: 0; padding: 0; }
                  table { border-spacing: 0 6px; width: 120px; }
                  th, td { box-sizing: border-box; height: 20px; padding: 0; }
                  tbody.repeat { display: table-header-group; }
                </style></head><body>
                  <table id="t">
                    <thead>
                      <tr><th id="h1">H1</th></tr>
                      <tr><th id="h1b">H1b</th></tr>
                    </thead>
                    <tbody class="repeat"><tr><td id="h2">H2</td></tr></tbody>
                    <tbody><tr><td id="b1">B1</td></tr></tbody>
                    <tfoot><tr><td id="foot">Foot</td></tr></tfoot>
                  </table>
                </body></html>
            "#,
            200.0,
        );
        let table_id = find_by_id(&doc, "t").unwrap();
        let h1 = find_by_id(&doc, "h1").unwrap();
        let h1b = find_by_id(&doc, "h1b").unwrap();
        let h2 = find_by_id(&doc, "h2").unwrap();
        let b1 = find_by_id(&doc, "b1").unwrap();
        let foot = find_by_id(&doc, "foot").unwrap();
        // The body now starts at the demoted second header group, not at `b1`.
        let body_y = doc.get_node(h2).unwrap().final_layout.location.y;

        let metadata = repeating_table_header(&doc, table_id, 1).unwrap();

        assert_eq!(metadata.table_id, table_id);
        // Only `<thead>`'s cells are headers; `tbody.repeat` is demoted.
        assert_eq!(metadata.header_cell_ids, vec![h1, h1b]);
        assert!(metadata.body_cell_ids.contains(&h2));
        assert!(metadata.body_cell_ids.contains(&b1));
        assert!(metadata.body_cell_ids.contains(&foot));
        assert!((metadata.body_origin_px - body_y).abs() < 0.5);
        assert!((metadata.band_height_px - body_y).abs() < 0.5);
    }

    #[test]
    fn repeating_table_metadata_honors_table_row_group_opt_out() {
        let doc = parse(
            r#"
                <html><head><style>
                  html, body { margin: 0; padding: 0; }
                  table { border-spacing: 0; }
                  thead { display: table-row-group; }
                  th, td { height: 20px; padding: 0; }
                </style></head><body>
                  <table id="t">
                    <thead><tr><th>Header</th></tr></thead>
                    <tbody><tr><td>Body</td></tr></tbody>
                  </table>
                </body></html>
            "#,
            200.0,
        );
        let table_id = find_by_id(&doc, "t").unwrap();

        assert!(repeating_table_header(&doc, table_id, 1).is_none());
    }

    #[test]
    fn repeating_table_metadata_rejects_non_table_parent() {
        let doc = parse(
            r#"
                <html><head><style>
                  html, body { margin: 0; padding: 0; }
                  .header { display: table-header-group; }
                  .row { display: table-row; }
                  .cell { display: table-cell; height: 20px; }
                </style></head><body>
                  <div id="not-table">
                    <div class="header"><div class="row"><div class="cell">Header</div></div></div>
                    <div class="row"><div class="cell">Body</div></div>
                  </div>
                </body></html>
            "#,
            200.0,
        );
        let parent_id = find_by_id(&doc, "not-table").unwrap();

        assert!(repeating_table_header(&doc, parent_id, 1).is_none());
    }

    #[test]
    fn repeating_table_metadata_honors_caller_depth() {
        let doc = parse(
            r#"
                <html><head><style>
                  html, body { margin: 0; padding: 0; }
                  table { border-spacing: 0; }
                  th, td { height: 20px; padding: 0; }
                </style></head><body>
                  <table id="t">
                    <thead><tr><th>Header</th></tr></thead>
                    <tbody><tr><td>Body</td></tr></tbody>
                  </table>
                </body></html>
            "#,
            200.0,
        );
        let table_id = find_by_id(&doc, "t").unwrap();

        assert!(repeating_table_header(&doc, table_id, crate::MAX_DOM_DEPTH).is_none());
    }

    #[test]
    fn table_header_repeats_and_reserves_body_space() {
        let html = r#"
            <html><head><style>
              html, body { margin: 0; padding: 0; }
              table { border-spacing: 0 6px; width: 100px; }
              th, td { box-sizing: border-box; height: 30px; padding: 0; }
            </style></head><body>
              <table id="table">
                <thead><tr><th id="header"><div id="header-block">HEADER</div></th></tr></thead>
                <tbody>
                  <tr><td id="row-1">1</td></tr>
                  <tr><td id="row-2">2</td></tr>
                  <tr><td id="row-3">3</td></tr>
                  <tr><td id="row-4">4</td></tr>
                  <tr><td id="row-5">5</td></tr>
                </tbody>
              </table>
            </body></html>
        "#;
        let mut doc = parse(html, 200.0);
        let table_id = find_by_id(&doc, "table").unwrap();
        let header_id = find_by_id(&doc, "header").unwrap();
        let header_block_id = find_by_id(&doc, "header-block").unwrap();
        let first_row_id = find_by_id(&doc, "row-1").unwrap();
        let last_row_id = find_by_id(&doc, "row-5").unwrap();
        let body_origin = doc.get_node(first_row_id).unwrap().final_layout.location.y;

        let geometry = run_pass(&mut doc, 90.0);
        let table_pages: Vec<u32> = geometry[&table_id]
            .fragments
            .iter()
            .map(|f| f.page_index)
            .collect();
        let header = &geometry[&header_id];
        let header_pages: Vec<u32> = header.fragments.iter().map(|f| f.page_index).collect();
        let header_block = &geometry[&header_block_id];

        assert!(
            header.is_repeat,
            "header geometry must represent full redraws"
        );
        assert_eq!(
            header_pages, table_pages,
            "header must cover every table page"
        );
        assert!(
            header_block.is_repeat,
            "header descendants must redraw in full"
        );
        assert_eq!(
            header_block
                .fragments
                .iter()
                .map(|f| f.page_index)
                .collect::<Vec<_>>(),
            table_pages,
            "header descendants must cover every table page"
        );
        assert!(geometry[&last_row_id].fragments.last().unwrap().page_index > 0);

        for (&node_id, node_geometry) in &geometry {
            if node_id == header_id || node_id == table_id {
                continue;
            }
            for fragment in node_geometry.fragments.iter().filter(|f| f.page_index > 0) {
                if [
                    first_row_id,
                    find_by_id(&doc, "row-2").unwrap(),
                    find_by_id(&doc, "row-3").unwrap(),
                    find_by_id(&doc, "row-4").unwrap(),
                    last_row_id,
                ]
                .contains(&node_id)
                {
                    let table_top = geometry[&table_id]
                        .fragments
                        .iter()
                        .find(|f| f.page_index == fragment.page_index)
                        .unwrap()
                        .y
                        .to_f32();
                    assert!(
                        fragment.y.to_f32() + 0.5 >= table_top + body_origin,
                        "body node {node_id} overlaps repeated header: {fragment:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn table_header_row_group_opt_out_does_not_repeat() {
        let html = r#"<!doctype html>
            <html><head><style>
              html, body { margin: 0; padding: 0; }
              table { margin: 0; border-spacing: 0; width: 100px; }
              thead { display: table-row-group; }
              th, td { box-sizing: border-box; height: 30px; padding: 0; }
            </style></head><body>
              <table id="t"><thead><tr><th id="h">Header</th></tr></thead><tbody>
                <tr><td>1</td></tr><tr><td>2</td></tr><tr><td>3</td></tr>
                <tr><td>4</td></tr><tr><td id="last">5</td></tr>
              </tbody></table>
            </body></html>"#;
        let mut doc = parse(html, 200.0);
        let table_id = find_by_id(&doc, "t").unwrap();
        let header_id = find_by_id(&doc, "h").unwrap();
        let last_id = find_by_id(&doc, "last").unwrap();

        let geometry = run_pass(&mut doc, 90.0);
        let header = &geometry[&header_id];

        assert!(!header.is_repeat);
        assert_eq!(header.fragments.len(), 1);
        assert!(geometry[&table_id].fragments.len() > 1);
        assert!(geometry[&last_id].fragments.last().unwrap().page_index > 0);
    }

    #[test]
    fn repeated_header_reservation_can_increase_page_count() {
        fn pages(extra_css: &str) -> u32 {
            let html = r#"<!doctype html>
                <html><head><style>
                  html, body { margin: 0; padding: 0; }
                  table { margin: 0; border-spacing: 0; width: 100px; }
                  th, td { box-sizing: border-box; height: 30px; padding: 0; }
                  /* extra css */
                </style></head><body>
                  <table><thead><tr><th>Header</th></tr></thead><tbody>
                    <tr><td>1</td></tr><tr><td>2</td></tr><tr><td>3</td></tr>
                    <tr><td>4</td></tr><tr><td>5</td></tr>
                  </tbody></table>
                </body></html>"#
                .replace("/* extra css */", extra_css);
            let mut doc = parse(&html, 200.0);
            implied_page_count(&run_pass(&mut doc, 90.0))
        }

        let repeated = pages("");
        let opt_out = pages("thead { display: table-row-group; }");

        assert_eq!(repeated, 3);
        assert_eq!(opt_out, 2);
        assert!(repeated > opt_out);
    }

    /// Supersedes `non_thead_and_multiple_header_groups_repeat_full_band`
    /// (PR #710), which asserted that *every* `table-header-group` repeats.
    /// css-tables-3 gives that status to the first one only; `tbody.repeat`
    /// below is the second and must paginate as ordinary body content.
    #[test]
    fn only_the_first_header_group_repeats_per_css_tables_3() {
        let html = r#"<!doctype html>
            <html><head><style>
              html, body { margin: 0; padding: 0; }
              table { margin: 0; border-spacing: 0; width: 100px; }
              th, td { box-sizing: border-box; height: 20px; padding: 0; }
              tbody.repeat { display: table-header-group; }
            </style></head><body>
              <table id="t">
                <thead><tr><th id="h1">H1</th></tr></thead>
                <tbody class="repeat"><tr><td id="h2">H2</td></tr></tbody>
                <tbody>
                  <tr><td id="b1">1</td></tr><tr><td>2</td></tr>
                  <tr><td>3</td></tr><tr><td id="b4">4</td></tr><tr><td>5</td></tr>
                </tbody>
              </table>
            </body></html>"#;
        let mut doc = parse(html, 200.0);
        let table_id = find_by_id(&doc, "t").unwrap();
        let h1_id = find_by_id(&doc, "h1").unwrap();
        let h2_id = find_by_id(&doc, "h2").unwrap();
        let b4_id = find_by_id(&doc, "b4").unwrap();

        let geometry = run_pass(&mut doc, 100.0);
        let table_pages = geometry[&table_id]
            .fragments
            .iter()
            .map(|fragment| fragment.page_index)
            .collect::<Vec<_>>();

        assert!(geometry[&h1_id].is_repeat, "the first header group repeats");
        assert_eq!(
            geometry[&h1_id]
                .fragments
                .iter()
                .map(|fragment| fragment.page_index)
                .collect::<Vec<_>>(),
            table_pages
        );
        assert!(
            !geometry[&h2_id].is_repeat,
            "the second header group is demoted to table-row-group and must not repeat"
        );
        let continuation = geometry[&b4_id]
            .fragments
            .iter()
            .filter(|fragment| fragment.page_index > table_pages[0])
            .collect::<Vec<_>>();
        assert!(!continuation.is_empty());
        // The reserved band is one 20px header row (`<thead>`), not two:
        // the demoted `tbody.repeat` paginates as body content now, so
        // continuation rows clear 20px rather than the former 40px.
        assert!(
            continuation
                .iter()
                .all(|fragment| fragment.y.to_f32() >= 19.5)
        );
    }

    #[test]
    fn multiple_rows_in_one_header_group_repeat_full_band() {
        let html = r#"<!doctype html>
            <html><head><style>
              html, body { margin: 0; padding: 0; }
              table { margin: 0; border-spacing: 0; width: 100px; }
              th, td { box-sizing: border-box; height: 20px; padding: 0; }
            </style></head><body>
              <table id="t">
                <thead>
                  <tr><th id="h1">H1</th></tr>
                  <tr><th id="h2">H2</th></tr>
                </thead>
                <tbody>
                  <tr><td>1</td></tr><tr><td>2</td></tr>
                  <tr><td>3</td></tr><tr><td id="b4">4</td></tr>
                </tbody>
              </table>
            </body></html>"#;
        let mut doc = parse(html, 200.0);
        let table_id = find_by_id(&doc, "t").unwrap();
        let h1_id = find_by_id(&doc, "h1").unwrap();
        let h2_id = find_by_id(&doc, "h2").unwrap();
        let b4_id = find_by_id(&doc, "b4").unwrap();

        let geometry = run_pass(&mut doc, 80.0);
        let table_pages = geometry[&table_id]
            .fragments
            .iter()
            .map(|fragment| fragment.page_index)
            .collect::<Vec<_>>();

        for header_id in [h1_id, h2_id] {
            assert!(geometry[&header_id].is_repeat);
            assert_eq!(
                geometry[&header_id]
                    .fragments
                    .iter()
                    .map(|fragment| fragment.page_index)
                    .collect::<Vec<_>>(),
                table_pages
            );
        }
        let continuation = geometry[&b4_id]
            .fragments
            .iter()
            .filter(|fragment| fragment.page_index > table_pages[0])
            .collect::<Vec<_>>();
        assert!(!continuation.is_empty());
        assert!(
            continuation
                .iter()
                .all(|fragment| fragment.y.to_f32() >= 39.5)
        );
    }

    #[test]
    fn single_page_table_does_not_create_repeat_geometry() {
        let html = r#"<!doctype html>
            <html><head><style>
              html, body { margin: 0; padding: 0; }
              table { margin: 0; border-spacing: 0; width: 100px; }
              th, td { box-sizing: border-box; height: 20px; padding: 0; }
            </style></head><body>
              <table><thead><tr><th id="h">Header</th></tr></thead>
                <tbody><tr><td>Body</td></tr></tbody>
              </table>
            </body></html>"#;
        let mut doc = parse(html, 200.0);
        let header_id = find_by_id(&doc, "h").unwrap();

        let geometry = run_pass(&mut doc, 800.0);
        let header = &geometry[&header_id];

        assert!(!header.is_repeat);
        assert_eq!(header.fragments.len(), 1);
    }

    #[test]
    fn over_page_height_table_header_uses_generic_bounded_fallback() {
        let html = r#"<!doctype html>
            <html><head><style>
              html, body { margin: 0; padding: 0; }
              table { margin: 0; border-spacing: 0; width: 100px; }
              th, td { box-sizing: border-box; padding: 0; }
              th { height: 120px; }
              td { height: 20px; }
            </style></head><body>
              <table id="t"><thead><tr><th id="h">Header</th></tr></thead>
                <tbody><tr><td id="body-cell">Body</td></tr></tbody>
              </table>
            </body></html>"#;
        let mut doc = parse(html, 200.0);
        let table_id = find_by_id(&doc, "t").unwrap();
        let header_id = find_by_id(&doc, "h").unwrap();
        let body_id = find_by_id(&doc, "body-cell").unwrap();

        let geometry = run_pass(&mut doc, 100.0);

        assert!(!geometry[&header_id].is_repeat);
        assert_eq!(implied_page_count(&geometry), 2);
        assert_eq!(geometry[&table_id].fragments.len(), 2);
        assert!(!geometry[&body_id].fragments.is_empty());
        assert_eq!(geometry[&body_id].fragments.last().unwrap().page_index, 1);
    }

    #[test]
    fn nested_multipage_table_keeps_inner_repeat_geometry() {
        let html = r#"<!doctype html>
            <html><head><style>
              html, body { margin: 0; padding: 0; }
              table { margin: 0; border-spacing: 0; }
              #outer { width: 300px; }
              #outer > thead > tr > th { box-sizing: border-box; height: 20px; padding: 0; }
              #outer > tbody > tr > td { box-sizing: border-box; height: 180px; padding: 0; }
              #inner { width: 300px; }
              #inner th, #inner td { box-sizing: border-box; height: 20px; padding: 0; }
            </style></head><body>
              <table id="outer">
                <thead><tr><th id="outer-h">Outer</th></tr></thead>
                <tbody><tr><td><table id="inner">
                  <thead><tr><th id="inner-h">Inner</th></tr></thead><tbody>
                    <tr><td>1</td></tr><tr><td>2</td></tr><tr><td>3</td></tr>
                    <tr><td>4</td></tr><tr><td>5</td></tr><tr><td>6</td></tr>
                    <tr><td>7</td></tr><tr><td>8</td></tr>
                  </tbody>
                </table></td></tr></tbody>
              </table>
            </body></html>"#;
        let mut doc = parse(html, 300.0);
        let outer_id = find_by_id(&doc, "outer").unwrap();
        let outer_header_id = find_by_id(&doc, "outer-h").unwrap();
        let inner_id = find_by_id(&doc, "inner").unwrap();
        let inner_header_id = find_by_id(&doc, "inner-h").unwrap();

        let geometry = run_pass(&mut doc, 80.0);
        let outer_pages = geometry[&outer_id]
            .fragments
            .iter()
            .map(|fragment| fragment.page_index)
            .collect::<Vec<_>>();
        let inner_pages = geometry[&inner_id]
            .fragments
            .iter()
            .map(|fragment| fragment.page_index)
            .collect::<Vec<_>>();

        assert!(outer_pages.len() > 1);
        assert!(inner_pages.len() > 1);
        assert!(geometry[&outer_header_id].is_repeat);
        assert!(geometry[&inner_header_id].is_repeat);
        assert_eq!(
            geometry[&outer_header_id]
                .fragments
                .iter()
                .map(|fragment| fragment.page_index)
                .collect::<Vec<_>>(),
            outer_pages
        );
        assert_eq!(
            geometry[&inner_header_id]
                .fragments
                .iter()
                .map(|fragment| fragment.page_index)
                .collect::<Vec<_>>(),
            inner_pages
        );

        for (inner_table, inner_header) in geometry[&inner_id]
            .fragments
            .iter()
            .zip(&geometry[&inner_header_id].fragments)
        {
            let outer_table = geometry[&outer_id]
                .fragments
                .iter()
                .find(|fragment| fragment.page_index == inner_table.page_index)
                .unwrap();
            let outer_header = geometry[&outer_header_id]
                .fragments
                .iter()
                .find(|fragment| fragment.page_index == inner_table.page_index)
                .unwrap();
            assert!(
                (outer_header.y.to_f32() - outer_table.y.to_f32()).abs() < 0.5,
                "outer header must stay at the table top"
            );
            assert!(
                (inner_table.y.to_f32() - outer_table.y.to_f32() - 20.0).abs() < 0.5,
                "inner table must stay below the outer header band"
            );
            assert!(
                (inner_header.y.to_f32() - inner_table.y.to_f32()).abs() < 0.5,
                "inner header must stay at the inner table top"
            );
        }
    }

    #[test]
    fn table_cells_in_one_row_co_split_from_same_cursor() {
        let html = r#"<!doctype html>
            <html><head><style>
              html, body { margin: 0; padding: 0; }
              table { margin: 0; border-spacing: 0; table-layout: fixed; width: 200px; }
              th, td { box-sizing: border-box; padding: 0; }
              th { height: 20px; }
              td { height: 120px; }
              #left > div { height: 30px; }
              #right > div { height: 20px; }
            </style></head><body>
              <table><thead><tr><th colspan="2">Header</th></tr></thead><tbody><tr>
                <td id="left"><div>1</div><div>2</div><div>3</div><div>4</div></td>
                <td id="right"><div>R</div></td>
              </tr></tbody></table>
            </body></html>"#;
        let mut doc = parse(html, 200.0);
        let left_id = find_by_id(&doc, "left").unwrap();
        let right_id = find_by_id(&doc, "right").unwrap();

        let geometry = run_pass(&mut doc, 70.0);
        let left = &geometry[&left_id].fragments;
        let right = &geometry[&right_id].fragments;

        assert!(left.len() > 1);
        assert_eq!(right[0].page_index, left[0].page_index);
        assert!((right[0].y.to_f32() - left[0].y.to_f32()).abs() < 0.5);
    }

    #[test]
    fn table_starting_mid_page_uses_remaining_first_page_capacity() {
        let html = r#"<!doctype html>
            <html><head><style>
              html, body { margin: 0; padding: 0; }
              #lead { height: 20px; }
              table { margin: 0; border-spacing: 0; width: 100px; }
              th, td { box-sizing: border-box; height: 20px; padding: 0; }
            </style></head><body>
              <div id="lead"></div>
              <table id="t"><thead><tr><th id="h">Header</th></tr></thead><tbody>
                <tr><td id="row1">1</td></tr><tr><td>2</td></tr>
                <tr><td id="row3">3</td></tr><tr><td>4</td></tr>
              </tbody></table>
            </body></html>"#;
        let mut doc = parse(html, 200.0);
        let table_id = find_by_id(&doc, "t").unwrap();
        let header_id = find_by_id(&doc, "h").unwrap();
        let row1_id = find_by_id(&doc, "row1").unwrap();
        let row3_id = find_by_id(&doc, "row3").unwrap();

        let geometry = run_pass(&mut doc, 100.0);
        let headers = &geometry[&header_id].fragments;

        assert!((headers[0].y.to_f32() - 20.0).abs() < 0.5);
        assert_eq!(geometry[&row1_id].fragments[0].page_index, 0);
        assert_eq!(headers[1].page_index, 1);
        assert!(headers[1].y.to_f32().abs() < 0.5);
        let later = geometry[&row3_id].fragments.last().unwrap();
        let table_top = geometry[&table_id]
            .fragments
            .iter()
            .find(|fragment| fragment.page_index == later.page_index)
            .unwrap()
            .y
            .to_f32();
        assert!(later.y.to_f32() >= table_top + 19.5);
    }

    /// Supersedes `table_moves_first_body_row_when_only_header_fits_remaining_space`
    /// (PR #710), which expected the header on pages `[0, 1]` — page 0 carrying
    /// the header with no row under it. The whole table now starts on page 1
    /// instead (fulgur-naj7.6).
    #[test]
    fn table_starts_on_next_page_when_only_the_header_would_fit() {
        let html = r#"<!doctype html>
            <html><head><style>
              html, body { margin: 0; padding: 0; }
              #lead { height: 60px; }
              table { margin: 0; border-spacing: 0; width: 100px; }
              th, td { box-sizing: border-box; padding: 0; }
              th { height: 20px; }
              td, td > div { height: 30px; }
            </style></head><body>
              <div id="lead"></div>
              <table id="t"><thead><tr><th id="h">Header</th></tr></thead><tbody>
                <tr><td><div id="row1">1</div></td></tr>
              </tbody></table>
            </body></html>"#;
        let mut doc = parse(html, 200.0);
        let table_id = find_by_id(&doc, "t").unwrap();
        let header_id = find_by_id(&doc, "h").unwrap();
        let row_id = find_by_id(&doc, "row1").unwrap();

        let geometry = run_pass(&mut doc, 100.0);
        let row = &geometry[&row_id].fragments[0];

        assert_eq!(row.page_index, 1);
        assert!((row.y.to_f32() - 20.0).abs() < 0.5);
        assert!(row.y.to_f32() + row.height.to_f32() <= 100.0);
        // No orphaned header on page 0 — the table begins on page 1.
        assert_eq!(
            geometry[&header_id]
                .fragments
                .iter()
                .map(|fragment| fragment.page_index)
                .collect::<Vec<_>>(),
            vec![1]
        );
        assert!(
            geometry[&table_id]
                .fragments
                .iter()
                .all(|fragment| fragment.y.to_f32() + fragment.height.to_f32() <= 100.0),
            "table fragments must stay within the page: {:?}",
            geometry[&table_id].fragments
        );
    }

    #[test]
    fn table_does_not_insert_header_only_page_for_oversized_first_row_at_page_top() {
        let html = r#"<!doctype html>
            <html><head><style>
              html, body { margin: 0; padding: 0; }
              table { margin: 0; border-spacing: 0; width: 100px; }
              th, td { box-sizing: border-box; padding: 0; }
              th { height: 20px; }
              #row1 { height: 90px; }
              #row2 { height: 20px; }
            </style></head><body>
              <table id="t"><thead><tr><th id="h">Header</th></tr></thead><tbody>
                <tr><td id="row1">1</td></tr>
                <tr><td id="row2">2</td></tr>
              </tbody></table>
            </body></html>"#;
        let mut doc = parse(html, 200.0);
        let table_id = find_by_id(&doc, "t").unwrap();
        let header_id = find_by_id(&doc, "h").unwrap();
        let row1_id = find_by_id(&doc, "row1").unwrap();
        let row2_id = find_by_id(&doc, "row2").unwrap();

        let geometry = run_pass(&mut doc, 100.0);
        let row1 = &geometry[&row1_id].fragments[0];
        let row2 = &geometry[&row2_id].fragments[0];

        assert_eq!(row1.page_index, 0);
        assert!((row1.y.to_f32() - 20.0).abs() < 0.5);
        assert_eq!(row2.page_index, 1);
        assert!((row2.y.to_f32() - 20.0).abs() < 0.5);
        assert_eq!(
            geometry[&header_id]
                .fragments
                .iter()
                .map(|fragment| fragment.page_index)
                .collect::<Vec<_>>(),
            vec![0, 1]
        );
        let first_table = geometry[&table_id]
            .fragments
            .iter()
            .find(|fragment| fragment.page_index == 0)
            .unwrap();
        assert!(
            first_table.height.to_f32() > 20.5,
            "first page must include the oversized body row, not a header-only band: {first_table:?}"
        );
    }

    #[test]
    fn table_moves_all_nested_cells_in_first_body_row_from_occupied_strip() {
        let html = r#"<!doctype html>
            <html><head><style>
              html, body { margin: 0; padding: 0; }
              #lead { height: 60px; }
              table { margin: 0; border-spacing: 0; table-layout: fixed; width: 100px; }
              th, td { box-sizing: border-box; height: 30px; padding: 0; }
              th { height: 20px; }
              td > div { height: 30px; }
            </style></head><body>
              <div id="lead"></div>
              <table><thead><tr><th colspan="2">Header</th></tr></thead><tbody><tr>
                <td><div id="left">L</div></td><td><div id="right">R</div></td>
              </tr></tbody></table>
            </body></html>"#;
        let mut doc = parse(html, 200.0);
        let left_id = find_by_id(&doc, "left").unwrap();
        let right_id = find_by_id(&doc, "right").unwrap();

        let geometry = run_pass(&mut doc, 100.0);
        let left = &geometry[&left_id].fragments[0];
        let right = &geometry[&right_id].fragments[0];

        assert_eq!(left.page_index, 1);
        assert_eq!(right.page_index, 1);
        assert!((left.y.to_f32() - 20.0).abs() < 0.5);
        assert!((right.y.to_f32() - left.y.to_f32()).abs() < 0.5);
    }

    #[test]
    fn table_keeps_nested_body_extent_that_fits_below_mid_page_header() {
        let html = r#"<!doctype html>
            <html><head><style>
              html, body { margin: 0; padding: 0; }
              #lead { height: 60px; }
              table { margin: 0; border-spacing: 0; width: 100px; }
              th, td { box-sizing: border-box; padding: 0; }
              th { height: 20px; }
              #short { height: 10px; }
              #tall { height: 30px; }
            </style></head><body>
              <div id="lead"></div>
              <table id="t"><thead><tr><th>Header</th></tr></thead><tbody><tr><td>
                <div id="short">short</div><div id="tall">tall</div>
              </td></tr></tbody></table>
            </body></html>"#;
        let mut doc = parse(html, 200.0);
        let table_id = find_by_id(&doc, "t").unwrap();
        let short_id = find_by_id(&doc, "short").unwrap();
        let tall_id = find_by_id(&doc, "tall").unwrap();

        let geometry = run_pass(&mut doc, 100.0);
        assert_eq!(geometry[&short_id].fragments[0].page_index, 0);
        assert_eq!(geometry[&tall_id].fragments[0].page_index, 1);
        let first_table = geometry[&table_id]
            .fragments
            .iter()
            .find(|fragment| fragment.page_index == 0)
            .unwrap();
        assert!((first_table.height.to_f32() - 30.0).abs() < 0.5);
    }

    #[test]
    fn table_uses_max_partial_extent_across_first_body_row_cells() {
        let html = r#"<!doctype html>
            <html><head><style>
              html, body { margin: 0; padding: 0; }
              #lead { height: 60px; }
              table { margin: 0; border-spacing: 0; table-layout: fixed; width: 100px; }
              th, td { box-sizing: border-box; padding: 0; }
              th { height: 20px; }
              #left-short { height: 5px; }
              #right-short { height: 15px; }
              .tall { height: 30px; }
            </style></head><body>
              <div id="lead"></div>
              <table id="t"><thead><tr><th colspan="2">Header</th></tr></thead><tbody><tr>
                <td><div id="left-short"></div><div class="tall"></div></td>
                <td><div id="right-short"></div><div class="tall"></div></td>
              </tr></tbody></table>
            </body></html>"#;
        let mut doc = parse(html, 200.0);
        let table_id = find_by_id(&doc, "t").unwrap();

        let geometry = run_pass(&mut doc, 100.0);
        let first_table = geometry[&table_id]
            .fragments
            .iter()
            .find(|fragment| fragment.page_index == 0)
            .unwrap();

        assert!(
            (first_table.height.to_f32() - 35.0).abs() < 0.5,
            "expected header plus max partial row extent: {first_table:?}"
        );
    }

    #[test]
    fn nested_oversized_header_fallback_honors_occupied_outer_strip() {
        let html = r#"<!doctype html>
            <html><head><style>
              html, body { margin: 0; padding: 0; }
              #lead { height: 60px; }
              table { margin: 0; border-spacing: 0; width: 100px; }
              th, td { box-sizing: border-box; padding: 0; }
              #outer-header { height: 20px; }
              #inner-header { height: 80px; }
              #inner-body { height: 30px; }
            </style></head><body>
              <div id="lead"></div>
              <table><thead><tr><th id="outer-header">Outer</th></tr></thead><tbody><tr><td>
                <table id="inner"><thead><tr><th id="inner-header">Inner</th></tr></thead>
                  <tbody><tr><td id="inner-body">Body</td></tr></tbody></table>
              </td></tr></tbody></table>
            </body></html>"#;
        let mut doc = parse(html, 200.0);
        let inner_id = find_by_id(&doc, "inner").unwrap();
        let inner_header_id = find_by_id(&doc, "inner-header").unwrap();

        let geometry = run_pass(&mut doc, 100.0);
        assert_eq!(geometry[&inner_header_id].fragments[0].page_index, 1);
        assert!(
            geometry[&inner_id]
                .fragments
                .iter()
                .filter(|fragment| fragment.page_index == 0)
                .all(|fragment| fragment.height.to_f32() <= 0.0)
        );
    }

    #[test]
    fn table_moves_to_fresh_page_when_header_does_not_fit() {
        let html = r#"<!doctype html>
            <html><head><style>
              html, body { margin: 0; padding: 0; }
              #lead { height: 90px; }
              table { margin: 0; border-spacing: 0; width: 100px; }
              th, td { box-sizing: border-box; height: 20px; padding: 0; }
            </style></head><body>
              <div id="lead"></div>
              <table id="t"><thead><tr><th id="h">Header</th></tr></thead><tbody>
                <tr><td>1</td></tr><tr><td>2</td></tr>
                <tr><td>3</td></tr><tr><td>4</td></tr>
              </tbody></table>
            </body></html>"#;
        let mut doc = parse(html, 200.0);
        let table_id = find_by_id(&doc, "t").unwrap();
        let header_id = find_by_id(&doc, "h").unwrap();

        let geometry = run_pass(&mut doc, 100.0);
        let table = &geometry[&table_id].fragments[0];
        let header = &geometry[&header_id].fragments[0];

        assert_eq!(table.page_index, 1);
        assert!(table.y.to_f32().abs() < 0.5);
        assert_eq!(header.page_index, 1);
        assert!(header.y.to_f32().abs() < 0.5);
    }

    #[test]
    fn repeated_header_clone_budget_is_shared_and_page_atomic() {
        let mut template = PaginationGeometryTable::new();
        template.entry(7).or_default().fragments.push(Fragment {
            page_index: 0,
            x: 0.0_f32.as_px(),
            y: 10.0_f32.as_px(),
            width: 50.0_f32.as_px(),
            height: 20.0_f32.as_px(),
        });
        template.entry(8).or_default().fragments.push(Fragment {
            page_index: 0,
            x: 0.0_f32.as_px(),
            y: 12.0_f32.as_px(),
            width: 30.0_f32.as_px(),
            height: 10.0_f32.as_px(),
        });
        let table_pages = [(0, 10.0), (1, 0.0)];
        let mut first = PaginationGeometryTable::new();
        let mut second = PaginationGeometryTable::new();
        let mut remaining_repeat_budget = 3;

        append_repeated_header_fragments(
            &mut first,
            &template,
            &table_pages,
            10.0,
            &mut remaining_repeat_budget,
        );
        append_repeated_header_fragments(
            &mut second,
            &template,
            &table_pages,
            10.0,
            &mut remaining_repeat_budget,
        );

        for node_id in [7, 8] {
            assert!(first[&node_id].is_repeat);
            assert_eq!(first[&node_id].fragments.len(), 2);
            assert_eq!(first[&node_id].fragments[1].page_index, 1);
            assert!(second[&node_id].is_repeat);
            assert_eq!(second[&node_id].fragments.len(), 1);
            assert_eq!(second[&node_id].fragments[0].page_index, 0);
        }
        assert_eq!(remaining_repeat_budget, 1);
    }

    /// fulgur-ezst: a tiny input with a pathologically tall CSS height on a
    /// CHILDLESS block prints only blank pages, so instead of slicing it to
    /// the `MAX_PAGES` cap (~10k blank pages) the fragmenter collapses it to
    /// a single page. `height: 99999999px` would otherwise slice into
    /// ~125 000 fragments — the small-input DoS.
    #[test]
    fn pathological_childless_tall_block_collapses() {
        let html = r#"<html><body><div style="height: 99999999px"></div></body></html>"#;
        let mut doc = parse(html, 600.0);
        let table = run_pass(&mut doc, 800.0);
        assert_eq!(
            implied_page_count(&table),
            1,
            "childless pathological height must collapse to a single page",
        );
    }

    /// fulgur-ezst: Stylo/Taffy clamps an absurd `<length>` to `f32::MAX`
    /// (≈3.4e38), the worst-case finite input. A childless block that tall
    /// also collapses to one page (the ceiling-bounded slice loop still runs
    /// its counter math but pushes no fragment).
    #[test]
    fn f32_max_childless_height_collapses() {
        let html = r#"<html><body><div style="height: 1e39px"></div></body></html>"#;
        let mut doc = parse(html, 600.0);
        let table = run_pass(&mut doc, 800.0);
        assert_eq!(
            implied_page_count(&table),
            1,
            "childless f32::MAX height must collapse to a single page",
        );
    }

    /// fulgur-ezst: background presence does not gate the collapse — a
    /// childless filled band this tall is still a pathological amplifier.
    #[test]
    fn childless_tall_block_with_background_collapses() {
        let html =
            r#"<html><body><div style="height: 99999999px; background: red"></div></body></html>"#;
        let mut doc = parse(html, 600.0);
        let table = run_pass(&mut doc, 800.0);
        assert_eq!(implied_page_count(&table), 1);
    }

    /// fulgur-ezst: a tall block WITH rendered content is not childless, so
    /// it is NOT collapsed — it still clamps to ~MAX_PAGES (truncate-and-
    /// warn). Also guards routing: a huge parent with a small child must
    /// reach the slice loop, not the recursion branch (the recursion gate
    /// measures descendant overflow, not the parent's intrinsic height).
    #[test]
    fn content_bearing_tall_block_is_page_capped() {
        let html = r#"<html><body><div style="height: 99999999px"><p>x</p></div></body></html>"#;
        let mut doc = parse(html, 600.0);
        let table = run_pass(&mut doc, 800.0);
        let pages = implied_page_count(&table);
        assert!(
            pages > 1_000,
            "content-bearing block must take the cap path, not collapse; got {pages}",
        );
        assert!(
            pages <= crate::MAX_PAGES + 1,
            "content-bearing block must stay clamped to ~MAX_PAGES ({}); got {pages}",
            crate::MAX_PAGES,
        );
    }

    /// fulgur-ezst: a childless band that fits WITHIN the cap renders its
    /// full page count — the collapse must not over-fire on ordinary
    /// multi-page spacers. `height: 4000px` on an 800px strip = 5 pages.
    #[test]
    fn childless_subcap_band_renders_full() {
        let html = r#"<html><body><div style="height: 4000px"></div></body></html>"#;
        let mut doc = parse(html, 600.0);
        let table = run_pass(&mut doc, 800.0);
        assert_eq!(
            implied_page_count(&table),
            5,
            "a sub-cap childless band must render fully, not collapse",
        );
    }

    /// fulgur-ezst (Codex P2 on PR #553): an empty *block* child lays out
    /// with positive width but zero height, so a `height <= 0 && width <= 0`
    /// emptiness test would wrongly count it as content and disable the
    /// collapse — a trivial DoS bypass. `subtree_has_rendered_content` treats
    /// any zero-AREA descendant as blank (recursing for overflow), so a tall
    /// block whose only child is an empty block still collapses to one page.
    #[test]
    fn childless_tall_block_with_empty_block_child_collapses() {
        let html = r#"<html><body><div style="height: 99999999px"><div></div></div></body></html>"#;
        let mut doc = parse(html, 600.0);
        let table = run_pass(&mut doc, 800.0);
        assert_eq!(
            implied_page_count(&table),
            1,
            "an empty (zero-area) block child must not defeat the collapse",
        );
    }

    /// fulgur-ezst: the emptiness recursion must still find VISIBLE content
    /// nested under a zero-area wrapper — a zero-height (overflow:visible)
    /// wrapper holding a real `<p>` is content, so the tall block is NOT
    /// childless and stays on the cap path. Guards the `||` fix against
    /// over-collapsing (dropping visibly-overflowing descendants).
    #[test]
    fn tall_block_with_content_under_zero_height_wrapper_is_not_collapsed() {
        let html = r#"<html><body><div style="height: 99999999px"><div style="height: 0"><p>x</p></div></div></body></html>"#;
        let mut doc = parse(html, 600.0);
        let table = run_pass(&mut doc, 800.0);
        let pages = implied_page_count(&table);
        assert!(
            pages > 1_000,
            "visible content under a zero-height wrapper must block the collapse; got {pages}",
        );
        assert!(
            pages <= crate::MAX_PAGES + 1,
            "still clamped to ~MAX_PAGES ({}); got {pages}",
            crate::MAX_PAGES,
        );
    }

    /// fulgur-ezst: the defensive guards of `subtree_has_rendered_content`
    /// read as "no content" (false) without panicking — a nonexistent node
    /// id (the `get_node` None guard) and a call already at the recursion
    /// ceiling (the `MAX_DOM_DEPTH` guard).
    #[test]
    fn subtree_has_rendered_content_guards() {
        use std::ops::DerefMut;
        let html = r#"<html><body><div id="x">hi</div></body></html>"#;
        let mut doc = parse(html, 600.0);
        let x = find_by_id(doc.deref_mut(), "x").expect("div#x");
        assert!(!subtree_has_rendered_content(
            doc.deref_mut(),
            usize::MAX,
            0
        ));
        assert!(!subtree_has_rendered_content(
            doc.deref_mut(),
            x,
            crate::MAX_DOM_DEPTH
        ));
    }

    /// fulgur-c8re (security): a pathologically tall CHILDLESS replaced
    /// element (`<img>` / `<svg>`) that paints nothing must collapse like any
    /// blank spacer. "Paints nothing" covers the common offline-first case of
    /// an unresolved `src` (no matching `AssetBundle` entry), a
    /// `visibility:hidden` image, an undecodable format, and an empty `<svg>`.
    ///
    /// The predecessor `is_replaced_content` exception (Codex P2 on PR #553 /
    /// fulgur-ezst) gated the collapse on tag name alone, so such a
    /// non-painting node disabled the collapse and amplified a few bytes of
    /// HTML into ~`MAX_PAGES` blank pages (a validated high-severity DoS). It
    /// was removed: a replaced element only reaches this branch when it is
    /// taller than `MAX_PAGES` pages (~10M px), a range no legitimate single
    /// image occupies, so clipping it to one page loses no real content.
    #[test]
    fn replaced_tall_childless_block_collapses() {
        for tag in [
            // Unresolved `src`: no `AssetBundle` on this test path, so the
            // image paints nothing — yet it is still a pathological amplifier.
            r#"<img src="missing.png" style="display:block;width:10px;height:99999999px">"#,
            // `visibility:hidden`: occupies layout, paints nothing.
            r#"<img src="x.png" style="display:block;visibility:hidden;width:10px;height:99999999px">"#,
            // Empty `<svg>`: no drawable content.
            r#"<svg style="display:block;width:10px;height:99999999px"></svg>"#,
        ] {
            let html = format!(r#"<html><body>{tag}</body></html>"#);
            let mut doc = parse(&html, 600.0);
            let table = run_pass(&mut doc, 800.0);
            assert_eq!(
                implied_page_count(&table),
                1,
                "a non-painting tall replaced element must collapse, not \
                 amplify into blank pages: {tag}",
            );
        }
    }

    /// fulgur-ezst (Codex P2 on PR #553): a `visibility:hidden` descendant
    /// occupies layout space but paints nothing, so it must not defeat the
    /// collapse — a tall block whose only child is invisible still collapses.
    #[test]
    fn invisible_only_child_collapses() {
        let html = r#"<html><body><div style="height:99999999px"><div style="visibility:hidden;height:1px"></div></div></body></html>"#;
        let mut doc = parse(html, 600.0);
        let table = run_pass(&mut doc, 800.0);
        assert_eq!(
            implied_page_count(&table),
            1,
            "a visibility:hidden-only descendant must not defeat the collapse",
        );
    }

    /// fulgur-ezst: the visibility skip must still recurse — a
    /// `visibility:visible` descendant under a `visibility:hidden` wrapper is
    /// real content, so the tall block is not childless and stays capped.
    #[test]
    fn visible_child_under_hidden_wrapper_blocks_collapse() {
        let html = r#"<html><body><div style="height:99999999px"><div style="visibility:hidden"><p style="visibility:visible">x</p></div></div></body></html>"#;
        let mut doc = parse(html, 600.0);
        let table = run_pass(&mut doc, 800.0);
        let pages = implied_page_count(&table);
        assert!(
            pages > 1_000,
            "visible content under a hidden wrapper must block the collapse; got {pages}",
        );
    }

    /// fulgur-c8re (security, Codex P1 on PR #575): the childless collapse must
    /// bound the SPACE the pathological element occupies, not just skip its
    /// per-page fragment pushes. The predecessor behaviour left the slice loop
    /// advancing `page_index` all the way to `MAX_PAGES`, so a following in-flow
    /// sibling was stranded on a deep page and `implied_page_count` — which
    /// reads the max fragment index across ALL nodes — re-inflated the document
    /// to ~`MAX_PAGES` blank pages (`<div huge></div><p>after</p>`), defeating
    /// the collapse. The element now consumes only its single first slice and
    /// following content reflows onto the next page. Asserts: the tall div
    /// contributes exactly one fragment (collapse fired) AND the `<p>` sibling
    /// lands on a bounded page, so the whole document stays a handful of pages.
    #[test]
    fn childless_collapse_reflows_following_sibling() {
        use std::ops::DerefMut;
        let html = r#"<html><body><div id="tall" style="height: 99999999px"></div><p id="after">after</p></body></html>"#;
        let mut doc = parse(html, 600.0);
        let table = run_pass(&mut doc, 800.0);
        let tall_id = find_by_id(doc.deref_mut(), "tall").expect("div#tall");
        let after_id = find_by_id(doc.deref_mut(), "after").expect("p#after");
        let tall_frags = table
            .get(&tall_id)
            .expect("div#tall must appear in geometry")
            .fragments
            .len();
        assert_eq!(
            tall_frags, 1,
            "collapsed childless div must contribute exactly one fragment, got {tall_frags}",
        );
        let after_page = table
            .get(&after_id)
            .expect("p#after must appear in geometry")
            .fragments[0]
            .page_index;
        assert!(
            after_page <= 1,
            "collapsed spacer must reflow its trailing sibling onto a bounded page \
             (<= 1), not strand it ~MAX_PAGES deep; got {after_page}",
        );
        assert!(
            implied_page_count(&table) <= 2,
            "a childless spacer followed by content must stay a handful of pages; got {}",
            implied_page_count(&table),
        );
    }

    /// fulgur-c8re (security, Codex P1 on PR #575): the replaced-element
    /// collapse must bound trailing content too. A non-painting tall image
    /// (`<img src="missing.png" height:99999999px>`) followed by a `<p>` must
    /// not amplify into ~`MAX_PAGES` blank pages — the same trailing-sibling
    /// vector as `childless_collapse_reflows_following_sibling`, but exercising
    /// the replaced-element path that the `is_replaced_content` removal opened.
    #[test]
    fn replaced_tall_collapse_bounds_trailing_sibling() {
        let html = r#"<html><body><img src="missing.png" style="display:block;width:10px;height:99999999px"><p>after</p></body></html>"#;
        let mut doc = parse(html, 600.0);
        let table = run_pass(&mut doc, 800.0);
        assert!(
            implied_page_count(&table) <= 2,
            "a non-painting tall replaced element followed by content must \
             collapse without amplifying; got {} pages",
            implied_page_count(&table),
        );
    }

    /// fulgur-2m6w: a non-finite Taffy height (`+inf` / `NaN`) is treated
    /// as zero so it can never reach the slicing loop (where `+inf` would
    /// make `remaining -= last_slice_h` loop forever) nor poison the
    /// `cursor_y` advance. CSS clamps to `f32::MAX` and cannot produce a
    /// non-finite height, so inject one directly into the resolved layout.
    /// The node still enters geometry (via the `child_h <= 0.0` branch) and
    /// the document stays single-page.
    #[test]
    fn non_finite_height_treated_as_zero() {
        use std::ops::DerefMut;
        for bad in [f32::INFINITY, f32::NAN] {
            let html = r#"<html><body><div id="x">hi</div></body></html>"#;
            let mut doc = parse(html, 600.0);
            let id = find_by_id(doc.deref_mut(), "x").expect("div#x");
            doc.deref_mut()
                .get_node_mut(id)
                .expect("div#x")
                .final_layout
                .size
                .height = bad;
            let table = run_pass(&mut doc, 800.0);
            assert!(
                implied_page_count(&table) == 1,
                "non-finite height {bad} must not paginate; got {} pages",
                implied_page_count(&table),
            );
            assert!(
                table.contains_key(&id),
                "non-finite-height node must still be recorded in geometry",
            );
        }
    }

    /// fulgur-i5a: `overflow: hidden` is a pure visual effect that must
    /// not affect pagination. A 50px-tall parent containing a 1200px-tall
    /// child stays single-page even though the child would otherwise
    /// extend past the 800px page strip. The clip is applied at draw
    /// time (`render.rs` push/pop_clip_path), and pagination follows the
    /// parent's layout box, not the child's overflowing intrinsic height.
    #[test]
    fn overflow_hidden_does_not_split_oversize_child() {
        let html = r#"
            <html><body>
              <div style="height: 50px; overflow: hidden">
                <div style="height: 1200px"></div>
              </div>
            </body></html>
        "#;
        let mut doc = parse(html, 600.0);
        let table = run_pass(&mut doc, 800.0);

        // body + outer (50px clip) + inner (1200px overflowing child)
        // = 3 entries; every entry has a single fragment on page 0.
        assert_eq!(table.len(), 3, "expected body + outer + inner = 3 entries");
        for (id, geom) in &table {
            assert_eq!(
                geom.fragments.len(),
                1,
                "node {id} should not split under overflow:hidden parent"
            );
            assert_eq!(geom.fragments[0].page_index, 0);
        }
    }

    /// Phase 4 prerequisite repro: confirm `string-set` carry semantic
    /// across page break.
    #[test]
    fn string_set_carry_across_page_break() {
        use crate::blitz_adapter;
        use crate::gcpm::parser::parse_gcpm;
        use std::ops::DerefMut;
        use std::sync::Arc;

        let html = r#"<!DOCTYPE html>
<html>
<head><style>
@page { size: A4; margin: 60pt; }
h2 { string-set: chapter-title content(text); }
.box { padding: 60pt 0; }
</style></head>
<body>
<h2>Introduction</h2>
<div class="box">f1</div>
<div class="box">f2</div>
<div class="box">f3</div>
<div class="box">f4</div>
<div class="box">f5</div>
<div class="box">f6</div>
<div class="box">f7</div>
<div class="box">f8</div>
<h2 style="page-break-before:always">Background</h2>
</body></html>"#;
        let css = "h2 { string-set: chapter-title content(text); }";
        let gcpm = parse_gcpm(css);
        let fonts: Vec<Arc<Vec<u8>>> = Vec::new();
        let mut doc = blitz_adapter::parse(html, 600.0, &fonts);
        let pass = blitz_adapter::StringSetPass::new(gcpm.string_set_mappings.clone());
        let pass_ctx = blitz_adapter::PassContext { font_data: &fonts };
        blitz_adapter::apply_single_pass(&pass, &mut doc, &pass_ctx);
        let store = pass.into_store();
        blitz_adapter::resolve(&mut doc);
        let column_styles = blitz_adapter::extract_column_style_table(&doc, &[]);
        let geometry =
            run_pass_with_break_styles(doc.deref_mut(), 720.0_f32.as_pt().in_px(), &column_styles);

        let mut by_node: std::collections::BTreeMap<usize, Vec<(String, String)>> =
            std::collections::BTreeMap::new();
        for entry in store.entries() {
            by_node
                .entry(entry.node_id)
                .or_default()
                .push((entry.name.clone(), entry.value.clone()));
        }
        let states = collect_string_set_states(&geometry, &by_node);
        assert!(
            states.len() >= 2,
            "must span at least 2 pages, got {}",
            states.len()
        );
        let p0 = states[0]
            .get("chapter-title")
            .expect("page 0 must have chapter-title state");
        assert_eq!(p0.first.as_deref(), Some("Introduction"), "page 0 first");
        let p1 = states[1]
            .get("chapter-title")
            .expect("page 1 must have chapter-title state (carry)");
        assert_eq!(
            p1.start.as_deref(),
            Some("Introduction"),
            "page 1 start (carry from page 0 last)"
        );
    }

    /// Phase 3.4 follow-up (PR #296 Devin): regression for the
    /// fragmenter's running-element handling. `fragment_pagination_root`
    /// must record a zero-height fragment for every
    /// `position: running()` element so the running NodeId appears in
    /// geometry; without this, the downstream collect walk returns
    /// all-empty maps and `content: element(name)` in margin boxes
    /// silently produces nothing. Drive the engine pipeline through
    /// `Engine::render_html` and inspect the geometry table built by
    /// the same fragmenter pass.
    #[test]
    fn running_element_node_lands_in_geometry_with_zero_height() {
        use crate::blitz_adapter;
        use crate::gcpm::parser::parse_gcpm;
        use std::ops::DerefMut;
        use std::sync::Arc;

        let css = ".header { position: running(pageHeader); }";
        let html = r#"<!DOCTYPE html>
<html><head><style>.header { position: running(pageHeader); }</style></head>
<body>
<div class="header">Doc Header</div>
<p>Body.</p>
</body></html>"#;

        let gcpm = parse_gcpm(css);
        let fonts: Vec<Arc<Vec<u8>>> = Vec::new();
        let mut doc = blitz_adapter::parse(html, 600.0, &fonts);
        let pass = blitz_adapter::RunningElementPass::new(gcpm.running_mappings.clone());
        let pass_ctx = blitz_adapter::PassContext { font_data: &fonts };
        blitz_adapter::apply_single_pass(&pass, &mut doc, &pass_ctx);
        let store = pass.into_running_store();
        blitz_adapter::resolve(&mut doc);
        let column_styles = blitz_adapter::extract_column_style_table(&doc, &[]);

        let geometry = run_pass_with_break_and_running(
            doc.deref_mut(),
            800.0_f32.as_pt().in_px().to_f32(),
            &column_styles,
            &store,
        );

        // The running element's NodeId must exist in geometry on page 0
        // with a zero-height fragment.
        let mut found_running_node = None;
        for (&node_id, geom) in &geometry {
            if store.instance_for_node(node_id).is_some() {
                found_running_node = Some((node_id, geom.fragments.clone()));
                break;
            }
        }
        let (node_id, fragments) =
            found_running_node.expect("running element NodeId must appear in geometry table");
        assert_eq!(fragments.len(), 1, "single zero-height fragment");
        assert_eq!(fragments[0].page_index, 0);
        assert_eq!(
            fragments[0].height.to_f32(),
            0.0,
            "running fragment must not advance the cursor"
        );

        // collect_running_element_states must surface the instance.
        let states = collect_running_element_states(&geometry, &store);
        let entry = states[0]
            .get("pageHeader")
            .expect("pageHeader entry must appear in page 0 state");
        assert_eq!(
            entry.instance_ids,
            vec![store.instance_for_node(node_id).unwrap()]
        );
    }

    /// fulgur-6tco: synthesize a geometry table + string_set_by_node
    /// map and verify `collect_string_set_states` produces the expected
    /// per-page `(start, first, last)` shape.
    #[test]
    fn string_set_state_carries_across_pages() {
        use super::StringSetPageState;

        // Three nodes: A on page 0, B on page 0, C on page 1.
        // A sets header="a", B sets header="b" (so first/last on page 0
        // differ), C sets nothing — page 1 inherits "b" via carry.
        let mut geom = PaginationGeometryTable::new();
        geom.entry(10).or_default().fragments.push(Fragment {
            page_index: 0,
            x: 0.0_f32.as_px(),
            y: 0.0_f32.as_px(),
            width: 100.0_f32.as_px(),
            height: 50.0_f32.as_px(),
        });
        geom.entry(20).or_default().fragments.push(Fragment {
            page_index: 0,
            x: 0.0_f32.as_px(),
            y: 50.0_f32.as_px(),
            width: 100.0_f32.as_px(),
            height: 50.0_f32.as_px(),
        });
        geom.entry(30).or_default().fragments.push(Fragment {
            page_index: 1,
            x: 0.0_f32.as_px(),
            y: 0.0_f32.as_px(),
            width: 100.0_f32.as_px(),
            height: 50.0_f32.as_px(),
        });

        let mut markers: BTreeMap<usize, Vec<(String, String)>> = BTreeMap::new();
        markers.insert(10, vec![("header".into(), "a".into())]);
        markers.insert(20, vec![("header".into(), "b".into())]);

        let states = super::collect_string_set_states(&geom, &markers);
        assert_eq!(states.len(), 2);

        // Page 0: no carry (first page), first set by A, last updated by B.
        let p0 = &states[0]["header"];
        assert_eq!(
            *p0,
            StringSetPageState {
                start: None,
                first: Some("a".into()),
                last: Some("b".into()),
            }
        );
        // Page 1: carry from p0.last ("b"). C sets nothing → first/last stay None.
        let p1 = &states[1]["header"];
        assert_eq!(
            *p1,
            StringSetPageState {
                start: Some("b".into()),
                first: None,
                last: None,
            }
        );
    }

    #[test]
    fn string_set_first_appearance_only_for_split_paragraph() {
        // A node spans two pages (inline-aware split). Markers fire
        // only on the first appearance.
        use super::StringSetPageState;

        let mut geom = PaginationGeometryTable::new();
        geom.entry(42).or_default().fragments.push(Fragment {
            page_index: 0,
            x: 0.0_f32.as_px(),
            y: 0.0_f32.as_px(),
            width: 100.0_f32.as_px(),
            height: 800.0_f32.as_px(),
        });
        geom.entry(42).or_default().fragments.push(Fragment {
            page_index: 1,
            x: 0.0_f32.as_px(),
            y: 0.0_f32.as_px(),
            width: 100.0_f32.as_px(),
            height: 200.0_f32.as_px(),
        });

        let mut markers: BTreeMap<usize, Vec<(String, String)>> = BTreeMap::new();
        markers.insert(42, vec![("title".into(), "intro".into())]);

        let states = super::collect_string_set_states(&geom, &markers);
        assert_eq!(states.len(), 2);
        assert_eq!(
            states[0]["title"],
            StringSetPageState {
                start: None,
                first: Some("intro".into()),
                last: Some("intro".into()),
            }
        );
        assert_eq!(
            states[1]["title"],
            StringSetPageState {
                start: Some("intro".into()),
                first: None,
                last: None,
            }
        );
    }

    #[test]
    fn string_set_states_empty_geometry_returns_one_empty_page() {
        // "Always at least one page" convention: even an empty
        // geometry yields a single empty per-page state so downstream
        // consumers can index by page without special-casing zero.
        let geom = PaginationGeometryTable::new();
        let markers = BTreeMap::new();
        let states = super::collect_string_set_states(&geom, &markers);
        assert_eq!(states.len(), 1);
        assert!(states[0].is_empty());
    }

    /// fulgur-jkl5: `position: fixed` element should emit one
    /// fragment per page so downstream rendering can repeat it.
    #[test]
    fn position_fixed_repeats_per_page() {
        let html = r#"
            <html><body>
              <div style="height: 600px"></div>
              <div style="height: 600px"></div>
              <div style="position: fixed; top: 10px; left: 20px;
                          width: 100px; height: 50px"></div>
            </body></html>
        "#;
        let mut doc = parse(html, 600.0);

        let mut geom = super::run_pass(doc.deref_mut(), 800.0);
        let pages_before = super::implied_page_count(&geom);
        assert!(
            pages_before >= 2,
            "two 600px blocks on 800px page should split → {pages_before} pages",
        );

        super::append_position_fixed_fragments(
            &mut geom,
            doc.deref_mut(),
            pages_before,
            600.0,
            800.0,
        );

        // The fixed div should now appear in `geom` with one fragment
        // per page. We don't know its NodeId statically, so locate it
        // by the per-fragment width = 100.0.
        let fixed_entries: Vec<_> = geom
            .iter()
            .filter(|(_, g)| {
                g.fragments.iter().any(|f| {
                    (f.width.to_f32() - 100.0).abs() < 0.5 && (f.height.to_f32() - 50.0).abs() < 0.5
                })
            })
            .collect();
        assert_eq!(
            fixed_entries.len(),
            1,
            "exactly one fixed element entry expected, got {}",
            fixed_entries.len()
        );
        let (_, fixed_geom) = fixed_entries[0];
        assert_eq!(
            fixed_geom.fragments.len() as u32,
            pages_before,
            "fixed element should have one fragment per page",
        );
        let pages_seen: Vec<u32> = fixed_geom.fragments.iter().map(|f| f.page_index).collect();
        assert_eq!(pages_seen, (0..pages_before).collect::<Vec<_>>());
    }

    #[test]
    fn position_fixed_with_no_pages_normalises_to_one_page() {
        // append_position_fixed_fragments(geom, doc, 0) should still
        // emit exactly one fragment per fixed element (the "always
        // at least one page" convention applied to fixed
        // repetition).
        let html = r#"
            <html><body>
              <div style="position: fixed; top: 0; left: 0;
                          width: 50px; height: 30px"></div>
            </body></html>
        "#;
        let mut doc = parse(html, 600.0);
        let mut geom = PaginationGeometryTable::new();
        super::append_position_fixed_fragments(&mut geom, doc.deref_mut(), 0, 600.0, 800.0);
        assert_eq!(geom.len(), 1);
        let (_, g) = geom.iter().next().unwrap();
        assert_eq!(g.fragments.len(), 1);
        assert_eq!(g.fragments[0].page_index, 0);
    }

    /// fulgur-a8m5: `append_position_fixed_fragments` must resolve
    /// `bottom: 0` against the viewport CB. Taffy's `compute_root_layout`
    /// (used by `relayout_position_fixed`) does not honour end-side
    /// insets when the absolute element IS the layout-tree root, so
    /// `final_layout.location.y` stays at 0 even for `bottom: 0`. v2's
    /// dispatch reads `pagination_geometry` directly, so without inset
    /// resolution here, WPT fixedpos-001 / fixedpos-002 / fixedpos-008
    /// render their `bottom: 0` fixed text at the top of every page
    /// instead of the bottom.
    #[test]
    fn position_fixed_bottom_zero_resolves_against_viewport() {
        let html = r#"
            <html><body style="margin:0">
              <div style="position: fixed; bottom: 0; height: 30px"></div>
            </body></html>
        "#;
        let mut doc = parse(html, 600.0);
        crate::blitz_adapter::relayout_position_fixed(&mut doc, 600.0, 800.0);
        let mut geom = PaginationGeometryTable::new();
        super::append_position_fixed_fragments(&mut geom, doc.deref_mut(), 1, 600.0, 800.0);

        // Locate the fixed div fragment by its 30px height.
        let entries: Vec<_> = geom
            .iter()
            .filter(|(_, g)| {
                g.fragments
                    .iter()
                    .any(|f| (f.height.to_f32() - 30.0).abs() < 0.5)
            })
            .collect();
        assert_eq!(entries.len(), 1, "exactly one fixed entry");
        let (_, g) = entries[0];
        assert_eq!(g.fragments.len(), 1);
        let frag = &g.fragments[0];
        // viewport_h_px=800, height=30 → bottom edge sits at 800 → top at 770.
        // body has zero height (no in-flow content), so body_offset_xy=(0,0).
        let frag_y = frag.y.to_f32();
        assert!(
            (frag_y - 770.0).abs() < 1.0,
            "bottom:0 fixed should resolve to y=770 (viewport_h - height); got {frag_y}",
        );
    }

    /// fulgur-orcx: `position: fixed` uses `bottom` anchoring against
    /// viewport-anchored CB. When both values are sub-pixel, resolving
    /// via the exact computed formula and rounding order used by Taffy
    /// keeps fixed root and abs-in-relative reference paths aligned.
    /// Without this, fixed-path can land 0.5px lower and fail
    /// WPT fixedpos-009-print by halo edge.
    #[test]
    fn position_fixed_bottom_zero_rounds_like_taffy_with_fractional_viewport_height() {
        let html = r#"
            <html><body style="margin:0">
              <div style="position: fixed; right: 0; bottom: 0; width: 36px; height: 36px">
              </div>
            </body></html>
        "#;
        let mut doc = parse(html, 600.0);
        crate::blitz_adapter::relayout_position_fixed(&mut doc, 600.0, 800.6);
        let mut geom = PaginationGeometryTable::new();
        super::append_position_fixed_fragments(&mut geom, doc.deref_mut(), 1, 600.0, 800.6);

        let entries: Vec<_> = geom
            .iter()
            .filter(|(_, g)| {
                g.fragments
                    .iter()
                    .any(|f| (f.width.to_f32() - 36.0).abs() < 0.5)
            })
            .collect();
        assert_eq!(entries.len(), 1, "expected one fixed entry");
        let frag = entries[0].1.fragments.first().unwrap();
        assert_eq!(frag.page_index, 0, "expected fixed fragment only on page 0");
        // With Taffy-like rounding: round(cb_h - b) - round(h) => round(800.6)-36 = 765.
        let frag_y = frag.y.to_f32();
        assert!(
            (frag_y - 765.0).abs() < 0.25,
            "fractional fixed bottom anchor should resolve to y≈765; got {frag_y}",
        );
    }

    #[test]
    fn position_absolute_body_direct_bottom_viewport_page_stride_keeps_page_local_y_stable() {
        let html = r#"
            <html><body style="margin:0">
              <div style="position: absolute; bottom: -971px; height: 19px">x</div>
            </body></html>
        "#;
        let mut doc = parse(html, 600.0);
        let mut geom = PaginationGeometryTable::new();
        super::append_position_absolute_body_direct_fragments(
            &mut geom,
            doc.deref_mut(),
            3,
            600.0,
            971.338_87,
            None,
        );

        let frag = geom
            .values()
            .flat_map(|g| &g.fragments)
            .find(|f| f.page_index == 1 && (f.height.to_f32() - 19.0).abs() < 0.5)
            .expect("absolute bottom:-viewport fragment should land on page 1");
        let frag_y = frag.y.to_f32();
        assert!(
            (frag_y - 952.0).abs() < 0.01,
            "absolute ref fragment should keep the same page-local bottom anchor as fixed; got {frag_y}",
        );
    }

    /// fulgur-a8m5: body's collapsed-margin offset (e.g. an in-flow
    /// child with `margin-top:4em`) appears in
    /// `drawables.body_offset_pt`, which the v2 dispatch path adds to
    /// every fragment's y. Viewport-anchored fixed elements must
    /// subtract that offset at storage time so the dispatched y lands
    /// at the page-relative position the CSS asks for. Locks the math
    /// PDF y = margin_top_pt + body_offset_pt + (frag.y_pt) — for
    /// `top:0` we want PDF y = margin_top_pt, so frag.y_px must equal
    /// `-body_offset_y_px`.
    #[test]
    fn position_fixed_top_zero_compensates_for_body_offset() {
        // The in-flow div pushes body's content area down by ~4em.
        let html = r#"
            <html><body>
              <div style="margin-top:4em">x</div>
              <div style="position: fixed; top: 0; height: 30px"></div>
            </body></html>
        "#;
        let mut doc = parse(html, 600.0);
        crate::blitz_adapter::relayout_position_fixed(&mut doc, 600.0, 800.0);
        let body_y_px = super::body_origin_in_px(doc.deref_mut()).1;
        // Sanity: body_offset must be non-zero, otherwise the test is
        // not exercising compensation at all.
        assert!(
            body_y_px > 0.5,
            "test assumes body has a non-zero offset; got {body_y_px}"
        );
        let mut geom = PaginationGeometryTable::new();
        super::append_position_fixed_fragments(&mut geom, doc.deref_mut(), 1, 600.0, 800.0);

        let entries: Vec<_> = geom
            .iter()
            .filter(|(_, g)| {
                g.fragments
                    .iter()
                    .any(|f| (f.height.to_f32() - 30.0).abs() < 0.5)
            })
            .collect();
        assert_eq!(entries.len(), 1, "exactly one fixed entry");
        let frag = entries[0].1.fragments.first().unwrap();
        // top:0 → resolved_y=0 → stored_y = 0 - body_y_px = -body_y_px.
        let frag_y = frag.y.to_f32();
        assert!(
            (frag_y - (-body_y_px)).abs() < 0.5,
            "top:0 fixed frag.y must be -body_offset (={}); got {}",
            -body_y_px,
            frag_y
        );
    }

    /// fulgur-4m16: when a `position: fixed` root has a sized
    /// block-element child, the child must also receive per-page
    /// repeated fragments. v2 dispatch reads
    /// `pagination_geometry[node_id]` and never recurses into a fixed
    /// root's subtree, so without per-descendant fragments the child
    /// is never drawn (WPT fixedpos-009: a `<div class="pencil"
    /// style="width:36px; height:36px">` inside the fixed root never
    /// renders, leaving every page blank where the pencil should be).
    #[test]
    fn position_fixed_emits_fragments_for_block_descendants() {
        // Use shrink-to-fit-friendly width / height on the fixed root
        // so Taffy gives it a definite size; otherwise an unsized fixed
        // root inherits available_space (600 wide), which obscures the
        // root-vs-child position relationship the test pins. The bug
        // being tested (descendants missing from geometry) is
        // independent of root sizing.
        let html = r#"
            <html><body style="margin:0">
              <div style="position: fixed; bottom: 0; width: 36px; height: 36px">
                <div style="width: 36px; height: 36px"></div>
              </div>
            </body></html>
        "#;
        let mut doc = parse(html, 600.0);
        crate::blitz_adapter::relayout_position_fixed(&mut doc, 600.0, 800.0);
        let mut geom = PaginationGeometryTable::new();
        super::append_position_fixed_fragments(&mut geom, doc.deref_mut(), 2, 600.0, 800.0);

        // Both root and its 36×36 child must appear in `geom`. The
        // root's fragments come from the existing inset-resolution
        // path; the child's fragments come from the new descendants
        // walker (fulgur-4m16). Without that walker, only one entry
        // (the root) shows up.
        let entries: Vec<_> = geom
            .iter()
            .filter(|(_, g)| {
                g.fragments.iter().any(|f| {
                    (f.width.to_f32() - 36.0).abs() < 0.5 && (f.height.to_f32() - 36.0).abs() < 0.5
                })
            })
            .collect();
        assert_eq!(
            entries.len(),
            2,
            "expected 2 entries (fixed root + child), got {} — fulgur-4m16: \
             without record_fixed_subtree_descendants the child entry is missing",
            entries.len(),
        );

        // Both must be `is_repeat = true` with one fragment per page.
        for (_, g) in &entries {
            assert!(g.is_repeat, "entry must be is_repeat=true");
            assert_eq!(g.fragments.len(), 2, "entry: one fragment per page");
            let pages_seen: Vec<u32> = g.fragments.iter().map(|f| f.page_index).collect();
            assert_eq!(pages_seen, vec![0u32, 1u32]);
        }

        // Both entries' first fragments must agree on (x, y) because
        // the child's `final_layout.location` inside the root is
        // (0, 0) (no padding/margin/border on the root). A divergence
        // here would mean the descendants walker is computing offsets
        // wrong.
        let f0 = &entries[0].1.fragments[0];
        let f1 = &entries[1].1.fragments[0];
        let f0x = f0.x.to_f32();
        let f0y = f0.y.to_f32();
        let f1x = f1.x.to_f32();
        let f1y = f1.y.to_f32();
        assert!(
            (f0x - f1x).abs() < 0.5 && (f0y - f1y).abs() < 0.5,
            "root and child must share (x, y); got root=({f0x},{f0y}) child=({f1x},{f1y})",
        );

        // Pin the y coordinate: bottom:0 with height=36 in an 800px
        // viewport places the box top at y=764. body is empty so
        // body_offset_xy=(0,0).
        assert!(
            (f0y - 764.0).abs() < 1.0,
            "bottom:0 fixed (h=36) must resolve to y=764 (viewport_h - h); got {f0y}",
        );
    }

    /// fulgur-a8m5: body-direct `position: absolute` with `bottom: 0`
    /// should land at the bottom of page 0 with its descendant Paragraph
    /// fragments at the same position. The fragmenter unconditionally
    /// skips out-of-flow children, so this pass is the only thing that
    /// puts these abs body-direct nodes into `pagination_geometry` for
    /// v2 dispatch (WPT fixedpos-001 ref, fixedpos-008 ref).
    #[test]
    fn position_absolute_body_direct_bottom_zero_lands_on_page_zero() {
        let html = r#"
            <html><body style="margin:0">
              <div style="position: absolute; bottom: 0; height: 30px">x</div>
            </body></html>
        "#;
        let mut doc = parse(html, 600.0);
        let mut geom = PaginationGeometryTable::new();
        super::append_position_absolute_body_direct_fragments(
            &mut geom,
            doc.deref_mut(),
            1,
            600.0,
            800.0,
            None,
        );

        // Locate the abs div by height=30.
        let mut found = None;
        for g in geom.values() {
            for f in &g.fragments {
                if (f.height.to_f32() - 30.0).abs() < 0.5 {
                    found = Some(f.clone());
                }
            }
        }
        let frag = found.expect("abs body-direct fragment for bottom:0 must be emitted");
        assert_eq!(frag.page_index, 0);
        // Same math as the fixed case: body has zero height, so
        // body_offset compensation is a no-op and viewport-CB
        // resolution gives y = 800 - 30 = 770.
        let frag_y = frag.y.to_f32();
        assert!(
            (frag_y - 770.0).abs() < 1.0,
            "abs body-direct bottom:0 should land at y=770; got {frag_y}",
        );
    }

    /// fulgur-z4zc: a body-direct `position:absolute` subtree whose
    /// viewport-CB y range crosses page boundaries must emit geometry on
    /// every intersected page. The main fragmenter skips absolute OOF
    /// children, so `append_position_absolute_body_direct_fragments` is
    /// responsible for recording these page-local placements.
    #[test]
    fn position_absolute_body_direct_overflow_emits_fragments_on_each_page() {
        let html = r#"
            <html><body style="margin:0">
              <div style="position: absolute; top: 0; width: 100px; height: 1800px">
                <div style="width: 50px; height: 1800px"></div>
              </div>
            </body></html>
        "#;
        let mut doc = parse(html, 600.0);
        let mut geom = PaginationGeometryTable::new();
        super::append_position_absolute_body_direct_fragments(
            &mut geom,
            doc.deref_mut(),
            1,
            600.0,
            800.0,
            None,
        );

        let mut tall_entries: Vec<Vec<u32>> = geom
            .values()
            .filter(|g| {
                g.fragments
                    .iter()
                    .any(|f| (f.height.to_f32() - 1800.0).abs() < 0.5)
            })
            .map(|g| {
                let mut pages: Vec<u32> = g.fragments.iter().map(|f| f.page_index).collect();
                pages.sort_unstable();
                pages
            })
            .collect();
        tall_entries.sort();

        assert_eq!(
            tall_entries,
            vec![vec![0, 1, 2], vec![0, 1, 2]],
            "expected absolute root and in-flow child to emit fragments on pages 0, 1, and 2; got {tall_entries:?}"
        );
    }

    /// fulgur-2m6w: a body-direct `position:absolute` node positioned far
    /// beyond the page budget (`top: 99999999px`) must not extend the page
    /// count without bound. The abs path emits one fragment per intersected
    /// page and `descendant_total_pages` feeds `implied_page_count`, so an
    /// unclamped page index from a tiny box makes `render_v2` allocate and
    /// render ~10^5 pages — the same small-input DoS the body-direct slice
    /// cap blocks, reached via the absolute-positioning path (Codex review
    /// on PR #501). Without the clamp this input lands at page ~125000;
    /// page indices are clamped to `MAX_PAGES`.
    #[test]
    fn position_absolute_far_offset_is_page_capped() {
        let html = r#"
            <html><body style="margin:0">
              <div style="position: absolute; top: 99999999px; width: 10px; height: 10px"></div>
            </body></html>
        "#;
        let mut doc = parse(html, 600.0);
        let mut geom = PaginationGeometryTable::new();
        super::append_position_absolute_body_direct_fragments(
            &mut geom,
            doc.deref_mut(),
            1,
            600.0,
            800.0,
            None,
        );
        // The fragment must still be emitted (not silently dropped) — just
        // pinned to the cap page rather than page ~125000.
        let max_page = geom
            .values()
            .flat_map(|g| g.fragments.iter())
            .map(|f| f.page_index)
            .max()
            .expect("abs fragment must be emitted");
        assert!(
            max_page <= crate::MAX_PAGES,
            "abs page index must be clamped to MAX_PAGES ({}), got {max_page}",
            crate::MAX_PAGES,
        );
    }

    /// fulgur-2m6w (Codex review on PR #501): the `MAX_PAGES` clamp must
    /// apply ONLY to the page-extension path. When `total_pages` legitimately
    /// exceeds `MAX_PAGES` (many ordinary in-flow pages — input-proportional,
    /// not amplified), a NON-extending absolute element starting at an
    /// in-budget page above the cap must emit a single fragment at its real
    /// page, not a spurious run from `MAX_PAGES` through the real page.
    #[test]
    fn position_absolute_in_budget_start_above_cap_not_clamped() {
        let page_h = 800.0_f32;
        let start_page = crate::MAX_PAGES + 20_000; // > MAX_PAGES
        let total_pages = start_page + 5; // in-budget
        let top = page_h * start_page as f32;
        // In-flow `<p>` makes `body_has_in_flow_content` true, so
        // `may_extend_pages` is false → the non-extending branch.
        let html = format!(
            r#"<html><body style="margin:0">
                 <p>in-flow</p>
                 <div style="position:absolute; top:{top}px; width:10px; height:10px"></div>
               </body></html>"#
        );
        let mut doc = parse(&html, 600.0);
        let mut geom = PaginationGeometryTable::new();
        super::append_position_absolute_body_direct_fragments(
            &mut geom,
            doc.deref_mut(),
            total_pages,
            600.0,
            page_h,
            None,
        );
        // Isolate the 10px-wide abs node's fragments.
        let abs_pages: Vec<u32> = geom
            .values()
            .filter(|g| {
                g.fragments
                    .iter()
                    .any(|f| (f.width.to_f32() - 10.0).abs() < 0.5)
            })
            .flat_map(|g| g.fragments.iter().map(|f| f.page_index))
            .collect();
        assert_eq!(
            abs_pages,
            vec![start_page],
            "non-extending in-budget abs must emit only at its real page \
             (no spurious clamp run), got {abs_pages:?}",
        );
    }

    #[test]
    fn position_absolute_body_direct_expanded_pages_reach_later_text() {
        let html = r#"
            <html><body style="margin:0">
              <div style="position: absolute; top: 0; width: 100%; background: yellow">
                <div style="contain: size; width: 50px; height: 1800px"></div>
                This text should land after the contained child.
              </div>
            </body></html>
        "#;
        let mut doc = parse(html, 600.0);
        let mut geom = PaginationGeometryTable::new();
        super::append_position_absolute_body_direct_fragments(
            &mut geom,
            doc.deref_mut(),
            1,
            600.0,
            800.0,
            None,
        );

        let has_later_text_fragment = geom.values().any(|g| {
            g.fragments.iter().any(|f| {
                f.page_index == 1
                    && f.height > crate::units::Px::ZERO
                    && f.height < 100.0_f32.as_px()
            })
        });

        assert!(
            has_later_text_fragment,
            "expected later text/anonymous fragment on page 1; got {geom:?}"
        );
    }

    #[test]
    fn position_fixed_repeats_on_pages_added_by_body_direct_absolute() {
        let html = r#"
            <html><body style="margin:0">
              <div style="position: fixed; top: 0; width: 10px; height: 20px"></div>
              <div style="position: absolute; top: 0; width: 100px; height: 1200px"></div>
            </body></html>
        "#;
        let engine = crate::Engine::builder().build();
        let (_, geom) = engine.build_drawables_and_geometry_for_testing_no_gcpm(html);

        let fixed_pages = geom
            .values()
            .find(|g| {
                g.is_repeat
                    && g.fragments.iter().any(|f| {
                        (f.width.to_f32() - 10.0).abs() < 0.5
                            && (f.height.to_f32() - 20.0).abs() < 0.5
                    })
            })
            .map(|g| {
                let mut pages: Vec<u32> = g.fragments.iter().map(|f| f.page_index).collect();
                pages.sort_unstable();
                pages
            });

        assert_eq!(fixed_pages, Some(vec![0, 1]));
    }

    #[test]
    fn fixed_subtree_fragment_total_is_bounded() {
        // Security regression: a `position: fixed` root and every in-flow
        // descendant each emit one fragment per page → O(nodes × pages).
        // The aggregate MAX_SUBTREE_PAGE_FRAGMENTS budget caps the retained
        // total regardless of how many descendants the subtree has.
        let mut kids = String::new();
        for _ in 0..20_000 {
            kids.push_str(r#"<div style="height:1px">x</div>"#);
        }
        let html = format!(
            r#"<html><body style="margin:0">
              <div style="position: fixed; top:0; width:50px; height:50px">{kids}</div>
              <div style="height:100000px"></div>
            </body></html>"#
        );
        let engine = crate::Engine::builder().build();
        let (_, geom) = engine.build_drawables_and_geometry_for_testing_no_gcpm(&html);
        let total: usize = geom
            .values()
            .filter(|g| g.is_repeat)
            .map(|g| g.fragments.len())
            .sum();
        assert!(
            total <= crate::MAX_SUBTREE_PAGE_FRAGMENTS,
            "fixed fragment total must be bounded, got {total}"
        );
    }

    #[test]
    fn absolute_subtree_fragment_total_is_bounded() {
        // Security regression (same class as fixed-subtree fragments): the
        // body-direct absolute pass records, for every node in each absolute
        // subtree, one fragment per page the node intersects
        // (`first_page..=last_page`, bounded per-node by MAX_PAGES). Many
        // page-spanning absolute elements amplify to O(nodes × pages). The
        // aggregate MAX_SUBTREE_PAGE_FRAGMENTS budget caps the retained total.
        let mut sibs = String::new();
        for _ in 0..15_000 {
            sibs.push_str(
                r#"<div style="position:absolute; top:0; width:10px; height:200000px"></div>"#,
            );
        }
        let html = format!(r#"<html><body style="margin:0">{sibs}</body></html>"#);
        let engine = crate::Engine::builder().build();
        let (_, geom) = engine.build_drawables_and_geometry_for_testing_no_gcpm(&html);
        let total: usize = geom.values().map(|g| g.fragments.len()).sum();
        // The absolute pass is capped at MAX_SUBTREE_PAGE_FRAGMENTS; the sum
        // also counts incidental non-absolute fragments (root/body/in-flow),
        // which are themselves bounded by MAX_PAGES (a single in-flow flow).
        // Uncapped this scenario emits ~3M fragments, so the budget clearly
        // fired.
        assert!(
            total <= crate::MAX_SUBTREE_PAGE_FRAGMENTS + crate::MAX_PAGES as usize,
            "absolute fragment total must be bounded, got {total}"
        );
    }

    #[test]
    fn position_absolute_body_direct_tiny_overflow_reaches_next_page() {
        let html = r#"
            <html><body style="margin:0">
              <div id="tiny" style="position: absolute; top: 0; width: 100px; height: 801px"></div>
              <div id="exact" style="position: absolute; top: 0; width: 100px; height: 800px"></div>
            </body></html>
        "#;
        let mut doc = parse(html, 600.0);
        // Reuses the module-level `find_by_id` helper (see the
        // pagination-cap tests) instead of redefining it here.
        let tiny_id = find_by_id(doc.deref_mut(), "tiny").expect("tiny abs node");
        doc.deref_mut()
            .get_node_mut(tiny_id)
            .expect("tiny abs node")
            .final_layout
            .size
            .height = 800.1;
        let mut geom = PaginationGeometryTable::new();
        super::append_position_absolute_body_direct_fragments(
            &mut geom,
            doc.deref_mut(),
            2,
            600.0,
            800.0,
            None,
        );

        let mut tiny_overflow_pages = None;
        let mut exact_boundary_pages = None;
        for g in geom.values() {
            if g.fragments
                .iter()
                .any(|f| (f.height.to_f32() - 800.1).abs() < 0.05)
            {
                let mut pages: Vec<u32> = g.fragments.iter().map(|f| f.page_index).collect();
                pages.sort_unstable();
                tiny_overflow_pages = Some(pages);
            }
            if g.fragments
                .iter()
                .any(|f| (f.height.to_f32() - 800.0).abs() < 0.05)
            {
                let mut pages: Vec<u32> = g.fragments.iter().map(|f| f.page_index).collect();
                pages.sort_unstable();
                exact_boundary_pages = Some(pages);
            }
        }

        assert_eq!(tiny_overflow_pages, Some(vec![0, 1]));
        assert_eq!(exact_boundary_pages, Some(vec![0]));
    }

    #[test]
    fn position_absolute_body_direct_height_overflow_extends_to_last_page() {
        let html = r#"
            <html><body style="margin:0">
              <div style="position: absolute; top: 0; width: 100px; height: 1px"></div>
            </body></html>
        "#;
        let mut doc = parse(html, 600.0);
        let abs_id = find_node_by_local_name(&doc, "div").expect("abs div");
        doc.deref_mut()
            .get_node_mut(abs_id)
            .expect("abs div")
            .final_layout
            .size
            .height = f32::MAX;
        let mut geom = PaginationGeometryTable::new();
        super::record_subtree_fragments_at_offset(
            &mut geom,
            doc.deref_mut(),
            abs_id,
            (0.0, f32::MAX),
            (0.0, 0.0),
            f32::MAX,
            f32::MAX,
            3,
            true,
            &mut 0,
        );

        let pages: Vec<u32> = geom
            .get(&abs_id)
            .expect("abs div geometry")
            .fragments
            .iter()
            .map(|f| f.page_index)
            .collect();
        assert_eq!(pages, vec![1, 2]);
    }

    /// Exercises `PaginationLayoutTree`'s `LayoutPartialTree` /
    /// `RoundTree` / `CacheTree` / `TraversePartialTree` impls
    /// at runtime by routing body's layout through
    /// `taffy::compute_root_layout`. Production reaches geometry via
    /// `fragment_pagination_root` directly (see the docstring on
    /// `drive_taffy_root_layout` for why), so this test is the only
    /// runtime user of those trait impls — without it, `cargo build`
    /// would still type-check the impls but no code path would actually
    /// invoke them. Asserts the geometry the Taffy-driven path produces
    /// matches the direct walk used in production.
    ///
    /// Both sides feed the same `ColumnStyleTable` so the parity check
    /// covers the break-style-aware code path that production wires
    /// through `run_pass_with_break_styles`. The fixture sets
    /// `break-before: page` on the middle child so the geometry differs
    /// from the style-unaware case (without the table all three blocks
    /// pack onto page 0; with it, the middle block opens page 1).
    #[test]
    fn taffy_driven_dispatch_matches_direct_walk() {
        let html = r#"
            <html><body>
              <div style="height: 200px"></div>
              <div style="break-before: page; height: 200px"></div>
              <div style="height: 200px"></div>
            </body></html>
        "#;

        let direct_geom = {
            let mut doc = parse(html, 600.0);
            let table = blitz_adapter::extract_column_style_table(&doc, &[]);
            super::run_pass_with_break_styles(doc.deref_mut(), 800.0_f32.as_px(), &table)
        };

        let taffy_geom = {
            let mut doc = parse(html, 600.0);
            let table = blitz_adapter::extract_column_style_table(&doc, &[]);
            let mut tree = PaginationLayoutTree::new(doc.deref_mut(), 800.0);
            tree.column_styles = Some(&table);
            tree.drive_taffy_root_layout();
            tree.take_geometry()
        };

        // Sanity: the break-* branch actually fired — page_index 1
        // appears at least once in the direct geometry.
        assert!(
            direct_geom
                .values()
                .flat_map(|g| g.fragments.iter())
                .any(|f| f.page_index == 1),
            "expected break-before: page to push a child onto page 1, got {direct_geom:?}"
        );

        assert_eq!(direct_geom.len(), taffy_geom.len());
        for (id, direct) in &direct_geom {
            let taffy = taffy_geom.get(id).expect("same node id in both passes");
            assert_eq!(direct.fragments, taffy.fragments, "node {id}");
        }
    }

    /// fulgur-kv0r: parallel siblings in a grid / flex parent should
    /// share the same page-local y when they share Taffy's
    /// `layout.location.y`. Pre-fix, `fragment_block_subtree`
    /// advanced `cursor_y` after each child via `cursor_y += child_h`,
    /// so card 2 (Taffy y=0) was recorded at y=200 (= card 1's
    /// height) in geometry. Post-fix the loop reads
    /// `child_page_y = page_start_y + (this_top_in_parent - page_taffy_origin)`
    /// directly from Taffy, and updates `cursor_y` only as a row's
    /// max bottom for break / overflow checks.
    #[test]
    fn fragment_block_subtree_grid_parallel_siblings_share_page_y() {
        // Two cells in a 2-column grid row, each 100px tall and
        // 100px wide so the grid container distinguishes them by x.
        // Pre-fix: card 2 placed at y=100 (cursor-advanced after
        // card 1). Post-fix: card 2 placed at y=0 (Taffy `location.y`).
        let html = r#"
            <html><body style="margin: 0; padding: 0">
              <div style="display: grid; grid-template-columns: 100px 100px; width: 200px;">
                <div style="height: 100px; width: 100px"></div>
                <div style="height: 100px; width: 100px"></div>
              </div>
            </body></html>
        "#;
        let mut doc = parse(html, 600.0);
        let table = blitz_adapter::extract_column_style_table(&doc, &[]);
        let geom = super::run_pass_with_break_styles(doc.deref_mut(), 800.0_f32.as_px(), &table);

        // Filter to fragments whose width is exactly the cell width
        // (100) — that's only the two cards. Grid container has
        // width 200 (two columns), html / body have viewport width.
        let card_y: Vec<f32> = geom
            .values()
            .flat_map(|g| g.fragments.iter())
            .filter(|f| {
                f.page_index == 0
                    && (f.height.to_f32() - 100.0).abs() < 0.5
                    && (f.width.to_f32() - 100.0).abs() < 0.5
            })
            .map(|f| f.y.to_f32())
            .collect();
        assert_eq!(
            card_y.len(),
            2,
            "expected two grid cells (100×100) on page 0, got {card_y:?}"
        );
        for y in &card_y {
            assert!(
                y.abs() < 0.5,
                "grid parallel siblings must share y=0, got {y} (pre-fix: card 2 at y=100 due \
                 to cursor-advance)",
            );
        }
    }

    #[test]
    fn fragment_block_subtree_following_block_continues_after_split_child_tail() {
        let html = r#"
            <html><body style="margin: 0; padding: 0">
              <section style="width: 220px;">
                <div style="height: 100px; width: 200px"></div>
                <div style="display: grid; grid-template-columns: 100px 100px; width: 200px;">
                  <div style="height: 100px; width: 100px"></div>
                  <div style="height: 100px; width: 100px"></div>
                  <div style="height: 100px; width: 100px"></div>
                  <div style="height: 100px; width: 100px"></div>
                </div>
                <h2 style="height: 30px; width: 200px; margin: 0">after grid</h2>
              </section>
            </body></html>
        "#;
        let mut doc = parse(html, 600.0);
        let table = blitz_adapter::extract_column_style_table(&doc, &[]);
        let geom = super::run_pass_with_break_styles(doc.deref_mut(), 250.0_f32.as_px(), &table);

        let mut candidates: Vec<_> = geom
            .values()
            .flat_map(|g| g.fragments.iter())
            .filter(|f| f.page_index == 1 && (f.height.to_f32() - 30.0).abs() < 0.5)
            .collect();
        candidates.sort_by(|a, b| a.y.partial_cmp(&b.y).unwrap());
        let h2 = candidates
            .first()
            .expect("expected the trailing h2 to land on page 1");
        let h2_y = h2.y.to_f32();
        assert!(
            h2_y >= 100.0,
            "block sibling after split grid must continue after the grid tail; got y={h2_y} (pre-fix: y=0 overlaps the tail)",
        );
    }

    /// fulgur-2m6w: a nested child with a non-finite Taffy height must not
    /// poison `cursor_y` inside the recursive splitter. The grid pattern
    /// routes the section through `fragment_block_subtree` (250px content vs
    /// 150px strip); a `+inf` height injected into one cell is sanitized to
    /// zero so the recursion neither panics nor produces a non-finite /
    /// unbounded page count, and the node is still recorded in geometry.
    #[test]
    fn fragment_block_subtree_non_finite_child_height_is_sanitized() {
        let html = r#"
            <html><body style="margin: 0; padding: 0">
              <section style="width: 220px;">
                <div style="display: grid; grid-template-columns: 100px 100px; width: 200px;">
                  <div id="bad" style="height: 100px; width: 100px"></div>
                  <div style="height: 100px; width: 100px"></div>
                  <div style="height: 100px; width: 100px"></div>
                  <div style="height: 100px; width: 100px"></div>
                </div>
              </section>
            </body></html>
        "#;
        let mut doc = parse(html, 600.0);
        let bad = find_by_id(doc.deref_mut(), "bad").expect("div#bad");
        doc.deref_mut()
            .get_node_mut(bad)
            .expect("div#bad")
            .final_layout
            .size
            .height = f32::INFINITY;
        let table = blitz_adapter::extract_column_style_table(&doc, &[]);
        let geom = super::run_pass_with_break_styles(doc.deref_mut(), 150.0_f32.as_px(), &table);
        // Load-bearing assertion: without the guard the injected `+inf`
        // reaches a Fragment height and poisons `cursor_y`, so emitted
        // fragments carry non-finite `y` / `height`. The guard zeroes it,
        // keeping every emitted coordinate finite.
        for (id, g) in geom.iter() {
            for f in &g.fragments {
                let fy = f.y.to_f32();
                let fh = f.height.to_f32();
                assert!(
                    fy.is_finite() && fh.is_finite(),
                    "node {id}: non-finite fragment y={fy} height={fh} leaked through \
                     fragment_block_subtree",
                );
            }
        }
        assert!(
            geom.contains_key(&bad),
            "nested non-finite-height node must still be recorded",
        );
    }

    #[test]
    fn fragment_block_subtree_following_block_continues_after_split_flex_tail() {
        let html = r#"
            <html><body style="margin: 0; padding: 0">
              <section style="width: 220px;">
                <div style="height: 100px; width: 200px"></div>
                <div style="display: flex; flex-wrap: wrap; width: 200px;">
                  <div style="height: 100px; width: 100px"></div>
                  <div style="height: 100px; width: 100px"></div>
                  <div style="height: 100px; width: 100px"></div>
                  <div style="height: 100px; width: 100px"></div>
                </div>
                <h2 style="height: 30px; width: 200px; margin: 0">after flex</h2>
              </section>
            </body></html>
        "#;
        let mut doc = parse(html, 600.0);
        let table = blitz_adapter::extract_column_style_table(&doc, &[]);
        let geom = super::run_pass_with_break_styles(doc.deref_mut(), 250.0_f32.as_px(), &table);

        let mut candidates: Vec<_> = geom
            .values()
            .flat_map(|g| g.fragments.iter())
            .filter(|f| f.page_index == 1 && (f.height.to_f32() - 30.0).abs() < 0.5)
            .collect();
        candidates.sort_by(|a, b| a.y.partial_cmp(&b.y).unwrap());
        let h2 = candidates
            .first()
            .expect("expected the trailing h2 to land on page 1");
        let h2_y = h2.y.to_f32();
        assert!(
            h2_y >= 100.0,
            "block sibling after split flex must continue after the flex tail; got y={h2_y} (pre-fix: y=0 overlaps the tail)",
        );
    }

    #[test]
    fn fragment_block_subtree_grid_later_row_parallel_siblings_share_page_y() {
        let html = r#"
            <html><body style="margin: 0; padding: 0">
              <section style="width: 220px;">
                <div style="height: 100px; width: 200px"></div>
                <div style="display: grid; grid-template-columns: 100px 100px; width: 200px;">
                  <div style="height: 100px; width: 100px"></div>
                  <div style="height: 100px; width: 100px"></div>
                  <div style="height: 100px; width: 100px"></div>
                  <div style="height: 100px; width: 100px"></div>
                </div>
              </section>
            </body></html>
        "#;
        let mut doc = parse(html, 600.0);
        let table = blitz_adapter::extract_column_style_table(&doc, &[]);
        let geom = super::run_pass_with_break_styles(doc.deref_mut(), 250.0_f32.as_px(), &table);

        let mut cells: Vec<_> = geom
            .values()
            .flat_map(|g| g.fragments.iter())
            .filter(|f| {
                (f.height.to_f32() - 100.0).abs() < 0.5 && (f.width.to_f32() - 100.0).abs() < 0.5
            })
            .map(|f| (f.page_index, f.x.to_f32(), f.y.to_f32()))
            .collect();
        cells.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let page_one_cells: Vec<_> = cells.iter().filter(|(p, _, _)| *p == 1).collect();
        assert_eq!(
            page_one_cells.len(),
            2,
            "expected the second grid row's two cells on page 1, got {cells:?}"
        );
        assert!(
            (page_one_cells[0].2 - page_one_cells[1].2).abs() < 0.5,
            "parallel cells in the same later grid row must share y; got {cells:?}"
        );
    }

    #[test]
    fn fragment_block_subtree_flex_later_row_parallel_siblings_share_page_y() {
        let html = r#"
            <html><body style="margin: 0; padding: 0">
              <section style="width: 220px;">
                <div style="height: 100px; width: 200px"></div>
                <div style="display: flex; flex-wrap: wrap; width: 200px;">
                  <div style="height: 100px; width: 100px"></div>
                  <div style="height: 100px; width: 100px"></div>
                  <div style="height: 100px; width: 100px"></div>
                  <div style="height: 100px; width: 100px"></div>
                </div>
              </section>
            </body></html>
        "#;
        let mut doc = parse(html, 600.0);
        let table = blitz_adapter::extract_column_style_table(&doc, &[]);
        let geom = super::run_pass_with_break_styles(doc.deref_mut(), 250.0_f32.as_px(), &table);

        let mut cells: Vec<_> = geom
            .values()
            .flat_map(|g| g.fragments.iter())
            .filter(|f| {
                (f.height.to_f32() - 100.0).abs() < 0.5 && (f.width.to_f32() - 100.0).abs() < 0.5
            })
            .map(|f| (f.page_index, f.x.to_f32(), f.y.to_f32()))
            .collect();
        cells.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let page_one_cells: Vec<_> = cells.iter().filter(|(p, _, _)| *p == 1).collect();
        assert_eq!(
            page_one_cells.len(),
            2,
            "expected the second flex row's two cells on page 1, got {cells:?}"
        );
        assert!(
            (page_one_cells[0].2 - page_one_cells[1].2).abs() < 0.5,
            "parallel cells in the same later flex row must share y; got {cells:?}"
        );
    }

    #[test]
    fn fragment_block_subtree_grid_later_row_preserves_parallel_sibling_offset() {
        let html = r#"
            <html><body style="margin: 0; padding: 0">
              <section style="width: 220px;">
                <div style="height: 100px; width: 200px"></div>
                <div style="display: grid; grid-template-columns: 100px 100px; align-items: start; width: 200px;">
                  <div style="height: 100px; width: 100px"></div>
                  <div style="height: 100px; width: 100px"></div>
                  <div style="height: 80px; width: 100px; margin-top: 20px"></div>
                  <div style="height: 100px; width: 100px"></div>
                </div>
              </section>
            </body></html>
        "#;
        let mut doc = parse(html, 600.0);
        let table = blitz_adapter::extract_column_style_table(&doc, &[]);
        let geom = super::run_pass_with_break_styles(doc.deref_mut(), 250.0_f32.as_px(), &table);

        let mut page_one_cells: Vec<_> = geom
            .values()
            .flat_map(|g| g.fragments.iter())
            .filter(|f| f.page_index == 1 && (f.width.to_f32() - 100.0).abs() < 0.5)
            .map(|f| (f.height.to_f32(), f.x.to_f32(), f.y.to_f32()))
            .collect();
        page_one_cells.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let unshifted = page_one_cells
            .iter()
            .find(|(h, _, _)| (*h - 100.0).abs() < 0.5)
            .expect("expected unshifted second-row grid cell on page 1");
        assert!(
            (unshifted.2 + 20.0).abs() < 0.5,
            "same-row sibling must preserve its cross-axis offset relative to the split row; got {page_one_cells:?}"
        );
    }

    #[test]
    fn fragment_block_subtree_flex_later_row_preserves_parallel_sibling_offset() {
        let html = r#"
            <html><body style="margin: 0; padding: 0">
              <section style="width: 220px;">
                <div style="height: 100px; width: 200px"></div>
                <div style="display: flex; flex-wrap: wrap; align-items: flex-start; width: 200px;">
                  <div style="height: 100px; width: 100px"></div>
                  <div style="height: 100px; width: 100px"></div>
                  <div style="height: 80px; width: 100px; margin-top: 20px"></div>
                  <div style="height: 100px; width: 100px"></div>
                </div>
              </section>
            </body></html>
        "#;
        let mut doc = parse(html, 600.0);
        let table = blitz_adapter::extract_column_style_table(&doc, &[]);
        let geom = super::run_pass_with_break_styles(doc.deref_mut(), 250.0_f32.as_px(), &table);

        let mut page_one_cells: Vec<_> = geom
            .values()
            .flat_map(|g| g.fragments.iter())
            .filter(|f| f.page_index == 1 && (f.width.to_f32() - 100.0).abs() < 0.5)
            .map(|f| (f.height.to_f32(), f.x.to_f32(), f.y.to_f32()))
            .collect();
        page_one_cells.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let unshifted = page_one_cells
            .iter()
            .find(|(h, _, _)| (*h - 100.0).abs() < 0.5)
            .expect("expected unshifted second-row flex item on page 1");
        assert!(
            (unshifted.2 + 20.0).abs() < 0.5,
            "same-row sibling must preserve its cross-axis offset relative to the split row; got {page_one_cells:?}"
        );
    }

    #[test]
    fn fragment_block_subtree_grid_row_recursive_cells_share_page_y() {
        // 2 cell の grid row で、両 cell が inner content を持ち
        // recursion 経路を通る (`needs_recursion=true`) case。両 cell
        // が page 内に収まるサイズなので page boundary は跨がない。
        //
        // pre-fix: 右 cell の recursion が parent の `cursor_y`
        // (= 左 cell の bottom = 200) を引きずり、右 column の inner
        // div が y=200 (block flow stacking) に積まれる。
        //
        // post-fix: 両 cell とも row top y=0 から開始し、各 inner div
        // が y=0..50, y=50..100 に並ぶ。
        let html = r#"
            <html><body style="margin: 0; padding: 0">
              <div style="display: grid; grid-template-columns: 100px 100px; width: 200px;">
                <div style="width: 100px">
                  <div style="height: 50px; width: 100px"></div>
                  <div style="height: 50px; width: 100px"></div>
                </div>
                <div style="width: 100px">
                  <div style="height: 50px; width: 100px"></div>
                  <div style="height: 50px; width: 100px"></div>
                </div>
              </div>
            </body></html>
        "#;
        let mut doc = parse(html, 600.0);
        let table = blitz_adapter::extract_column_style_table(&doc, &[]);
        let geom = super::run_pass_with_break_styles(doc.deref_mut(), 800.0_f32.as_px(), &table);

        // 100×50 の inner div fragment 4 個を集める。
        let mut inner: Vec<(u32, f32, f32)> = geom
            .values()
            .flat_map(|g| g.fragments.iter())
            .filter(|f| {
                (f.width.to_f32() - 100.0).abs() < 0.5 && (f.height.to_f32() - 50.0).abs() < 0.5
            })
            .map(|f| (f.page_index, f.x.to_f32(), f.y.to_f32()))
            .collect();
        inner.sort_by(|a, b| a.partial_cmp(b).unwrap());

        assert_eq!(
            inner.len(),
            4,
            "expected 4 inner divs (2 per column × 2 columns), got inner={inner:?}"
        );

        // すべて page 0 に収まる
        assert!(
            inner.iter().all(|(p, _, _)| *p == 0),
            "all 4 inner divs must be on page 0, inner={inner:?}"
        );

        // 左 column (x=0): y=0 と y=50 の 2 個
        let left_ys: Vec<f32> = inner
            .iter()
            .filter(|(_, x, _)| x.abs() < 0.5)
            .map(|(_, _, y)| *y)
            .collect();
        let approx_eq = |a: &[f32], b: &[f32]| -> bool {
            a.len() == b.len() && a.iter().zip(b).all(|(x, y)| (x - y).abs() < 0.5)
        };
        assert!(
            approx_eq(&left_ys, &[0.0, 50.0]),
            "left column y, inner={inner:?}"
        );

        // 右 column (x=100): y=0 と y=50 の 2 個 (block flow になっていれば
        // y=100, y=150 になる)
        let right_ys: Vec<f32> = inner
            .iter()
            .filter(|(_, x, _)| (x - 100.0).abs() < 0.5)
            .map(|(_, _, y)| *y)
            .collect();
        assert!(
            approx_eq(&right_ys, &[0.0, 50.0]),
            "right column y must match left column (parallel siblings, not stacked), inner={inner:?}"
        );
    }

    #[test]
    fn fragment_block_subtree_flex_row_recursive_cells_share_page_y() {
        let html = r#"
            <html><body style="margin: 0; padding: 0">
              <div style="display: flex; width: 200px;">
                <div style="width: 100px; flex: 0 0 100px">
                  <div style="height: 50px; width: 100px"></div>
                  <div style="height: 50px; width: 100px"></div>
                </div>
                <div style="width: 100px; flex: 0 0 100px">
                  <div style="height: 50px; width: 100px"></div>
                  <div style="height: 50px; width: 100px"></div>
                </div>
              </div>
            </body></html>
        "#;
        let mut doc = parse(html, 600.0);
        let table = blitz_adapter::extract_column_style_table(&doc, &[]);
        let geom = super::run_pass_with_break_styles(doc.deref_mut(), 800.0_f32.as_px(), &table);

        let mut inner: Vec<(u32, f32, f32)> = geom
            .values()
            .flat_map(|g| g.fragments.iter())
            .filter(|f| {
                (f.width.to_f32() - 100.0).abs() < 0.5 && (f.height.to_f32() - 50.0).abs() < 0.5
            })
            .map(|f| (f.page_index, f.x.to_f32(), f.y.to_f32()))
            .collect();
        inner.sort_by(|a, b| a.partial_cmp(b).unwrap());

        assert_eq!(
            inner.len(),
            4,
            "expected 4 inner divs (2 per column × 2 columns), got inner={inner:?}"
        );
        assert!(
            inner.iter().all(|(p, _, _)| *p == 0),
            "all 4 inner divs must be on page 0, inner={inner:?}"
        );

        let left_ys: Vec<f32> = inner
            .iter()
            .filter(|(_, x, _)| x.abs() < 0.5)
            .map(|(_, _, y)| *y)
            .collect();
        let right_ys: Vec<f32> = inner
            .iter()
            .filter(|(_, x, _)| (x - 100.0).abs() < 0.5)
            .map(|(_, _, y)| *y)
            .collect();
        let approx_eq = |a: &[f32], b: &[f32]| -> bool {
            a.len() == b.len() && a.iter().zip(b).all(|(x, y)| (x - y).abs() < 0.5)
        };
        assert!(
            approx_eq(&left_ys, &[0.0, 50.0]),
            "left column y, inner={inner:?}"
        );
        assert!(
            approx_eq(&right_ys, &[0.0, 50.0]),
            "right column y must match left column (parallel siblings, not stacked), inner={inner:?}"
        );
    }

    /// fulgur-916y: a multicol container with a `column-span: all`
    /// child whose subtree exceeds one page must split across pages
    /// in the partition path. Pre-fix, the multicol gate
    /// (`!is_multicol`) blocked recursion, so the whole multicol
    /// container ended up as a single fragment regardless of
    /// overflow — fragmenter reported 1 page. Post-fix, the gate
    /// admits multicol containers that have a span:all child, so
    /// `fragment_block_subtree` recurses into the span subtree and
    /// splits it across pages via the regular block-flow logic.
    ///
    /// Pins `implied_page_count(geometry) >= 2` for the
    /// `multicol_span_all` integration fixture's HTML rendered with
    /// the fragmenter's strip height set small enough that the
    /// span:all section overflows page 0.
    #[test]
    fn fragment_pagination_root_recurses_into_multicol_with_span_all() {
        let mut long = String::new();
        for _ in 0..40 {
            long.push_str(
                "<p>Lorem ipsum dolor sit amet, consectetur adipiscing elit. \
                 Sed do eiusmod tempor incididunt ut labore et dolore magna \
                 aliqua. Ut enim ad minim veniam, quis nostrud exercitation.</p>",
            );
        }
        let html = format!(
            r#"<!doctype html><html><head><style>
                body {{ margin: 10pt; font-size: 10pt; }}
                .mc {{ column-count: 2; column-gap: 10pt; }}
                .span {{ column-span: all; }}
            </style></head><body>
              <div class="mc">
                <p>before column content.</p>
                <section class="span">{long}</section>
                <p>after column content.</p>
              </div>
            </body></html>"#,
            long = long
        );

        // 600 viewport, 400 page strip (small enough to overflow).
        let mut doc = parse(&html, 600.0);
        let table = blitz_adapter::extract_column_style_table(&doc, &[]);
        let geom = super::run_pass_with_break_styles(doc.deref_mut(), 400.0_f32.as_px(), &table);
        let pages = super::implied_page_count(&geom);
        assert!(
            pages >= 2,
            "expected multicol with span:all overflow to split into >=2 pages, got {pages}",
        );
    }

    /// fulgur-2s7p.1: a first in-flow child whose subtree contains a
    /// nested multi-line `<p>` (wrapped in one or more plain `<div>`s)
    /// must have its lines split across the page boundary, the same
    /// way a body-direct paragraph already does — it must not fall
    /// through to the block-child gate (`child_page_y > page_start_y`,
    /// this function's strip-overflow check) that can only push a
    /// *whole* child to the next page or emit it as one oversized
    /// fragment. Repro shape matches the reported bug: a sibling
    /// occupies part of page 0, so the nested `<p>` — the parent's
    /// first and only in-flow child — is itself mid-page and overflows
    /// the remaining strip. Pre-fix, `child_page_y == page_start_y` for
    /// this child (it's first), the strip-overflow gate never fires,
    /// and the entire paragraph (including the ~30 words that don't
    /// fit) is emitted as a single fragment overflowing the page
    /// bottom — silently lost once rendering clips to the page.
    ///
    /// Uses `margin: 150px 0` rather than the originally reported
    /// `padding: 150px 0` — see the identically-shaped end-to-end test
    /// in `crates/fulgur/tests/render_smoke.rs`
    /// (`fulgur_2s7p1_nested_first_child_overflow_continues_across_page`)
    /// for why: `padding-top` on inline roots is a separate,
    /// pre-existing, already documented Blitz limitation, verified to
    /// affect body-direct paragraphs identically on unmodified `main`,
    /// not something this fix touches.
    #[test]
    fn nested_inline_root_splits_at_line_boundary_when_first_child_overflows() {
        let mut words = String::new();
        for i in 0..120 {
            words.push_str(&format!("W{i:04} "));
        }
        let html = format!(
            r#"<!doctype html><html><body style="margin:0; font-size:14px">
                <div style="height:100px"></div>
                <div><div><p style="margin:150px 0; padding:0; line-height:20px">{words}</p></div></div>
            </body></html>"#
        );
        let mut doc = parse(&html, 500.0);

        fn find_p(doc: &blitz_dom::BaseDocument, node_id: usize) -> Option<usize> {
            let node = doc.get_node(node_id)?;
            if node
                .element_data()
                .is_some_and(|e| e.name.local.as_ref() == "p")
            {
                return Some(node_id);
            }
            for &child in &node.children {
                if let Some(found) = find_p(doc, child) {
                    return Some(found);
                }
            }
            None
        }
        let body_id = find_body_id(&doc).expect("body must exist");
        let p_id = find_p(&doc, body_id).expect("fixture must contain a <p>");

        let table = run_pass(doc.deref_mut(), 400.0);
        let p_geom = table.get(&p_id).expect("<p> must be recorded in geometry");

        assert!(
            p_geom.fragments.len() >= 2,
            "expected the nested paragraph to split across >=2 pages, got {:?}",
            p_geom.fragments
        );
        for frag in &p_geom.fragments {
            assert!(
                frag.y.to_f32() + frag.height.to_f32() <= 400.0 + 0.5,
                "fragment must not overflow the page strip: {frag:?}"
            );
        }
        let pages: std::collections::BTreeSet<u32> =
            p_geom.fragments.iter().map(|f| f.page_index).collect();
        assert_eq!(
            pages.len(),
            p_geom.fragments.len(),
            "each fragment should land on a distinct page: {:?}",
            p_geom.fragments
        );
    }

    /// fulgur-2s7p.1 (inverse-failure guard, epic `fulgur-2s7p` design
    /// note #2): the new inline-root split branch's own split-before
    /// pre-check reads `cursor_y > page_start_y` — the same style of
    /// proxy the epic's landmine list warns must not be misread as
    /// "real content already placed on this page". A parent's own
    /// `padding-top` alone (no preceding sibling) also advances
    /// `cursor_y` past `page_start_y` for its first child, exactly like
    /// real content would. If the pre-check fired on that basis alone
    /// regardless of whether the paragraph actually overflows, it would
    /// spuriously push a fresh page (and an extra parent fragment) for
    /// content that fits fine. Here the padding (50px) plus the
    /// paragraph's natural height comfortably fit one page strip
    /// (400px) — assert exactly one fragment for both the paragraph and
    /// its wrapping div, i.e. no spurious extra fragment was emitted.
    #[test]
    fn nested_inline_root_padding_top_alone_does_not_spawn_spurious_fragment() {
        let html = r#"<!doctype html><html><body style="margin:0; font-size:14px">
            <div id="wrap" style="padding-top:50px">
                <p style="margin:0; line-height:20px">one two three four five</p>
            </div>
        </body></html>"#;
        let mut doc = parse(html, 500.0);
        let wrap_id = find_by_id(&doc, "wrap").expect("div#wrap");

        fn find_p(doc: &blitz_dom::BaseDocument, node_id: usize) -> Option<usize> {
            let node = doc.get_node(node_id)?;
            if node
                .element_data()
                .is_some_and(|e| e.name.local.as_ref() == "p")
            {
                return Some(node_id);
            }
            for &child in &node.children {
                if let Some(found) = find_p(doc, child) {
                    return Some(found);
                }
            }
            None
        }
        let p_id = find_p(&doc, wrap_id).expect("fixture must contain a <p>");

        let table = run_pass(doc.deref_mut(), 400.0);
        let p_geom = table.get(&p_id).expect("<p> must be recorded in geometry");
        assert_eq!(
            p_geom.fragments.len(),
            1,
            "padding-top alone must not force a page split: {:?}",
            p_geom.fragments
        );
        let wrap_geom = table
            .get(&wrap_id)
            .expect("div#wrap must be recorded in geometry");
        assert_eq!(
            wrap_geom.fragments.len(),
            1,
            "padding-top alone must not spawn a spurious/ghost parent fragment: {:?}",
            wrap_geom.fragments
        );
    }

    /// fulgur-2s7p.1 (epic `fulgur-2s7p` design note #4 — break-before
    /// / break-after symmetry): forcing the same break point via
    /// `break-after: page` on the multi-line nested paragraph vs
    /// `break-before: page` on its sibling must close the wrapping
    /// div's page-0 fragment to the *same* height either way. The new
    /// inline-root split branch has its own `break_after_page` handling
    /// (mirroring the pre-existing block-child branches' pattern);
    /// `break-before` on the sibling is handled by this function's
    /// shared upstream check (unrelated to this fix). If cursor-derived
    /// height and full-remaining-strip-derived height ever disagreed
    /// between the two paths, the same logical break would produce a
    /// different-looking parent background/border depending on which
    /// side declared the break — this pins that they agree.
    #[test]
    fn nested_inline_root_break_after_vs_break_before_same_parent_height() {
        let make_html = |p1_style: &str, p2_style: &str| {
            format!(
                r#"<!doctype html><html><body style="margin:0; font-size:14px">
                    <div><div id="parent">
                        <p id="p1" style="{p1_style} margin:0; line-height:20px">one two three four five six seven eight nine ten eleven twelve</p>
                        <p id="p2" style="{p2_style} margin:0; line-height:20px">short tail</p>
                    </div></div>
                </body></html>"#
            )
        };
        let html_after = make_html("break-after:page;", "");
        let html_before = make_html("", "break-before:page;");

        let run = |html: &str| -> (usize, f32) {
            // Narrow viewport forces p1's 12 words to wrap across
            // multiple lines, so the assertion exercises the new
            // inline-root split branch's `break_after_page` handling
            // (only reached when `line_metrics.len() > 1`), not the
            // pre-existing single-line block-child path.
            let mut doc = parse(html, 150.0);
            let table_cs = blitz_adapter::extract_column_style_table(&doc, &[]);
            let parent_id = find_by_id(&doc, "parent").expect("div#parent");
            let p1_id = find_by_id(&doc, "p1").expect("p#p1");
            let lines = super::collect_inline_line_metrics(doc.get_node(p1_id).expect("p1 node"));
            let geom =
                super::run_pass_with_break_styles(doc.deref_mut(), 400.0_f32.as_px(), &table_cs);
            let parent_geom = geom.get(&parent_id).expect("div#parent must be recorded");
            let page0 = parent_geom
                .fragments
                .iter()
                .find(|f| f.page_index == 0)
                .expect("page 0 fragment for div#parent");
            (lines.len(), page0.height.to_f32())
        };

        let (lines_after, h_after) = run(&html_after);
        let (lines_before, h_before) = run(&html_before);
        assert!(
            lines_after > 1 && lines_before > 1,
            "fixture must wrap p1 to >1 line to exercise the new branch: after={lines_after} before={lines_before}"
        );
        assert!(
            (h_after - h_before).abs() < 0.5,
            "break-after vs break-before must close the parent fragment to the same height: after={h_after} before={h_before}"
        );
    }

    /// codex P1 review on PR #741 (fulgur-2s7p.1 follow-up): the new
    /// inline-root split branch's split-before pre-check advances
    /// `page_index` / `page_start_y` to a fresh page but, pre-fix, never
    /// rebased `page_taffy_origin` to the splitting child's own top.
    /// When the paragraph then fits entirely on that fresh page (no
    /// further split — `new_page_index == pre_split_page`), the
    /// `new_page_index > pre_split_page` rebase-pending path below never
    /// runs either, so `page_taffy_origin` stays stale. The FOLLOWING
    /// sibling then computes `child_page_y` from that stale origin and
    /// lands far past where the paragraph actually ended instead of
    /// immediately after it.
    ///
    /// Fixture: A (90px) pushes `cursor_y` to 90 on a 100px strip, then
    /// a narrow multi-line `<p>` (one word per line, comfortably under
    /// 100px total) doesn't fit the remaining 10px — triggering
    /// split-before — but fits whole on the fresh page. `div#after`
    /// must land immediately after the paragraph's single fragment on
    /// that same fresh page.
    #[test]
    fn nested_inline_root_split_before_rebases_taffy_origin_for_sibling() {
        let html = r#"<!doctype html><html><body style="margin:0; font-size:12px">
            <div>
                <div style="height:90px"></div>
                <p style="margin:0; padding:0; line-height:20px; width:20px">one two three four</p>
                <div id="after" style="height:20px"></div>
            </div>
        </body></html>"#;
        let mut doc = parse(html, 200.0);
        let after_id = find_by_id(&doc, "after").expect("div#after");

        fn find_p(doc: &blitz_dom::BaseDocument, node_id: usize) -> Option<usize> {
            let node = doc.get_node(node_id)?;
            if node
                .element_data()
                .is_some_and(|e| e.name.local.as_ref() == "p")
            {
                return Some(node_id);
            }
            for &child in &node.children {
                if let Some(found) = find_p(doc, child) {
                    return Some(found);
                }
            }
            None
        }
        let body_id = find_body_id(&doc).expect("body must exist");
        let p_id = find_p(&doc, body_id).expect("fixture must contain a <p>");

        let table = run_pass(doc.deref_mut(), 100.0);

        let p_geom = table.get(&p_id).expect("<p> must be recorded in geometry");
        assert_eq!(
            p_geom.fragments.len(),
            1,
            "fixture must fit the paragraph on one fresh page after split-before \
             (this reproduces the `new_page_index == pre_split_page` case where \
             the rebase-pending path is skipped): {:?}",
            p_geom.fragments
        );
        let p_frag = &p_geom.fragments[0];
        assert_eq!(
            p_frag.page_index, 1,
            "expected the split-before pre-check to push the paragraph to page 1: {p_frag:?}"
        );

        let after_geom = table
            .get(&after_id)
            .expect("div#after must be recorded in geometry");
        assert_eq!(after_geom.fragments.len(), 1, "{:?}", after_geom.fragments);
        let after_frag = &after_geom.fragments[0];

        assert_eq!(
            after_frag.page_index, p_frag.page_index,
            "div#after must land on the same page the paragraph continued to \
             (stale page_taffy_origin bug pushes it to a later page): \
             p_frag={p_frag:?} after_frag={after_frag:?}"
        );
        assert!(
            (after_frag.y.to_f32() - (p_frag.y.to_f32() + p_frag.height.to_f32())).abs() < 1.0,
            "div#after must immediately follow the paragraph's fragment — a stale \
             page_taffy_origin would place it far past the page bottom instead: \
             p_frag={p_frag:?} after_frag={after_frag:?}"
        );
    }

    /// codex P1 + CodeRabbit review on PR #741 (fulgur-2s7p.1
    /// follow-up): when the new inline-root split branch's multi-line
    /// `<p>` is a grid/flex row's parallel sibling (not the row's first
    /// cell), `fragment_inline_root` was started from the parent's
    /// running `cursor_y` (the previous cell's row-bottom) instead of
    /// this cell's own row-local `child_page_y`, stacking the paragraph
    /// below the previous cell instead of beside it at the row's y.
    ///
    /// Fixture: 3-column grid row on a 100px strip, 70px into the page
    /// (30px available on the current strip). Column A (5px) advances
    /// `cursor_y` to 75 while the row itself starts at row-local y=70.
    /// Column B is a narrow 2-line `<p>` (one word per line, tight
    /// 5px `line-height` — small enough that it fits the page from
    /// *either* candidate start (70 or 75), isolating the
    /// start-position bug from split-before / page-crossing behaviour
    /// (covered separately by
    /// `grid_row_multiline_paragraph_cosplits_with_later_row_siblings`
    /// below). Column C (20px) exists only so the body-level preflight
    /// (`would_split_block_subtree`, which sums direct children's
    /// heights) sees enough total height to force recursion into the
    /// grid at all — without it the grid is emitted as one atomic
    /// fragment via `record_subtree_descendants`, never reaching the
    /// per-child fragmenter loop this bug lives in.
    #[test]
    fn grid_row_inline_split_starts_at_row_local_y_not_prior_cell_bottom() {
        let html = r#"
            <html><body style="margin: 0; padding: 0; font-size: 12px">
              <div style="height: 70px"></div>
              <div style="display: grid; grid-template-columns: 60px 60px 60px; width: 180px;">
                <div id="col_a" style="height: 5px; width: 60px"></div>
                <p id="col_b" style="margin:0; padding:0; line-height:5px; width:20px">one two</p>
                <div id="col_c" style="height: 20px; width: 60px"></div>
              </div>
            </body></html>
        "#;
        let mut doc = parse(html, 200.0);
        let table_cs = blitz_adapter::extract_column_style_table(&doc, &[]);
        let col_b_id = find_by_id(&doc, "col_b").expect("p#col_b");

        let geom = super::run_pass_with_break_styles(doc.deref_mut(), 100.0_f32.as_px(), &table_cs);

        let col_b_geom = geom.get(&col_b_id).expect("p#col_b must be recorded");
        assert_eq!(
            col_b_geom.fragments.len(),
            1,
            "fixture must fit col_b on the current page from either candidate \
             start (isolating the start-position bug from page-crossing): {:?}",
            col_b_geom.fragments
        );
        let frag = &col_b_geom.fragments[0];
        assert_eq!(frag.page_index, 0, "{frag:?}");
        assert!(
            (frag.y.to_f32() - 70.0).abs() < 1.0,
            "col_b must start at the row-local y=70 (col_a's row-top), not \
             col_a's bottom y=75 (the `cursor_y`-vs-`child_page_y` start-arg \
             bug): frag={frag:?}"
        );
    }

    /// CodeRabbit review on PR #741 (fulgur-2s7p.1 follow-up): when the
    /// new inline-root split branch's multi-line `<p>` is a grid/flex
    /// row's FIRST cell and crosses a page boundary, it never set
    /// `origin_pending_same_row` / `row_state.crossed_by_recursion`
    /// (the same-row co-split bookkeeping the recursion branch already
    /// has, fulgur-ysms). Later cells in the same row then never
    /// restored to the row-start state — they landed only on the page
    /// the paragraph's tail ended up on, losing their earlier-page row
    /// content entirely.
    ///
    /// Fixture: 3-column grid row on a 100px strip, 70px into the page
    /// (matches the sibling `grid_row_recursive_cells_cosplit_across_page_boundary`
    /// fixture's numbers). Column 1 is a narrow multi-line `<p>` (one
    /// word per line) tall enough to cross the page boundary — as the
    /// row's first cell, `cursor_y == page_start_y` so split-before
    /// doesn't fire and the split runs in place. Columns 2 and 3 must
    /// still land on page 0 at the row-local y (70).
    #[test]
    fn grid_row_multiline_paragraph_cosplits_with_later_row_siblings() {
        let html = r#"
            <html><body style="margin: 0; padding: 0; font-size: 12px">
              <div style="height: 70px"></div>
              <div style="display: grid; grid-template-columns: 60px 60px 60px; width: 180px;">
                <p id="col_p" style="margin:0; padding:0; line-height:20px; width:20px">one two three four five</p>
                <div id="col_b" style="height: 10px; width: 60px"></div>
                <div id="col_c" style="height: 10px; width: 60px"></div>
              </div>
            </body></html>
        "#;
        let mut doc = parse(html, 200.0);
        let table_cs = blitz_adapter::extract_column_style_table(&doc, &[]);
        let col_p_id = find_by_id(&doc, "col_p").expect("p#col_p");
        let col_b_id = find_by_id(&doc, "col_b").expect("div#col_b");
        let col_c_id = find_by_id(&doc, "col_c").expect("div#col_c");

        let geom = super::run_pass_with_break_styles(doc.deref_mut(), 100.0_f32.as_px(), &table_cs);

        let col_p_geom = geom.get(&col_p_id).expect("p#col_p must be recorded");
        assert!(
            col_p_geom.fragments.len() >= 2,
            "fixture must cross the page boundary to exercise the co-split path: {:?}",
            col_p_geom.fragments
        );

        for (id, geom_entry) in [("col_b", col_b_id), ("col_c", col_c_id)] {
            let cell_geom = geom
                .get(&geom_entry)
                .unwrap_or_else(|| panic!("{id} must be recorded in geometry"));
            let page0 = cell_geom
                .fragments
                .iter()
                .find(|f| f.page_index == 0)
                .unwrap_or_else(|| {
                    panic!(
                        "{id} must co-split back to page 0 at the row-local y once \
                     col_p crossed a page boundary — but has no page-0 fragment \
                     at all (lost its earlier-page row content): {:?}",
                        cell_geom.fragments
                    )
                });
            assert!(
                (page0.y.to_f32() - 70.0).abs() < 1.0,
                "{id} must land at the row-local y=70 on page 0: page0={page0:?}"
            );
        }
    }

    /// codex P1 review on PR #741 (second round, commit 84654dc):
    /// when the split-before pre-check alone pushes a grid/flex row's
    /// multi-line `<p>` to a fresh page — and the paragraph then fits
    /// *whole* on that fresh page, so `fragment_inline_root` itself
    /// never advances past `pre_split_page` — the row was still never
    /// marked as crossed (the row-bookkeeping was gated on
    /// `new_page_index > pre_split_page`, which is false here even
    /// though the row DID cross a page, via the split-before advance
    /// itself). A later same-row cell then never restored to the
    /// row-start state and lost its earlier-page presence entirely.
    ///
    /// Fixture: 2-column grid, two rows. Row 1 (two plain 20px cells)
    /// advances `cursor_y` past the container's own entry point so
    /// row 2's first cell — the multi-line `<p>` — does not qualify
    /// for the "first in-flow child" split-before exemption. The `<p>`
    /// is sized to fit whole on the fresh page after split-before
    /// fires (isolating this from the multi-page-crossing case the
    /// sibling test above covers). Row 2's second cell must land on
    /// page 0 at the row-local y, not on the fresh page split-before
    /// pushed the paragraph to.
    #[test]
    fn grid_row_split_before_only_crossing_still_cosplits_with_row_sibling() {
        let html = r#"
            <html><body style="margin: 0; padding: 0; font-size: 12px">
              <div style="height: 70px"></div>
              <div id="grid2" style="display: grid; grid-template-columns: 60px 60px; width: 120px;">
                <div style="height: 20px; width: 60px"></div>
                <div style="height: 20px; width: 60px"></div>
                <p id="col_p2" style="margin:0; padding:0; line-height:20px; width:20px">one two three four five</p>
                <div id="col_b2" style="height: 10px; width: 60px"></div>
              </div>
            </body></html>
        "#;
        let mut doc = parse(html, 200.0);
        let table_cs = blitz_adapter::extract_column_style_table(&doc, &[]);
        let grid2_id = find_by_id(&doc, "grid2").expect("div#grid2");
        let col_p2_id = find_by_id(&doc, "col_p2").expect("p#col_p2");
        let col_b2_id = find_by_id(&doc, "col_b2").expect("div#col_b2");

        let geom = super::run_pass_with_break_styles(doc.deref_mut(), 100.0_f32.as_px(), &table_cs);

        let col_p2_geom = geom.get(&col_p2_id).expect("p#col_p2 must be recorded");
        assert_eq!(
            col_p2_geom.fragments.len(),
            1,
            "fixture must fit col_p2 on one fresh page after split-before \
             (isolating the split-before-only crossing from a further \
             mid-paragraph split): {:?}",
            col_p2_geom.fragments
        );
        assert_eq!(
            col_p2_geom.fragments[0].page_index, 1,
            "expected split-before to push col_p2 to page 1: {:?}",
            col_p2_geom.fragments[0]
        );

        let col_b2_geom = geom.get(&col_b2_id).expect("div#col_b2 must be recorded");
        let page0 = col_b2_geom
            .fragments
            .iter()
            .find(|f| f.page_index == 0)
            .unwrap_or_else(|| {
                panic!(
                    "col_b2 must co-split back to page 0 at the row-local y once \
                     col_p2's split-before pushed it to page 1 — but has no \
                     page-0 fragment at all: {:?}",
                    col_b2_geom.fragments
                )
            });
        assert!(
            (page0.y.to_f32() - 90.0).abs() < 1.0,
            "col_b2 must land at the row-local y=90 on page 0: page0={page0:?}"
        );

        // coderabbit review on PR #741: the grid's own page-0 parent
        // fragment (its background/border strip) must cover the full
        // remaining page-0 strip (page_start_y=70 through the page
        // bottom at 100), not just `cursor_y - page_start_y` (90 - 70 =
        // 20) at the moment split-before fired for col_p2. col_b2
        // restores back to page 0 (row-local y=90..100) *after* that
        // push, so a `cursor_y`-bounded parent fragment would stop at
        // row 1's bottom (90) and leave col_b2's paint region
        // (90..100) uncovered by the grid's own background.
        let grid2_geom = geom.get(&grid2_id).expect("div#grid2 must be recorded");
        let grid2_page0 = grid2_geom
            .fragments
            .iter()
            .find(|f| f.page_index == 0)
            .unwrap_or_else(|| {
                panic!(
                    "grid2 must have a page-0 parent fragment: {:?}",
                    grid2_geom.fragments
                )
            });
        assert!(
            (grid2_page0.height.to_f32() - 30.0).abs() < 1.0,
            "grid2's page-0 fragment must span the full remaining strip \
             (70..100, height 30) to cover col_b2's restored paint \
             region at row-local y=90..100, not stop at row 1's bottom \
             (90, height 20): grid2_page0={grid2_page0:?}"
        );
    }

    /// codex P1 review on PR #741 (second round, commit 84654dc): the
    /// split-before overflow check compared `cursor_y + para_total_h`
    /// against `page_height_px`. For a grid/flex row's later cell,
    /// `cursor_y` is the row's running max bottom from earlier cells,
    /// not this cell's own row-local start (`child_page_y`) — so a
    /// tall preceding cell can make the check see overflow even though
    /// this paragraph would fit fine at its own position.
    ///
    /// Fixture: 2-column grid row, 70px into a 100px strip. Column A
    /// (25px) pushes `cursor_y` to 95. Column B is a narrow 2-line
    /// `<p>` whose own row-local start (`child_page_y` = 70) plus its
    /// height fits comfortably under 100, but `cursor_y` (95) plus that
    /// same height overflows — the false-positive split-before this
    /// finding describes. Column B must land on page 0 (no split-before
    /// push at all), not page 1.
    #[test]
    fn grid_row_split_before_check_uses_row_local_y_not_prior_cell_bottom() {
        let html = r#"
            <html><body style="margin: 0; padding: 0; font-size: 12px">
              <div style="height: 70px"></div>
              <div style="display: grid; grid-template-columns: 60px 60px; width: 120px;">
                <div id="col_a" style="height: 25px; width: 60px"></div>
                <p id="col_b" style="margin:0; padding:0; line-height:10px; width:20px">one two</p>
              </div>
            </body></html>
        "#;
        let mut doc = parse(html, 200.0);
        let table_cs = blitz_adapter::extract_column_style_table(&doc, &[]);
        let col_b_id = find_by_id(&doc, "col_b").expect("p#col_b");

        let geom = super::run_pass_with_break_styles(doc.deref_mut(), 100.0_f32.as_px(), &table_cs);

        let col_b_geom = geom.get(&col_b_id).expect("p#col_b must be recorded");
        assert_eq!(
            col_b_geom.fragments.len(),
            1,
            "col_b must fit whole at its row-local position, needing no split \
             at all: {:?}",
            col_b_geom.fragments
        );
        assert_eq!(
            col_b_geom.fragments[0].page_index, 0,
            "col_b fits at row-local y=70 on page 0 — a split-before push driven \
             by col_a's row-max cursor_y (95) instead of col_b's own row-local \
             y (70) would wrongly land it on page 1 instead: {:?}",
            col_b_geom.fragments[0]
        );
    }

    /// codex P2 review on PR #741 (second round, commit 84654dc): after
    /// the line-split branch returns without crossing a page
    /// (`new_page_index == pre_split_page`), `cursor_y` was set
    /// unconditionally to `new_cursor_y` — the split paragraph's own
    /// bottom. For a grid/flex row where an earlier cell is taller
    /// than this paragraph, that shrinks `cursor_y` below the row's
    /// true max extent (mirrors the recursion branch's fulgur-u0p0
    /// `cursor_y.max(nc)` handling, which this branch skipped).
    ///
    /// Fixture: 2-column grid row. Column A (60px) establishes the
    /// row's true bottom. Column B is a short 2-line `<p>` with
    /// `break-after: page` whose own bottom is well under 60. The
    /// grid's own parent fragment on page 0 — closed by column B's
    /// `break-after: page` — must span the row's true height (60), not
    /// column B's shorter one.
    #[test]
    fn grid_row_same_page_split_keeps_row_max_cursor_for_break_after() {
        let html = r#"
            <html><body style="margin: 0; padding: 0; font-size: 12px">
              <div id="grid" style="display: grid; grid-template-columns: 60px 60px; width: 120px;">
                <div id="col_a" style="height: 60px; width: 60px"></div>
                <p id="col_b" style="margin:0; padding:0; line-height:10px; width:20px; break-after:page">one two</p>
              </div>
            </body></html>
        "#;
        let mut doc = parse(html, 200.0);
        let table_cs = blitz_adapter::extract_column_style_table(&doc, &[]);
        let grid_id = find_by_id(&doc, "grid").expect("div#grid");
        let col_b_id = find_by_id(&doc, "col_b").expect("p#col_b");

        let geom = super::run_pass_with_break_styles(doc.deref_mut(), 200.0_f32.as_px(), &table_cs);

        let col_b_geom = geom.get(&col_b_id).expect("p#col_b must be recorded");
        assert_eq!(
            col_b_geom.fragments.len(),
            1,
            "col_b must fit whole on the same page as its row-local start \
             (isolating the same-page cursor_y handling from a crossing): {:?}",
            col_b_geom.fragments
        );
        assert_eq!(
            col_b_geom.fragments[0].page_index, 0,
            "{:?}",
            col_b_geom.fragments[0]
        );
        assert!(
            col_b_geom.fragments[0].height.to_f32() < 59.0,
            "fixture must make col_b's own bottom shorter than col_a's 60px \
             row height: {:?}",
            col_b_geom.fragments[0]
        );

        let grid_geom = geom.get(&grid_id).expect("div#grid must be recorded");
        let page0 = grid_geom
            .fragments
            .iter()
            .find(|f| f.page_index == 0)
            .expect("div#grid must have a page-0 fragment");
        assert!(
            (page0.height.to_f32() - 60.0).abs() < 1.0,
            "break-after: page on col_b must close the grid's page-0 fragment \
             at the row's true max bottom (60, from col_a) — shrinking to \
             col_b's own shorter bottom would clip col_a's background/border: \
             page0={page0:?}"
        );
    }

    /// CodeRabbit review on PR #741 (third round, commit 32aa763):
    /// `row_state.is_some()` alone doesn't distinguish a later cell of
    /// the row *already on the current page* from the row's *first*
    /// cell, which can itself trigger split-before onto a fresh page.
    /// In the latter case `cursor_y` still holds the *previous row's*
    /// bottom on the *old* page — not a same-page previous-cell bottom
    /// — so `.max(new_cursor_y)` against it is exactly as stale as the
    /// no-row case the surrounding fix (32aa763) was written to guard
    /// against.
    ///
    /// Fixture: row 1 is two 90px cells (`cursor_y` = 90 on page 0).
    /// Row 2's first cell is a 2-line `<p>` (`line-height:20px`, wraps
    /// to 40px total) with `break-after:page` — short enough that
    /// 90 + 40 > 100 forces split-before, but 40 alone fits the fresh
    /// page whole (`new_page_index == pre_split_page`). The `<p>`'s own
    /// `break-after:page` then closes the grid's page-1 fragment right
    /// after it: that close must use the paragraph's actual bottom on
    /// page 1 (40), not the stale row-1 bottom (90) carried over from
    /// the old page.
    #[test]
    fn grid_row_first_cell_split_before_does_not_inherit_prior_row_cursor() {
        let html = r#"
            <html><body style="margin: 0; padding: 0; font-size: 12px">
              <div id="grid3" style="display: grid; grid-template-columns: 60px 60px; width: 120px;">
                <div style="height: 90px; width: 60px"></div>
                <div style="height: 90px; width: 60px"></div>
                <p id="col_p3" style="margin:0; padding:0; line-height:20px; width:20px; break-after:page">one two</p>
                <div id="col_b3" style="height: 10px; width: 60px"></div>
              </div>
            </body></html>
        "#;
        let mut doc = parse(html, 200.0);
        let table_cs = blitz_adapter::extract_column_style_table(&doc, &[]);
        let col_p3_id = find_by_id(&doc, "col_p3").expect("p#col_p3");
        let grid3_id = find_by_id(&doc, "grid3").expect("div#grid3");

        let geom = super::run_pass_with_break_styles(doc.deref_mut(), 100.0_f32.as_px(), &table_cs);

        let col_p3_geom = geom.get(&col_p3_id).expect("p#col_p3 must be recorded");
        assert_eq!(
            col_p3_geom.fragments.len(),
            1,
            "fixture must fit col_p3 whole on the fresh page after \
             split-before (isolating the same-page cursor_y bug from a \
             further mid-paragraph split): {:?}",
            col_p3_geom.fragments
        );
        let p3_frag = &col_p3_geom.fragments[0];
        assert_eq!(
            p3_frag.page_index, 1,
            "expected split-before to push col_p3 to page 1: {p3_frag:?}"
        );
        assert!(
            (p3_frag.height.to_f32() - 40.0).abs() < 1.0,
            "fixture must make col_p3's own page-1 bottom (40, two 20px \
             lines) shorter than row 1's 90px bottom: {p3_frag:?}"
        );

        let grid3_geom = geom.get(&grid3_id).expect("div#grid3 must be recorded");
        let page1 = grid3_geom
            .fragments
            .iter()
            .find(|f| f.page_index == 1)
            .expect("div#grid3 must have a page-1 fragment");
        assert!(
            (page1.height.to_f32() - 40.0).abs() < 1.0,
            "col_p3's break-after:page must close the grid's page-1 \
             fragment at col_p3's own bottom (40) — inheriting row 1's \
             stale 90px bottom from the old page would overstate it: \
             page1={page1:?}"
        );
    }

    /// codex P2 review on PR #741: a nested multi-line `<p>` with a CSS
    /// transform paints as a single atomic box (CSS Transforms §6.1) —
    /// it must not be split into independently rendered per-page
    /// fragments (the rotation / skew / matrix would then apply to each
    /// slice separately instead of the whole box). Before the new
    /// inline-root split branch existed, such a child fell through to
    /// the oversized-child / recursion path, which already excludes
    /// transformed subtrees (see `has_transform` in
    /// `fragment_pagination_root`) — this pins that the new branch
    /// preserves the same exclusion instead of splitting it.
    #[test]
    fn nested_inline_root_with_transform_stays_atomic() {
        let html = r#"<!doctype html><html><body style="margin:0; font-size:12px">
            <div>
                <div style="height:90px"></div>
                <p style="margin:0; padding:0; line-height:20px; width:20px; transform:rotate(1deg)">one two three four five six seven eight</p>
            </div>
        </body></html>"#;
        let mut doc = parse(html, 200.0);

        fn find_p(doc: &blitz_dom::BaseDocument, node_id: usize) -> Option<usize> {
            let node = doc.get_node(node_id)?;
            if node
                .element_data()
                .is_some_and(|e| e.name.local.as_ref() == "p")
            {
                return Some(node_id);
            }
            for &child in &node.children {
                if let Some(found) = find_p(doc, child) {
                    return Some(found);
                }
            }
            None
        }
        let body_id = find_body_id(&doc).expect("body must exist");
        let p_id = find_p(&doc, body_id).expect("fixture must contain a <p>");

        let table = run_pass(doc.deref_mut(), 100.0);
        let p_geom = table.get(&p_id).expect("<p> must be recorded in geometry");
        assert_eq!(
            p_geom.fragments.len(),
            1,
            "a transformed multi-line paragraph must stay atomic (one fragment), \
             not be split at line boundaries: {:?}",
            p_geom.fragments
        );
    }

    /// Devin Review on PR #285 (fulgur-a36m Phase 3.1.5b):
    /// `fragment_block_subtree` had `break-before: page` firing BEFORE
    /// the inter-child gap was folded into `cursor_y`, so the gap was
    /// re-applied AFTER the break-before reset — placing the child at
    /// `y=gap` on the new page instead of `y=0`. The body-level
    /// `fragment_pagination_root` had the correct ordering. This test
    /// pins B's y-coordinate on the new page and would catch the
    /// pre-fix value (gap≈20, was 26.6 in CSS px after Stylo's pt→px).
    ///
    /// Setup: outer wrapper triggers recursion via
    /// `has_forced_break_below`. Inside, A (h=100) at y=0 and B
    /// (h=100) at y=120 with `break-before: page`. The `margin-top:
    /// 20px` on B creates a 20px gap that the bug would leak through.
    #[test]
    fn fragment_block_subtree_break_before_after_gap_places_child_at_y_zero() {
        let html = r#"
            <html><body style="margin: 0; padding: 0">
              <div id="outer" style="margin: 0; padding: 0">
                <div id="a" style="height: 100px; margin: 0"></div>
                <div id="b" style="margin-top: 20px; break-before: page; height: 100px"></div>
              </div>
            </body></html>
        "#;
        let mut doc = parse(html, 600.0);
        let table = blitz_adapter::extract_column_style_table(&doc, &[]);
        let geom = super::run_pass_with_break_styles(doc.deref_mut(), 800.0_f32.as_px(), &table);

        // Find every fragment with height ≈ 100 on page 1; B is the
        // only such fragment (outer's page-1 fragment height is the
        // total parent strip, which equals 100 after the fix because
        // only B sits on page 1; outer's page-0 fragment carries
        // A + gap = 120; A is on page 0).
        let b_on_page1: Vec<&Fragment> = geom
            .values()
            .flat_map(|g| g.fragments.iter())
            .filter(|f| f.page_index == 1 && (f.height.to_f32() - 100.0).abs() < 0.5)
            .collect();
        assert!(
            !b_on_page1.is_empty(),
            "expected B fragment on page 1, geom={geom:?}"
        );
        for f in &b_on_page1 {
            let fy = f.y.to_f32();
            assert!(
                fy.abs() < 0.5,
                "B should land at y=0 on the new page (forced break discards \
                 the inter-child gap), but got y={fy} (gap leaked through \
                 break-before — see Devin Review on PR #285). frag={f:?}",
            );
        }
    }

    #[test]
    fn body_level_break_before_preserves_own_top_margin_on_new_page() {
        let html = r#"
            <html><body style="margin: 0; padding: 0">
              <div style="height: 40px; margin: 0"></div>
              <div style="height: 90px; margin-top: 10px; break-before: page"></div>
            </body></html>
        "#;
        let mut doc = parse(html, 600.0);
        let table = blitz_adapter::extract_column_style_table(&doc, &[]);
        let geom = super::run_pass_with_break_styles(doc.deref_mut(), 100.0_f32.as_px(), &table);

        let second_on_page1: Vec<&Fragment> = geom
            .values()
            .flat_map(|g| g.fragments.iter())
            .filter(|f| f.page_index == 1 && (f.height.to_f32() - 90.0).abs() < 0.5)
            .collect();
        assert_eq!(
            second_on_page1.len(),
            1,
            "expected only the second child on page 1, geom={geom:?}"
        );
        assert!(
            (second_on_page1[0].y.to_f32() - 10.0).abs() < 0.5,
            "body-level break-before should keep the element's own top margin on the new page; geom={geom:?}"
        );
    }

    #[test]
    fn implied_page_count_is_one_for_empty_geometry() {
        let geom = PaginationGeometryTable::new();
        assert_eq!(super::implied_page_count(&geom), 1);
    }

    #[test]
    fn implied_page_count_uses_max_index_plus_one() {
        let mut geom = PaginationGeometryTable::new();
        geom.entry(1).or_default().fragments.push(Fragment {
            page_index: 2,
            x: 0.0_f32.as_px(),
            y: 0.0_f32.as_px(),
            width: 1.0_f32.as_px(),
            height: 1.0_f32.as_px(),
        });
        assert_eq!(super::implied_page_count(&geom), 3);
    }

    #[test]
    fn conflicting_limits_prefer_orphans_on_a_fresh_page() {
        let lines = [(0., 75.), (75., 150.), (150., 225.)];
        let mut geom = PaginationGeometryTable::new();
        let result = super::fragment_inline_root(&mut geom, 1, 0., 100., 0., 0, 200., &lines);
        assert_eq!(result, (1, 75., 2));
        assert_eq!(geom.get(&1).unwrap().fragments[0].height.to_f32(), 150.);
    }

    /// fulgur-s67g Phase 2.1: a 4-line paragraph splittable at line 2
    /// (first 2 lines on page 0, last 2 on page 1) honours both
    /// orphans = 2 and widows = 2.
    #[test]
    fn widow_orphan_minimum_allows_balanced_split() {
        let mut geom = PaginationGeometryTable::new();
        // Each line 75px; bottoms at 75, 150, 225, 300.
        // Page strip = 200 → natural split at line 2 (bottom 225 > 200).
        // first_size = 2 ≥ orphans, remaining_size = 2 ≥ widows. Split OK.
        let lines = vec![(0.0, 75.0), (75.0, 150.0), (150.0, 225.0), (225.0, 300.0)];
        let (new_page, new_cursor, emitted) =
            super::fragment_inline_root(&mut geom, 1, 0.0, 100.0, 0.0, 0, 200.0, &lines);
        assert_eq!(emitted, 2, "valid split → 2 fragments");
        assert_eq!(new_page, 1);
        let frags = &geom.get(&1).unwrap().fragments;
        assert_eq!(frags.len(), 2);
        assert_eq!(frags[0].page_index, 0);
        assert_eq!(frags[1].page_index, 1);
        // First fragment: lines 0-1 (height = 150).
        assert!((frags[0].height.to_f32() - 150.0).abs() < 0.01);
        // Second fragment: lines 2-3 (height = 150 in para-local).
        assert!((frags[1].height.to_f32() - 150.0).abs() < 0.01);
        // cursor_y on page 1 = paragraph_top_in_body (0.0) + 150 = 150.
        assert!((new_cursor - 150.0).abs() < 0.01);
    }

    #[test]
    fn a_single_line_page_still_makes_progress() {
        let lines = [(0., 75.), (75., 150.), (150., 225.)];
        let mut geom = PaginationGeometryTable::new();
        let result = super::fragment_inline_root(&mut geom, 1, 0., 100., 0., 0, 100., &lines);
        assert_eq!(result, (2, 75., 3));
        assert!(geom.get(&1).unwrap().fragments.iter().all(|f| f.height.to_f32() == 75.));
    }

    #[test]
    fn taller_than_page_block_emits_single_oversize_fragment() {
        // 1000px block on a 800px page. Block-only fragmenter emits it whole
        // on the page where its top lands, with the full height — true
        // split is the next iteration's job.
        let html = r#"
            <html><body>
              <div style="height: 1000px"></div>
            </body></html>
        "#;
        let mut doc = parse(html, 600.0);
        let table = run_pass(&mut doc, 800.0);
        // Phase 2.3 fix: body + 1 oversized child = 2 entries.
        assert_eq!(table.len(), 2);
        // The oversized child is the entry whose height ≈ 1000.
        let oversize = table
            .values()
            .find(|g| (g.fragments[0].height.to_f32() - 1000.0).abs() < 1.0)
            .expect("oversized child fragment");
        assert_eq!(oversize.fragments.len(), 1);
        assert_eq!(oversize.fragments[0].page_index, 0);
    }

    /// fulgur-yb27: `fragment_block_subtree` must walk `layout_children`
    /// so anonymous block wrappers Stylo synthesizes around inline-
    /// level siblings (CSS 2.1 §9.2.1.1) are visited. Without this,
    /// a tail inline string after a tall block sibling never
    /// fragments to the next page — the block consumes page 1, the
    /// trailing inline run is treated as a zero-height text node
    /// (`final_layout` defaults), and pagination terminates with a
    /// single fragment.
    #[test]
    fn fragment_block_subtree_walks_layout_children_for_anon_block_synthesis() {
        // Outer wrapper > [tall block sibling, trailing inline text].
        // Stylo wraps the trailing text in an anon block whose Taffy
        // location.y is past the page boundary.
        let html = r#"
            <html><body style="margin: 0; padding: 0">
              <div style="width: 200px;">
                <div style="height: 300px; width: 50px; background:hotpink;"></div>
                trailing tail
              </div>
            </body></html>
        "#;
        let mut doc = parse(html, 600.0);
        let table = blitz_adapter::extract_column_style_table(&doc, &[]);
        let geom = super::run_pass_with_break_styles(doc.deref_mut(), 200.0_f32.as_px(), &table);
        // Page count must be ≥ 2 — without yb27 the trailing inline
        // text never reaches a new page (single fragment, page 0 only).
        let max_page = geom
            .values()
            .flat_map(|g| g.fragments.iter())
            .map(|f| f.page_index)
            .max()
            .unwrap_or(0);
        assert!(
            max_page >= 1,
            "yb27: anon block from mixed inline/block siblings must \
             paginate to a new page; max_page={max_page}",
        );
    }

    /// fulgur-oc51: when `fragment_block_subtree`'s recursion advances
    /// `page_index`, the parent's pre-recursion-page span must be
    /// recorded as a fragment. Without this, a tall nested subtree
    /// that crosses pages inside the recursion lifts the parent's
    /// only fragment to the *last* page (line 1799 close), leaving
    /// page 1 with no parent paint at all (background/borders gone).
    #[test]
    fn fragment_block_subtree_emits_parent_fragment_when_recursion_crosses_page() {
        // Two-deep nesting: outer (with background) > inner > [tall
        // child, trailing inline]. Inner's recursion will cross the
        // page boundary; outer (the <section>) must still get a
        // fragment on page 0.
        let html = r#"
            <html><body style="margin: 0; padding: 0">
              <section style="width: 200px;">
                <div style="width: 200px;">
                  <div style="height: 300px; width: 50px; background:hotpink;"></div>
                  tail
                </div>
              </section>
            </body></html>
        "#;
        let mut doc = parse(html, 600.0);
        let table = blitz_adapter::extract_column_style_table(&doc, &[]);
        // Locate the <section> node id explicitly so the assertion
        // targets the specific block that should keep a page-0
        // fragment — without this, a wide body fragment on page 0
        // would satisfy a generic "any wide page-0 fragment" check
        // even when the section itself has no page-0 entry.
        let section_id =
            find_node_by_local_name(&doc, "section").expect("fixture must contain a <section>");
        let geom = super::run_pass_with_break_styles(doc.deref_mut(), 200.0_f32.as_px(), &table);
        let section_geom = geom.get(&section_id).unwrap_or_else(|| {
            panic!("oc51: <section> (node_id={section_id}) missing from geometry; geom={geom:?}")
        });
        let has_page_0 = section_geom.fragments.iter().any(|f| f.page_index == 0);
        assert!(
            has_page_0,
            "oc51: <section> (node_id={section_id}) must keep a page-0 \
             fragment when its nested recursion crosses a page boundary; \
             section_fragments={:?}",
            section_geom.fragments,
        );
        // Must also reach page 1+ — otherwise the test isn't actually
        // exercising the recursion-cross-page path.
        let max_page = geom
            .values()
            .flat_map(|g| g.fragments.iter())
            .map(|f| f.page_index)
            .max()
            .unwrap_or(0);
        assert!(
            max_page >= 1,
            "oc51: fixture must paginate to ≥ 2 pages to exercise the \
             recursion-cross-page path; max_page={max_page}",
        );
    }

    /// Locate the first node in the document whose element local name
    /// matches `tag`. Used by tests that need a node_id reference for
    /// a specific HTML element without depending on Stylo's internal
    /// node numbering.
    fn find_node_by_local_name(doc: &blitz_html::HtmlDocument, tag: &str) -> Option<usize> {
        use std::ops::Deref;
        let base: &blitz_dom::BaseDocument = doc.deref();
        let root_id = base.root_element().id;
        fn walk(base: &blitz_dom::BaseDocument, id: usize, tag: &str) -> Option<usize> {
            let node = base.get_node(id)?;
            if let Some(elem) = node.element_data()
                && elem.name.local.as_ref() == tag
            {
                return Some(id);
            }
            for &child_id in &node.children {
                if let Some(found) = walk(base, child_id, tag) {
                    return Some(found);
                }
            }
            None
        }
        walk(base, root_id, tag)
    }

    /// fulgur-puml: `explicit_inset_axes` must classify each axis as
    /// explicit (length/percentage inset present) vs auto, since the nested-
    /// abs base selection depends on it. A silent regression here would
    /// mis-anchor abs descendants across a static intermediate.
    #[test]
    fn explicit_inset_axes_classifies_per_axis() {
        use std::ops::Deref;
        // (fragment, (x_explicit, y_explicit))
        let cases: &[(&str, (bool, bool))] = &[
            ("<div style=\"position:absolute\"></div>", (false, false)),
            (
                "<div style=\"position:absolute; top:10px\"></div>",
                (false, true),
            ),
            (
                "<div style=\"position:absolute; right:0\"></div>",
                (true, false),
            ),
            (
                "<div style=\"position:absolute; left:0; right:0\"></div>",
                (true, false),
            ),
            (
                "<div style=\"position:absolute; top:0; left:0\"></div>",
                (true, true),
            ),
        ];
        for (frag, expected) in cases {
            let html = format!("<html><body>{frag}</body></html>");
            let doc = parse(&html, 600.0);
            let id = find_node_by_local_name(&doc, "div").expect("div present");
            let node = doc.deref().get_node(id).expect("node present");
            assert_eq!(explicit_inset_axes(node), *expected, "fragment: {frag}");
        }
    }

    /// coderabbit: body containing only a `position: running()` element
    /// plus a tall `position: absolute` div must treat the body as
    /// having no in-flow content so `may_extend_pages = true`.
    /// Without the running_store guard, the running child increments
    /// `body_has_in_flow_content` and truncates the abs subtree.
    #[test]
    fn position_absolute_body_direct_running_only_body_extends_pages() {
        use crate::blitz_adapter;
        use crate::gcpm::parser::parse_gcpm;
        use std::sync::Arc;

        let css = ".header { position: running(pageHeader); }";
        let html = r#"<!DOCTYPE html>
<html><head></head>
<body style="margin:0">
<div class="header">Doc Header</div>
<div style="position: absolute; top: 0; width: 100px; height: 1800px">x</div>
</body></html>"#;

        let gcpm = parse_gcpm(css);
        let fonts: Vec<Arc<Vec<u8>>> = Vec::new();
        let mut doc = blitz_adapter::parse(html, 600.0, &fonts);
        let pass = blitz_adapter::RunningElementPass::new(gcpm.running_mappings.clone());
        let pass_ctx = blitz_adapter::PassContext { font_data: &fonts };
        blitz_adapter::apply_single_pass(&pass, &mut doc, &pass_ctx);
        let store = pass.into_running_store();
        blitz_adapter::resolve(&mut doc);

        let mut geom = PaginationGeometryTable::new();
        super::append_position_absolute_body_direct_fragments(
            &mut geom,
            doc.deref_mut(),
            1,
            600.0,
            800.0,
            Some(&store),
        );

        let max_page = geom
            .values()
            .flat_map(|g| g.fragments.iter())
            .filter(|f| (f.height.to_f32() - 1800.0).abs() < 0.5)
            .map(|f| f.page_index)
            .max();
        assert!(
            max_page.is_some_and(|p| p >= 2),
            "tall abs div in running-only body should extend to page 2; max_page={max_page:?}"
        );
    }

    /// coderabbit: abs subtree starting beyond the current page budget
    /// must still emit fragments when `may_extend_pages` is true.
    /// Regression for the condition `first_page_f < total_pages` that
    /// blocked fragment emission even when the absolute pass is
    /// responsible for extending the page count.
    #[test]
    fn position_absolute_body_direct_beyond_page_budget_extends_pages() {
        let html = r#"
            <html><body style="margin:0">
              <div style="position: absolute; top: 1600px; width: 100px; height: 100px">x</div>
            </body></html>
        "#;
        let mut doc = parse(html, 600.0);
        let mut geom = PaginationGeometryTable::new();
        super::append_position_absolute_body_direct_fragments(
            &mut geom,
            doc.deref_mut(),
            1,
            600.0,
            800.0,
            None,
        );
        let max_page = geom
            .values()
            .flat_map(|g| g.fragments.iter())
            .map(|f| f.page_index)
            .max();
        assert!(
            max_page.is_some_and(|p| p >= 2),
            "abs div at top:1600px with 800px pages should land on page 2; max_page={max_page:?}"
        );
    }

    #[test]
    fn grid_row_leaf_cells_cosplit_across_page_boundary() {
        // 2-col grid, each leaf cell 60px tall.
        // spacer 80px pushes grid to y=80 on a 100px page.
        // pre-fix: cell 2 pushed to page 1 at y=0 (whole cell).
        // post-fix: both cells split — page 0 y=80..100 (20px),
        //           page 1 y=0..40 (40px).
        let html = r#"
            <html><body style="margin: 0; padding: 0">
              <div style="height: 80px"></div>
              <div style="display: grid; grid-template-columns: 100px 100px; width: 200px;">
                <div style="height: 60px; width: 100px"></div>
                <div style="height: 60px; width: 100px"></div>
              </div>
            </body></html>
        "#;
        let mut doc = parse(html, 400.0);
        let table = blitz_adapter::extract_column_style_table(&doc, &[]);
        let geom = super::run_pass_with_break_styles(doc.deref_mut(), 100.0_f32.as_px(), &table);

        // collect all 60px-tall, 100px-wide fragments (the two leaf cells)
        let mut frags: Vec<(u32, f32, f32)> = geom
            .values()
            .flat_map(|g| g.fragments.iter())
            .filter(|f| {
                (f.height.to_f32() - 60.0).abs() < 0.5 && (f.width.to_f32() - 100.0).abs() < 0.5
            })
            .map(|f| (f.page_index, f.x.to_f32(), f.y.to_f32()))
            .collect();
        frags.sort_by(|a, b| a.partial_cmp(b).unwrap());

        let on_page0: Vec<_> = frags.iter().filter(|(p, _, _)| *p == 0).collect();
        assert_eq!(
            on_page0.len(),
            2,
            "both leaf cells must have a fragment on page 0 (co-split); frags={frags:?}"
        );
        let ys: Vec<f32> = on_page0.iter().map(|(_, _, y)| *y).collect();
        assert!(
            (ys[0] - ys[1]).abs() < 0.5,
            "page-0 fragments must share the same y (parallel row); ys={ys:?}"
        );
    }

    #[test]
    fn flex_row_leaf_cells_cosplit_across_page_boundary() {
        let html = r#"
            <html><body style="margin: 0; padding: 0">
              <div style="height: 80px"></div>
              <div style="display: flex; width: 200px;">
                <div style="height: 60px; width: 100px; flex: 0 0 100px"></div>
                <div style="height: 60px; width: 100px; flex: 0 0 100px"></div>
              </div>
            </body></html>
        "#;
        let mut doc = parse(html, 400.0);
        let table = blitz_adapter::extract_column_style_table(&doc, &[]);
        let geom = super::run_pass_with_break_styles(doc.deref_mut(), 100.0_f32.as_px(), &table);

        let mut frags: Vec<(u32, f32, f32)> = geom
            .values()
            .flat_map(|g| g.fragments.iter())
            .filter(|f| {
                (f.height.to_f32() - 60.0).abs() < 0.5 && (f.width.to_f32() - 100.0).abs() < 0.5
            })
            .map(|f| (f.page_index, f.x.to_f32(), f.y.to_f32()))
            .collect();
        frags.sort_by(|a, b| a.partial_cmp(b).unwrap());

        let on_page0: Vec<_> = frags.iter().filter(|(p, _, _)| *p == 0).collect();
        assert_eq!(
            on_page0.len(),
            2,
            "both leaf cells must have a fragment on page 0 (co-split); frags={frags:?}"
        );
        let ys: Vec<f32> = on_page0.iter().map(|(_, _, y)| *y).collect();
        assert!(
            (ys[0] - ys[1]).abs() < 0.5,
            "page-0 fragments must share the same y; ys={ys:?}"
        );
    }

    #[test]
    fn grid_row_recursive_cells_cosplit_across_page_boundary() {
        // 2-col grid, each cell has 2 inner divs (40px each) = 80px total.
        // spacer 70px, page_height 100px → grid starts at y=70.
        // Row bottom = 70 + 80 = 150 > 100 → crosses page boundary.
        //
        // pre-fix: cell 2 recursion starts at page 1 cursor=0 (because
        //   cell 1's recursion advanced page_index to 1) → both inner
        //   divs of cell 2 land entirely on page 1.
        // post-fix: both cells start recursion at page 0 cursor=70 →
        //   first inner div (40px) splits at page boundary, landing
        //   partly on page 0 (y=70..100) and partly on page 1 (y=0..10).
        //   Specifically: both columns' first inner divs must appear on page 0.
        let html = r#"
            <html><body style="margin: 0; padding: 0">
              <div style="height: 70px"></div>
              <div style="display: grid; grid-template-columns: 100px 100px; width: 200px;">
                <div style="width: 100px">
                  <div style="height: 40px; width: 100px"></div>
                  <div style="height: 40px; width: 100px"></div>
                </div>
                <div style="width: 100px">
                  <div style="height: 40px; width: 100px"></div>
                  <div style="height: 40px; width: 100px"></div>
                </div>
              </div>
            </body></html>
        "#;
        let mut doc = parse(html, 400.0);
        let table = blitz_adapter::extract_column_style_table(&doc, &[]);
        let geom = super::run_pass_with_break_styles(doc.deref_mut(), 100.0_f32.as_px(), &table);

        // inner divs: 40px tall, 100px wide
        let mut inner: Vec<(u32, f32, f32)> = geom
            .values()
            .flat_map(|g| g.fragments.iter())
            .filter(|f| {
                (f.height.to_f32() - 40.0).abs() < 0.5 && (f.width.to_f32() - 100.0).abs() < 0.5
            })
            .map(|f| (f.page_index, f.x.to_f32(), f.y.to_f32()))
            .collect();
        inner.sort_by(|a, b| a.partial_cmp(b).unwrap());

        // Each column has 2 inner divs (40px each).
        // After the fix, both columns' FIRST inner div must appear on page 0
        // (at y≈70, since the grid row starts there).
        // Pre-fix: only cell 1's first inner div is on page 0; cell 2's
        // recursion starts from page 1 so its inner divs are at y=0,40 on page 1.
        let _first_divs_page0: Vec<_> = inner
            .iter()
            .filter(|(p, _, y)| *p == 0 && *y > 60.0)
            .collect();
        // The critical assertion: the RIGHT column's first inner div must also
        // appear on page 0 (at x=100, y≈70). Pre-fix: cell 2's recursion starts
        // from page 1, so its inner divs land at x=100 only on page 1.
        let right_col_page0: Vec<_> = inner
            .iter()
            .filter(|(p, x, y)| *p == 0 && (x - 100.0).abs() < 0.5 && *y > 60.0)
            .collect();
        assert!(
            !right_col_page0.is_empty(),
            "right column's first inner div must appear on page 0 at x=100 (pre-fix: only on page 1); inner={inner:?}"
        );
    }

    #[test]
    fn flex_row_recursive_cells_cosplit_across_page_boundary() {
        let html = r#"
            <html><body style="margin: 0; padding: 0">
              <div style="height: 70px"></div>
              <div style="display: flex; width: 200px;">
                <div style="width: 100px; flex: 0 0 100px">
                  <div style="height: 40px; width: 100px"></div>
                  <div style="height: 40px; width: 100px"></div>
                </div>
                <div style="width: 100px; flex: 0 0 100px">
                  <div style="height: 40px; width: 100px"></div>
                  <div style="height: 40px; width: 100px"></div>
                </div>
              </div>
            </body></html>
        "#;
        let mut doc = parse(html, 400.0);
        let table = blitz_adapter::extract_column_style_table(&doc, &[]);
        let geom = super::run_pass_with_break_styles(doc.deref_mut(), 100.0_f32.as_px(), &table);

        let mut inner: Vec<(u32, f32, f32)> = geom
            .values()
            .flat_map(|g| g.fragments.iter())
            .filter(|f| {
                (f.height.to_f32() - 40.0).abs() < 0.5 && (f.width.to_f32() - 100.0).abs() < 0.5
            })
            .map(|f| (f.page_index, f.x.to_f32(), f.y.to_f32()))
            .collect();
        inner.sort_by(|a, b| a.partial_cmp(b).unwrap());

        let right_col_page0: Vec<_> = inner
            .iter()
            .filter(|(p, x, y)| *p == 0 && (x - 100.0).abs() < 0.5 && *y > 60.0)
            .collect();
        assert!(
            !right_col_page0.is_empty(),
            "right column's first inner div must appear on page 0 at x=100 (pre-fix: only on page 1); inner={inner:?}"
        );
    }

    // ── break-after: page in nested block subtree (lines 2263-2279) ─────────────

    /// `break-after: page` on a child inside a non-body container must close
    /// the parent's current-page fragment and advance page_index, so the
    /// sibling that follows lands on page 1.
    #[test]
    fn fragment_block_subtree_break_after_page_pushes_sibling_to_next_page() {
        let html = r#"
            <html><body style="margin: 0; padding: 0">
              <div>
                <div style="height: 100px; break-after: page"></div>
                <div style="height: 100px"></div>
              </div>
            </body></html>
        "#;
        let mut doc = parse(html, 600.0);
        let table = blitz_adapter::extract_column_style_table(&doc, &[]);
        let geom = super::run_pass_with_break_styles(doc.deref_mut(), 800.0_f32.as_px(), &table);
        assert!(
            geom.values()
                .flat_map(|g| g.fragments.iter())
                .any(|f| f.page_index == 1),
            "break-after: page must push the following sibling onto page 1; geom={geom:?}"
        );
    }

    // ── zero-height body-direct children with break (lines 639-668) ─────────────

    /// A zero-height body-direct element with `break-before: page` must fire
    /// a page break when cursor_y > 0 (lines 643-644).
    #[test]
    fn zero_height_body_direct_break_before_page_fires_page_break() {
        let html = r#"
            <html><body style="margin: 0; padding: 0">
              <div style="height: 100px"></div>
              <div style="height: 0px; break-before: page"></div>
              <div style="height: 100px"></div>
            </body></html>
        "#;
        let mut doc = parse(html, 600.0);
        let table = blitz_adapter::extract_column_style_table(&doc, &[]);
        let geom = super::run_pass_with_break_styles(doc.deref_mut(), 800.0_f32.as_px(), &table);
        assert!(
            geom.values()
                .flat_map(|g| g.fragments.iter())
                .any(|f| f.page_index == 1),
            "break-before: page on a zero-height body-direct child must advance to page 1; \
             geom={geom:?}"
        );
    }

    /// A zero-height body-direct element with `break-after: page` must fire
    /// a page break (lines 667-668).
    #[test]
    fn zero_height_body_direct_break_after_page_fires_page_break() {
        let html = r#"
            <html><body style="margin: 0; padding: 0">
              <div style="height: 100px"></div>
              <div style="height: 0px; break-after: page"></div>
              <div style="height: 100px"></div>
            </body></html>
        "#;
        let mut doc = parse(html, 600.0);
        let table = blitz_adapter::extract_column_style_table(&doc, &[]);
        let geom = super::run_pass_with_break_styles(doc.deref_mut(), 800.0_f32.as_px(), &table);
        assert!(
            geom.values()
                .flat_map(|g| g.fragments.iter())
                .any(|f| f.page_index == 1),
            "break-after: page on a zero-height body-direct child must advance to page 1; \
             geom={geom:?}"
        );
    }

    // ── zero-height nested children with break (lines 1900-1953) ────────────────

    /// A zero-height element inside a block container with `break-before: page`
    /// must fire a page break and flush a parent fragment (lines 1900-1918).
    #[test]
    fn zero_height_nested_break_before_page_fires_page_break() {
        let html = r#"
            <html><body style="margin: 0; padding: 0">
              <div>
                <div style="height: 100px"></div>
                <div style="height: 0px; break-before: page"></div>
              </div>
            </body></html>
        "#;
        let mut doc = parse(html, 600.0);
        let table = blitz_adapter::extract_column_style_table(&doc, &[]);
        let geom = super::run_pass_with_break_styles(doc.deref_mut(), 800.0_f32.as_px(), &table);
        assert!(
            geom.values()
                .flat_map(|g| g.fragments.iter())
                .any(|f| f.page_index == 1),
            "break-before: page on a zero-height nested child must advance to page 1; \
             geom={geom:?}"
        );
    }

    /// A zero-height element inside a block container with `break-after: page`
    /// must fire a page break and flush a parent fragment (lines 1936-1953).
    #[test]
    fn zero_height_nested_break_after_page_fires_page_break() {
        let html = r#"
            <html><body style="margin: 0; padding: 0">
              <div>
                <div style="height: 100px"></div>
                <div style="height: 0px; break-after: page"></div>
                <div style="height: 100px"></div>
              </div>
            </body></html>
        "#;
        let mut doc = parse(html, 600.0);
        let table = blitz_adapter::extract_column_style_table(&doc, &[]);
        let geom = super::run_pass_with_break_styles(doc.deref_mut(), 800.0_f32.as_px(), &table);
        assert!(
            geom.values()
                .flat_map(|g| g.fragments.iter())
                .any(|f| f.page_index == 1),
            "break-after: page on a zero-height nested child must advance to page 1; \
             geom={geom:?}"
        );
    }

    // ── record_subtree_walk: position:fixed skip (line 3386) ────────────────────

    /// A `position: fixed` child inside an abs subtree must be skipped by
    /// `record_subtree_fragments_at_offset`'s walk (line 3386 `continue`).
    /// The fixed pass handles those separately; the abs walk must not emit them.
    #[test]
    fn record_subtree_walk_skips_position_fixed_child() {
        let html = r#"
            <html><body style="margin: 0">
              <div id="abs_root" style="position: absolute; top: 0; left: 0; width: 200px; height: 200px">
                <div id="fixed_child" style="position: fixed; top: 10px; left: 10px; width: 50px; height: 50px"></div>
              </div>
            </body></html>
        "#;
        let mut doc = parse(html, 600.0);
        let abs_id = find_by_id(doc.deref_mut(), "abs_root").expect("abs_root");
        let fixed_id = find_by_id(doc.deref_mut(), "fixed_child").expect("fixed_child");
        let mut geom = PaginationGeometryTable::new();
        super::record_subtree_fragments_at_offset(
            &mut geom,
            doc.deref_mut(),
            abs_id,
            (0.0, 0.0),
            (0.0, 0.0),
            800.0,
            800.0,
            1,
            false,
            &mut 0,
        );
        assert!(
            !geom.contains_key(&fixed_id),
            "position:fixed child must not be emitted by the abs subtree walk; \
             geom keys={:?}",
            geom.keys().collect::<Vec<_>>()
        );
    }

    // ── record_subtree_walk: position:absolute recursion (lines 3387-3441) ──────

    /// A `position: absolute` child nested inside an abs subtree must be
    /// recursively walked and appear in geometry (lines 3387-3441).
    #[test]
    fn record_subtree_walk_recurses_into_nested_position_absolute_child() {
        let html = r#"
            <html><body style="margin: 0">
              <div id="abs_root" style="position: absolute; top: 0; left: 0; width: 200px; height: 200px">
                <div id="nested_abs" style="position: absolute; top: 10px; left: 10px; width: 80px; height: 80px"></div>
              </div>
            </body></html>
        "#;
        let mut doc = parse(html, 600.0);
        let abs_id = find_by_id(doc.deref_mut(), "abs_root").expect("abs_root");
        let nested_id = find_by_id(doc.deref_mut(), "nested_abs").expect("nested_abs");
        let mut geom = PaginationGeometryTable::new();
        super::record_subtree_fragments_at_offset(
            &mut geom,
            doc.deref_mut(),
            abs_id,
            (0.0, 0.0),
            (0.0, 0.0),
            800.0,
            800.0,
            1,
            false,
            &mut 0,
        );
        assert!(
            geom.contains_key(&nested_id),
            "position:absolute child must be recursively walked and appear in geometry; \
             geom keys={:?}",
            geom.keys().collect::<Vec<_>>()
        );
    }

    // ── has_forced_break_below: recursive return (line 1423) ────────────────────

    /// `has_forced_break_below` must recurse into grandchildren: when a body-
    /// direct outer div contains a middle div (no direct break) that in turn
    /// contains an inner div with `break-after: page`, the recursive call at
    /// line 1422 must return `true` (triggering line 1423) so the outer div
    /// enters `fragment_block_subtree` and the break fires.
    #[test]
    fn has_forced_break_below_recursive_return_detects_grandchild_break() {
        let html = r#"
            <html><body style="margin: 0; padding: 0">
              <div style="height: 300px">
                <div style="height: 150px">
                  <div style="height: 50px; break-after: page"></div>
                  <div style="height: 50px"></div>
                </div>
                <div style="height: 100px"></div>
              </div>
            </body></html>
        "#;
        let mut doc = parse(html, 600.0);
        let table = blitz_adapter::extract_column_style_table(&doc, &[]);
        let geom = super::run_pass_with_break_styles(doc.deref_mut(), 800.0_f32.as_px(), &table);
        // The inner div has break-after: page; has_forced_break_below must
        // recurse through the middle div and detect it, causing the outer
        // subtree to be split and emitting a page-1 fragment.
        assert!(
            geom.values()
                .flat_map(|g| g.fragments.iter())
                .any(|f| f.page_index == 1),
            "has_forced_break_below must recurse into grandchild and detect \
             break-after: page (line 1423); geom={geom:?}"
        );
    }

    // ── break-after: page on a normal-height body-direct block (lines 1118-1124)

    /// A body-direct block with positive height and `break-after: page` must
    /// advance page_index and reset cursor_y even when the block does NOT
    /// overflow the page and does NOT need recursion. This exercises lines
    /// 1118-1124 in `fragment_pagination_root` (the normal-emit path), which
    /// is distinct from the zero-height path (lines 628-658) and the
    /// slice/recursion paths that both also carry a `break-after` arm.
    #[test]
    fn break_after_page_on_normal_height_body_direct_block_pushes_sibling() {
        let html = r#"
            <html><body style="margin: 0; padding: 0">
              <div style="height: 200px; break-after: page"></div>
              <div style="height: 100px"></div>
            </body></html>
        "#;
        let mut doc = parse(html, 600.0);
        let table = blitz_adapter::extract_column_style_table(&doc, &[]);
        let geom = super::run_pass_with_break_styles(doc.deref_mut(), 800.0_f32.as_px(), &table);
        // The second div must land on page 1 because the first carries
        // break-after: page; both divs fit in the 800px strip so overflow
        // logic is not what triggers the break.
        assert!(
            geom.values()
                .flat_map(|g| g.fragments.iter())
                .any(|f| f.page_index == 1),
            "break-after: page on a normal-height body-direct block (normal path, \
             lines 1118-1124) must push the sibling to page 1; geom={geom:?}"
        );
    }

    // ── is_float guard in body-direct normal-height path (lines 1108-1110) ──────

    /// A `float: left` body-direct child must be processed by
    /// `fragment_pagination_root` with `is_float = true`, causing the
    /// `if !is_float { prev_used_page = ... }` guard (lines 1108-1110) to
    /// take its false branch. This exercises the normal-height float path.
    ///
    /// The float carries `page: float-page` so that, without the guard,
    /// `prev_used_page` would be set to `Some("float-page")`.  The
    /// following in-flow sibling has the default (unnamed) page, so without
    /// the guard `page_name_changed` would fire and push the sibling to
    /// page 1 — causing `implied_page_count` to become 2.  The guard
    /// suppresses that forced break, keeping both elements on page 0.
    #[test]
    fn body_direct_float_child_processed_without_prev_used_page_update() {
        let html = r#"
            <html><body style="margin: 0; padding: 0">
              <div style="float: left; height: 200px; width: 100px; page: float-page"></div>
              <div style="clear: left; height: 100px"></div>
            </body></html>
        "#;
        let mut doc = parse(html, 600.0);
        let table = blitz_adapter::extract_column_style_table(&doc, &[]);
        let geom = super::run_pass_with_break_styles(doc.deref_mut(), 800.0_f32.as_px(), &table);
        // The is_float guard prevents the float's named page from being stored
        // in prev_used_page, so the following in-flow sibling must stay on page 0.
        assert_eq!(
            super::implied_page_count(&geom),
            1,
            "is_float guard must prevent float's named page from triggering a \
             forced break before the sibling; both must remain on page 0; geom={geom:?}"
        );
        assert!(
            geom.len() >= 2,
            "float and its sibling must both appear in geometry; geom={geom:?}"
        );
    }

    // ── is_float guard in body-direct slicing path (lines 1056-1058) ────────────

    /// A `float: left` body-direct child whose height exceeds the page height
    /// must be sliced across pages (the `child_h > page_height_px + 1.0` path)
    /// with `is_float = true`. This exercises the `if !is_float` guard at
    /// lines 1056-1058 inside the slicing branch of `fragment_pagination_root`.
    ///
    /// The float carries `page: float-page` so that, without the guard,
    /// `prev_used_page` would be set to `Some("float-page")` after slicing.
    /// The following `clear: left` sibling has the default page, so removing
    /// the guard would trigger `page_name_changed` and advance `page_index`
    /// to 2, landing the sibling on page 2 instead of page 1.
    #[test]
    fn body_direct_tall_float_sliced_across_pages_is_float_guard() {
        let html = r#"
            <html><body style="margin: 0; padding: 0">
              <div style="float: left; height: 1200px; width: 100px; page: float-page"></div>
              <div style="clear: left; height: 100px"></div>
            </body></html>
        "#;
        let mut doc = parse(html, 600.0);
        let table = blitz_adapter::extract_column_style_table(&doc, &[]);
        let geom = super::run_pass_with_break_styles(doc.deref_mut(), 800.0_f32.as_px(), &table);
        // The 1200px float must be sliced into ≥ 2 fragments (slicing path exercised).
        let max_frags = geom.values().map(|g| g.fragments.len()).max().unwrap_or(0);
        assert!(
            max_frags >= 2,
            "a 1200px float on an 800px page must be sliced into ≥ 2 fragments \
             (exercises lines 1056-1058); max_frags={max_frags}, geom={geom:?}"
        );
        // The is_float guard must prevent the float's named page from being stored
        // in prev_used_page after slicing, so the clear sibling stays on page 1
        // (not forced to page 2 by a spurious page_name_changed).
        assert_eq!(
            super::implied_page_count(&geom),
            2,
            "is_float guard must keep the clear sibling on page 1, not page 2; \
             implied_page_count must be 2 (pages 0 and 1); geom={geom:?}"
        );
    }

    // ── break-inside: avoid (lines 718-720, 732-733) ─────────────────────────

    /// A body-direct element with `break-inside: avoid` must set `avoid_inside`
    /// and take the `Vec::new()` branch (lines 718-733), suppressing the inline
    /// split path so the element is treated as an atomic block.
    #[test]
    fn break_inside_avoid_suppresses_inline_split() {
        let html = r#"
            <html><body style="margin: 0; padding: 0">
              <p style="break-inside: avoid">first paragraph</p>
              <p style="break-inside: avoid">second paragraph</p>
            </body></html>
        "#;
        let mut doc = parse(html, 600.0);
        let table = blitz_adapter::extract_column_style_table(&doc, &[]);
        let geom = super::run_pass_with_break_styles(doc.deref_mut(), 800.0_f32.as_px(), &table);
        assert_eq!(
            super::implied_page_count(&geom),
            1,
            "two short avoid-inside paragraphs on an 800px page must land on page 0; \
             geom={geom:?}"
        );
    }

    // ── break-after: page after recursive split (lines 876-882) ──────────────

    /// A body-direct element with `break-after: page` that triggers the
    /// recursion path (children overflow the page) must advance the page cursor
    /// *after* the subtree is processed, so the following sibling lands two
    /// pages after where the recursion started (lines 876-882).
    #[test]
    fn break_after_page_advances_after_recursive_split() {
        // 600px page; outer div (break-after: page) has two 400px children —
        // total 800px overflows the page, so `needs_recursion = true`.
        // fragment_block_subtree places inner1 on page 0, inner2 on page 1,
        // leaving page=1, cursor=400.
        // break-after fires: page=2, cursor=0.
        // Trailing 100px sibling must land on page 2.
        //
        // Discriminant vs the oversized-slice path (which would also produce
        // page=2 for #after): in the recursion path `fragment_block_subtree`
        // records inner2 on page 1; in the slice path `record_subtree_descendants`
        // records both inner children on page 0 (the first slice's page).
        let html = r#"
            <html><body style="margin: 0; padding: 0">
              <div style="break-after: page">
                <div id="inner1" style="height: 400px"></div>
                <div id="inner2" style="height: 400px"></div>
              </div>
              <div id="after" style="height: 100px"></div>
            </body></html>
        "#;
        let mut doc = parse(html, 600.0);
        let inner2_id = find_by_id(doc.deref_mut(), "inner2").expect("div#inner2");
        let after_id = find_by_id(doc.deref_mut(), "after").expect("div#after");
        let table = blitz_adapter::extract_column_style_table(&doc, &[]);
        let geom = super::run_pass_with_break_styles(doc.deref_mut(), 600.0_f32.as_px(), &table);
        // Recursion-specific check: fragment_block_subtree records inner2 on
        // page 1. The slice path would record it on page 0 instead.
        let inner2_geom = geom
            .get(&inner2_id)
            .expect("div#inner2 must be in geometry");
        assert_eq!(
            inner2_geom.fragments[0].page_index, 1,
            "recursion path must place inner2 on page 1; slice path would give page 0; \
             geom={geom:?}"
        );
        let after_geom = geom.get(&after_id).expect("div#after must be in geometry");
        assert_eq!(after_geom.fragments.len(), 1);
        assert_eq!(
            after_geom.fragments[0].page_index, 2,
            "break-after: page after recursive split must push sibling to page 2; \
             geom={geom:?}"
        );
    }

    // ── break-after: page after oversized slice (lines 1059-1065) ────────────

    /// A body-direct element taller than the page (slice path) with
    /// `break-after: page` must advance the page cursor after the last slice
    /// so the following sibling lands on a fresh page (lines 1059-1065).
    #[test]
    fn break_after_page_advances_after_oversized_slice() {
        // 800px page; childless 900px div is sliced: first slice on page 0
        // (800px), second slice on page 1 (100px), cursor=100.
        // break-after fires: page=2, cursor=0.
        // Trailing 100px sibling must land on page 2.
        let html = r#"
            <html><body style="margin: 0; padding: 0">
              <div style="break-after: page; height: 900px"></div>
              <div id="after" style="height: 100px"></div>
            </body></html>
        "#;
        let mut doc = parse(html, 600.0);
        let after_id = find_by_id(doc.deref_mut(), "after").expect("div#after");
        let table = blitz_adapter::extract_column_style_table(&doc, &[]);
        let geom = super::run_pass_with_break_styles(doc.deref_mut(), 800.0_f32.as_px(), &table);
        let after_geom = geom.get(&after_id).expect("div#after must be in geometry");
        assert_eq!(after_geom.fragments.len(), 1);
        assert_eq!(
            after_geom.fragments[0].page_index, 2,
            "break-after: page after slice must push sibling to page 2; geom={geom:?}"
        );
    }

    // ── zero page height guard (line 412) ─────────────────────────────────────

    /// `fragment_pagination_root` must return 0 immediately and leave the
    /// geometry table empty when `page_height_px` is zero (line 412 guard).
    /// `run_pass_with_break_styles` short-circuits before calling
    /// `fragment_pagination_root`, so this test exercises the guard directly.
    #[test]
    fn zero_page_height_guard_returns_empty() {
        let mut doc = parse(
            "<html><body><div style=\"height: 100px\"></div></body></html>",
            600.0,
        );
        let mut tree = PaginationLayoutTree::new(doc.deref_mut(), 0.0);
        let emitted = tree.fragment_pagination_root();
        assert_eq!(
            emitted, 0,
            "zero page height must trigger the early-return guard"
        );
        assert!(
            tree.take_geometry().is_empty(),
            "zero page height must leave geometry table empty"
        );
    }

    // ── PaginationGeometry::is_split ──────────────────────────────────────────

    #[test]
    fn is_split_empty_fragments_returns_false() {
        let geom = PaginationGeometry::default();
        assert!(!geom.is_split());
    }

    #[test]
    fn is_split_single_fragment_not_repeat_returns_false() {
        let mut geom = PaginationGeometry::default();
        geom.fragments.push(Fragment {
            page_index: 0,
            x: 0.0_f32.as_px(),
            y: 0.0_f32.as_px(),
            width: 100.0_f32.as_px(),
            height: 50.0_f32.as_px(),
        });
        assert!(!geom.is_split());
    }

    #[test]
    fn is_split_two_fragments_not_repeat_returns_true() {
        let mut geom = PaginationGeometry::default();
        for page in [0_u32, 1] {
            geom.fragments.push(Fragment {
                page_index: page,
                x: 0.0_f32.as_px(),
                y: 0.0_f32.as_px(),
                width: 100.0_f32.as_px(),
                height: 50.0_f32.as_px(),
            });
        }
        assert!(geom.is_split());
    }

    #[test]
    fn is_split_two_fragments_is_repeat_returns_false() {
        let mut geom = PaginationGeometry {
            local_y: f32::NAN, physical: false, resume_units: 0, trailing_lines: 0,
            is_repeat: true,
            ..Default::default()
        };
        for page in [0_u32, 1] {
            geom.fragments.push(Fragment {
                page_index: page,
                x: 0.0_f32.as_px(),
                y: 0.0_f32.as_px(),
                width: 100.0_f32.as_px(),
                height: 50.0_f32.as_px(),
            });
        }
        assert!(
            !geom.is_split(),
            "is_repeat=true prevents split classification"
        );
    }

    // ── collect_counter_states ───────────────────────────────────────────────

    #[test]
    fn counter_states_empty_geometry_returns_one_empty_page() {
        let geom = PaginationGeometryTable::new();
        let ops: BTreeMap<usize, Vec<crate::gcpm::CounterOp>> = BTreeMap::new();
        let states = collect_counter_states(&geom, &ops);
        assert_eq!(states.len(), 1);
        assert!(states[0].is_empty());
    }

    #[test]
    fn counter_states_reset_op_sets_counter_value() {
        let mut geom = PaginationGeometryTable::new();
        geom.entry(10).or_default().fragments.push(Fragment {
            page_index: 0,
            x: 0.0_f32.as_px(),
            y: 0.0_f32.as_px(),
            width: 100.0_f32.as_px(),
            height: 50.0_f32.as_px(),
        });
        let mut ops: BTreeMap<usize, Vec<crate::gcpm::CounterOp>> = BTreeMap::new();
        ops.insert(
            10,
            vec![crate::gcpm::CounterOp::Reset {
                name: "chapter".into(),
                value: 3,
            }],
        );
        let states = collect_counter_states(&geom, &ops);
        assert_eq!(states.len(), 1);
        assert_eq!(states[0].get("chapter").copied(), Some(3));
    }

    #[test]
    fn counter_states_increment_op_adds_to_counter() {
        let mut geom = PaginationGeometryTable::new();
        for (node_id, page) in [(10_usize, 0_u32), (20, 0)] {
            geom.entry(node_id).or_default().fragments.push(Fragment {
                page_index: page,
                x: 0.0_f32.as_px(),
                y: 0.0_f32.as_px(),
                width: 100.0_f32.as_px(),
                height: 50.0_f32.as_px(),
            });
        }
        let mut ops: BTreeMap<usize, Vec<crate::gcpm::CounterOp>> = BTreeMap::new();
        ops.insert(
            10,
            vec![crate::gcpm::CounterOp::Reset {
                name: "chapter".into(),
                value: 0,
            }],
        );
        ops.insert(
            20,
            vec![crate::gcpm::CounterOp::Increment {
                name: "chapter".into(),
                value: 1,
            }],
        );
        let states = collect_counter_states(&geom, &ops);
        assert_eq!(states.len(), 1);
        assert_eq!(states[0].get("chapter").copied(), Some(1));
    }

    #[test]
    fn counter_states_set_op_forces_counter_value() {
        let mut geom = PaginationGeometryTable::new();
        geom.entry(10).or_default().fragments.push(Fragment {
            page_index: 0,
            x: 0.0_f32.as_px(),
            y: 0.0_f32.as_px(),
            width: 100.0_f32.as_px(),
            height: 50.0_f32.as_px(),
        });
        let mut ops: BTreeMap<usize, Vec<crate::gcpm::CounterOp>> = BTreeMap::new();
        ops.insert(
            10,
            vec![
                crate::gcpm::CounterOp::Reset {
                    name: "idx".into(),
                    value: 99,
                },
                crate::gcpm::CounterOp::Set {
                    name: "idx".into(),
                    value: 7,
                },
            ],
        );
        let states = collect_counter_states(&geom, &ops);
        assert_eq!(states.len(), 1);
        assert_eq!(states[0].get("idx").copied(), Some(7));
    }

    #[test]
    fn counter_states_carries_across_pages() {
        let mut geom = PaginationGeometryTable::new();
        geom.entry(10).or_default().fragments.push(Fragment {
            page_index: 0,
            x: 0.0_f32.as_px(),
            y: 0.0_f32.as_px(),
            width: 100.0_f32.as_px(),
            height: 50.0_f32.as_px(),
        });
        geom.entry(20).or_default().fragments.push(Fragment {
            page_index: 1,
            x: 0.0_f32.as_px(),
            y: 0.0_f32.as_px(),
            width: 100.0_f32.as_px(),
            height: 50.0_f32.as_px(),
        });
        let mut ops: BTreeMap<usize, Vec<crate::gcpm::CounterOp>> = BTreeMap::new();
        ops.insert(
            10,
            vec![crate::gcpm::CounterOp::Reset {
                name: "chapter".into(),
                value: 1,
            }],
        );
        let states = collect_counter_states(&geom, &ops);
        assert_eq!(states.len(), 2);
        assert_eq!(states[0].get("chapter").copied(), Some(1));
        assert_eq!(states[1].get("chapter").copied(), Some(1));
    }

    #[test]
    fn counter_states_node_without_ops_is_skipped() {
        let mut geom = PaginationGeometryTable::new();
        geom.entry(99).or_default().fragments.push(Fragment {
            page_index: 0,
            x: 0.0_f32.as_px(),
            y: 0.0_f32.as_px(),
            width: 100.0_f32.as_px(),
            height: 50.0_f32.as_px(),
        });
        let ops: BTreeMap<usize, Vec<crate::gcpm::CounterOp>> = BTreeMap::new();
        let states = collect_counter_states(&geom, &ops);
        assert_eq!(states.len(), 1);
        assert!(states[0].is_empty());
    }

    // ── fragment_inline_root: additional branch coverage ────────────────────

    /// Empty `line_metrics` must trigger the early-return guard at the top
    /// of `fragment_inline_root` and return the input coordinates unchanged
    /// with zero emitted fragments.
    #[test]
    fn fragment_inline_root_empty_line_metrics_returns_early() {
        let mut geom = PaginationGeometryTable::new();
        let (new_page, new_cursor, emitted) =
            super::fragment_inline_root(&mut geom, 1, 0.0, 100.0, 42.0, 3, 800.0, &[]);
        assert_eq!(emitted, 0, "empty metrics → no fragments emitted");
        assert_eq!(new_page, 3, "page unchanged");
        assert!(
            (new_cursor - 42.0).abs() < 0.01,
            "cursor unchanged: {new_cursor}"
        );
        assert!(
            geom.is_empty(),
            "empty metrics must not create a geometry entry"
        );
    }

    /// A paragraph starting partway down a page (non-zero `initial_cursor_y`)
    /// must account for the existing offset when deciding where the page
    /// boundary falls.  This tests that `projected_bottom_in_body` is
    /// computed as `initial_cursor_y + (line_bottom_local - frag_top_local)`.
    #[test]
    fn fragment_inline_root_nonzero_initial_cursor_y_splits_correctly() {
        // Paragraph starts at y=50 on a 80px page.
        // 4 lines of 25px each → line bottoms at 25, 50, 75, 100 (para-local).
        // projected bottoms = 50 + cumulative = 75, 100, 125, 150.
        // At i=1 overflow: first_size=1 < orphans=2 → skip.
        // At i=2 overflow: first_size=2, remaining_size=2 → VALID split.
        let lines = vec![(0.0_f32, 25.0), (25.0, 50.0), (50.0, 75.0), (75.0, 100.0)];
        let mut geom = PaginationGeometryTable::new();
        let (new_page, new_cursor, emitted) = super::fragment_inline_root(
            &mut geom, 1, 5.0, 100.0, /*initial_cursor_y=*/ 50.0,
            /*initial_page_index=*/ 0, /*page_height_px=*/ 80.0, &lines,
        );
        assert_eq!(emitted, 2, "expected split into 2 fragments");
        assert_eq!(new_page, 1, "second fragment lands on page 1");
        let frags = &geom.get(&1).unwrap().fragments;
        assert_eq!(frags.len(), 2);
        assert_eq!(frags[0].page_index, 0);
        // First fragment: lines 0-1, height = line_metrics[1].1 - line_metrics[0].0 = 50.
        assert!(
            (frags[0].height.to_f32() - 50.0).abs() < 0.01,
            "first fragment height: {}",
            frags[0].height.to_f32()
        );
        // First fragment starts at cursor y=50 (initial_cursor_y).
        assert!(
            (frags[0].y.to_f32() - 50.0).abs() < 0.01,
            "first fragment y: {}",
            frags[0].y.to_f32()
        );
        assert_eq!(frags[1].page_index, 1);
        // After the page break cursor resets to 0 for the second fragment.
        assert!(
            (frags[1].y.to_f32()).abs() < 0.01,
            "second fragment y (after reset): {}",
            frags[1].y.to_f32()
        );
        // cursor_y on page 1 = 0 + (line_metrics[3].1 - line_metrics[2].0) = 50.
        assert!(
            (new_cursor - 50.0).abs() < 0.01,
            "cursor_y on new page: {new_cursor}"
        );
    }

    /// A paragraph that spans three pages must emit three fragments.
    /// Exercises the loop body more than once (each earlier emission
    /// resets `paragraph_top_in_body` and `fragment_start_idx`).
    #[test]
    fn fragment_inline_root_three_page_span_emits_three_fragments() {
        // 6 lines of 50px each → line tops 0, 50, 100, 150, 200, 250;
        // bottoms 50, 100, 150, 200, 250, 300.
        // page_height_px=100.
        // Split 1 at i=2: first_size=2 ≥ 2, remaining_size=4 ≥ 2 → OK.
        // Split 2 at i=4: first_size=2 ≥ 2, remaining_size=2 ≥ 2 → OK.
        // Final fragment: lines 4-5.
        let lines: Vec<(f32, f32)> = (0..6)
            .map(|i| (i as f32 * 50.0, i as f32 * 50.0 + 50.0))
            .collect();
        let mut geom = PaginationGeometryTable::new();
        let (new_page, new_cursor, emitted) =
            super::fragment_inline_root(&mut geom, 7, 0.0, 200.0, 0.0, 0, 100.0, &lines);
        assert_eq!(
            emitted, 3,
            "six lines at 50px on a 100px page → 3 fragments"
        );
        assert_eq!(new_page, 2, "last fragment lands on page 2");
        assert!((new_cursor - 100.0).abs() < 0.01, "cursor: {new_cursor}");
        let frags = &geom.get(&7).unwrap().fragments;
        assert_eq!(frags.len(), 3);
        assert_eq!(frags[0].page_index, 0);
        assert_eq!(frags[1].page_index, 1);
        assert_eq!(frags[2].page_index, 2);
        for (idx, frag) in frags.iter().enumerate() {
            let h = frag.height.to_f32();
            assert!(
                (h - 100.0).abs() < 0.01,
                "fragment {idx} height should be 100px, got {h}"
            );
        }
    }

    /// codex P1 review on PR #741 (second round, commit 84654dc): unlike
    /// the oversized-block re-slice loop and the absolute-positioning
    /// path (both bounded by `crate::MAX_PAGES`), `fragment_inline_root`
    /// had no cap on how far it advances `page_index` — bounded only by
    /// the paragraph's own line count. A pathologically long
    /// `word-break: break-all` paragraph (attacker-controlled HTML) can
    /// wrap into far more lines than `MAX_PAGES`, and the resulting
    /// `page_index` feeds `implied_page_count`, which drives per-page
    /// allocation and rendering for every implied page — the exact
    /// "small input amplifies into huge output" shape the other
    /// `MAX_PAGES` guards in this file exist to prevent.
    ///
    /// 50,000 lines of 10px each on a 25px page strip split every 2
    /// lines (satisfying `orphans`/`widows`), which would
    /// advance `page_index` by roughly 25,000 uncapped — far past
    /// `MAX_PAGES` (10,000).
    #[test]
    fn fragment_inline_root_caps_page_advancement_at_max_pages() {
        let lines: Vec<(f32, f32)> = (0..50_000)
            .map(|i| (i as f32 * 10.0, i as f32 * 10.0 + 10.0))
            .collect();
        let mut geom = PaginationGeometryTable::new();
        let (new_page, _new_cursor, _emitted) =
            super::fragment_inline_root(&mut geom, 7, 0.0, 200.0, 0.0, 0, 25.0, &lines);
        assert!(
            new_page <= crate::MAX_PAGES,
            "fragment_inline_root must clamp page advancement to MAX_PAGES \
             ({}); got {new_page} — uncapped this would be ~25,000",
            crate::MAX_PAGES,
        );
        let max_frag_page = geom
            .get(&7)
            .unwrap()
            .fragments
            .iter()
            .map(|f| f.page_index)
            .max()
            .unwrap();
        assert!(
            max_frag_page <= crate::MAX_PAGES,
            "no emitted fragment should exceed MAX_PAGES ({}); got {max_frag_page}",
            crate::MAX_PAGES,
        );
    }

    /// A paragraph starting on a non-zero `initial_page_index` must record
    /// its first fragment on that page and advance from it correctly.
    #[test]
    fn fragment_inline_root_nonzero_initial_page_index() {
        // 4 lines of 60px; page_height_px=100; initial_page_index=2.
        // At i=1: projected=120>100. first_size=1<2(orphans) → skip.
        // At i=2: projected=180>100. first_size=2, remaining_size=2 → emit on page 2.
        // At i=3: frag_top=120. projected=0+(240-120)=120>100. first_size=1 → skip.
        // Final: 2 lines on page 3.
        let lines: Vec<(f32, f32)> = (0..4)
            .map(|i| (i as f32 * 60.0, i as f32 * 60.0 + 60.0))
            .collect();
        let mut geom = PaginationGeometryTable::new();
        let (new_page, _new_cursor, emitted) = super::fragment_inline_root(
            &mut geom, 99, 0.0, 100.0, 0.0, /*initial_page_index=*/ 2, 100.0, &lines,
        );
        assert_eq!(emitted, 2, "4 lines → 2 fragments");
        let frags = &geom.get(&99).unwrap().fragments;
        assert_eq!(frags.len(), 2);
        assert_eq!(frags[0].page_index, 2, "first fragment on initial page");
        assert_eq!(frags[1].page_index, 3, "second fragment on next page");
        assert_eq!(new_page, 3);
    }

    // ── StringSetPageState / PageRunningState derived-trait coverage ─────────

    #[test]
    fn string_set_page_state_default_has_none_fields() {
        let s = StringSetPageState::default();
        assert!(s.start.is_none());
        assert!(s.first.is_none());
        assert!(s.last.is_none());
    }

    #[test]
    fn string_set_page_state_clone_and_eq() {
        let s = StringSetPageState {
            start: Some("x".into()),
            first: Some("y".into()),
            last: Some("z".into()),
        };
        let c = s.clone();
        assert_eq!(s, c);
    }

    #[test]
    fn string_set_page_state_debug_contains_field_names() {
        let s = StringSetPageState {
            start: None,
            first: Some("hello".into()),
            last: None,
        };
        let dbg = format!("{s:?}");
        assert!(dbg.contains("StringSetPageState"), "got: {dbg}");
        assert!(dbg.contains("hello"), "first value should appear: {dbg}");
    }

    #[test]
    fn page_running_state_default_has_empty_instance_ids() {
        let s = PageRunningState::default();
        assert!(s.instance_ids.is_empty());
    }

    #[test]
    fn page_running_state_clone_preserves_ids() {
        let mut s = PageRunningState::default();
        s.instance_ids.push(3);
        s.instance_ids.push(7);
        let c = s.clone();
        assert_eq!(c.instance_ids, vec![3, 7]);
    }

    #[test]
    fn page_running_state_debug_contains_struct_name() {
        let s = PageRunningState {
            instance_ids: vec![1, 2],
        };
        let dbg = format!("{s:?}");
        assert!(dbg.contains("PageRunningState"), "got: {dbg}");
        assert!(dbg.contains('1'), "instance id should appear: {dbg}");
    }

    // ── Fragment / PaginationGeometry derived-trait coverage ─────────────────

    #[test]
    fn fragment_clone_and_eq() {
        let f = Fragment {
            page_index: 5,
            x: 10.0_f32.as_px(),
            y: 20.0_f32.as_px(),
            width: 30.0_f32.as_px(),
            height: 40.0_f32.as_px(),
        };
        let c = f.clone();
        assert_eq!(f, c);
    }

    #[test]
    fn fragment_debug_contains_page_index() {
        let f = Fragment {
            page_index: 9,
            x: 0.0_f32.as_px(),
            y: 0.0_f32.as_px(),
            width: 1.0_f32.as_px(),
            height: 1.0_f32.as_px(),
        };
        let dbg = format!("{f:?}");
        assert!(dbg.contains("Fragment"), "got: {dbg}");
        assert!(dbg.contains('9'), "page_index should appear: {dbg}");
    }

    #[test]
    fn pagination_geometry_clone_preserves_is_repeat_and_fragments() {
        let mut g = PaginationGeometry {
            local_y: f32::NAN, physical: false, resume_units: 0, trailing_lines: 0,
            is_repeat: true,
            ..Default::default()
        };
        g.fragments.push(Fragment {
            page_index: 0,
            x: 0.0_f32.as_px(),
            y: 0.0_f32.as_px(),
            width: 50.0_f32.as_px(),
            height: 50.0_f32.as_px(),
        });
        let c = g.clone();
        assert!(c.is_repeat);
        assert_eq!(c.fragments.len(), 1);
    }

    #[test]
    fn pagination_geometry_debug_contains_struct_name() {
        let g = PaginationGeometry::default();
        let dbg = format!("{g:?}");
        assert!(dbg.contains("PaginationGeometry"), "got: {dbg}");
    }

    // ── collect_running_element_states: pure-function branch coverage ─────────

    /// Empty geometry → exactly one empty page state (same convention as the
    /// other collect_* functions).
    #[test]
    fn running_states_empty_geometry_returns_one_empty_page() {
        let geom = PaginationGeometryTable::new();
        let store = crate::gcpm::running::RunningElementStore::new();
        let states = collect_running_element_states(&geom, &store);
        assert_eq!(states.len(), 1);
        assert!(states[0].is_empty());
    }

    /// Node appears in geometry but has no entry in the running store →
    /// its page slot stays empty (the `instance_for_node` guard fires).
    #[test]
    fn running_states_node_not_in_store_is_skipped() {
        let mut geom = PaginationGeometryTable::new();
        geom.entry(42).or_default().fragments.push(Fragment {
            page_index: 0,
            x: 0.0_f32.as_px(),
            y: 0.0_f32.as_px(),
            width: 100.0_f32.as_px(),
            height: 50.0_f32.as_px(),
        });
        let store = crate::gcpm::running::RunningElementStore::new();
        let states = collect_running_element_states(&geom, &store);
        assert_eq!(states.len(), 1);
        assert!(states[0].is_empty(), "node not in store must not appear");
    }

    /// Node has geometry with empty fragments → the `first_frag` guard fires
    /// and the node is silently skipped.
    #[test]
    fn running_states_node_with_empty_fragments_is_skipped() {
        let mut geom = PaginationGeometryTable::new();
        geom.entry(5).or_default(); // entry exists but fragments vec is empty
        let mut store = crate::gcpm::running::RunningElementStore::new();
        store.register(5, "header".into(), "<h1>hi</h1>".into());
        let states = collect_running_element_states(&geom, &store);
        assert_eq!(states.len(), 1);
        assert!(
            states[0].is_empty(),
            "empty fragments must not emit a state"
        );
    }

    /// A node with two fragments (page 0 and page 1) must be recorded only under
    /// the page of its *first* fragment. The implementation calls
    /// `geom.fragments.first()` and does not scan subsequent fragments, so only
    /// page 0 carries the state entry.
    #[test]
    fn running_states_only_first_fragment_page_is_used() {
        let mut geom = PaginationGeometryTable::new();
        let entry = geom.entry(7).or_default();
        entry.fragments.push(Fragment {
            page_index: 0,
            x: 0.0_f32.as_px(),
            y: 0.0_f32.as_px(),
            width: 100.0_f32.as_px(),
            height: 50.0_f32.as_px(),
        });
        entry.fragments.push(Fragment {
            page_index: 1,
            x: 0.0_f32.as_px(),
            y: 0.0_f32.as_px(),
            width: 100.0_f32.as_px(),
            height: 50.0_f32.as_px(),
        });
        let mut store = crate::gcpm::running::RunningElementStore::new();
        let instance_id = store.register(7, "banner".into(), "<p>B</p>".into());
        let states = collect_running_element_states(&geom, &store);
        assert_eq!(states.len(), 2, "two pages expected");
        let p0 = &states[0];
        let p1 = &states[1];
        assert!(
            p0.contains_key("banner"),
            "banner must be recorded on page 0 (first fragment)"
        );
        assert_eq!(p0["banner"].instance_ids, vec![instance_id]);
        assert!(
            p1.is_empty(),
            "page 1 must not carry a duplicate entry for the second fragment"
        );
    }

    /// Two nodes sharing the same running name on the same page must accumulate
    /// both instance_ids under that name entry, ordered by geometry traversal
    /// (BTreeMap key order), not by registration order.
    ///
    /// Registering node 20 before node 10 in the store gives node 20 a lower
    /// instance_id. The assertion still expects [id_for_10, id_for_20] because
    /// the geometry loop visits node 10 (smaller key) before node 20.
    #[test]
    fn running_states_two_nodes_same_name_same_page_accumulate_ids() {
        let mut geom = PaginationGeometryTable::new();
        for node_id in [10_usize, 20] {
            geom.entry(node_id).or_default().fragments.push(Fragment {
                page_index: 0,
                x: 0.0_f32.as_px(),
                y: 0.0_f32.as_px(),
                width: 50.0_f32.as_px(),
                height: 20.0_f32.as_px(),
            });
        }
        let mut store = crate::gcpm::running::RunningElementStore::new();
        // Intentionally register in reverse order (20 before 10) so that the
        // instance_id for node 20 is lower than for node 10. The assertion
        // below proves the order is driven by BTreeMap traversal, not by
        // registration order.
        let id_for_20 = store.register(20, "section".into(), "<p>B</p>".into());
        let id_for_10 = store.register(10, "section".into(), "<p>A</p>".into());
        let states = collect_running_element_states(&geom, &store);
        assert_eq!(states.len(), 1);
        let entry = states[0].get("section").expect("section must be present");
        // geometry traversal: key 10 < 20, so id_for_10 is pushed first.
        assert_eq!(entry.instance_ids, vec![id_for_10, id_for_20]);
    }

    /// Two nodes with different running names each appear in their own slot.
    #[test]
    fn running_states_two_different_names_produce_separate_entries() {
        let mut geom = PaginationGeometryTable::new();
        for node_id in [1_usize, 2] {
            geom.entry(node_id).or_default().fragments.push(Fragment {
                page_index: 0,
                x: 0.0_f32.as_px(),
                y: 0.0_f32.as_px(),
                width: 50.0_f32.as_px(),
                height: 10.0_f32.as_px(),
            });
        }
        let mut store = crate::gcpm::running::RunningElementStore::new();
        store.register(1, "header".into(), "<h1>H</h1>".into());
        store.register(2, "footer".into(), "<p>F</p>".into());
        let states = collect_running_element_states(&geom, &store);
        assert_eq!(states.len(), 1);
        assert!(states[0].contains_key("header"), "header entry must exist");
        assert!(states[0].contains_key("footer"), "footer entry must exist");
    }

    /// Running element on page 1 must not appear in the page 0 slot.
    #[test]
    fn running_states_node_on_page_1_appears_only_in_slot_1() {
        let mut geom = PaginationGeometryTable::new();
        // Node 10 on page 0, node 20 on page 1.
        geom.entry(10).or_default().fragments.push(Fragment {
            page_index: 0,
            x: 0.0_f32.as_px(),
            y: 0.0_f32.as_px(),
            width: 100.0_f32.as_px(),
            height: 50.0_f32.as_px(),
        });
        geom.entry(20).or_default().fragments.push(Fragment {
            page_index: 1,
            x: 0.0_f32.as_px(),
            y: 0.0_f32.as_px(),
            width: 100.0_f32.as_px(),
            height: 50.0_f32.as_px(),
        });
        let mut store = crate::gcpm::running::RunningElementStore::new();
        store.register(20, "chapter".into(), "<h2>Ch2</h2>".into());
        let states = collect_running_element_states(&geom, &store);
        assert_eq!(states.len(), 2, "two pages expected");
        assert!(
            states[0].is_empty(),
            "page 0 must not carry the page-1 element"
        );
        assert!(
            states[1].contains_key("chapter"),
            "chapter must appear on page 1"
        );
    }

    /// A node registered in the store but absent from geometry is never visited
    /// by the geometry loop — it produces no state entry.
    #[test]
    fn running_states_store_only_node_not_in_geom_produces_no_entry() {
        let mut geom = PaginationGeometryTable::new();
        geom.entry(10).or_default().fragments.push(Fragment {
            page_index: 0,
            x: 0.0_f32.as_px(),
            y: 0.0_f32.as_px(),
            width: 100.0_f32.as_px(),
            height: 50.0_f32.as_px(),
        });
        // node 77 is in the store but has no geometry entry → loop never visits it.
        let mut store = crate::gcpm::running::RunningElementStore::new();
        store.register(77, "ghost".into(), "<p>x</p>".into());
        let states = collect_running_element_states(&geom, &store);
        assert_eq!(states.len(), 1);
        assert!(
            states[0].is_empty(),
            "store-only node (not in geom) must not produce a state entry"
        );
    }
}

/// Text with CSS fixed-point advances can be sliced without using
/// selection bounds. Preserve the box, rotation and integer paths.
pub(crate) fn fractional_text_lines(node: &blitz_dom::Node) -> bool {
    let Some(text) = node.element_data().and_then(|e| e.inline_layout_data.as_deref()) else { return false };
    let layout = &text.layout;
    layout.inline_boxes().is_empty() && !node.flags.has_sideways_text()
        && layout.lines().next().is_some_and(|line| line.metrics().line_height.fract() != 0.)
        && layout.lines().all(|line| {
            let h = line.metrics().line_height;
            h > 0. && (h * 64.).fract() == 0.
        })
}

// An unwrapped column advances serially. A fragment starts its own
// rounding phase, with cloned padding included once at the page origin.
// Use differences of logical positions so inter-item margins survive
// even when an earlier item was consumed on a different page.
fn rebase_column(
    doc: &BaseDocument,
    parent: &blitz_dom::Node,
    parts: &mut PaginationGeometryTable,
    mut page: u32,
    capacity: f32,
    inset: f32,
    snapped_inset: f32,
    styles: Option<&crate::column_css::ColumnStyleTable>,
) {
    let mut prior_id = None;
    let mut start = Some(inset);
    let mut table_end = None;
    let first = page;
    let mut prior_after = 0.;
    let children = parent.layout_children.borrow();
    for &id in children.as_deref().unwrap_or(&parent.children) {
        let Some(g) = parts.get(&id) else { continue };
        let Some(last) = g.fragments.last() else {
            continue;
        };
        if g.is_repeat || last.page_index < page {
            continue;
        }
        let Some(child) = doc.get_node(id) else {
            continue;
        };
        if child.style.position == taffy::Position::Absolute {
            continue;
        }
        let raw = &child.unrounded_layout;
        // Column flex margins do not collapse. Both adjacent margins
        // contribute to the distance crossing an automatic sheet break.
        let previous_id = prior_id.replace(id);
        let after = std::mem::replace(&mut prior_after, raw.margin.bottom);
        if last.page_index == first { continue; }
        if g.is_split() {
            page = last.page_index;
            table_end = None;
            start = if child.flags.is_inline_root() {
                Some(
                    raw.location.y
                        + g.fragments[..g.fragments.len() - 1]
                            .iter()
                            .map(|f| f.height.to_f32())
                            .sum::<f32>(),
                )
            } else if child.flags.is_table_root() {
                table_end = Some(raw.location.y + raw.size.height);
                // Repeated headers consume the first body's original inset.
                // Only rows omitted before this page contribute to the cut.
                let ids = child.layout_children.borrow();
                let cells = ids.as_deref().unwrap_or_default();
                let row = |id: &usize| {
                    let g = parts.get(id)?;
                    if g.is_repeat {
                        return None;
                    }
                    let [f] = g.fragments.as_slice() else {
                        return None;
                    };
                    Some((f.page_index, doc.get_node(*id)?.unrounded_layout.location.y))
                };
                let body = cells.iter().find_map(row);
                let resumed = cells
                    .iter()
                    .rev()
                    .filter_map(row)
                    .take_while(|(n, _)| *n == page)
                    .map(|(_, y)| y)
                    .min_by(f32::total_cmp);
                // Separate borders and their content share the physical
                // row box. Recompute both edges at the continuation,
                // using the original header extent and the cloned inset.
                if child.collapsed_borders.is_none()
                    && let Some((first_page, top)) = body
                    && !cells.iter().any(|id| parts.get(id).is_some_and(|g| g.is_split()))
                {
                    let mut origin = None;
                    for id in cells {
                        let Some(g) = parts.get(id) else { continue };
                        let [f] = g.fragments.as_slice() else { continue };
                        let p = f.page_index;
                        if g.is_repeat || p <= first_page { continue; }
                        let Some(cell) = doc.get_node(*id) else { continue };
                        let y = cell.unrounded_layout.location.y;
                        let start = match origin {
                            Some((n, v)) if n == p => v,
                            _ => { origin = Some((p, y)); y }
                        };
                        place_column_item(doc, cell, parts, p, inset + top + (y - start), snapped_inset, 0, None);
                    }
                }
                match (body, resumed) {
                    (Some((_, first)), Some(current)) => Some(raw.location.y + (current - first)),
                    _ => None,
                }
            } else {
                None
            };
            continue;
        }
        // Table conversion already carries the fractional border phase
        // through a table abutting the resumed table.
        if last.page_index == page
            && child.flags.is_table_root()
            && child.collapsed_borders.is_some()
            && table_end.is_some_and(|end| end == raw.location.y)
        {
            table_end = Some(raw.location.y + raw.size.height);
            continue;
        }
        table_end = None;
        if last.page_index > page {
            page = last.page_index;
            let forced = styles.is_some_and(|styles| {
                use crate::draw_primitives::{BreakAfter, BreakBefore};
                styles.get(&id).is_some_and(|s| s.break_before == Some(BreakBefore::Page))
                    || previous_id.and_then(|prev| styles.get(&prev))
                        .is_some_and(|s| s.break_after == Some(BreakAfter::Page))
            });
            let gap = if forced { raw.margin.top } else { after + raw.margin.top };
            // Consume only the part of a positive margin that fit.
            let carry = start.map_or(0., |previous| {
                (raw.location.y - previous - capacity).clamp(0., gap.max(0.))
            });
            start = Some(raw.location.y - carry);
        }
        if let Some(start) = start {
            place_column_item(
                doc,
                child,
                parts,
                page,
                inset + (raw.location.y - start),
                snapped_inset,
                0,
                None,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn place_column_item(
    doc: &BaseDocument,
    node: &blitz_dom::Node,
    parts: &mut PaginationGeometryTable,
    page: u32,
    y: f32,
    inset: f32,
    depth: usize,
    sheet_phase: Option<f32>,
) {
    if depth >= crate::MAX_DOM_DEPTH || node.style.position == taffy::Position::Absolute {
        return;
    }
    let Some(g) = parts.get_mut(&node.id) else {
        return;
    };
    let split = g.is_split();
    if g.is_repeat || (split && sheet_phase.is_none()) {
        return;
    }
    let Some(f) = g.fragments.first_mut().filter(|f| f.page_index == page) else {
        return;
    };
    let origin = y + sheet_phase.unwrap_or(0.);
    f.y = (origin.round() - inset).as_px();
    if !split {
        g.local_y = y;
        g.physical = sheet_phase.is_some();
        f.height = ((origin + node.unrounded_layout.size.height).round() - origin.round()).as_px();
    }
    if node.flags.is_inline_root() {
        return;
    }
    if let Some(ids) = node.layout_children.borrow().as_deref() {
        for &id in ids {
            if let Some(child) = doc.get_node(id) {
                place_column_item(
                    doc,
                    child,
                    parts,
                    page,
                    y + child.unrounded_layout.location.y,
                    inset,
                    depth + 1,
                    sheet_phase,
                );
            }
        }
    }
}
#[derive(Default)]
pub(crate) struct SheetInsets {
    pub middle: f32,
    pub last: f32,
}

/// A new sheet starts a new pixel grid. Preserve the measured inter-item
/// distances within a serial flow and snap both edges against that sheet.
/// Break decisions and the extents of split boxes remain with pagination.
pub(crate) fn rebase_sheet_groups(
    doc: &BaseDocument,
    parts: &mut PaginationGeometryTable,
    styles: &crate::column_css::ColumnStyleTable,
    phases: &[f32],
    insets: SheetInsets,
) {
    // Only containers with a break can introduce a new local origin.
    // Scan the existing fragment records once instead of looking up
    // each DOM node (including text and skipped nodes) in the tree map.
    let split: Vec<_> = parts.iter().filter_map(|(&id, g)| g.is_split().then_some(id)).collect();
    for id in split {
        let Some(parent) = doc.get_node(id) else { continue };
        if parent.flags.is_table_root() {
            follow_detached_table(doc, parts, parent, phases);
            continue;
        }
        let children = parent.layout_children.borrow();
        let ids = children.as_deref().unwrap_or(&parent.children);
        let band = parent
            .element_data()
            .and_then(|el| crate::blitz_adapter::get_attr(el, "data-repeat-container"))
            .and_then(|_| {
                ids.iter()
                    .filter_map(|&id| doc.get_node(id))
                    .find(|n| n.final_layout.size.height > 0.)
            })
            .filter(|n| {
                n.element_data().is_some_and(|el| {
                    crate::blitz_adapter::get_attr(el, "data-repeat-element").is_some()
                })
            });
        let named = styles
            .get(&id)
            .is_some_and(|s| matches!(s.page, Some(crate::column_css::PageName::Named(_))));
        if band.is_none() && !named {
            continue;
        }
        let mut anchor = None;
        let mut resumed = None;
        for &child in ids {
            let Some(node) = doc.get_node(child) else {
                continue;
            };
            let Some(g) = parts.get(&child) else { continue };
            let Some(first) = g.fragments.first() else {
                continue;
            };
            let page = first.page_index;
            if g.is_repeat
                || node.style.position == taffy::Position::Absolute
                || band.is_some_and(|h| h.id == child)
            {
                continue;
            }
            // A resumed table's rows and repeated header own the next
            // origin. Do not reconstruct it from the full table height.
            let blocked = resumed == Some(page);
            if g.is_split() {
                resumed = g.fragments.last().map(|f| f.page_index);
            }
            if blocked || page == 0 || node.style.margin.top.is_auto() {
                anchor = None;
                continue;
            }
            let Some(&phase) = phases.get(page as usize) else {
                continue;
            };
            let raw = node.unrounded_layout.location.y;
            let base = match anchor {
                Some((p, base)) if p == page => base,
                _ => {
                    let mut start = first.y.to_f32();
                    if let Some(header) = band {
                        if !parts
                            .get(&header.id)
                            .is_some_and(|h| h.fragments.iter().any(|f| f.page_index == page))
                        {
                            continue;
                        }
                        // Replace the actual snapped reservation. Its height
                        // is the difference of two snapped edges, which can
                        // differ from rounding the height in isolation.
                        let inset = if page as usize + 1 == phases.len() {
                            insets.last
                        } else {
                            insets.middle
                        };
                        start += header.unrounded_layout.size.height
                            - header.final_layout.size.height + inset;
                    }
                    let base = raw - start;
                    anchor = Some((page, base));
                    base
                }
            };
            place_column_item(doc, node, parts, page, raw - base, 0., 0, Some(phase));
        }
        // If the last in-flow child closes a repeated group, its last
        // fragment supplies the parent's physical end. Carry that origin
        // into ordinary following items in the same column. A new break
        // or auto margin establishes an independent position.
        let Some((page, base)) = anchor else {continue};
        if band.is_none() || parts.get(&id).and_then(|g|g.fragments.last()).is_none_or(|f| f.page_index!=page) {
            continue;
        }
        let Some(last) = ids.iter().rev().filter_map(|&i|doc.get_node(i))
            .find(|n| n.style.position != taffy::Position::Absolute && n.unrounded_layout.size.height>0.) else {continue};
        let Some(tail) = parts.get(&last.id).filter(|g|g.physical) else {continue};
        let raw = &last.unrounded_layout;
        if raw.location.y + raw.size.height != parent.unrounded_layout.size.height
            || tail.local_y != raw.location.y - base {continue;}
        let Some(container) = parent.layout_parent.get().and_then(|n|doc.get_node(n)) else {continue};
        if container.style.display != taffy::Display::Block && (container.style.display != taffy::Display::Flex
            || container.style.flex_direction != taffy::FlexDirection::Column
            || container.style.flex_wrap != taffy::FlexWrap::NoWrap) {continue;}
        let siblings = container.layout_children.borrow();
        let list = siblings.as_deref().unwrap_or(&container.children);
        let Some(index) = list.iter().position(|&n| n==id) else {continue};
        let start = parent.unrounded_layout.location.y + base;
        for &next in &list[index+1..] {
            let Some(item) = doc.get_node(next) else {continue};
            if item.style.position==taffy::Position::Absolute {continue;}
            if item.style.margin.top.is_auto() || !parts.get(&next).is_some_and(|g|!g.is_repeat &&
                matches!(g.fragments.as_slice(),[f] if f.page_index==page)) {break;}
            place_column_item(doc,item,parts,page,item.unrounded_layout.location.y-start,0.,0,Some(phases[page as usize]));
        }
    }
}
// A detached thead reserves its original row-box height. The first
// resumed body row has no shared top edge when its own top border is
// absent. Resolve the table end from the surviving rows, including the
// outer half-border, before placing the next sibling.
fn follow_detached_table(
    doc: &BaseDocument,
    parts: &mut PaginationGeometryTable,
    table: &blitz_dom::Node,
    phases: &[f32],
) {
    use crate::blitz_adapter::get_attr;
    if !table.element_data().is_some_and(|e|get_attr(e,"data-repeat-container").is_some()) {
        return;
    }
    let Some(last) = parts.get(&table.id).and_then(|g|g.fragments.last()) else {return};
    let page = last.page_index;
    let Some(&phase) = phases.get(page as usize) else {return};
    let Some(parent) = table.layout_parent.get().and_then(|n|doc.get_node(n)) else {return};
    let siblings = parent.layout_children.borrow();
    let list = siblings.as_deref().unwrap_or(&parent.children);
    let Some(index) = list.iter().position(|&n|n==table.id) else {return};
    let Some(next) = list[index+1..].iter().filter_map(|&n|doc.get_node(n))
        .find(|n| n.style.position != taffy::Position::Absolute && n.unrounded_layout.size.height>0.) else {return};
    if next.style.margin.top.is_auto() || parts.get(&next.id).and_then(|g|g.fragments.first()).is_none_or(|f|f.page_index!=page) {return;}
    let children = table.layout_children.borrow();
    let Some(ids) = children.as_deref() else {return};
    let mut head_top=f32::INFINITY;
    let mut head_end=0f32;
    let mut first=None;
    for &id in ids {
        let Some(g)=parts.get(&id) else {continue};
        let Some(n)=doc.get_node(id) else {continue};
        let raw=&n.unrounded_layout;
        if g.is_repeat {
            head_top=head_top.min(raw.location.y);
            head_end=head_end.max(raw.location.y+raw.size.height);
        } else if matches!(g.fragments.as_slice(),[f] if f.page_index==page) {
            first=Some(n);
            break;
        }
    }
    let Some(first)=first else {return};
    let Some(edges)=first.collapsed_borders.as_ref() else {return};
    if !head_top.is_finite() || first.primary_styles().is_none_or(|s|s.get_border().border_top_width.to_f32_px()!=0.) {return;}
    let raw=&table.unrounded_layout;
    let gap=next.unrounded_layout.location.y-(raw.location.y+raw.size.height);
    let start=enclosing_repeat_band(doc,table.id)
        .filter(|n|parts.get(&n.id).is_some_and(|g|g.is_repeat)).map_or(0., |n|n.unrounded_layout.size.height);
    let y=start+(head_end-head_top)+(raw.size.height-first.unrounded_layout.location.y)-edges[0].0*0.5+gap;
    if next.flags.is_table_root() {
        place_column_item(doc,next,parts,page,y,0.,0,Some(phase));
    } else if next.element_data().is_some_and(|e|get_attr(e,"data-repeat-container").is_some()) {
        let kids=next.layout_children.borrow();
        let Some(band)=kids.as_deref().unwrap_or(&next.children).iter().filter_map(|&i|doc.get_node(i))
            .find(|n|n.unrounded_layout.size.height>0.) else {return};
        if !band.element_data().is_some_and(|e|get_attr(e,"data-repeat-element").is_some()) {return;}
        let Some(g)=parts.get_mut(&band.id).filter(|g|g.is_repeat) else {return};
        let Some(f)=g.fragments.first_mut().filter(|f|f.page_index==page) else {return};
        g.physical=true;
        let local=y+band.unrounded_layout.location.y;
        f.y=(local+phase).round().as_px();
        f.height=((local+phase+band.unrounded_layout.size.height).round()-f.y.to_f32()).as_px();
    }
}
