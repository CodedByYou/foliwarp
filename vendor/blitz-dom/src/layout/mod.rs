//! Enable the dom to lay itself out using taffy
//!
//! In servo, style and layout happen together during traversal
//! However, in Blitz, we do a style pass then a layout pass.
//! This is slower, yes, but happens fast enough that it's not a huge issue.

use crate::node::{ImageData, NodeData, SpecialElementData};
use crate::{document::BaseDocument, node::Node};
use markup5ever::local_name;
use std::cell::Ref;
use std::sync::Arc;
use style::Atom;
use style::values::computed::CSSPixelLength;
use style::values::computed::length_percentage::CalcLengthPercentage;
use taffy::{
    CollapsibleMarginSet, FlexDirection, LayoutPartialTree, NodeId, ResolveOrZero, RoundTree,
    Style, TraversePartialTree, TraverseTree, compute_block_layout, compute_cached_layout,
    compute_flexbox_layout, compute_grid_layout, compute_leaf_layout, prelude::*,
};

pub(crate) mod construct;
pub use construct::inline_insets;
pub(crate) mod damage;
pub(crate) mod inline;
pub(crate) mod list;
pub(crate) mod replaced;
pub(crate) mod table;

use self::replaced::{ReplacedContext, replaced_measure_function};
use self::table::TableTreeWrapper;

/// Whether the box itself depends on the size of its containing block
fn has_percentages(style: &Style<Atom>) -> bool {
    [style.size, style.min_size, style.max_size].iter()
        .any(|v| v.width.into_raw().uses_percentage() || v.height.into_raw().uses_percentage())
        || [style.margin.left, style.margin.right, style.margin.top, style.margin.bottom].iter()
            .any(|v| v.into_raw().uses_percentage())
        || [style.padding.left, style.padding.right, style.padding.top, style.padding.bottom].iter()
            .any(|v| v.into_raw().uses_percentage())
}

pub(crate) fn resolve_calc_value(calc_ptr: *const (), parent_size: f32) -> f32 {
    let calc = unsafe { &*(calc_ptr as *const CalcLengthPercentage) };
    let result = calc.resolve(CSSPixelLength::new(parent_size));
    result.px()
}

impl BaseDocument {
    fn node_from_id(&self, node_id: taffy::prelude::NodeId) -> &Node {
        &self.nodes[node_id.into()]
    }
    fn node_from_id_mut(&mut self, node_id: taffy::prelude::NodeId) -> &mut Node {
        &mut self.nodes[node_id.into()]
    }
}

impl TraversePartialTree for BaseDocument {
    type ChildIter<'a> = RefCellChildIter<'a>;

    fn child_ids(&self, node_id: NodeId) -> Self::ChildIter<'_> {
        let layout_children = self.node_from_id(node_id).layout_children.borrow(); //.unwrap().as_ref();
        RefCellChildIter::new(Ref::map(layout_children, |children| {
            children.as_ref().map(|c| c.as_slice()).unwrap_or(&[])
        }))
    }

    fn child_count(&self, node_id: NodeId) -> usize {
        self.node_from_id(node_id)
            .layout_children
            .borrow()
            .as_ref()
            .map(|c| c.len())
            .unwrap_or(0)
    }

    fn get_child_id(&self, node_id: NodeId, index: usize) -> NodeId {
        NodeId::from(
            self.node_from_id(node_id)
                .layout_children
                .borrow()
                .as_ref()
                .unwrap()[index],
        )
    }
}
impl TraverseTree for BaseDocument {}

impl LayoutPartialTree for BaseDocument {
    fn inline_rtl(&self, node: NodeId) -> bool {
        self.node_from_id(node).primary_styles().is_some_and(|s|
            if s.writing_mode.is_vertical() { !s.writing_mode.is_vertical_lr() }
            else { s.clone_direction() == style::computed_values::direction::T::Rtl })
    }

    fn use_layout_units(&self) -> bool { self.print_inline_size.is_some() }
    fn use_logical_layout_units(&self) -> bool { true }
    fn percentage_table(&self, id: NodeId) -> bool {
        let n = self.node_from_id(id);
        n.flags.is_table_root() && n.style.size.width.into_raw().uses_percentage()
    }

    type CoreContainerStyle<'a>
        = &'a taffy::Style<Atom>
    where
        Self: 'a;

    type CustomIdent = Atom;

    fn get_core_container_style(&self, node_id: NodeId) -> &Style<Atom> {
        &self.node_from_id(node_id).style
    }

    fn set_unrounded_layout(&mut self, node_id: NodeId, layout: &Layout) {
        self.node_from_id_mut(node_id).unrounded_layout = *layout;
    }

    #[inline]
    fn item_baseline(&mut self, item: NodeId, parent_size: taffy::Size<Option<f32>>) -> Option<taffy::ItemBaseline> {
        if !self.reusable_baseline_group(item.into()) { return None; }
        self.node_from_id_mut(item).cache.item_baseline(parent_size)
    }

    fn store_item_baseline(&mut self, item: NodeId, mut baseline: taffy::ItemBaseline) {
        if !self.reusable_baseline_group(item.into()) { return; }
        let node = self.node_from_id_mut(item);
        if !has_percentages(&node.style) {
            baseline.parent_size = None;
        }
        node.cache.store_item_baseline(baseline);
    }

    fn resolve_calc_value(&self, calc_ptr: *const (), parent_size: f32) -> f32 {
        resolve_calc_value(calc_ptr, parent_size)
    }

    fn compute_child_layout(
        &mut self,
        node_id: NodeId,
        inputs: taffy::tree::LayoutInput,
    ) -> taffy::tree::LayoutOutput {
        // Keep the existing Taffy cache and its invalidation rules. A
        // definite table can reuse its final grid across page-width changes.
        let mut inputs = inputs;
        let node = self.node_from_id(node_id);
        if inputs.vertical_margins_are_collapsible.start && node.flags.is_inline_root()
            && node.flags.contains(crate::node::NodeFlags::INLINE_MIN_CONTENT)
            && (construct::simple_intrinsic_spans(node, &self.nodes)
                || construct::has_intrinsic_inline_edges(node, &self.nodes)
                || construct::padded_runs(node, &self.nodes)
                || node.children.last().is_some_and(|&span|
                    matches!(self.nodes[span].children.as_slice(), [id]
                        if self.nodes[*id].style.position == Position::Absolute
                        && construct::positioned_edges(node,*id,&self.nodes).is_some())))
        {
            inputs.known_dimensions.width = None;
            inputs.available_space.width = AvailableSpace::MinContent;
        }
        if (node.style.aspect_ratio.is_some() || matches!(node.style.display,Display::Flex|Display::Grid)) && node.style.size.width.is_auto()
            && let Some(css) = node.primary_styles()
        {
            use style::values::computed::Size as CssSize;
            let width = css.clone_width();
            if inputs.vertical_margins_are_collapsible.start
                && (matches!(width, CssSize::MinContent | CssSize::MaxContent | CssSize::FitContent)
                    || node.style.justify_self == Some(taffy::AlignItems::Center))
            {
                inputs.known_dimensions.width = None;
            }
            if inputs.known_dimensions.width.is_none() {
                match width {
                    CssSize::MinContent => inputs.available_space.width = AvailableSpace::MinContent,
                    CssSize::MaxContent => inputs.available_space.width = AvailableSpace::MaxContent,
                    _ => {}
                }
            }
        }
        // Taffy's block parent passes MinContent as a placeholder for
        // indefinite available height. Implicit auto rows must reach
        // their intrinsic growth limits in normal flow.
        if node.style.display == Display::Grid
            && inputs.available_space.height == AvailableSpace::MinContent
            && inputs.known_dimensions.height.is_none() && node.style.size.height.is_auto()
            && ((node.style.grid_auto_rows.is_empty() && node.style.grid_template_rows.is_empty()
                    && node.layout_parent.get().is_some_and(|i| {
                        let parent = &self.nodes[i];
                        // In block layout MinContent is a placeholder, not
                        // a request for the automatic minimum of a scroller.
                        // Max-height still clamps the grid after sizing rows.
                        parent.flags.is_inline_root() || (parent.style.display == Display::Block
                            && inputs.vertical_margins_are_collapsible.start
                            && node.layout_children.borrow().as_deref().is_some_and(|items|
                                items.iter().any(|&id| {
                                    let style = &self.nodes[id].style;
                                    style.position != taffy::Position::Absolute && style.display != Display::None
                                        && matches!(style.overflow.y, taffy::Overflow::Hidden | taffy::Overflow::Scroll)
                                })))
                    }))
                || node.style.grid_auto_rows.iter().any(|track| track.max.is_auto() || track.max.uses_percentage())
                // The block's indefinite-height placeholder propagates through
                // a column flex container into its content-based flex bases.
                // Explicit auto maxima need the same growth as auto rows.
                || (node.layout_parent.get().is_some_and(|p| {
                    let parent = &self.nodes[p].style;
                    parent.display == Display::Flex && matches!(parent.flex_direction, taffy::FlexDirection::Column | taffy::FlexDirection::ColumnReverse)
                        && parent.size.height.is_auto()
                }) && node.style.aspect_ratio.is_none()
                    && node.style.grid_template_rows.iter().any(|track| match track {
                        taffy::GridTemplateComponent::Single(t) => t.max.is_auto(),
                        taffy::GridTemplateComponent::Repeat(r) => r.tracks.iter().any(|t| t.max.is_auto()),
                    }))
                || (node.style.aspect_ratio.is_none() && node.style.grid_template_rows.iter().any(|track| match track {
                    taffy::GridTemplateComponent::Single(t) => t.max.is_fr(),
                    taffy::GridTemplateComponent::Repeat(r) => r.tracks.iter().any(|t| t.max.is_fr()),
                })))
        {
            inputs.available_space.height = AvailableSpace::MaxContent;
        }
        if node.flags.is_inline_root() && inputs.vertical_margins_are_collapsible.start
            && node.style.aspect_ratio.is_some() && node.style.size.width.is_auto()
            && node.style.size.height.is_auto()
            && node.primary_styles().is_some_and(|s| s.writing_mode.is_vertical())
        {
            // The parent offers a physical stretch width. In an orthogonal
            // block, first determine the inline extent and transfer it.
            if let Some(text) = node.element_data().and_then(|e| e.inline_layout_data.as_ref())
                && text.layout.inline_boxes().is_empty() && text.text.is_ascii()
                && let Some(ratio) = node.style.aspect_ratio
                && ratio > 0. && ratio.is_finite()
            {
                let h = text.layout.calculate_content_widths().max / self.viewport.scale();
                inputs.known_dimensions.height = Some(h);
                inputs.known_dimensions.width = Some(h * ratio);
            }
        }
        if node.style.aspect_ratio.is_some() && node.style.size.height.is_auto()
            && node.flags.is_inline_root() && inputs.known_dimensions.width.is_some()
            && node.primary_styles().is_some_and(|s| matches!(s.clone_height(), style::values::computed::Size::MinContent))
        {
            inputs.known_dimensions.height = None;
        }
        // An intrinsic grid track can offer zero space for an item with
        // hidden overflow. Its max-content contribution still includes
        // the text, capped by the transferred block-axis maximum.
        if node.flags.is_inline_root() && node.style.size.width.is_auto() && node.style.size.height.is_auto()
            && !node.style.max_size.height.is_auto()
            && let Some(r) = node.style.aspect_ratio
            && r.is_finite() && r > 0.
            && node.layout_parent.get().is_some_and(|i| self.nodes[i].style.display == Display::Grid)
            && let Some(text) = node.element_data().and_then(|e| e.inline_layout_data.as_ref())
            && text.layout.inline_boxes().is_empty() && !text.text.is_empty()
        {
            use taffy::MaybeResolve as _;
            if let Some(max) = node.style.max_size.height.maybe_resolve(None, resolve_calc_value) {
                let min = text.layout.calculate_content_widths().min / self.viewport.scale();
                if min >= max * r {
                    // Visible ink can enlarge a min-content track even
                    // when the item's own transferred size stays capped.
                    let intrinsic = inputs.run_mode == taffy::RunMode::ComputeSize
                        && inputs.available_space.width == AvailableSpace::MinContent
                        && node.style.overflow.x == taffy::Overflow::Visible;
                    let width = if intrinsic { (min*64.).ceil()/64. } else { max*r };
                    inputs.known_dimensions.height = Some(max);
                    inputs.known_dimensions.width = Some(width.max(
                        node.style.min_size.width.maybe_resolve(None,resolve_calc_value).unwrap_or(0.)));
                }
            }
        }
        // Block layout supplies an implicit stretch width. Preserve the
        // intrinsic keyword lost in the Stylo-to-Taffy AUTO conversion.
        if inputs.vertical_margins_are_collapsible.start && node.style.size.width.is_auto()
            && inputs.known_dimensions.width.is_some() && !node.flags.is_table_root()
        {
            let flags = node.flags;
            if flags.contains(crate::node::NodeFlags::GRID_MAX_CONTENT)
                || (flags.contains(crate::node::NodeFlags::AUTO_FLOAT)
                    && !node.children.iter().any(|&id| self.nodes[id].flags.is_table_root())) {
                inputs.known_dimensions.width = None;
                inputs.available_space.width = AvailableSpace::MaxContent;
            } else if flags.contains(crate::node::NodeFlags::GRID_AUTO_RATIO)
                && !node.style.grid_template_rows.iter().any(|track| match track {
                    taffy::GridTemplateComponent::Single(t) => t.max.is_fr(),
                    taffy::GridTemplateComponent::Repeat(r) => r.tracks.iter().any(|t| t.max.is_fr()),
                })
                && node.style.size.height.is_auto() && inputs.known_dimensions.height.is_none()
                && let (Some(w), Some(r)) = (inputs.known_dimensions.width, node.style.aspect_ratio)
                && r.is_finite() && r > 0. && node.style.min_size.height.is_auto() && node.style.max_size.height.is_auto()
                && node.style.padding == taffy::Rect::zero()
                && node.style.border == taffy::Rect::zero()
            {
                inputs.known_dimensions.height = Some(w / r);
            }
        }
        if node.flags.is_table_root()
            && inputs.run_mode == taffy::RunMode::PerformLayout
            && inputs.sizing_mode == taffy::SizingMode::InherentSize
            && inputs.parent_size.height.is_none()
            && inputs.known_dimensions == taffy::Size::NONE
            && inputs.available_space.width.is_definite()
            && let Some(SpecialElementData::TableRoot(ctx)) =
                node.element_data().map(|e| &e.special_data)
            && let Some(width) = ctx.definite_inline_space()
        {
            inputs.available_space.width = taffy::AvailableSpace::Definite(width);
        }
        compute_cached_layout(self, node_id, inputs, |tree, node_id, inputs| {
            // A percentage on the sole table cannot establish its auto
            // float's shrink-to-fit width. Measure without the cyclic basis.
            let mut inputs = inputs;
            let n = tree.node_from_id(node_id);
            if n.flags.contains(crate::node::NodeFlags::AUTO_FLOAT)
                && n.style.padding == taffy::Rect::zero() && n.style.border == taffy::Rect::zero()
                && let Some(limit) = inputs.known_dimensions.width.or(inputs.available_space.width.into_option())
                && let Some(child) = { n.layout_children.borrow().as_deref().and_then(|v|
                    if let [id] = v { Some(*id) } else { None }) }
                && tree.percentage_table(child.into())
            {
                let mut probe = inputs;
                probe.parent_size.width = None;
                probe.known_dimensions = taffy::Size::NONE;
                probe.available_space.width = AvailableSpace::Definite(limit);
                probe.run_mode = taffy::RunMode::ComputeSize;
                probe.sizing_mode = taffy::SizingMode::InherentSize;
                let width = tree.compute_child_layout(child.into(), probe).size.width;
                inputs.known_dimensions.width = Some(width);
            }
            let node = &mut tree.nodes[node_id.into()];

            // Only form controls use these font metrics on the Taffy path.
            let font_styles = node.element_data().filter(|e|
                e.name.local == local_name!("textarea") || e.name.local == local_name!("input"))
                .and_then(|_|node.primary_styles()).map(|style| {
                use style::values::computed::font::LineHeight;

                let font_size = style.clone_font_size().used_size().px();
                let line_height = match style.clone_line_height() {
                    LineHeight::Normal => font_size * 1.2,
                    LineHeight::Number(num) => font_size * num.0,
                    LineHeight::Length(value) => value.0.px(),
                };

                (font_size, line_height)
            });
            let font_size = font_styles.map(|s| s.0);
            let resolved_line_height = font_styles.map(|s| s.1);

            match &mut node.data {
                NodeData::Text(data) => {
                    // With the new "inline context" architecture all text nodes should be wrapped in an "inline layout context"
                    // and should therefore never be measured individually.
                    println!(
                        "ERROR: Tried to lay out text node individually ({})",
                        usize::from(node_id)
                    );
                    dbg!(data);
                    taffy::LayoutOutput::HIDDEN
                    // unreachable!();

                    // compute_leaf_layout(inputs, &*node.style, |known_dimensions, available_space| {
                    //     let context = TextContext {
                    //         text_content: &data.content.trim(),
                    //         writing_mode: WritingMode::Horizontal,
                    //     };
                    //     let font_metrics = FontMetrics {
                    //         char_width: 8.0,
                    //         char_height: 16.0,
                    //     };
                    //     text_measure_function(
                    //         known_dimensions,
                    //         available_space,
                    //         &context,
                    //         &font_metrics,
                    //     )
                    // })
                }
                NodeData::Element(element_data) | NodeData::AnonymousBlock(element_data) => {
                    // TODO: deduplicate with single-line text input
                    if *element_data.name.local == *"textarea" {
                        let rows = element_data
                            .attr(local_name!("rows"))
                            .and_then(|val| val.parse::<f32>().ok())
                            .unwrap_or(2.0);

                        let cols = element_data
                            .attr(local_name!("cols"))
                            .and_then(|val| val.parse::<u16>().ok()).filter(|&n| n>0)
                            .unwrap_or(20);

                        return compute_leaf_layout(
                            inputs,
                            &*node.style,
                            resolve_calc_value,
                            |_known_size, _available_space| taffy::Size {
                                width: cols as f32 * font_size.unwrap_or(16.0) * 0.6,
                                height: resolved_line_height.unwrap_or(16.0) * rows,
                            },
                        );
                    }

                    if *element_data.name.local == *"input" {
                        match element_data.attr(local_name!("type")) {
                            // if the input type is hidden, hide it
                            Some("hidden") => {
                                node.style.display = Display::None;
                                return taffy::LayoutOutput::HIDDEN;
                            }
                            Some("checkbox") => {
                                return compute_leaf_layout(
                                    inputs,
                                    &*node.style,
                                    resolve_calc_value,
                                    |_known_size, _available_space| {
                                        let width = node.style.size.width.resolve_or_zero(
                                            inputs.parent_size.width,
                                            resolve_calc_value,
                                        );
                                        let height = node.style.size.height.resolve_or_zero(
                                            inputs.parent_size.height,
                                            resolve_calc_value,
                                        );
                                        let min_size = width.min(height);
                                        taffy::Size {
                                            width: min_size,
                                            height: min_size,
                                        }
                                    },
                                );
                            }
                            None | Some("text" | "password" | "email" | "search" | "url" | "tel") => {
                                let size = element_data.attr(local_name!("size"))
                                    .and_then(|n| n.parse::<u16>().ok()).filter(|&n| n>0).unwrap_or(20);
                                return compute_leaf_layout(
                                    inputs,
                                    &*node.style,
                                    resolve_calc_value,
                                    |_known_size, _available_space| taffy::Size {
                                        width: size as f32 * font_size.unwrap_or(16.) * 0.55,
                                        height: resolved_line_height.unwrap_or(16.),
                                    },
                                );
                            }
                            _ => {}
                        }
                    }

                    if *element_data.name.local == *"img"
                        || *element_data.name.local == *"canvas"
                        || (cfg!(feature = "svg") && *element_data.name.local == *"svg")
                    {
                        // Get width and height attributes on image element
                        //
                        // TODO: smarter sizing using these (depending on object-fit, they shouldn't
                        // necessarily just override the native size)
                        let attr_size = taffy::Size {
                            width: element_data
                                .attr(local_name!("width"))
                                .and_then(|val| val.parse::<f32>().ok()),
                            height: element_data
                                .attr(local_name!("height"))
                                .and_then(|val| val.parse::<f32>().ok()),
                        };

                        // Get image's native sizespecial_data
                        let inherent_size = match &element_data.special_data {
                            SpecialElementData::Image(image_data) => match &**image_data {
                                #[cfg(feature = "headless-pdf")]
                                ImageData::Intrinsic { width, height } => taffy::Size {
                                    width: *width as f32,
                                    height: *height as f32,
                                },
                                ImageData::Raster(image) => taffy::Size {
                                    width: image.width as f32,
                                    height: image.height as f32,
                                },
                                #[cfg(feature = "svg")]
                                ImageData::Svg(svg) => {
                                    let size = svg.size();
                                    taffy::Size {
                                        width: size.width(),
                                        height: size.height(),
                                    }
                                }
                                ImageData::None => taffy::Size::ZERO,
                            },
                            SpecialElementData::Canvas(_) => taffy::Size::ZERO,
                            SpecialElementData::None => taffy::Size::ZERO,
                            _ => unreachable!(),
                        };

                        // Positive HTML image dimensions supply a fallback ratio
                        // when the resource has no intrinsic dimensions yet.
                        let inherent_size = match (attr_size.width, attr_size.height) {
                            (Some(w), Some(h)) if element_data.name.local == local_name!("img")
                                && inherent_size == taffy::Size::ZERO
                                && w > 0. && h > 0. && w.is_finite() && h.is_finite() =>
                                taffy::Size { width: w, height: h },
                            _ => inherent_size,
                        };
                        let replaced_context = ReplacedContext {
                            inherent_size,
                            attr_size,
                        };

                        let computed = replaced_measure_function(
                            inputs.known_dimensions,
                            inputs.parent_size,
                            inputs.available_space,
                            &replaced_context,
                            &*node.style,
                            false,
                        );

                        return taffy::LayoutOutput {
                            size: computed,
                            content_size: computed,
                            first_baselines: taffy::Point::NONE,
                            top_margin: CollapsibleMarginSet::ZERO,
                            bottom_margin: CollapsibleMarginSet::ZERO,
                            margins_can_collapse_through: false,
                        };
                    }

                    if node.flags.is_table_root() {
                        let SpecialElementData::TableRoot(context) = &tree.nodes[node_id.into()]
                            .data
                            .downcast_element()
                            .unwrap()
                            .special_data
                        else {
                            panic!("Node marked as table root but doesn't have TableContext");
                        };
                        let context = Arc::clone(context);

                        let mut table_wrapper = TableTreeWrapper {
                            doc: tree,
                            ctx: context,
                            resolved: None,
                            widths: None,
                            prepared: Vec::new(),
                            lines: Default::default(),
                        };
                        let inputs = table_wrapper.resolve_columns(inputs);
                        if cfg!(feature = "headless-pdf") && inputs.run_mode == taffy::RunMode::PerformLayout {
                            table_wrapper.widths = table_wrapper.regular_columns(inputs.available_space.width.is_definite());
                        }
                        return compute_grid_layout(&mut table_wrapper, node_id, inputs);
                    }

                    if node.flags.is_inline_root() {
                        return tree.compute_inline_layout(usize::from(node_id), inputs);
                    }

                    // The default CSS file will set
                    match node.style.display {
                        Display::Block if node.primary_styles().is_some_and(|s| s.writing_mode.is_vertical()) => {
                            let mut orthogonal = inputs;
                            // An orthogonal block with intrinsic physical width
                            // cannot use the containing block's full stretch width.
                            if node.style.size.width.is_auto() && node.style.aspect_ratio.is_none() {
                                orthogonal.known_dimensions.width = None;
                                orthogonal.available_space.width = AvailableSpace::MaxContent;
                            }
                            let rtl = node.primary_styles().is_some_and(|s| !s.writing_mode.is_vertical_lr());
                            let output = compute_block_layout(tree, node_id, orthogonal);
                            if rtl && inputs.run_mode == taffy::RunMode::PerformLayout {
                                for i in 0..tree.child_count(node_id) {
                                    let id = tree.get_child_id(node_id, i);
                                    let child = &mut tree.nodes[usize::from(id)];
                                    if child.style.position != taffy::Position::Absolute {
                                        let l = &mut child.unrounded_layout;
                                        l.location.x = output.size.width - l.location.x - l.size.width;
                                    }
                                }
                            }
                            output
                        }
                        Display::Block => {
                            // A multi-column container establishes an independent
                            // formatting context. Its first/last child margins are
                            // internal to the columns even in the measurement pass.
                            let mut inputs = inputs;
                            if cfg!(feature = "headless-pdf") && node.primary_styles().is_some_and(|s|s.is_multicol()) {
                                inputs.vertical_margins_are_collapsible = taffy::Line::FALSE;
                            }
                            let mut result = compute_block_layout(tree, node_id, inputs);
                            if inputs.run_mode == taffy::RunMode::PerformLayout {
                                let id = usize::from(node_id);
                                // A blockified absolute inline after anonymous text
                                // takes its static position from the last line.
                                let after_inline = (|| {
                                    let root = &tree.nodes[id];
                                    let kids = root.layout_children.borrow();
                                    let [.., run_id, abs_id] = kids.as_deref()? else {return None};
                                    let (run, abs) = (&tree.nodes[*run_id], &tree.nodes[*abs_id]);
                                    if abs.style.position != taffy::Position::Absolute || !run.is_anonymous()
                                        || !abs.style.inset.left.is_auto() || !abs.style.inset.right.is_auto()
                                        || !abs.style.inset.top.is_auto() || !abs.style.inset.bottom.is_auto()
                                        || abs.primary_styles()?.get_box().original_display != style::values::specified::box_::Display::inline()
                                    { return None; }
                                    let data = run.element_data()?.inline_layout_data.as_ref()?;
                                    if data.layout.is_rtl() || !data.layout.inline_boxes().is_empty() { return None; }
                                    let line = data.layout.lines().last()?;
                                    let m = line.metrics();
                                    let edges = construct::terminal_insets(run,&tree.nodes).unwrap_or(0.);
                                    let w = (m.advance - m.trailing_whitespace).max(0.);
                                    let x = run.unrounded_layout.location.x + m.offset + (w*64.).ceil()/64. + edges;
                                    let y = run.unrounded_layout.location.y + data.layout.height() - m.line_height;
                                    Some((*abs_id,x,y))
                                })();
                                if let Some((abs,x,y)) = after_inline {
                                    tree.nodes[abs].unrounded_layout.location.x = x;
                                    tree.nodes[abs].unrounded_layout.location.y = y;
                                }
                                let packed = tree.place_floats(id, inputs, &mut result);
                                tree.nodes[id].flags.set(crate::node::NodeFlags::PACKED_FLOATS, packed);
                                // CSS 2.1 §10.3.3 resolves an over-constrained
                                // inline axis against the containing block's start
                                // edge. In RTL any residual belongs on the left.
                                if tree.nodes[id].primary_styles().is_some_and(|s|
                                    !s.writing_mode.is_vertical()
                                    && s.clone_direction() == style::computed_values::direction::T::Rtl)
                                {
                                    // The print viewport is ceiled to whole CSS pixels.
                                    // A physical sheet filling that viewport already
                                    // receives its fractional offset at paint time.
                                    let viewport = tree.nodes[id].element_data()
                                        .is_some_and(|e| e.name.local == local_name!("body"));
                                    let parent = &tree.nodes[id].style;
                                    let right = result.size.width
                                        - parent.padding.resolve_or_zero(inputs.parent_size.width,resolve_calc_value).right
                                        - parent.border.resolve_or_zero(inputs.parent_size.width,resolve_calc_value).right;
                                    for i in 0..tree.child_count(node_id) {
                                        let child = tree.get_child_id(node_id,i);
                                        let item = &mut tree.nodes[usize::from(child)];
                                        if item.style.position == taffy::Position::Relative
                                            && !item.flags.intersects(crate::node::NodeFlags::FLOAT_RIGHT
                                                | crate::node::NodeFlags::FLOAT_LEFT)
                                            && item.style.inset.left.is_auto() && item.style.inset.right.is_auto()
                                        {
                                            let l = &mut item.unrounded_layout;
                                            let start = right - l.margin.right - l.size.width;
                                            let fills_viewport = viewport && l.size.width.ceil() == result.size.width;
                                            if start > l.location.x && !fills_viewport
                                                && !item.style.margin.left.is_auto() && !item.style.margin.right.is_auto()
                                                && (!item.style.size.width.is_auto() || !item.style.max_size.width.is_auto()
                                                    || item.flags.is_table_root())
                                            {
                                                l.location.x = start;
                                            } else if item.flags.is_table_root() {
                                                l.location.x = l.location.x.min(start);
                                            }
                                        }
                                    }
                                }
                                // Direction propagates from body to the initial containing block.
                                // Resolve the over-constrained right edge before rounding the two
                                // physical sides. Descendants must inherit the unsnapped origin.
                                if tree.nodes[id].element_data().is_some_and(|e| e.name.local == local_name!("html")) {
                                    let parent = &tree.nodes[id].style;
                                    let right = result.size.width
                                        - parent.padding.resolve_or_zero(inputs.parent_size.width,resolve_calc_value).right
                                        - parent.border.resolve_or_zero(inputs.parent_size.width,resolve_calc_value).right;
                                    for i in 0..tree.child_count(node_id) {
                                        let child = tree.get_child_id(node_id,i);
                                        let body = &mut tree.nodes[usize::from(child)];
                                        if body.element_data().is_some_and(|e| e.name.local == local_name!("body"))
                                            && !body.style.size.width.is_auto()
                                            && !body.style.margin.left.is_auto() && !body.style.margin.right.is_auto()
                                            && body.style.position != taffy::Position::Absolute
                                            && body.primary_styles().is_some_and(|s| !s.writing_mode.is_vertical()
                                                && s.clone_direction() == style::computed_values::direction::T::Rtl)
                                        {
                                            let l = &mut body.unrounded_layout;
                                            l.location.x = right - l.margin.right - l.size.width;
                                        }
                                    }
                                }
                            }
                            result
                        }
                        Display::Flex => {
                            let mut resolved = inputs;
                            if inputs.known_dimensions.width.is_none() && !inputs.available_space.width.is_definite()
                                && node.style.size.width.is_auto()
                                && node.primary_styles().is_some_and(|s| matches!(s.clone_width(),
                                    style::values::computed::Size::MinContent | style::values::computed::Size::MaxContent))
                                && let Some(width) = tree.intrinsic_row_width(usize::from(node_id), inputs)
                            {
                                resolved.known_dimensions.width = Some(width);
                                resolved.available_space.width = AvailableSpace::Definite(width);
                            }
                            compute_flexbox_layout(tree, node_id, resolved)
                        },
                        Display::Grid => compute_grid_layout(tree, node_id, inputs),
                        Display::None => taffy::LayoutOutput::HIDDEN,
                    }
                }
                NodeData::Document => compute_block_layout(tree, node_id, inputs),

                _ => taffy::LayoutOutput::HIDDEN,
            }
        })
    }
}

impl BaseDocument {
    // A leading float and the anonymous text that follows it share
    // a formatting context. Reuse shaped runs, then advance by lines
    // instead of stacking the anonymous block after the float.
    fn wrap_float(&mut self, id: usize, first: usize, text: usize, inputs: taffy::tree::LayoutInput,
        result: &mut taffy::LayoutOutput) -> bool {
        use style::values::specified::{TextAlignKeyword,box_::DisplayInside};
        let parent = &self.nodes[id];
        let float = &self.nodes[first];
        let l = float.unrounded_layout;
        let left = float.flags.contains(crate::node::NodeFlags::FLOAT_LEFT);
        if !parent.style.size.height.is_auto() || !parent.style.min_size.height.is_auto()
            || !parent.style.max_size.height.is_auto() || inputs.known_dimensions.height.is_some()
            || parent.style.aspect_ratio.is_some() || parent.style.padding != Rect::zero()
            || parent.style.border != Rect::zero() || float.style.position == Position::Absolute
            || float.style.inset != Rect::auto() || l.margin != Rect::zero()
            || l.size.width <= 0. || l.size.height <= 0. || l.size.width >= result.size.width
            || !parent.primary_styles().is_some_and(|s| !s.writing_mode.is_vertical()
                && matches!(s.clone_text_align(), TextAlignKeyword::Start | TextAlignKeyword::Left)
                && s.clone_text_wrap_mode()!=style::computed_values::text_wrap_mode::T::Nowrap)
        {return false;}
        let encloses = parent.primary_styles().is_some_and(|s| s.clone_display().inside()==DisplayInside::FlowRoot)
            || parent.style.overflow != taffy::Point{x:taffy::Overflow::Visible,y:taffy::Overflow::Visible};
        let Some(data) = self.nodes[text].element_data_mut().and_then(|el| el.inline_layout_data.as_mut()) else {return false};
        let layout = &mut data.layout;
        if layout.is_rtl() || !layout.inline_boxes().is_empty() || layout.is_empty() {return false;}
        let scale = layout.scale();
        if layout.calculate_content_widths().min > (result.size.width-l.size.width)*scale {return false;}
        layout.wrap_beside_float(result.size.width*scale,l.size.width*scale,l.size.height*scale,left);
        let height = layout.height()/scale;
        result.first_baselines.y = layout.lines().next().map(|line| line.metrics().baseline/scale);
        let line = &mut self.nodes[text].unrounded_layout;
        line.location.y = 0.;
        line.size.height = height;
        line.content_size.height = height;
        if !left {self.nodes[first].unrounded_layout.location.x = result.size.width-l.size.width;}
        result.content_size.height = height.max(l.size.height);
        result.size.height = if encloses { result.content_size.height } else { height };
        true
    }

    // A leading float's margin box excludes lines in subsequent blocks
    // until a clearing sibling. The paragraph boxes themselves stay full width.
    // Validate the entire run before changing any of its shared line data.
    fn wrap_float_blocks(&mut self, id: usize, children: &[usize], inputs: taffy::tree::LayoutInput,
        result: &mut taffy::LayoutOutput) -> bool {
        use crate::node::NodeFlags;
        use style::values::specified::{TextAlignKeyword, box_::Clear};
        let &[first, ref paragraphs @ .., end] = children else { return false };
        let parent = &self.nodes[id];
        let float = &self.nodes[first];
        let left = float.flags.contains(NodeFlags::FLOAT_LEFT);
        let clear = &self.nodes[end];
        let Some(side) = clear.primary_styles().map(|s| s.get_box().clone_clear()) else { return false };
        if paragraphs.is_empty() || !(side == Clear::Both || (left && side == Clear::Left) || (!left && side == Clear::Right))
            || clear.unrounded_layout.size.height != 0. || clear.unrounded_layout.margin != Rect::zero()
            || clear.style.position == Position::Absolute || clear.flags.intersects(NodeFlags::FLOAT_LEFT | NodeFlags::FLOAT_RIGHT)
            || parent.style.padding != Rect::zero() || parent.style.border != Rect::zero()
            || !parent.style.size.height.is_auto() || !parent.style.min_size.height.is_auto()
            || !parent.style.max_size.height.is_auto() || inputs.known_dimensions.height.is_some()
            || parent.style.aspect_ratio.is_some() || float.style.position == Position::Absolute
            || float.style.inset != Rect::auto() || parent.flags.has_sideways_text()
        {return false;}
        let l = float.unrounded_layout;
        let m = l.margin;
        let width = result.size.width;
        let inset = l.size.width + m.left + m.right;
        let bottom = l.size.height + m.top + m.bottom;
        if inset <= 0. || bottom <= 0. || inset >= width || m.top.min(m.bottom).min(m.left).min(m.right)<0. {return false;}
        for &item in paragraphs {
            let n = &self.nodes[item];
            let b = n.unrounded_layout;
            if n.style.overflow != (taffy::Point{x:taffy::Overflow::Visible,y:taffy::Overflow::Visible})
                || !n.flags.is_inline_root() || n.flags.intersects(NodeFlags::FLOAT_LEFT | NodeFlags::FLOAT_RIGHT)
                || n.style.position == Position::Absolute || n.style.display != Display::Block
                || n.style.inset != Rect::auto() || b.margin.top != 0. || b.margin.bottom < 0.
                || b.location.x != 0. || b.size.width != width || b.padding != Rect::zero() || b.border != Rect::zero()
                || !n.style.size.height.is_auto() || !n.style.min_size.height.is_auto() || !n.style.max_size.height.is_auto()
                || !n.primary_styles().is_some_and(|s| !s.writing_mode.is_vertical()
                    && s.get_box().clone_clear() == Clear::None
                    && matches!(s.clone_text_align(), TextAlignKeyword::Start | TextAlignKeyword::Left)
                    && s.clone_text_wrap_mode()!=style::computed_values::text_wrap_mode::T::Nowrap)
            {return false;}
            let Some(lines) = n.element_data().and_then(|e|e.inline_layout_data.as_ref()) else {return false};
            let layout = &lines.layout;
            if layout.is_rtl() || !layout.inline_boxes().is_empty() || layout.is_empty()
                || layout.calculate_content_widths().min > (width-inset)*layout.scale() {return false;}
        }
        let pos = &mut self.nodes[first].unrounded_layout.location;
        pos.x = if left { m.left } else { width-l.size.width-m.right };
        pos.y = m.top;
        let mut cursor = 0.;
        for &item in paragraphs {
            let node = &mut self.nodes[item];
            let layout = &mut node.element_data_mut().unwrap().inline_layout_data.as_mut().unwrap().layout;
            let scale = layout.scale();
            if cursor < bottom {
                layout.wrap_beside_float(width*scale,inset*scale,(bottom-cursor)*scale,left);
            } else {
                layout.break_all_lines(Some(width*scale));
            }
            if cursor == 0. {result.first_baselines.y = layout.lines().next().map(|line| line.metrics().baseline/scale);}
            let h = layout.height()/scale;
            let b = &mut node.unrounded_layout;
            b.location.y = cursor;
            b.size.height = h;
            b.content_size.height = h;
            cursor += h+b.margin.bottom;
        }
        // A float's own top margin contributes to its margin box, not to
        // the strut exported by its parent. The first paragraph has zero
        // top margin here. Taffy merges the parent's own margin separately.
        if inputs.vertical_margins_are_collapsible.start {
            result.top_margin = taffy::tree::CollapsibleMarginSet::ZERO;
        }
        let height = cursor.max(bottom);
        self.nodes[end].unrounded_layout.location.y = height;
        result.content_size.height = height;
        result.size.height = height;
        true
    }

    // An independent float-only formatting context has no line boxes to
    // reflow. Each child was measured against the full containing width.
    fn place_floats(&mut self, id: usize, inputs: taffy::tree::LayoutInput,
        result: &mut taffy::LayoutOutput) -> bool {
        use crate::node::NodeFlags;
        use style::values::specified::box_::{Clear, DisplayInside};
        let parent = &self.nodes[id];
        let list = parent.layout_children.borrow();
        let Some(ids) = list.as_deref() else { return false };
        // An ordinary block may let its float extend below the last
        // line. A surrounding flow root encloses that float, while the
        // inner block's own border box continues to end at the line.
        if let &[child] = ids
            && self.nodes[child].flags.has_packed_floats()
            && self.nodes[child].unrounded_layout.content_size.height > self.nodes[child].unrounded_layout.size.height
            && parent.style.size.height.is_auto() && parent.style.max_size.height.is_auto()
            && inputs.known_dimensions.height.is_none()
            && parent.primary_styles().is_some_and(|s| s.clone_display().inside()==DisplayInside::FlowRoot)
        {
            let l = self.nodes[child].unrounded_layout;
            let bottom = parent.style.padding.resolve_or_zero(inputs.parent_size.width,resolve_calc_value).bottom
                + parent.style.border.resolve_or_zero(inputs.parent_size.width,resolve_calc_value).bottom;
            result.size.height = result.size.height.max(l.location.y + l.content_size.height + bottom);
        }
        let floating = NodeFlags::FLOAT_LEFT | NodeFlags::FLOAT_RIGHT;
        // Hidden siblings and empty anonymous wrappers generate no margin
        // boxes. They must not terminate an otherwise contiguous float row.
        let mut ids = ids;
        while let Some(&id) = ids.last() {
            let n = &self.nodes[id];
            if n.style.display != Display::None && !(n.is_anonymous()
                && n.unrounded_layout.size.height == 0. && n.unrounded_layout.margin == Rect::zero()) {
                break;
            }
            ids = &ids[..ids.len()-1];
        }
        if ids.len() < 2 { return false; }
        let leading = self.nodes[ids[0]].flags.intersects(floating);
        if leading && ids.len() >= 3 && self.nodes[ids[1]].flags.is_inline_root()
            && self.nodes[*ids.last().unwrap()].primary_styles().is_some_and(|s| s.get_box().clone_clear()!=Clear::None) {
            let children = ids.to_vec();
            drop(list);
            return self.wrap_float_blocks(id, &children, inputs, result);
        }
        let ends_on_line = self.nodes[*ids.last().unwrap()].is_anonymous() && leading;
        if !ends_on_line && !leading && !self.nodes[ids[ids.len()-1]].flags.intersects(floating) { return false; }
        if leading && let &[first, text] = ids && self.nodes[text].is_anonymous() && self.nodes[text].flags.is_inline_root() {
            drop(list);
            return self.wrap_float(id,first,text,inputs,result);
        }
        if !parent.primary_styles().is_some_and(|s| !s.writing_mode.is_vertical()
                && (ends_on_line || s.clone_display().inside() == DisplayInside::FlowRoot
                    || parent.element_data().is_some_and(|e| e.name.local == local_name!("body"))))
            || !parent.style.size.height.is_auto() || parent.style.aspect_ratio.is_some()
            || !parent.style.min_size.height.is_auto() || !parent.style.max_size.height.is_auto()
            || inputs.known_dimensions.height.is_some()
        { return false; }
        let pad = parent.style.padding.resolve_or_zero(inputs.parent_size.width,resolve_calc_value);
        let edge = parent.style.border.resolve_or_zero(inputs.parent_size.width,resolve_calc_value);
        let start = pad.left + edge.left;
        let end = result.size.width - pad.right - edge.right;
        let mut band = pad.top + edge.top;
        // A trailing sequence of floats starts at the hypothetical next
        // block position, including the preceding collapsed bottom margin.
        // The normal-flow prefix keeps its own locations and baseline.
        let mut flow_end = band;
        let Some(first) = ids.iter().position(|&c| self.nodes[c].flags.intersects(floating)) else { return false };
        if first != 0 {
            if ids[..first].iter().any(|&c| {
                let n = &self.nodes[c];
                n.style.position == Position::Absolute || n.style.inset != taffy::Rect::auto()
                    || n.flags.has_packed_floats() || n.flags.has_sideways_text()
            }) { return false; }
            let prev = self.nodes[ids[first-1]].unrounded_layout;
            if prev.size.height <= 0. || prev.margin.bottom < 0. { return false; }
            flow_end = prev.location.y + prev.size.height;
            band = flow_end + prev.margin.bottom;
        }
        let ids = &ids[first..];
        let mut bottoms = [band;2];
        let mut active = Vec::<(bool,f32,f32)>::new();
        let mut left = start;
        let mut right = end;
        let mut next = f32::INFINITY;
        let mut placements = Vec::with_capacity(ids.len());
        for &child in ids {
            let n = &self.nodes[child];
            let l = n.unrounded_layout;
            let m = l.margin;
            // For a BR-only anonymous line the strut starts beside the floats.
            // Clearance extends the line's trailing edge, not its start.
            if n.is_anonymous() && n.flags.is_inline_root() {
                let mut clear = None;
                for &id in &n.children {
                    let child = &self.nodes[id];
                    match &child.data {
                        NodeData::Comment => (),
                        NodeData::Text(t) if t.content.chars().all(|c| c.is_ascii_whitespace()) => (),
                        NodeData::Element(e) if e.name.local == local_name!("br") && clear.is_none() => {
                            clear = child.primary_styles().map(|s| s.get_box().clone_clear());
                        },
                        _ => return false,
                    }
                }
                let bottom = match clear {
                    Some(Clear::Both) => bottoms[0].max(bottoms[1]),
                    Some(Clear::Left) => bottoms[0],
                    Some(Clear::Right) => bottoms[1],
                    _ => return false,
                };
                placements.push((child,start,band));
                band = (band + l.size.height).max(bottom);
                flow_end = band;
                continue;
            }
            if !n.flags.intersects(NodeFlags::FLOAT_LEFT | NodeFlags::FLOAT_RIGHT)
                || n.style.position == Position::Absolute || n.style.size.width.is_auto()
                || n.style.margin.left.is_auto() || n.style.margin.right.is_auto()
                || [m.left,m.right,m.top,m.bottom].iter().any(|&v| v < 0.)
                || n.style.inset != taffy::Rect::auto() || n.flags.has_sideways_text()
            { return false; }
            let to_right = n.flags.contains(NodeFlags::FLOAT_RIGHT);
            let w = l.size.width + m.left + m.right;
            let h = l.size.height + m.top + m.bottom;
            match n.primary_styles().unwrap().get_box().clone_clear() {
                Clear::None => (),
                Clear::Left => band = band.max(bottoms[0]),
                Clear::Right => band = band.max(bottoms[1]),
                Clear::Both => band = band.max(bottoms[0]).max(bottoms[1]),
                _ => return false,
            }
            loop {
                if band >= next {
                    left = start;
                    right = end;
                    next = f32::INFINITY;
                    active.retain(|&(side, x, bottom)| {
                        if bottom <= band {return false;}
                        if side {right = right.min(x);} else {left = left.max(x);}
                        next = next.min(bottom);
                        true
                    });
                }
                if w <= right - left || active.is_empty() { break; }
                band = next;
            }
            let x = if to_right { right - w } else { left };
            let bottom = band + h;
            placements.push((child,x + m.left,band + m.top));
            bottoms[to_right as usize] = bottoms[to_right as usize].max(bottom);
            if w > 0. && bottom > band {
                if to_right { right = x; } else { left = x + w; }
                next = next.min(bottom);
                active.push((to_right, if to_right { right } else { left }, bottom));
            }
        }
        drop(list);
        for (child,x,y) in placements {
            self.nodes[child].unrounded_layout.location = taffy::Point {x,y};
        }
        if first == 0 { result.first_baselines.y = None; }
        result.content_size.height = bottoms[0].max(bottoms[1]).max(flow_end);
        // An ordinary body lets floats protrude. Only a new formatting
        // context encloses the float bottoms in its auto block size.
        let encloses = self.nodes[id].primary_styles().is_some_and(|style|
            style.clone_display().inside() == DisplayInside::FlowRoot)
            || self.nodes[id].style.overflow != taffy::Point {x: taffy::Overflow::Visible, y: taffy::Overflow::Visible};
        result.size.height = if encloses {result.content_size.height} else {flow_end};
        result.size.height += pad.bottom + edge.bottom;
        result.margins_can_collapse_through = false;
        true
    }
}

impl taffy::CacheTree for BaseDocument {
    #[inline]
    fn cache_get(
        &self,
        node_id: NodeId,
        known_dimensions: Size<Option<f32>>,
        available_space: Size<AvailableSpace>,
        run_mode: taffy::RunMode,
    ) -> Option<taffy::LayoutOutput> {
        self.node_from_id(node_id)
            .cache
            .get(known_dimensions, available_space, run_mode)
    }

    #[inline]
    fn cache_store(
        &mut self,
        node_id: NodeId,
        known_dimensions: Size<Option<f32>>,
        available_space: Size<AvailableSpace>,
        run_mode: taffy::RunMode,
        layout_output: taffy::LayoutOutput,
    ) {
        self.node_from_id_mut(node_id).cache.store(
            known_dimensions,
            available_space,
            run_mode,
            layout_output,
        );
    }

    #[inline]
    fn cache_lookup(&self, node_id: NodeId, inputs: &taffy::tree::LayoutInput) -> taffy::CacheLookup {
        self.node_from_id(node_id).cache.lookup(inputs)
    }

    #[inline]
    fn cache_store_request(&mut self, node_id: NodeId, inputs: &taffy::tree::LayoutInput, output: taffy::LayoutOutput) {
        self.node_from_id_mut(node_id).cache.store_request(inputs, output)
    }

    #[inline]
    fn cache_clear(&mut self, node_id: NodeId) {
        self.node_from_id_mut(node_id).cache.clear();
    }
}

impl taffy::LayoutBlockContainer for BaseDocument {
    fn exports_first_line(&self, node: NodeId) -> bool {
        self.node_from_id(node).layout_parent.get().is_some_and(|id| {
            let parent = &self.nodes[id];
            // Only a text formatting context can forward the requested
            // last line directly. A table's first row is not its last line.
            if parent.flags.is_inline_root() && self.node_from_id(node).layout_children.borrow()
                .as_deref().is_some_and(|v| matches!(v, [child] if self.nodes[*child].flags.is_inline_root()))
            { return true; }
            parent.style.display == Display::Flex
                && matches!(parent.style.flex_direction, FlexDirection::Row | FlexDirection::RowReverse)
                && parent.layout_parent.get().is_some_and(|p| self.nodes[p].flags.is_inline_root())
        })
    }

    type BlockContainerStyle<'a>
        = &'a Style<Atom>
    where
        Self: 'a;

    type BlockItemStyle<'a>
        = &'a Style<Atom>
    where
        Self: 'a;

    fn get_block_container_style(&self, node_id: NodeId) -> Self::BlockContainerStyle<'_> {
        self.get_core_container_style(node_id)
    }

    fn get_block_child_style(&self, child_node_id: NodeId) -> Self::BlockItemStyle<'_> {
        self.get_core_container_style(child_node_id)
    }
}

impl taffy::LayoutFlexboxContainer for BaseDocument {
    fn intrinsic_row_shares(&self, node: NodeId) -> bool {
        // The sheet area is a LayoutUnit width. Split negative space
        // from the remaining balance in reverse order (Blink LineFlexer).
        if self.print_inline_size.is_some() { return true; }
        let n = self.node_from_id(node);
        n.style.size.width.is_auto() && n.primary_styles().is_some_and(|s| !s.writing_mode.is_vertical()
            && matches!(s.clone_width(), style::values::computed::Size::MinContent | style::values::computed::Size::MaxContent))
            || n.layout_children.borrow().as_ref().is_some_and(|ids| ids.iter().any(|&id| self.nodes[id].is_anonymous()))
    }

    fn is_empty_image(&self, child: NodeId) -> bool {
        self.node_from_id(child).element_data().is_some_and(|e|
            e.name.local == local_name!("img") && e.attr(local_name!("src")).is_none()
            && e.attr(local_name!("alt")).is_none() && e.attr(local_name!("height")).is_none())
    }
    fn is_vertical_item(&self, child: NodeId) -> bool {
        self.node_from_id(child).primary_styles().is_some_and(|s|s.writing_mode.is_vertical())
    }
    fn flex_basis_is_content(&self, child: NodeId) -> bool {
        self.node_from_id(child).primary_styles().is_some_and(|s|
            matches!(s.get_position().flex_basis, style::values::generics::flex::GenericFlexBasis::Content))
    }

    type FlexboxContainerStyle<'a>
        = &'a Style<Atom>
    where
        Self: 'a;

    type FlexboxItemStyle<'a>
        = &'a Style<Atom>
    where
        Self: 'a;

    fn get_flexbox_container_style(&self, node_id: NodeId) -> Self::FlexboxContainerStyle<'_> {
        self.get_core_container_style(node_id)
    }

    fn get_flexbox_child_style(&self, child_node_id: NodeId) -> Self::FlexboxItemStyle<'_> {
        self.get_core_container_style(child_node_id)
    }
}

// Skipping a measurement is only safe if nothing can tell afterwards. These
// contents qualify: text without boxes, empty boxes, and flex and grid
// containers of only those.
impl BaseDocument {
    /// Baseline probes can recurse into another baseline group. Reuse only
    /// intrinsically sized, auto-track groups. A text leaf needs its ordinary
    /// line layout and mixed tracks can resolve to a different width later.
    fn reusable_baseline_group(&self, id: usize) -> bool {
        let node = &self.nodes[id];
        let s = &node.style;
        if s.display != Display::Grid || s.align_items != Some(taffy::AlignItems::Baseline)
            || !s.size.width.is_auto() || !s.size.height.is_auto() || has_percentages(s)
            || s.aspect_ratio.is_some() || s.grid_template_columns.is_empty()
            || !s.grid_template_columns.iter().chain(s.grid_template_rows.iter()).all(|t|
                matches!(t, taffy::GridTemplateComponent::Single(track)
                    if track.min.is_auto() && track.max.is_auto()))
        {
            return false;
        }
        node.layout_children.borrow().iter().flatten().all(|&child| {
            let n = &self.nodes[child];
            !has_percentages(&n.style)
                && n.style.position != Position::Absolute
                && n.style.align_self.is_none_or(|a| a == taffy::AlignItems::Baseline)
                && (n.flags.is_inline_root() || n.style.display == Display::Grid)
        })
    }

    /// Blocks and tables place their children while they are measured, and
    /// justification changes how the text measures from then on.
    pub(crate) fn has_plain_content(&self, id: usize) -> bool {
        let node = &self.nodes[id];
        if node.flags.is_inline_root() {
            return !inline::is_justified(node)
                && node.element_data().and_then(|e| e.inline_layout_data.as_ref())
                    .is_some_and(|text| text.layout.inline_boxes().is_empty());
        }
        if node.layout_children.borrow().as_ref().is_none_or(|children| children.is_empty()) {
            return true;
        }
        matches!(node.style.display, Display::Flex | Display::Grid)
            && !node.element_data().is_some_and(|e| matches!(e.special_data, SpecialElementData::TableRoot(_)))
            && self.has_only_plain_items(id)
    }

    /// A baseline probe can also lay out descendants. Skip that work only
    /// for a self-contained group of text leaves on flexible tracks. Mixed
    /// tracks can feed intrinsic heights back into the column calculation,
    /// and an ancestor measuring our baseline needs the full line layout.
    fn plain_baseline_grid(&self, id: usize) -> bool {
        let node = &self.nodes[id];
        let columns = &node.style.grid_template_columns;
        node.style.display == Display::Grid
            && node.style.align_items == Some(taffy::AlignItems::Baseline)
            && !taffy::LayoutGridContainer::exports_grid_baseline(self, id.into())
            && !columns.is_empty()
            && columns.iter().all(|col| match col {
                taffy::GridTemplateComponent::Single(t) => t.min.is_auto() && t.max.is_fr(),
                taffy::GridTemplateComponent::Repeat(r) => r.tracks.iter()
                    .all(|t| t.min.is_auto() && t.max.is_fr()),
            })
    }

    fn has_only_plain_items(&self, id: usize) -> bool {
        let node = &self.nodes[id];
        let baseline = Some(taffy::AlignItems::Baseline);
        let aligned = node.style.align_items == baseline;
        if aligned && !self.plain_baseline_grid(id) {
            return false;
        }
        node.layout_children.borrow().iter().flatten().all(|&child| {
            let item = &self.nodes[child];
            let style = &item.style;
            let independent = if aligned {
                item.flags.is_inline_root()
                    && style.align_self.or(node.style.align_items) == baseline
                    && style.position != Position::Absolute
            } else {
                style.align_self != baseline
            };
            independent
                && (style.aspect_ratio.is_none() || style.item_is_replaced)
                && !has_percentages(style)
                && self.has_plain_content(child)
        })
    }
}

impl taffy::LayoutGridContainer for BaseDocument {
    fn has_plain_items(&self, node: NodeId) -> bool {
        self.has_only_plain_items(node.into())
    }
    fn grid_last_baseline(&self, node: NodeId) -> bool {
        self.node_from_id(node).primary_styles().is_some_and(|s|
            s.get_position().align_self.0.0 == style::values::specified::align::AlignFlags::LAST_BASELINE)
    }

    fn exports_grid_baseline(&self, node: NodeId) -> bool {
        let child = self.node_from_id(node);
        child.layout_parent.get().is_some_and(|p| {
            let parent = &self.nodes[p];
            parent.flags.is_inline_root() || (parent.style.display == taffy::Display::Grid &&
                child.style.align_self.or(parent.style.align_items) == Some(taffy::AlignItems::Baseline))
        })
    }

    type GridContainerStyle<'a>
        = &'a Style<Atom>
    where
        Self: 'a;

    type GridItemStyle<'a>
        = &'a Style<Atom>
    where
        Self: 'a;

    fn get_grid_container_style(&self, node_id: NodeId) -> Self::GridContainerStyle<'_> {
        self.get_core_container_style(node_id)
    }

    fn get_grid_child_style(&self, child_node_id: NodeId) -> Self::GridItemStyle<'_> {
        self.get_core_container_style(child_node_id)
    }
}

impl Node {
    /// Translations preserve the ancestor grid. Scaling and rotation
    /// instead map an already snapped subtree into the parent space.
    pub fn starts_local_grid(&self) -> bool {
        use style::values::generics::transform::GenericTransformOperation::*;
        self.primary_styles().is_some_and(|s| s.get_box().transform.0.iter().any(|op| match op {
            Translate(..) | TranslateX(_) | TranslateY(_) => false,
            Matrix(m) => m.a != 1.0 || m.b != 0.0 || m.c != 0.0 || m.d != 1.0,
            Scale(x,y) => *x != 1.0 || *y != 1.0,
            ScaleX(s) | ScaleY(s) => *s != 1.0,
            _ => true,
        }))
    }
}

impl RoundTree for BaseDocument {
    fn starts_local_grid(&self, node_id: NodeId) -> bool {
        self.node_from_id(node_id).starts_local_grid()
    }

    fn get_unrounded_layout(&self, node_id: NodeId) -> Layout {
        self.node_from_id(node_id).unrounded_layout
    }

    fn set_final_layout(&mut self, node_id: NodeId, layout: &Layout) {
        self.node_from_id_mut(node_id).final_layout = *layout;
    }
}

impl PrintTree for BaseDocument {
    fn get_debug_label(&self, node_id: NodeId) -> &'static str {
        let node = &self.node_from_id(node_id);
        let style = &node.style;

        match node.data {
            NodeData::Document => "DOCUMENT",
            // NodeData::Doctype { .. } => return "DOCTYPE",
            NodeData::Text { .. } => node.node_debug_str().leak(),
            NodeData::Comment => "COMMENT",
            NodeData::AnonymousBlock(_) => "ANONYMOUS BLOCK",
            NodeData::Element(_) => {
                let display = match style.display {
                    Display::Flex => match style.flex_direction {
                        FlexDirection::Row | FlexDirection::RowReverse => "FLEX ROW",
                        FlexDirection::Column | FlexDirection::ColumnReverse => "FLEX COL",
                    },
                    Display::Grid => "GRID",
                    Display::Block => "BLOCK",
                    Display::None => "NONE",
                };
                format!("{} ({})", node.node_debug_str(), display).leak()
            } // NodeData::ProcessingInstruction { .. } => return "PROCESSING INSTRUCTION",
        }
    }

    fn get_final_layout(&self, node_id: NodeId) -> Layout {
        self.node_from_id(node_id).final_layout
    }
}

// pub struct ChildIter<'a>(std::slice::Iter<'a, usize>);
// impl<'a> Iterator for ChildIter<'a> {
//     type Item = NodeId;
//     fn next(&mut self) -> Option<Self::Item> {
//         self.0.next().copied().map(NodeId::from)
//     }
// }

pub struct RefCellChildIter<'a> {
    items: Ref<'a, [usize]>,
    idx: usize,
}
impl<'a> RefCellChildIter<'a> {
    fn new(items: Ref<'a, [usize]>) -> RefCellChildIter<'a> {
        RefCellChildIter { items, idx: 0 }
    }
}

impl Iterator for RefCellChildIter<'_> {
    type Item = NodeId;
    fn next(&mut self) -> Option<Self::Item> {
        self.items.get(self.idx).map(|id| {
            self.idx += 1;
            NodeId::from(*id)
        })
    }
}
