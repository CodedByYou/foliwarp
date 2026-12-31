//! This module is a partial implementation of the CSS Grid Level 1 specification
//! <https://www.w3.org/TR/css-grid-1>
use crate::geometry::{AbsoluteAxis, AbstractAxis, InBothAbsAxis};
use crate::geometry::{Line, Point, Rect, Size};
use crate::style::{AlignItems, AlignSelf, AvailableSpace, Overflow, Position};
use crate::tree::{Layout, LayoutInput, LayoutOutput, LayoutPartialTreeExt, NodeId, RunMode, SizingMode};
use crate::util::debug::debug_log;
use crate::util::sys::{f32_max, GridTrackVec, Vec};
use crate::util::MaybeMath;
use crate::util::{MaybeResolve, ResolveOrZero};
use crate::{
    style_helpers::*, AlignContent, BoxGenerationMode, BoxSizing, CoreStyle, GridContainerStyle, GridItemStyle,
    JustifyContent, LayoutGridContainer,
};
use alignment::{align_and_position_item, align_tracks};
use explicit_grid::{compute_explicit_grid_size_in_axis, initialize_grid_tracks, AutoRepeatStrategy};
use implicit_grid::compute_grid_size_estimate;
use placement::place_grid_items;
use track_sizing::{
    determine_if_item_crosses_flexible_or_intrinsic_tracks, rebase_items, track_sizing_algorithm,
};
use types::{CellOccupancyMatrix, GridTrack, NamedLineResolver};

#[cfg(feature = "detailed_layout_info")]
use types::{GridItem, GridTrackKind, TrackCounts};

pub(crate) use types::{GridCoordinate, GridLine, OriginZeroLine};

mod alignment;
mod explicit_grid;
mod implicit_grid;
mod placement;
mod track_sizing;
mod types;
mod util;

/// A stretched item with an aspect ratio turns row sizes back into column sizes
fn block_dependent(outer: &Size<Option<f32>>, items: &[GridItem]) -> bool {
    outer.width.is_none()
        && items.iter().any(|item| {
            item.crosses_intrinsic_column
                && item.aspect_ratio.is_some()
                && item.size.width.is_auto()
                && item.size.height.is_auto()
                && item.align_self == AlignSelf::Stretch
        })
}

/// Grid layout algorithm
/// This consists of a few phases:
///   - Resolving the explicit grid
///   - Placing items (which also resolves the implicit grid)
///   - Track (row/column) sizing
///   - Alignment & Final item placement
pub fn compute_grid_layout<Tree: LayoutGridContainer>(
    tree: &mut Tree,
    node: NodeId,
    inputs: LayoutInput,
) -> LayoutOutput {
    let LayoutInput { known_dimensions, parent_size, available_space, run_mode, .. } = inputs;

    let style = tree.get_grid_container_style(node);

    // 1. Compute "available grid space"
    // https://www.w3.org/TR/css-grid-1/#available-grid-space
    let aspect_ratio = style.aspect_ratio();
    let padding = style.padding().resolve_or_zero(parent_size.width, |val, basis| tree.calc(val, basis));
    let border = style.border().resolve_or_zero(parent_size.width, |val, basis| tree.calc(val, basis));
    let padding_border = padding + border;
    let padding_border_size = padding_border.sum_axes();
    let box_sizing_adjustment =
        if style.box_sizing() == BoxSizing::ContentBox { padding_border_size } else { Size::ZERO };

    let min_size = style
        .min_size()
        .maybe_resolve(parent_size, |val, basis| tree.calc(val, basis))
        .maybe_apply_aspect_ratio(aspect_ratio)
        .maybe_add(box_sizing_adjustment);
    let max_size = style
        .max_size()
        .maybe_resolve(parent_size, |val, basis| tree.calc(val, basis))
        .maybe_apply_aspect_ratio(aspect_ratio)
        .maybe_add(box_sizing_adjustment);
    let preferred_size = if inputs.sizing_mode == SizingMode::InherentSize {
        style
            .size()
            .maybe_resolve(parent_size, |val, basis| tree.calc(val, basis))
            .maybe_apply_aspect_ratio(style.aspect_ratio())
            .maybe_add(box_sizing_adjustment)
    } else {
        Size::NONE
    };

    // A ratio-derived automatic height is a floor for an intrinsic grid.
    let mut preferred_size = preferred_size;
    let mut known_dimensions = known_dimensions;
    let mut min_size = min_size;
    if aspect_ratio.is_some() && style.min_size().height.is_auto() && style.size().height.is_auto()
        && !style.overflow().y.is_scroll_container() && preferred_size.height.is_some()
        && (known_dimensions.height.is_none() || known_dimensions.height == preferred_size.height)
    {
        min_size.height = preferred_size.height;
        preferred_size.height = None;
        known_dimensions.height = None;
    }

    // Scrollbar gutters are reserved when the `overflow` property is set to `Overflow::Scroll`.
    // However, the axis are switched (transposed) because a node that scrolls vertically needs
    // *horizontal* space to be reserved for a scrollbar
    let scrollbar_gutter = style.overflow().transpose().map(|overflow| match overflow {
        Overflow::Scroll => style.scrollbar_width(),
        _ => 0.0,
    });
    // TODO: make side configurable based on the `direction` property
    let mut content_box_inset = padding_border;
    content_box_inset.right += scrollbar_gutter.x;
    content_box_inset.bottom += scrollbar_gutter.y;

    let align_content = style.align_content().unwrap_or(AlignContent::Stretch);
    let justify_content = style.justify_content().unwrap_or(JustifyContent::Stretch);
    let align_items = style.align_items();
    let justify_items = style.justify_items();

    // Note: we avoid accessing the grid rows/columns methods more than once as this can
    // cause an expensive-ish computation
    let grid_template_columns = style.grid_template_columns();
    let grid_template_rows = style.grid_template_rows();
    let grid_auto_columns = style.grid_auto_columns();
    let grid_auto_rows = style.grid_auto_rows();

    let constrained_available_space = known_dimensions
        .or(preferred_size)
        .map(|size| size.map(AvailableSpace::Definite))
        .unwrap_or(available_space)
        .maybe_clamp(min_size, max_size)
        .maybe_max(padding_border_size);

    let available_grid_space = Size {
        width: constrained_available_space
            .width
            .map_definite_value(|space| space - content_box_inset.horizontal_axis_sum()),
        height: constrained_available_space
            .height
            .map_definite_value(|space| space - content_box_inset.vertical_axis_sum()),
    };

    let outer_node_size =
        known_dimensions.or(preferred_size).maybe_clamp(min_size, max_size).maybe_max(padding_border_size);
    let mut inner_node_size = Size {
        width: outer_node_size.width.map(|space| space - content_box_inset.horizontal_axis_sum()),
        height: outer_node_size.height.map(|space| space - content_box_inset.vertical_axis_sum()),
    };

    debug_log!("parent_size", dbg:parent_size);
    debug_log!("outer_node_size", dbg:outer_node_size);
    debug_log!("inner_node_size", dbg:inner_node_size);

    if let (RunMode::ComputeSize, Some(width), Some(height)) = (run_mode, outer_node_size.width, outer_node_size.height)
    {
        if tree.collapsed_columns().is_empty() { return LayoutOutput::from_outer_size(Size { width, height }); }
    }

    // A definite width answers a request for the width alone.
    if let (true, Some(width)) = (inputs.width_only(), outer_node_size.width) {
        if tree.collapsed_columns().is_empty() && tree.has_plain_items(node) { return LayoutOutput::from_width(width); }
    }

    // 2. Resolve the explicit grid

    // This is very similar to the inner_node_size except if the inner_node_size is not definite but the node
    // has a min- or max- size style then that will be used in it's place.
    let auto_fit_container_size = outer_node_size
        .or(max_size)
        .or(min_size)
        .maybe_clamp(min_size, max_size)
        .maybe_max(padding_border_size)
        .maybe_sub(content_box_inset.sum_axes());

    // If the grid container has a definite size or max size in the relevant axis:
    //   - then the number of repetitions is the largest possible positive integer that does not cause the grid to overflow the content
    //     box of its grid container.
    // Otherwise, if the grid container has a definite min size in the relevant axis:
    //   - then the number of repetitions is the smallest possible positive integer that fulfills that minimum requirement
    // Otherwise, the specified track list repeats only once.
    let auto_repeat_fit_strategy = outer_node_size.or(max_size).map(|val| match val {
        Some(_) => AutoRepeatStrategy::MaxRepetitionsThatDoNotOverflow,
        None => AutoRepeatStrategy::MinRepetitionsThatDoOverflow,
    });

    // Compute the number of rows and columns in the explicit grid *template*
    // (explicit tracks from grid_areas are computed separately below)
    let (col_auto_repetition_count, grid_template_col_count) = compute_explicit_grid_size_in_axis(
        &style,
        auto_fit_container_size.width,
        auto_repeat_fit_strategy.width,
        |val, basis| tree.calc(val, basis),
        AbsoluteAxis::Horizontal,
    );
    let (row_auto_repetition_count, grid_template_row_count) = compute_explicit_grid_size_in_axis(
        &style,
        auto_fit_container_size.height,
        auto_repeat_fit_strategy.height,
        |val, basis| tree.calc(val, basis),
        AbsoluteAxis::Vertical,
    );

    // A rectangular print table has a single independent row at a time.
    // Use the normal track solver for width distribution and align each
    // cell at its final width. No item array or occupancy grid is needed.
    // Overflowing intrinsic minima require the general grid's
    // cross-axis remeasurement. Never guess the row height there.
    if let (Some(width), Some(outer), None, Some(bounds)) = (
        inner_node_size.width,
        outer_node_size.width,
        outer_node_size.height,
        tree.regular_table_columns(),
    ) {
        if width > 0.
            && grid_template_col_count > 0
            && run_mode == RunMode::PerformLayout
            && (bounds.is_empty()
                || (bounds.len() == grid_template_col_count as usize
                    && bounds.iter().map(|w| w.0).sum::<f32>() < width))
            && align_content == AlignContent::Stretch
            && justify_content == JustifyContent::Stretch
        {
            let mut columns = GridTrackVec::new();
            initialize_grid_tracks(
                &mut columns,
                types::TrackCounts::from_raw(0, grid_template_col_count, 0),
                &style,
                AbsoluteAxis::Horizontal,
                |_| true,
            );
            drop(grid_template_rows);
            drop(grid_template_columns);
            drop(grid_auto_rows);
            drop(grid_auto_columns);
            drop(style);
            track_sizing_algorithm(
                tree,
                AbstractAxis::Inline,
                min_size
                    .width
                    .map(|v| (v - content_box_inset.horizontal_axis_sum()).max(0.)),
                max_size
                    .width
                    .map(|v| (v - content_box_inset.horizontal_axis_sum()).max(0.)),
                justify_content,
                align_content,
                available_grid_space,
                inner_node_size,
                &mut columns,
                &mut [],
                &mut [],
                |_, _, _| None,
                false,
            );
            if let Some(rtl) = tree.percentage_table_rtl() {
                size_percent_table(tree, &mut columns, width, rtl);
            }
            align_tracks(
                width,
                Line {
                    start: padding.left,
                    end: padding.right,
                },
                Line {
                    start: border.left,
                    end: border.right,
                },
                &mut columns,
                justify_content,
            );
            let alignment = InBothAbsAxis {
                horizontal: justify_items,
                vertical: align_items,
            };
            let mut content = Size::ZERO;
            let mut sum = 0f32;
            let mut top = padding.top + border.top;
            let mut baseline = None;
            let n = grid_template_col_count as usize;
            // Child IDs and paint order stay logical. Track widths and
            // offsets are physical, including the RTL rounding residue.
            let rtl = tree.table_rtl();
            let physical = |logical: usize| if rtl { n - 1 - logical } else { logical };
            for row in 0..grid_template_row_count as usize {
                let start = row * (n + 1);
                let mut height = 0f32;
                for logical in 0..n {
                    let col = physical(logical);
                    let span = columns[2 * col + 1].base_size;
                    let cell = tree.get_child_id(node, start + logical + 1);
                    let placed = columns[2 * col + 2].offset - columns[2 * col + 1].offset;
                    if placed == span {
                        if let Some(h) = tree.prepare_table_cell(cell, span) {
                            height = height.max(h);
                            continue;
                        }
                    }
                    let result = tree.compute_child_layout(
                        cell,
                        LayoutInput {
                            run_mode: RunMode::ComputeSize,
                            sizing_mode: SizingMode::InherentSize,
                            axis: crate::tree::RequestedAxis::Vertical,
                            known_dimensions: Size {
                                width: Some(span),
                                height: None,
                            },
                            parent_size: inner_node_size,
                            available_space: Size {
                                width: AvailableSpace::Definite(span),
                                height: AvailableSpace::MinContent,
                            },
                            vertical_margins_are_collapsible: Line::FALSE,
                        },
                    );
                    height = height.max(result.size.height);
                }
                sum += height;
                let bottom = top + height;
                for i in 0..=n {
                    // The synthetic row's grid lines (0, -1) resolve to the
                    // last track. Its baseline is the bottom of the first row.
                    let col = if i == 0 { n - 1 } else { physical(i - 1) };
                    let area = Rect {
                        left: columns[2 * col + 1].offset,
                        right: columns[2 * col + 2].offset,
                        top,
                        bottom,
                    };
                    let child = tree.get_child_id(node, start + i);
                    let (extent, y, h, _) =
                        align_and_position_item(tree, child, (start + i) as u32, area, alignment, 0., false);
                    if row == 0 && i == 0 {
                        baseline = Some(y + h);
                    }
                    content = content.f32_max(extent);
                }
                top = bottom;
            }
            return LayoutOutput::from_sizes_and_baselines(
                Size {
                    width: outer,
                    height: sum + content_box_inset.vertical_axis_sum(),
                },
                content,
                Point { x: None, y: baseline },
            );
        }
    }

    let get_child_styles_iter =
        |node| tree.child_ids(node).map(|child_node: NodeId| tree.get_grid_child_style(child_node));
    let child_styles_iter = get_child_styles_iter(node);

    // type CustomIdent<'a> = <<Tree as LayoutPartialTree>::CoreContainerStyle<'_> as CoreStyle>::CustomIdent;
    let mut name_resolver = NamedLineResolver::new(&style, col_auto_repetition_count, row_auto_repetition_count);

    let explicit_col_count = grid_template_col_count.max(name_resolver.area_column_count());
    let explicit_row_count = grid_template_row_count.max(name_resolver.area_row_count());

    name_resolver.set_explicit_column_count(explicit_col_count);
    name_resolver.set_explicit_row_count(explicit_row_count);

    // 3. Implicit Grid: Estimate Track Counts
    // Estimate the number of rows and columns in the implicit grid (= the entire grid)
    // This is necessary as part of placement. Doing it early here is a perf optimisation to reduce allocations.
    let (est_col_counts, est_row_counts) =
        compute_grid_size_estimate(explicit_col_count, explicit_row_count, child_styles_iter);

    // 4. Grid Item Placement
    // Match items (children) to a definite grid position (row start/end and column start/end position)
    // A table exposes synthetic row items as well as DOM cells. Reserve
    // the iterator's lower bound without changing out-of-flow traversal.
    let mut items = Vec::with_capacity(tree.child_count(node).max(tree.child_ids(node).size_hint().0));
    let mut cell_occupancy_matrix = CellOccupancyMatrix::with_track_counts(est_col_counts, est_row_counts);
    let in_flow_children_iter = || {
        tree.child_ids(node)
            .enumerate()
            .map(|(index, child_node)| (index, child_node, tree.get_grid_child_style(child_node)))
            .filter(|(_, _, style)| {
                style.box_generation_mode() != BoxGenerationMode::None && style.position() != Position::Absolute
            })
    };
    place_grid_items(
        &mut cell_occupancy_matrix,
        &mut items,
        in_flow_children_iter,
        style.grid_auto_flow(),
        align_items.unwrap_or(AlignItems::Stretch),
        justify_items.unwrap_or(AlignItems::Stretch),
        &name_resolver,
    );

    // Extract track counts from previous step (auto-placement can expand the number of tracks)
    let final_col_counts = *cell_occupancy_matrix.track_counts(AbsoluteAxis::Horizontal);
    let final_row_counts = *cell_occupancy_matrix.track_counts(AbsoluteAxis::Vertical);

    // 5. Initialize Tracks
    // Initialize (explicit and implicit) grid tracks (and gutters)
    // This resolves the min and max track sizing functions for all tracks and gutters
    let mut columns = GridTrackVec::new();
    let mut rows = GridTrackVec::new();
    initialize_grid_tracks(&mut columns, final_col_counts, &style, AbsoluteAxis::Horizontal, |column_index| {
        cell_occupancy_matrix.column_is_occupied(column_index)
    });
    initialize_grid_tracks(&mut rows, final_row_counts, &style, AbsoluteAxis::Vertical, |row_index| {
        cell_occupancy_matrix.row_is_occupied(row_index)
    });

    drop(cell_occupancy_matrix);
    drop(grid_template_rows);
    drop(grid_template_columns);
    drop(grid_auto_rows);
    drop(grid_auto_columns);
    drop(style);

    // 6. Track Sizing

    // Relative order and spans are unchanged. Index from the first implicit
    // track so lookups no longer need an offset for leading implicit tracks.
    rebase_items(&mut items, final_col_counts, final_row_counts);

    // For each item, and in each axis, determine whether the item crosses any flexible (fr) tracks
    // Record this as a boolean (per-axis) on each item for later use in the track-sizing algorithm
    determine_if_item_crosses_flexible_or_intrinsic_tracks(&mut items, &columns, &rows);

    // Determine if the grid has any baseline aligned items
    let has_baseline_aligned_item = items.iter().any(|item| item.align_self == AlignSelf::Baseline);

    // Run track sizing algorithm for Inline axis
    track_sizing_algorithm(
        tree,
        AbstractAxis::Inline,
        min_size.width.map(|v| (v - content_box_inset.horizontal_axis_sum()).max(0.)),
        max_size.width.map(|v| (v - content_box_inset.horizontal_axis_sum()).max(0.)),
        justify_content,
        align_content,
        available_grid_space,
        inner_node_size,
        &mut columns,
        &mut rows,
        &mut items,
        |track: &GridTrack, parent_size: Option<f32>, tree: &Tree| {
            track.max_track_sizing_function.definite_value(parent_size, |val, basis| tree.calc(val, basis))
        },
        has_baseline_aligned_item,
    );
    // Measure rows at the used column widths, including border spacing.
    if let (Some(rtl), Some(width)) = (tree.percentage_table_rtl(), inner_node_size.width) {
        size_percent_table(tree, &mut columns, width, rtl);
    }
    let initial_column_sum = columns.iter().map(|track| track.base_size).sum::<f32>();
    // Rows are sized after the columns and cannot change them in this pass.
    if inputs.width_only()
        && tree.collapsed_columns().is_empty()
        && !block_dependent(&outer_node_size, &items)
        && tree.has_plain_items(node)
    {
        return LayoutOutput::from_width(outer_node_size.width.unwrap_or_else(|| {
            (initial_column_sum + content_box_inset.horizontal_axis_sum())
                .maybe_clamp(min_size.width, max_size.width)
                .max(padding_border_size.width)
        }));
    }
    inner_node_size.width = inner_node_size.width.or_else(|| initial_column_sum.into());

    items.iter_mut().for_each(|item| item.available_space_cache = None);

    // Run track sizing algorithm for Block axis
    track_sizing_algorithm(
        tree,
        AbstractAxis::Block,
        min_size.get(AbstractAxis::Block),
        max_size.get(AbstractAxis::Block),
        align_content,
        justify_content,
        available_grid_space,
        inner_node_size,
        &mut rows,
        &mut columns,
        &mut items,
        |track: &GridTrack, _, _| Some(track.base_size),
        false, // TODO: Support baseline alignment in the vertical axis
    );
    let initial_row_sum = rows.iter().map(|track| track.base_size).sum::<f32>();
    inner_node_size.height = inner_node_size.height.or_else(|| initial_row_sum.into());

    debug_log!("initial_column_sum", dbg:initial_column_sum);
    debug_log!(dbg: columns.iter().map(|track| track.base_size).collect::<Vec<_>>());
    debug_log!("initial_row_sum", dbg:initial_row_sum);
    debug_log!(dbg: rows.iter().map(|track| track.base_size).collect::<Vec<_>>());

    // 6. Compute container size
    let resolved_style_size = known_dimensions.or(preferred_size);
    let mut container_border_box = Size {
        width: resolved_style_size
            .get(AbstractAxis::Inline)
            .unwrap_or_else(|| initial_column_sum + content_box_inset.horizontal_axis_sum())
            .maybe_clamp(min_size.width, max_size.width)
            .max(padding_border_size.width),
        height: resolved_style_size
            .get(AbstractAxis::Block)
            .unwrap_or_else(|| initial_row_sum + content_box_inset.vertical_axis_sum())
            .maybe_clamp(min_size.height, max_size.height)
            .max(padding_border_size.height),
    };
    let container_content_box = Size {
        width: f32_max(0.0, container_border_box.width - content_box_inset.horizontal_axis_sum()),
        height: f32_max(0.0, container_border_box.height - content_box_inset.vertical_axis_sum()),
    };

    // Preserve pre-collapse track and row measurement. Rebase only the
    // two physical edges per column before laying out the final grid items.
    let collapsed = tree.collapsed_columns();
    if !collapsed.is_empty() && columns.len() == 2 * collapsed.len() + 1 {
        let gap = if columns.len() > 3 { columns[2].base_size } else { 0. };
        let content = collapse_edges(&mut columns, collapsed, tree.table_rtl(), gap, None);
        container_border_box.width = content + content_box_inset.horizontal_axis_sum();
    }

    if run_mode == RunMode::ComputeSize {
        if !collapsed.is_empty() || !block_dependent(&outer_node_size, &items) {
            return LayoutOutput::from_outer_size(container_border_box);
        }
        // The provisional total cannot become a constraint on the new pass.
        inner_node_size.width = None;
    }

    // 7. Resolve percentage track base sizes
    // In the case of an indefinitely sized container these resolve to zero during the "Initialise Tracks" step
    // and therefore need to be re-resolved here based on the content-sized content box of the container
    if !available_grid_space.width.is_definite() {
        for column in &mut columns {
            let min: Option<f32> = column
                .min_track_sizing_function
                .resolved_percentage_size(container_content_box.width, |val, basis| tree.calc(val, basis));
            let max: Option<f32> = column
                .max_track_sizing_function
                .resolved_percentage_size(container_content_box.width, |val, basis| tree.calc(val, basis));
            // A percentage maximum is re-resolved after intrinsic sizing.
            // It cannot shrink the track below a definite minmax() floor.
            if min.is_some() || max.is_some() {
                let floor = min.or_else(|| column.min_track_sizing_function
                    .definite_value(Some(container_content_box.width), |v,b| tree.calc(v,b)));
                column.base_size = column.base_size.maybe_clamp(floor, max);
            }
        }
    }
    if !available_grid_space.height.is_definite() {
        for row in &mut rows {
            let min: Option<f32> = row
                .min_track_sizing_function
                .resolved_percentage_size(container_content_box.height, |val, basis| tree.calc(val, basis));
            let max: Option<f32> = row
                .max_track_sizing_function
                .resolved_percentage_size(container_content_box.height, |val, basis| tree.calc(val, basis));
            // A percentage maximum is re-resolved after intrinsic sizing.
            // It cannot shrink the track below a definite minmax() floor.
            if min.is_some() || max.is_some() {
                let floor = min.or_else(|| row.min_track_sizing_function
                    .definite_value(Some(container_content_box.height), |v,b| tree.calc(v,b)));
                row.base_size = row.base_size.maybe_clamp(floor, max);
            }
        }
    }

    // Column sizing must be re-run (once) if:
    //   - The grid container's width was initially indefinite and there are any columns with percentage track sizing functions
    //   - Any grid item crossing an intrinsically sized track's min content contribution width has changed
    // TODO: Only rerun sizing for tracks that actually require it rather than for all tracks if any need it.
    let mut rerun_column_sizing;

    let has_percentage_column = columns.iter().any(|track| track.uses_percentage());
    let parent_width_indefinite = !available_space.width.is_definite();
    rerun_column_sizing = run_mode == RunMode::ComputeSize
        || (parent_width_indefinite && has_percentage_column);

    if !rerun_column_sizing {
        let min_content_contribution_changed =
            items.iter_mut().filter(|item| item.crosses_intrinsic_column).any(|item| {
                let available_space = item.available_space(
                    AbstractAxis::Inline,
                    &rows,
                    inner_node_size.height,
                    |track: &GridTrack, _| Some(track.base_size),
                );
                let new_min_content_contribution =
                    item.min_content_contribution(AbstractAxis::Inline, tree, available_space, inner_node_size);

                item.available_space_cache = Some(available_space);
                item.contributions.width.replace_min_content(new_min_content_contribution)
            });
        rerun_column_sizing = min_content_contribution_changed;
    } else {
        // Clear intrinsic width caches
        items.iter_mut().for_each(|item| {
            item.available_space_cache = None;
            item.contributions.width = Default::default();
        });
    }

    if rerun_column_sizing {
        // Re-run track sizing algorithm for Inline axis
        track_sizing_algorithm(
            tree,
            AbstractAxis::Inline,
            min_size.width.map(|v| (v - content_box_inset.horizontal_axis_sum()).max(0.)),
            max_size.width.map(|v| (v - content_box_inset.horizontal_axis_sum()).max(0.)),
            justify_content,
            align_content,
            available_grid_space,
            inner_node_size,
            &mut columns,
            &mut rows,
            &mut items,
            |track: &GridTrack, _, _| Some(track.base_size),
            has_baseline_aligned_item,
        );

        if run_mode == RunMode::ComputeSize {
            container_border_box.width = (columns.iter().map(|track| track.base_size).sum::<f32>()
                + content_box_inset.horizontal_axis_sum())
                .maybe_clamp(min_size.width, max_size.width)
                .max(padding_border_size.width);
            return LayoutOutput::from_outer_size(container_border_box);
        }
        // Row sizing must be re-run (once) if:
        //   - The grid container's height was initially indefinite and there are any rows with percentage track sizing functions
        //   - Any grid item crossing an intrinsically sized track's min content contribution height has changed
        // TODO: Only rerun sizing for tracks that actually require it rather than for all tracks if any need it.
        let mut rerun_row_sizing;

        let has_percentage_row = rows.iter().any(|track| track.uses_percentage());
        let parent_height_indefinite = !available_space.height.is_definite();
        rerun_row_sizing = parent_height_indefinite && has_percentage_row;

        if !rerun_row_sizing {
            let min_content_contribution_changed =
                items.iter_mut().filter(|item| item.crosses_intrinsic_column).any(|item| {
                    let available_space = item.available_space(
                        AbstractAxis::Block,
                        &columns,
                        inner_node_size.width,
                        |track: &GridTrack, _| Some(track.base_size),
                    );
                    let new_min_content_contribution =
                        item.min_content_contribution(AbstractAxis::Block, tree, available_space, inner_node_size);

                    item.available_space_cache = Some(available_space);
                    item.contributions.height.replace_min_content(new_min_content_contribution)
                });
            rerun_row_sizing = min_content_contribution_changed;
        } else {
            items.iter_mut().for_each(|item| {
                // Clear intrinsic height caches
                item.available_space_cache = None;
                item.contributions.height = Default::default();
            });
        }

        if rerun_row_sizing {
            // Re-run track sizing algorithm for Block axis
            track_sizing_algorithm(
                tree,
                AbstractAxis::Block,
                min_size.get(AbstractAxis::Block),
                max_size.get(AbstractAxis::Block),
                align_content,
                justify_content,
                available_grid_space,
                inner_node_size,
                &mut rows,
                &mut columns,
                &mut items,
                |track: &GridTrack, _, _| Some(track.base_size),
                false, // TODO: Support baseline alignment in the vertical axis
            );
        }
    }

    // 8. Track Alignment

    if let Some(rtl) = tree.percentage_table_rtl() {
        size_percent_table(tree, &mut columns, container_content_box.width, rtl);
    }
    // Align columns
    align_tracks(
        container_content_box.get(AbstractAxis::Inline),
        Line { start: padding.left, end: padding.right },
        Line { start: border.left, end: border.right },
        &mut columns,
        justify_content,
    );
    let collapsed = tree.collapsed_columns();
    if !collapsed.is_empty() && columns.len() == 2 * collapsed.len() + 1 {
        let gap = if columns.len() > 3 { columns[2].base_size } else { 0. };
        let start = columns[1].offset;
        collapse_edges(&mut columns, collapsed, tree.table_rtl(), gap, Some(start));
    }
    // Align rows
    align_tracks(
        container_content_box.get(AbstractAxis::Block),
        Line { start: padding.top, end: padding.bottom },
        Line { start: border.top, end: border.bottom },
        &mut rows,
        align_content,
    );

    // 9. Size, Align, and Position Grid Items

    #[cfg_attr(not(feature = "content_size"), allow(unused_mut))]
    let mut item_content_size_contribution = Size::ZERO;

    // Sort items back into original order to allow them to be matched up with styles
    sort_for_layout(&mut items, |item| item.source_order);

    let container_alignment_styles = InBothAbsAxis { horizontal: justify_items, vertical: align_items };

    let inline_grid = tree.exports_grid_baseline(node);
    // Placement indexes remain logical, even for implicit tracks. Convert
    // both endpoints together before resolving margins, insets and size.
    let rtl = tree.inline_rtl(node);
    let physical = |start: Option<usize>, end: Option<usize>| {
        let left = border.left;
        let right = container_border_box.width - border.right - scrollbar_gutter.x;
        if rtl {
            let mirror = |i: usize| right - padding.right - (columns[i].offset - left - padding.left);
            (end.map(mirror).unwrap_or(left), start.map(mirror).unwrap_or(right))
        } else {
            (start.map(|i| columns[i].offset).unwrap_or(left),
             end.map(|i| columns[i].offset).unwrap_or(right))
        }
    };
    // Keep only the best baseline on the earliest row. Items are back in
    // source order, so strict comparison preserves the first item on ties.
    let mut first_row = i32::MAX;
    let mut priority = 0;
    let mut grid_container_baseline = None;
    for (index, item) in items.iter().enumerate() {
        let cols = item.placement_indexes(AbstractAxis::Inline);
        let row = item.placement_indexes(AbstractAxis::Block);
        let (left, right) = physical(Some(cols.start + 1), Some(cols.end));
        let grid_area = Rect {
            top: rows[row.start + 1].offset,
            bottom: rows[row.end].offset,
            left,
            right,
        };
        #[cfg_attr(not(feature = "content_size"), allow(unused_variables))]
        let (content_size_contribution, y_position, height, final_baseline) = align_and_position_item(
            tree,
            item.node,
            index as u32,
            grid_area,
            container_alignment_styles,
            item.baseline_shim,
            rtl,
        );
        if item.row.start.0 <= first_row {
            let last = item.align_self == AlignSelf::End && tree.grid_last_baseline(item.node);
            let rank = if item.align_self == AlignSelf::Baseline { 2 } else { u8::from(last) };
            if item.row.start.0 < first_row || rank > priority {
                first_row = item.row.start.0;
                priority = rank;
                let baseline = if inline_grid || last || inputs.sizing_mode == SizingMode::ContentSize
                    || item.aspect_ratio.is_some()
                {
                    final_baseline.or(item.baseline)
                } else {
                    item.baseline
                };
                grid_container_baseline = Some(y_position + baseline.unwrap_or(height));
            }
        }

        #[cfg(feature = "content_size")]
        {
            item_content_size_contribution = item_content_size_contribution.f32_max(content_size_contribution);
        }
    }

    // Position hidden and absolutely positioned children
    let mut order = items.len() as u32;
    (0..tree.child_count(node)).for_each(|index| {
        let child = tree.get_child_id(node, index);
        let child_style = tree.get_grid_child_style(child);

        // Position hidden child
        if child_style.box_generation_mode() == BoxGenerationMode::None {
            drop(child_style);
            tree.set_unrounded_layout(child, &Layout::with_order(order));
            tree.perform_child_layout(
                child,
                Size::NONE,
                Size::NONE,
                Size::MAX_CONTENT,
                SizingMode::InherentSize,
                Line::FALSE,
            );
            order += 1;
            return;
        }

        // Position absolutely positioned child
        if child_style.position() == Position::Absolute {
            // Convert grid-col-{start/end} into Option's of indexes into the columns vector
            // The Option is None if the style property is Auto and an unresolvable Span
            let maybe_col_indexes = name_resolver
                .resolve_column_names(&child_style.grid_column())
                .into_origin_zero(final_col_counts.explicit)
                .resolve_absolutely_positioned_grid_tracks()
                .map(|maybe_grid_line| {
                    maybe_grid_line.and_then(|line: OriginZeroLine| line.try_into_track_vec_index(final_col_counts))
                });
            // Convert grid-row-{start/end} into Option's of indexes into the row vector
            // The Option is None if the style property is Auto and an unresolvable Span
            let maybe_row_indexes = name_resolver
                .resolve_row_names(&child_style.grid_row())
                .into_origin_zero(final_row_counts.explicit)
                .resolve_absolutely_positioned_grid_tracks()
                .map(|maybe_grid_line| {
                    maybe_grid_line.and_then(|line: OriginZeroLine| line.try_into_track_vec_index(final_row_counts))
                });

            let (left, right) = physical(maybe_col_indexes.start, maybe_col_indexes.end);
            let grid_area = Rect {
                top: maybe_row_indexes.start.map(|index| rows[index].offset).unwrap_or(border.top),
                bottom: maybe_row_indexes
                    .end
                    .map(|index| rows[index].offset)
                    .unwrap_or(container_border_box.height - border.bottom - scrollbar_gutter.y),
                left,
                right,
            };
            // The default static position is at logical inline-start.
            // The area is already physical, so in RTL align from the right.
            // Explicit self alignment and physical insets still win.
            let mut abs_alignment = container_alignment_styles;
            if rtl && matches!(justify_items, None | Some(AlignItems::Stretch)) {
                abs_alignment.horizontal = Some(AlignItems::End);
            }
            drop(child_style);

            // TODO: Baseline alignment support for absolutely positioned items (should check if is actually specified)
            #[cfg_attr(not(feature = "content_size"), allow(unused_variables))]
            let (content_size_contribution, _, _, _) =
                align_and_position_item(tree, child, order, grid_area, abs_alignment, 0.0, rtl);
            #[cfg(feature = "content_size")]
            {
                item_content_size_contribution = item_content_size_contribution.f32_max(content_size_contribution);
            }

            order += 1;
        }
    });

    // Set detailed grid information
    #[cfg(feature = "detailed_layout_info")]
    tree.set_detailed_grid_info(
        node,
        DetailedGridInfo {
            rows: DetailedGridTracksInfo::from_grid_tracks_and_track_count(final_row_counts, rows),
            columns: DetailedGridTracksInfo::from_grid_tracks_and_track_count(final_col_counts, columns),
            items: items.iter().map(DetailedGridItemsInfo::from_grid_item).collect(),
        },
    );

    if items.is_empty() {
        return LayoutOutput::from_outer_size(container_border_box);
    }

    LayoutOutput::from_sizes_and_baselines(
        container_border_box,
        item_content_size_contribution,
        Point { x: None, y: grid_container_baseline },
    )
}

/// Information from the computation of grid
#[derive(Debug, Clone, PartialEq)]
#[cfg(feature = "detailed_layout_info")]
pub struct DetailedGridInfo {
    /// <https://drafts.csswg.org/css-grid-1/#grid-row>
    pub rows: DetailedGridTracksInfo,
    /// <https://drafts.csswg.org/css-grid-1/#grid-column>
    pub columns: DetailedGridTracksInfo,
    /// <https://drafts.csswg.org/css-grid-1/#grid-items>
    pub items: Vec<DetailedGridItemsInfo>,
}

/// Information from the computation of grids tracks
#[derive(Debug, Clone, PartialEq)]
#[cfg(feature = "detailed_layout_info")]
pub struct DetailedGridTracksInfo {
    /// Number of leading implicit grid tracks
    pub negative_implicit_tracks: u32,
    /// Number of explicit grid tracks
    pub explicit_tracks: u16,
    /// Number of trailing implicit grid tracks
    pub positive_implicit_tracks: u32,

    /// Gutters between tracks
    pub gutters: Vec<f32>,
    /// The used size of the tracks
    pub sizes: Vec<f32>,
}

#[cfg(feature = "detailed_layout_info")]
impl DetailedGridTracksInfo {
    /// Get the base_size of [`GridTrack`] with a kind [`types::GridTrackKind`]
    #[inline(always)]
    fn grid_track_base_size_of_kind(grid_tracks: &[GridTrack], kind: GridTrackKind) -> Vec<f32> {
        grid_tracks
            .iter()
            .filter_map(|track| match track.kind == kind {
                true => Some(track.base_size),
                false => None,
            })
            .collect()
    }

    /// Get the sizes of the gutters
    fn gutters_from_grid_track_layout(grid_tracks: &[GridTrack]) -> Vec<f32> {
        DetailedGridTracksInfo::grid_track_base_size_of_kind(grid_tracks, GridTrackKind::Gutter)
    }

    /// Get the sizes of the tracks
    fn sizes_from_grid_track_layout(grid_tracks: &[GridTrack]) -> Vec<f32> {
        DetailedGridTracksInfo::grid_track_base_size_of_kind(grid_tracks, GridTrackKind::Track)
    }

    /// Construct DetailedGridTracksInfo from TrackCounts and GridTracks
    fn from_grid_tracks_and_track_count(track_count: TrackCounts, grid_tracks: Vec<GridTrack>) -> Self {
        DetailedGridTracksInfo {
            negative_implicit_tracks: track_count.negative_implicit,
            explicit_tracks: track_count.explicit,
            positive_implicit_tracks: track_count.positive_implicit,
            gutters: DetailedGridTracksInfo::gutters_from_grid_track_layout(&grid_tracks),
            sizes: DetailedGridTracksInfo::sizes_from_grid_track_layout(&grid_tracks),
        }
    }
}

/// Grid area information from the placement algorithm
///
/// The values is 1-indexed grid line numbers bounding the area.
/// This matches the Chrome and Firefox's format as of 2nd Jan 2024.
#[derive(Debug, Clone, PartialEq)]
#[cfg(feature = "detailed_layout_info")]
pub struct DetailedGridItemsInfo {
    /// row-start with 1-indexed grid line numbers
    pub row_start: u32,
    /// row-end with 1-indexed grid line numbers
    pub row_end: u32,
    /// column-start with 1-indexed grid line numbers
    pub column_start: u32,
    /// column-end with 1-indexed grid line numbers
    pub column_end: u32,
}

/// Grid area information from the placement algorithm
#[cfg(feature = "detailed_layout_info")]
impl DetailedGridItemsInfo {
    /// Construct from GridItems
    #[inline(always)]
    fn from_grid_item(grid_item: &GridItem) -> Self {
        /// Convert track indexes into 1-indexed grid line numbers.
        #[inline(always)]
        fn to_one_indexed_grid_line(grid_track_index: usize) -> u32 {
            (grid_track_index / 2) as u32 + 1
        }

        DetailedGridItemsInfo {
            row_start: to_one_indexed_grid_line(grid_item.placement_indexes(AbstractAxis::Block).start),
            row_end: to_one_indexed_grid_line(grid_item.placement_indexes(AbstractAxis::Block).end),
            column_start: to_one_indexed_grid_line(grid_item.placement_indexes(AbstractAxis::Inline).start),
            column_end: to_one_indexed_grid_line(grid_item.placement_indexes(AbstractAxis::Inline).end),
        }
    }
}

// A collapsed logical slot sits at the preceding visible end. Charge
// spacing only when another visible slot actually begins.
#[inline(never)]
fn collapse_edges(columns: &mut [GridTrack], hidden: &[bool], rtl: bool, gap: f32, start: Option<f32>) -> f32 {
    let mut cursor = 0.;
    let mut seen = false;
    for i in 0..hidden.len() {
        let j = if rtl { hidden.len()-1-i } else { i };
        let k = 2*j+1;
        if !hidden[j] && seen { cursor += gap; }
        if start.is_some() { columns[k].offset = cursor; }
        if !hidden[j] {
            cursor += columns[k].base_size;
            seen = true;
        }
        if start.is_some() { columns[k+1].offset = cursor; }
    }
    if let Some(origin) = start {
        for pair in columns[1..].chunks_exact_mut(2) {
            let (left,right) = (pair[0].offset,pair[1].offset);
            pair[0].offset = origin + if rtl {cursor-right} else {left};
            pair[1].offset = origin + if rtl {cursor-left} else {right};
        }
    }
    cursor
}

/// The table adapter guarantees all column hints are percentages totaling
/// 100%. The table has already reserved the two outside gaps as padding.
fn size_percent_table<Tree: LayoutGridContainer>(
    tree: &Tree, columns: &mut [GridTrack], width: f32, rtl: bool,
) {
    if columns.len() < 3 { return; }
    let gaps: f32 = columns.iter().step_by(2).map(|track| track.base_size).sum();
    let available = (width - gaps).max(0.);
    let last = if rtl { 1 } else { columns.len() - 2 };
    let mut remaining = available;
    for (i, track) in columns.iter_mut().enumerate().skip(1).step_by(2) {
        if i == last { continue; }
        let size = track.min_track_sizing_function
            .resolved_percentage_size(available, |val, basis| tree.calc(val, basis))
            .unwrap_or(track.base_size);
        track.base_size = ((size * 64.).floor() / 64.).min(remaining);
        remaining -= track.base_size;
    }
    columns[last].base_size = remaining;
}

// Preserve stable tie order. On long grids sort compact keys and permute the
// items once, avoiding a scratch buffer of full GridItems. Already ordered
// runs are common when switching axes and need no temporary storage.
fn sort_for_layout<K: Ord>(items: &mut [types::GridItem], key: impl Fn(&types::GridItem) -> K) {
    if items.len() < 256 {
        items.sort_by_key(key);
    } else if !items.is_sorted_by_key(&key) {
        items.sort_by_cached_key(key);
    }
}
