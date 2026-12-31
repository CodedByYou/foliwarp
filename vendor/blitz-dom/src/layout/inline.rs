use parley::AlignmentOptions;
use taffy::{
    AvailableSpace, LayoutPartialTree as _, MaybeMath as _, MaybeResolve as _, NodeId, Position,
    ResolveOrZero as _, Size, compute_leaf_layout,
};

use super::resolve_calc_value;
use crate::BaseDocument;

impl BaseDocument {
    // Atomic inline layout sizes the box against the containing block
    // before Parley tests line fit. Only handle horizontal, single-line
    // rows whose contributions have no cross-size or inset dependency.
    fn inline_flex_width(&mut self, id: usize, input: taffy::tree::LayoutInput) -> Option<f32> {
        use taffy::{Display, FlexDirection, FlexWrap, Overflow, RunMode};
        let node = &self.nodes[id];
        let style = &node.style;
        if style.display != Display::Flex || !style.size.width.is_auto()
            || !style.size.height.is_auto() || style.aspect_ratio.is_some()
            || style.flex_wrap != FlexWrap::NoWrap
            || !matches!(style.flex_direction, FlexDirection::Row | FlexDirection::RowReverse)
            || style.padding != taffy::Rect::zero() || style.border != taffy::Rect::zero()
            || !style.min_size.width.is_auto() || !style.max_size.width.is_auto()
            || node.primary_styles().is_some_and(|s| s.writing_mode.is_vertical())
        { return None; }
        let AvailableSpace::Definite(width) = input.available_space.width else {return None};
        let gap = style.gap.width.maybe_resolve(None, resolve_calc_value)?;
        let margin = style.margin.resolve_or_zero(input.parent_size,resolve_calc_value);
        let limit = (width - margin.left - margin.right).max(0.);
        let count = node.layout_children.borrow().as_ref()?.len();
        if count == 0 { return None; }
        let mut lo = 0.;
        let mut hi = 0.;
        let mut seen = false;
        for idx in 0..count {
            let child = self.nodes[id].layout_children.borrow().as_ref()?[idx];
            let item = &self.nodes[child].style;
            if item.position == Position::Absolute || item.display == Display::None {continue;}
            if item.aspect_ratio.is_some() || item.padding != taffy::Rect::zero()
                || item.border != taffy::Rect::zero() || item.size.width.into_raw().uses_percentage()
                || !item.min_size.width.is_auto() || !item.max_size.width.is_auto()
            { return None; }
            let m = item.margin.resolve_or_zero(Size::NONE,resolve_calc_value);
            let basis = item.flex_basis.maybe_resolve(None,resolve_calc_value)
                .or_else(|| item.flex_basis.is_auto().then(||item.size.width.maybe_resolve(None,resolve_calc_value)).flatten());
            let grow = item.flex_grow;
            let shrink = item.flex_shrink;
            let auto_min = matches!(item.overflow.x,Overflow::Visible | Overflow::Clip);
            let mut measure = |width| self.compute_child_layout(child.into(), taffy::tree::LayoutInput {
                available_space: Size {width,height:AvailableSpace::MaxContent},
                parent_size: Size::NONE, known_dimensions: Size::NONE,
                run_mode: RunMode::ComputeSize, ..input
            }).size.width;
            let min = measure(AvailableSpace::MinContent);
            let max = measure(AvailableSpace::MaxContent);
            let contribution = |v| match basis {
                Some(b) if (v > b && grow == 0.) || (v < b && shrink == 0.) =>
                    if auto_min {b.max(min)} else {b},
                _ => v,
            };
            let extra = m.left + m.right + if seen {gap} else {0.};
            seen = true;
            lo += contribution(min) + extra;
            hi += contribution(max) + extra;
        }
        seen.then(|| limit.min(hi).max(lo).max(0.))
    }

    // Resolve an explicit intrinsic inline size before forming flex lines.
    // The intrinsic constraint on the row is not the space for its items
    // during the subsequent flex layout.
    pub(super) fn intrinsic_row_width(&mut self, id: usize, input: taffy::tree::LayoutInput) -> Option<f32> {
        use taffy::{FlexDirection, FlexWrap, Overflow, RunMode, SizingMode};
        let node = &self.nodes[id];
        let row = &node.style;
        if !matches!(row.flex_direction, FlexDirection::Row | FlexDirection::RowReverse)
            || row.aspect_ratio.is_some() || row.padding != taffy::Rect::zero()
            || row.border != taffy::Rect::zero() || !row.min_size.width.is_auto()
            || !row.max_size.width.is_auto() || node.primary_styles()?.writing_mode.is_vertical()
        { return None; }
        let wrap = row.flex_wrap != FlexWrap::NoWrap;
        let gap = row.gap.width.maybe_resolve(None, resolve_calc_value)?;
        let count = node.layout_children.borrow().as_ref()?.len();
        let mut min: f32 = 0.;
        let mut max: f32 = 0.;
        let mut seen = false;
        for index in 0..count {
            let child = self.nodes[id].layout_children.borrow().as_ref()?[index];
            let item = &self.nodes[child].style;
            if item.position == Position::Absolute || item.display == taffy::Display::None {continue;}
            if item.aspect_ratio.is_some() || item.size.width.into_raw().uses_percentage()
                || item.padding.left.into_raw().uses_percentage() || item.padding.right.into_raw().uses_percentage()
                || item.margin.left.into_raw().uses_percentage() || item.margin.right.into_raw().uses_percentage()
            { return None; }
            let m = item.margin.resolve_or_zero(Size::NONE, resolve_calc_value);
            let outer = m.left + m.right;
            let inset = item.padding.resolve_or_zero(None, resolve_calc_value)
                + item.border.resolve_or_zero(None, resolve_calc_value);
            let floor = inset.left + inset.right;
            let extra = if item.box_sizing == taffy::BoxSizing::ContentBox {floor} else {0.};
            let border_box = |v:f32| (v + extra).max(floor);
            let preferred = item.size.width.maybe_resolve(None, resolve_calc_value).map(border_box);
            let basis = if item.flex_basis.is_auto() { preferred }
                else { item.flex_basis.maybe_resolve(None,resolve_calc_value).map(border_box) };
            let lower = item.min_size.width.maybe_resolve(None,resolve_calc_value).map(border_box);
            let upper = item.max_size.width.maybe_resolve(None,resolve_calc_value).map(border_box).unwrap_or(f32::INFINITY);
            let auto_min = matches!(item.overflow.x, Overflow::Visible | Overflow::Clip);
            let grow = item.flex_grow;
            let shrink = item.flex_shrink;
            // Measure text content independently of the authored width cap.
            // The same uncapped result can then supply flex-basis:auto.
            let text = self.nodes[child].flags.is_inline_root() && floor == 0.;
            let mut measure = |width| self.compute_child_layout(child.into(), taffy::tree::LayoutInput {
                known_dimensions: Size::NONE, parent_size: Size::NONE,
                available_space: Size {width, height:AvailableSpace::MaxContent},
                vertical_margins_are_collapsible: taffy::Line::FALSE,
                sizing_mode: if text {SizingMode::ContentSize} else {SizingMode::InherentSize}, run_mode: RunMode::ComputeSize, ..input
            }).size.width.min(upper).max(lower.unwrap_or(floor));
            let lo = preferred.map(|v|v.min(upper).max(lower.unwrap_or(0.)))
                .unwrap_or_else(||measure(AvailableSpace::MinContent));
            let hi = if preferred.is_some() || input.available_space.width == AvailableSpace::MinContent {
                lo
            } else { measure(AvailableSpace::MaxContent) };
            let contribution = |v| match basis {
                Some(b) if (v > b && grow == 0.) || (v < b && shrink == 0.) =>
                    b.min(upper).max(lower.unwrap_or(if auto_min {lo} else {0.})),
                _ => v,
            };
            let space = if seen {gap} else {0.};
            seen = true;
            // Wrapped min-content uses the largest raw min contribution.
            // Signed outer sizes participate in sums even when negative.
            if wrap { min = min.max(lo + outer); }
            else { min += contribution(lo) + outer + space; }
            max += contribution(hi) + outer + space;
        }
        Some(if input.available_space.width == AvailableSpace::MinContent {min.max(0.)}
             else {max.max(min).max(0.)})
    }

    pub(crate) fn compute_inline_layout(
        &mut self,
        node_id: usize,
        inputs: taffy::tree::LayoutInput,
    ) -> taffy::LayoutOutput {
        let scale = self.viewport.scale();
        // Nested blocks also contribute to the intrinsic width of a cell.
        // Keep this walk out of normal layout and definite-width measurement.
        let in_table = inputs.available_space.width == AvailableSpace::MinContent &&
            std::iter::successors(self.nodes[node_id].layout_parent.get(), |&p| self.nodes[p].layout_parent.get()).take(self.nodes.len())
                .any(|p| self.nodes[p].flags.is_table_root());

        // Take inline layout to satisfy borrow checker
        let mut inline_layout = self.nodes[node_id]
            .data
            .downcast_element_mut()
            .unwrap()
            .take_inline_layout()
            .unwrap();

        // A shared handle. Only the rare adjustments below detach a copy.
        let mut style = self.nodes[node_id].style.clone();
        let mut inputs = inputs;
        let mut ratio_min = None;
        if inputs.parent_size.width.is_none() && style.size.width.into_raw().is_calc() && style.size.height.is_auto()
            && let Some(r) = style.aspect_ratio && r > 0.
            && inline_layout.layout.inline_boxes().is_empty()
            && let Some(parent) = self.nodes[node_id].layout_parent.get().map(|i| &self.nodes[i])
            && parent.style.display == taffy::Display::Grid && parent.style.size.width.is_auto()
            && matches!(parent.style.align_items, None | Some(taffy::AlignItems::Stretch))
            && matches!(style.align_self, None | Some(taffy::AlignItems::Stretch))
            && parent.layout_parent.get().is_some_and(|p| self.nodes[p].flags.contains(crate::node::NodeFlags::AUTO_FLOAT))
        {
            let min = inline_layout.content_widths().min;
            let h = inline_layout.layout.measure_lines(min, false).0 / scale;
            inputs.known_dimensions.width = Some(h*r);
        }
        if let Some(r) = style.aspect_ratio && r > 0.
            && style.size.height.is_auto() && style.min_size.height.is_auto()
            && style.overflow.y == taffy::Overflow::Visible
            && style.size.width.into_raw().uses_percentage()
            && let Some(parent) = self.nodes[node_id].layout_parent.get().map(|i| &self.nodes[i])
            && ((parent.style.display == taffy::Display::Grid
                && parent.layout_parent.get().is_some_and(|p| self.nodes[p].flags.contains(crate::node::NodeFlags::AUTO_FLOAT)))
                || (parent.style.display == taffy::Display::Block && parent.style.size.width.is_auto()
                    && parent.layout_parent.get().is_some_and(|p| self.nodes[p].style.display == taffy::Display::Flex
                        || self.nodes[p].layout_parent.get().is_some_and(|i| self.nodes[i].flags.is_inline_root()))))
            && let Some(w) = style.size.width.maybe_resolve(inputs.parent_size.width, resolve_calc_value)
        {
            let mut width = (w * 64.).trunc() / 64.;
            // A normal-aligned ratio item can transfer its automatic
            // minimum back to the inline axis in a shrink-to-fit grid.
            if parent.style.display == taffy::Display::Grid && matches!(parent.style.align_items, None | Some(taffy::AlignItems::Stretch))
                && matches!(style.align_self, None | Some(taffy::AlignItems::Stretch))
                && inline_layout.layout.inline_boxes().is_empty()
            {
                let h = inline_layout.layout.measure_lines(width * scale, false).0 / scale;
                if h * r > width {
                    let wrapped = inline_layout.layout.measure_lines(h * r * scale, false).0 / scale;
                    width = width.max(wrapped * r);
                    inputs.known_dimensions.width = Some(width);
                }
            }
            ratio_min = Some((width / r * 64.).trunc() / 64.);
            style.aspect_ratio = None;
            inputs.known_dimensions.height = None;
        }

        // An inline-block contributes its last line to its containing line.
        // Flex and grid need the first line of their inline formatting context.
        let mut ancestor = self.nodes[node_id].layout_parent.get();
        let use_last = loop {
            let Some(id) = ancestor else { break false };
            let parent = &self.nodes[id];
            if parent.flags.is_inline_root() { break true; }
            if parent.style.display == taffy::Display::Block
                && parent.layout_parent.get().is_some_and(|p| self.nodes[p].flags.is_inline_root())
                && parent.layout_children.borrow().as_ref().is_some_and(|v| v.len() == 1)
            { break true; }
            if !matches!(parent.style.display, taffy::Display::Flex | taffy::Display::Grid) {
                break false;
            }
            if parent.style.align_items == Some(taffy::AlignItems::Baseline) {
                break parent.primary_styles().is_some_and(|s| {
                    s.get_position().align_items.0 == style::values::specified::align::AlignFlags::LAST_BASELINE
                });
            }
            // Inline flex and grid containers export the first item
            // baseline. In a constrained ratio item the last line can
            // even lie outside the used box.
            if style.aspect_ratio.is_some() && (!style.max_size.height.is_auto() || !style.size.height.is_auto()) { break false; }
            // A single-item container can forward the requested line directly.
            if !parent.layout_children.borrow().as_ref().is_some_and(|v| v.len() == 1) { break false; }
            ancestor = parent.layout_parent.get();
        };
        // Orthogonal text uses physical height as its inline constraint.
        // Limit the initial implementation to unidirectional sideways
        // runs. Upright and mixed-orientation runs need vertical shaping.
        let (sideways, nowrap, vertical) = self.nodes[node_id].primary_styles().map_or((false, false, false), |s| {
            let mode = s.writing_mode;
            (mode.is_vertical() && mode.is_inline_tb() && !mode.is_upright()
                && inline_layout.layout.inline_boxes().is_empty()
                && inline_layout.text.is_ascii() && !inline_layout.text.is_empty(),
             s.clone_text_wrap_mode() == style::computed_values::text_wrap_mode::T::Nowrap, mode.is_vertical())
        });
        self.nodes[node_id].flags.set(crate::node::NodeFlags::SIDEWAYS_TEXT, sideways);
        // Resolve percentage edges separately on the containing inline size.
        // The block parent supplied a tentative border box before truncation.
        if sideways && let Some(w) = inputs.parent_size.width
            && style.padding != taffy::Rect::zero()
        {
            let mut dh = 0.;
            let padding = &mut style.padding;
            for edge in [&mut padding.top, &mut padding.bottom] {
                let raw = edge.into_raw();
                if raw.tag() == taffy::CompactLength::PERCENT_TAG {
                    let px = raw.value()*w;
                    let used = (px*64.).trunc()/64.;
                    dh += used - px;
                    *edge = taffy::style_helpers::length(used);
                }
            }
            if inputs.vertical_margins_are_collapsible.start && style.size.width.is_auto()
                && style.size.height.into_raw().tag() == taffy::CompactLength::LENGTH_TAG
            {
                if style.box_sizing == taffy::BoxSizing::ContentBox {
                    inputs.known_dimensions.height = inputs.known_dimensions.height.map(|v|v+dh);
                }
                let mut horizontal = 0.;
                let padding = &mut style.padding;
                for edge in [&mut padding.left, &mut padding.right] {
                    let raw = edge.into_raw();
                    if raw.tag() == taffy::CompactLength::PERCENT_TAG {
                        let used = (raw.value()*w*64.).trunc()/64.;
                        *edge = taffy::style_helpers::length(used);
                        horizontal += used;
                    }
                }
                if horizontal > 0. && let Some(width) = inputs.known_dimensions.width {
                    let h = inputs.known_dimensions.height.unwrap_or(0.) * scale;
                    let min = inline_layout.layout.measure_lines(h, false).0 / scale;
                    inputs.known_dimensions.width = Some(width.max(min + horizontal));
                }
            }
        }
        let mut line_baseline = None;
        let mut height_unknown = false;
        let mut output = compute_leaf_layout(
            inputs,
            &*style,
            resolve_calc_value,
            |_known_dimensions, available_space| {
                // Short circuit if inline context contains no text or inline boxes
                if inline_layout.text.is_empty() && inline_layout.layout.inline_boxes().is_empty() {
                    return Size::ZERO;
                }

                if sideways {
                    let widths = inline_layout.content_widths();
                    let layout = &mut inline_layout.layout;
                    let parent = self.nodes[node_id].layout_parent.get().map(|id| &self.nodes[id].style);
                    let limit = parent.and_then(|p| {
                        let max_height = p.max_size.height.maybe_resolve(None, resolve_calc_value);
                        let cap = p.size.height.maybe_resolve(None, resolve_calc_value)
                            .maybe_min(max_height).or(max_height);
                        if p.display == taffy::Display::Grid && p.grid_template_rows.len() == 1
                            && let taffy::GridTemplateComponent::Single(track) = &p.grid_template_rows[0]
                            && track.max.is_fit_content()
                        {
                            return track.max.definite_limit(cap, resolve_calc_value);
                        }
                        cap
                    });
                    let advance = match available_space.height {
                        AvailableSpace::Definite(h) => (h * scale).min(widths.max).max(widths.min),
                        // Horizontal Taffy parents use MinContent as the
                        // indefinite block-axis placeholder. For orthogonal
                        // runs this is an unconstrained inline measurement.
                        AvailableSpace::MinContent if inputs.sizing_mode == taffy::SizingMode::ContentSize
                            && parent.is_some_and(|p| p.display == taffy::Display::Flex
                                && (!p.size.height.is_auto() || !style.size.height.is_auto() || style.flex_basis.tag() == taffy::CompactLength::LENGTH_TAG)
                                && matches!(p.flex_direction, taffy::FlexDirection::Column | taffy::FlexDirection::ColumnReverse))
                            => widths.min,
                        AvailableSpace::MinContent => widths.max,
                        AvailableSpace::MaxContent => widths.max,
                    };
                    let advance = if style.size.height.is_auto() {
                        advance.maybe_min(limit.map(|v| v * scale)).max(widths.min)
                    } else { advance };
                    let extent = if available_space.height == AvailableSpace::MinContent && advance == widths.min && widths.max > widths.min {
                        (advance / scale * 64.).trunc() / 64.
                    } else { (advance / scale * 64.).ceil() / 64. };
                    let measure = extent * scale;
                    let block = if inputs.run_mode == taffy::RunMode::ComputeSize {
                        layout.measure_lines(measure, false).0
                    } else {
                        layout.break_all_lines(Some(measure));
                        layout.align(Some(measure), parley::layout::Alignment::Start,
                            AlignmentOptions { align_when_overflowing: false });
                        layout.height()
                    };
                    return Size { width: block / scale, height: extent };
                }

                // Compute size of inline boxes
                let child_inputs = taffy::tree::LayoutInput {
                    known_dimensions: Size::NONE,
                    // Atomic inline boxes retain their own CSS dimensions even
                    // when their containing line is measured intrinsically.
                    sizing_mode: taffy::SizingMode::InherentSize,
                    available_space,
                    parent_size: available_space.into_options(),
                    // The height of a box is part of its line.
                    axis: taffy::RequestedAxis::Both,
                    ..inputs
                };
                let mut baselines = Vec::with_capacity(inline_layout.layout.inline_boxes().len());
                for ibox in inline_layout.layout.inline_boxes_mut() {
                    let style = &self.nodes[ibox.id as usize].style;
                    let margin = style
                        .margin
                        .resolve_or_zero(inputs.parent_size, resolve_calc_value);
                    let scrolls = [style.overflow.x, style.overflow.y].into_iter()
                        .any(|axis| matches!(axis, taffy::Overflow::Hidden | taffy::Overflow::Scroll));
                    let exports_first = matches!(style.display, taffy::Display::Flex | taffy::Display::Grid);

                    if style.position == Position::Absolute {
                        ibox.width = super::construct::positioned_edges(
                            &self.nodes[node_id],ibox.id as usize,&self.nodes)
                            .map_or(0.,|(l,r)| (l+r)*scale);
                        ibox.height = 0.0;
                        baselines.push(None);
                    } else {
                        let mut atom = child_inputs;
                        // Child margins cannot collapse through an atomic inline box.
                        atom.vertical_margins_are_collapsible = taffy::Line { start: false, end: false };
                        let is_flex = style.display == taffy::Display::Flex;
                        if is_flex {
                            atom.known_dimensions.width = self.inline_flex_width(ibox.id as usize, atom);
                        }
                        let mut output = self.compute_child_layout(NodeId::from(ibox.id), atom);
                        // A size-only flex pass can omit its first baseline.
                        // Parley needs it now to measure the enclosing line:
                        // an end-edge fallback would inflate its ascent.
                        if is_flex && atom.run_mode == taffy::RunMode::ComputeSize
                            && output.first_baselines.y.is_none() && !scrolls
                        {
                            atom.run_mode = taffy::RunMode::PerformLayout;
                            output = self.compute_child_layout(NodeId::from(ibox.id), atom);
                        }
                        // The parent's opening and closing edges participate
                        // in line fitting and text alignment, not image size.
                        let edges = super::construct::positioned_edges(
                            &self.nodes[node_id],ibox.id as usize,&self.nodes);
                        ibox.width = (margin.left + margin.right + output.size.width
                            + edges.map_or(0., |(l,r)|l+r)) * scale;
                        ibox.height = (margin.top + margin.bottom + output.size.height) * scale;
                        // Clip alone does not create a scroll container. For a
                        // scrollable flex/grid box constrain its exported baseline
                        // before adding margins. Inline-block falls back to its end.
                        // Checkable controls export the bottom border edge as
                        // their baseline. The bottom margin belongs below it.
                        let checkable = self.nodes[ibox.id as usize].element_data()
                            .is_some_and(|e| e.checkbox_input_checked().is_some());
                        let baseline = match (scrolls, exports_first) {
                            _ if checkable => Some(output.size.height),
                            (true, true) => output.first_baselines.y.map(|b| b.max(0.).min(output.size.height)),
                            (true, false) => None,
                            (false, _) => output.first_baselines.y,
                        };
                        baselines.push(baseline.map(|b| (margin.top + b) * scale));
                    }
                }
                let placeholder = inline_layout.layout.inline_boxes().last().is_some_and(|b| {
                    b.width == 0. && self.nodes[b.id as usize].style.position == Position::Absolute
                });
                inline_layout.layout.set_terminal_placeholder(placeholder);
                inline_layout.layout.set_inline_box_baselines(baselines);

                // Determine width
                let padding = style
                    .padding
                    .resolve_or_zero(inputs.parent_size, resolve_calc_value);
                let border = style
                    .border
                    .resolve_or_zero(inputs.parent_size, resolve_calc_value);
                let container_pb = padding + border;
                let pbw = container_pb.horizontal_components().sum() * scale;

                let width = inputs
                    .known_dimensions
                    .width
                    .map(|w| (w * scale) - pbw)
                    .unwrap_or_else(|| {
                        //
                        // Text-only advances are immutable between edits. Inline
                        // boxes can change size for every available width.
                        let content_sizes = if inline_layout.layout.inline_boxes().is_empty() {
                            if available_space.width == AvailableSpace::MinContent
                                && !nowrap && scale == 1.
                                && (in_table || self.nodes[node_id].layout_parent.get().is_some_and(|p|
                                    self.nodes[p].style.display == taffy::Display::Grid
                                    && !self.nodes[p].flags.is_table_root()))
                            {
                                // A segment spans two cumulative inline positions.
                                inline_layout.layout.content_widths_at_positions(|v| (v*64.).ceil()/64.)
                            } else { inline_layout.content_widths() }
                        } else { inline_layout.layout.calculate_content_widths() };
                        let mut content_sizes = content_sizes;
                        if scale == 1. && inline_layout.layout.inline_boxes().is_empty()
                            && inline_layout.layout.is_rtl() && self.nodes[node_id].layout_parent.get()
                                .is_some_and(|p| self.nodes[p].style.display == taffy::Display::Flex) {
                            content_sizes.max = inline_layout.layout.directional_max_width(content_sizes.max);
                        }
                        let computed_width = match available_space.width {
                            _ if nowrap => content_sizes.max,
                            AvailableSpace::MinContent => content_sizes.min,
                            AvailableSpace::MaxContent => content_sizes.max,
                            AvailableSpace::Definite(limit) => (limit * scale)
                                .min(content_sizes.max)
                                .max(content_sizes.min),
                        }
                        ;
                        // Flex base measurement must precede min/max clamping.
                        if inputs.sizing_mode == taffy::SizingMode::ContentSize
                            && inputs.run_mode == taffy::RunMode::ComputeSize
                            && available_space.width == AvailableSpace::MaxContent
                            && style.size.width.is_auto() && !style.max_size.width.is_auto()
                            && style.aspect_ratio.is_none() && pbw == 0.
                            && self.nodes[node_id].layout_parent.get().is_some_and(|p| {
                                let row = &self.nodes[p].style;
                                row.display == taffy::Display::Flex
                                    && matches!(row.flex_direction, taffy::FlexDirection::Row | taffy::FlexDirection::RowReverse)
                            })
                        { return computed_width; }
                        let style_width = style
                            .size
                            .width
                            .maybe_resolve(inputs.parent_size.width, resolve_calc_value)
                            .map(|w| w * scale);
                        let min_width = style
                            .min_size
                            .width
                            .maybe_resolve(inputs.parent_size.width, resolve_calc_value)
                            .map(|w| w * scale);
                        let max_width = style
                            .max_size
                            .width
                            .maybe_resolve(inputs.parent_size.width, resolve_calc_value)
                            .map(|w| w * scale);

                        let intrinsic_outer = computed_width + pbw;
                        let outer = style_width
                            .unwrap_or(intrinsic_outer)
                            .max(computed_width)
                            .maybe_clamp(min_width, max_width);
                        // Keep the original advance when an intrinsic box is
                        // unconstrained. Adding and subtracting padding can
                        // otherwise lose one float ULP and force a line break.
                        if style_width.is_none() && outer == intrinsic_outer {
                            computed_width
                        } else {
                            outer - pbw
                        }
                    });

                // Line breaking uses the used content size, including the
                // transferred minimum, even in an intrinsic measurement.
                let width = if style.size.width.is_auto() && style.min_size.width.is_auto()
                    && let Some(r) = style.aspect_ratio
                    && let Some(min) = style.min_size.height.maybe_resolve(inputs.parent_size.height, resolve_calc_value)
                {
                    let extra = if style.box_sizing == taffy::BoxSizing::BorderBox { pbw } else { 0. };
                    (min*r*scale - extra).max(width)
                } else { width };

                // For an intrinsic width, a transferred maximum can cap
                // the box before line breaking.
                let width = if style.size.width.is_auto() && inputs.known_dimensions.width.is_none()
                    && let Some(r) = style.aspect_ratio
                    && let Some(max) = style.max_size.height.maybe_resolve(inputs.parent_size.height, resolve_calc_value)
                    && style.min_size.width.is_auto() && style.min_size.height.is_auto()
                {
                    width.min(max*r*scale)
                } else { width };

                // A definite box width constrains alignment, while nowrap text
                // can extend past it on the same line.
                let measure_width = if nowrap && inline_layout.layout.inline_boxes().is_empty()
                { width.max(inline_layout.content_widths().max) }
                else if inputs.known_dimensions.width.is_some_and(|w| w.fract() != 0.)
                    && inline_layout.layout.inline_boxes().is_empty()
                {
                    let max = inline_layout.content_widths().max;
                    if (max/scale*64.).trunc() <= (width/scale*64.).trunc() { width.max(max) } else { width }
                } else { width };
                if inputs.run_mode == taffy::RunMode::ComputeSize {
                    // Lines only decide the height. For a short text they cost
                    // less than coming back for it.
                    height_unknown = inputs.width_only() && inline_layout.text.len() > 12
                        && inline_layout.layout.inline_boxes().is_empty()
                        && !is_justified(&self.nodes[node_id]);
                    let (height, baseline) = if height_unknown { (0., None) } else {
                        inline_layout.layout.measure_lines(measure_width, use_last)
                    };
                    line_baseline = baseline.map(|v| v / scale);
                    return taffy::Size {
                        width: if inputs.sizing_mode == taffy::SizingMode::ContentSize
                            && available_space.width == AvailableSpace::MinContent
                            && !self.nodes[node_id].layout_parent.get().is_some_and(|p| self.nodes[p].style.display==taffy::Display::Flex && self.nodes[p].style.aspect_ratio.is_none() && self.nodes[p].style.size.width.is_auto())
                        { (width / scale * 64.0).round() / 64.0 }
                        else { (width / scale * 64.0).ceil() / 64.0 },
                        height: height / scale,
                    };
                }

                // Perform inline layout
                inline_layout.layout.break_all_lines(Some(measure_width));
                line_baseline = (if use_last { inline_layout.layout.lines().last() } else { inline_layout.layout.lines().next() })
                    .map(|line| line.metrics().baseline / scale);

                let alignment = self.nodes[node_id]
                    .primary_styles()
                    .map(|s| inline_alignment(&s))
                    .unwrap_or(parley::layout::Alignment::Start);

                inline_layout.layout.align(
                    Some(width),
                    alignment,
                    AlignmentOptions {
                        align_when_overflowing: false,
                    },
                );

                inline_layout.layout.align_hanging_space(&inline_layout.text, alignment);
                if matches!(alignment, parley::layout::Alignment::End | parley::layout::Alignment::Right)
                    && inline_layout.layout.inline_boxes().is_empty()
                    && let Some(end) = super::construct::terminal_insets(&self.nodes[node_id],&self.nodes)
                {
                    inline_layout.layout.align_terminal_insets(end*scale);
                }

                // Text-only paragraphs have no atomic boxes to position.
                // Avoid a second walk of the glyph runs after alignment.
                if inline_layout.layout.inline_boxes().is_empty() {
                    return inputs.known_dimensions.unwrap_or(taffy::Size {
                        // A second ceiling on the ink advance can add a
                        // LayoutUnit back to an already measured segment.
                        width: if in_table && available_space.width == AvailableSpace::MinContent
                            && !nowrap && scale == 1. {
                            width
                        } else {
                            (inline_layout.layout.width() / scale * 64.).ceil() / 64.
                        },
                        height: inline_layout.layout.height() / scale,
                    });
                }
                // Quantize complete LTR text advances at the transition to
                // an in-flow atom. Keep glyphs, line offsets and margins raw.
                let horizontal = !vertical && !inline_layout.layout.is_rtl();
                for line in inline_layout.layout.lines() {
                    let mut advance = 0.;
                    let mut residual = 0.;
                    for item in line.items() {
                        if let parley::layout::PositionedLayoutItem::GlyphRun(run) = &item {
                            advance += run.advance();
                        }
                        if let parley::layout::PositionedLayoutItem::InlineBox(ibox) = item {
                            let (static_inset,end_inset) = super::construct::positioned_edges(
                                &self.nodes[node_id],ibox.id as usize,&self.nodes).unwrap_or_default();
                            let node = &mut self.nodes[ibox.id as usize];
                            let padding = node
                                .style
                                .padding
                                .resolve_or_zero(child_inputs.parent_size, resolve_calc_value);
                            let border = node
                                .style
                                .border
                                .resolve_or_zero(child_inputs.parent_size, resolve_calc_value);
                            let margin = node
                                .style
                                .margin
                                .resolve_or_zero(child_inputs.parent_size, resolve_calc_value);

                            // Resolve inset
                            let left = node
                                .style
                                .inset
                                .left
                                .maybe_resolve(child_inputs.parent_size.width, resolve_calc_value);
                            let right = node
                                .style
                                .inset
                                .right
                                .maybe_resolve(child_inputs.parent_size.width, resolve_calc_value);
                            let top = node
                                .style
                                .inset
                                .top
                                .maybe_resolve(child_inputs.parent_size.height, resolve_calc_value);
                            let bottom = node
                                .style
                                .inset
                                .bottom
                                .maybe_resolve(child_inputs.parent_size.height, resolve_calc_value);

                            if node.style.position == Position::Absolute {
                                let output =
                                    self.compute_child_layout(NodeId::from(ibox.id), child_inputs);

                                let layout = &mut self.nodes[ibox.id as usize].unrounded_layout;
                                layout.size = output.size;

                                // TODO: Implement absolute positioning
                                layout.location.x = left
                                    .or_else(|| {
                                        child_inputs
                                            .parent_size
                                            .width
                                            .zip(right)
                                            .map(|(w, r)| w - r)
                                    })
                                    .unwrap_or((ibox.x / scale) + static_inset + margin.left + container_pb.left);
                                layout.location.y = top
                                    .or_else(|| {
                                        child_inputs
                                            .parent_size
                                            .height
                                            .zip(bottom)
                                            .map(|(w, r)| w - r)
                                    })
                                    .unwrap_or((ibox.y / scale) + margin.top + container_pb.top);

                                layout.padding = padding; //.map(|p| p / scale);
                                layout.border = border; //.map(|p| p / scale);
                            } else {
                                let layout = &mut node.unrounded_layout;
                                layout.size.width =
                                    (ibox.width / scale) - margin.left - margin.right - static_inset - end_inset;
                                layout.size.height =
                                    (ibox.height / scale) - margin.top - margin.bottom;
                                if horizontal && advance > 0. {
                                    let width = advance / scale;
                                    residual += (width * 64.).ceil() / 64. - width;
                                }
                                advance = 0.;
                                layout.location.x =
                                    (ibox.x / scale) + residual + static_inset + margin.left + container_pb.left;
                                layout.location.y =
                                    (ibox.y / scale) + margin.top + container_pb.top;
                                layout.padding = padding; //.map(|p| p / scale);
                                layout.border = border; //.map(|p| p / scale);
                            }
                        }
                    }
                }

                // println!("INLINE LAYOUT FOR {:?}. max_advance: {:?}", node_id, max_advance);
                // dbg!(&inline_layout.text);
                // println!("Computed: w: {} h: {}", inline_layout.layout.width(), inline_layout.layout.height());
                // println!("known_dimensions: w: {:?} h: {:?}", inputs.known_dimensions.width, inputs.known_dimensions.height);
                // println!("\n");

                inputs.known_dimensions.unwrap_or(taffy::Size {
                    width: (inline_layout.layout.width() / scale * 64.0).ceil() / 64.0,
                    height: inline_layout.layout.height() / scale,
                })
            },
        );

        let padding = style.padding.resolve_or_zero(inputs.parent_size, resolve_calc_value);
        let border = style.border.resolve_or_zero(inputs.parent_size, resolve_calc_value);
        // An orthogonal text baseline cannot be used as a horizontal
        // baseline. Let the containing layout synthesize one on this axis.
        if line_baseline.is_some() && !vertical
        {
            output.first_baselines.y = line_baseline.map(|b| b + padding.top + border.top);
        }

        // The leaf callback returns a known border-box width when the parent
        // assigned one. Taffy adds padding to its reported content size.
        // Measure real line overflow here to avoid counting that padding twice.
        if inputs.run_mode == taffy::RunMode::PerformLayout {
            let ink_width = if sideways { inline_layout.layout.height() } else { inline_layout.layout.width() } / scale;
            output.content_size.width = padding.left + border.left + ink_width;
        }
        if let Some(min) = ratio_min {
            output.size.height = output.size.height.max(min);
        }
        if height_unknown {
            output.size.height = f32::NAN;
        }
        // Put layout back
        self.nodes[node_id]
            .data
            .downcast_element_mut()
            .unwrap()
            .inline_layout_data = Some(inline_layout);

        output
    }
}

/// Justification edits the advances of the text in place. It measures
/// differently afterwards, so its measurements cannot be skipped or put off.
pub(super) fn is_justified(node: &crate::Node) -> bool {
    node.primary_styles().is_some_and(|s| matches!(inline_alignment(&s), parley::layout::Alignment::Justify))
}

pub(super) fn inline_alignment(s: &style::properties::ComputedValues) -> parley::layout::Alignment {
    use parley::layout::Alignment;
    use style::values::specified::TextAlignKeyword;

    match s.clone_text_align() {
        TextAlignKeyword::Start => Alignment::Start,
        TextAlignKeyword::Left => Alignment::Left,
        TextAlignKeyword::Right => Alignment::Right,
        TextAlignKeyword::Center => Alignment::Center,
        TextAlignKeyword::Justify => Alignment::Justify,
        TextAlignKeyword::End => Alignment::End,
        TextAlignKeyword::MozCenter => Alignment::Center,
        TextAlignKeyword::MozLeft => Alignment::Left,
        TextAlignKeyword::MozRight => Alignment::Right,
    }
}
