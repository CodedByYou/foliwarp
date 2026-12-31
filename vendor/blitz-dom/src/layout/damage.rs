use crate::NON_INCREMENTAL;
use crate::node::NodeFlags;
use crate::{BaseDocument, net::ImageHandler, node::BackgroundImageData, util::ImageType};
use blitz_traits::net::Request;
use style::properties::ComputedValues;
#[cfg(not(feature = "headless-pdf"))]
use style::properties::generated::longhands::position::computed_value::T as Position;
use style::selector_parser::RestyleDamage;
use style::servo::url::ComputedUrl;
use style::values::generics::image::Image as StyloImage;
use style::values::specified::align::AlignFlags;
use style::values::specified::box_::DisplayInside;
use style::values::specified::box_::DisplayOutside;

pub(crate) const CONSTRUCT_BOX: RestyleDamage =
    RestyleDamage::from_bits_retain(0b_0000_0000_0001_0000);
pub(crate) const CONSTRUCT_FC: RestyleDamage =
    RestyleDamage::from_bits_retain(0b_0000_0000_0010_0000);
pub(crate) const CONSTRUCT_DESCENDENT: RestyleDamage =
    RestyleDamage::from_bits_retain(0b_0000_0000_0100_0000);

pub(crate) const ONLY_RELAYOUT: RestyleDamage =
    RestyleDamage::from_bits_retain(0b_0000_0000_0000_1000);

pub(crate) const ALL_DAMAGE: RestyleDamage =
    RestyleDamage::from_bits_retain(0b_0000_0000_0111_1111);

impl BaseDocument {
    #[cfg(feature = "incremental")]
    pub(crate) fn propagate_damage_flags(
        &mut self,
        node_id: usize,
        damage_from_parent: RestyleDamage,
    ) -> RestyleDamage {
        let Some(mut damage) = self.nodes[node_id].damage() else {
            return RestyleDamage::empty();
        };
        damage |= damage_from_parent;

        let damage_for_children = RestyleDamage::empty();
        let children = std::mem::take(&mut self.nodes[node_id].children);
        let layout_children = std::mem::take(self.nodes[node_id].layout_children.get_mut());
        let use_layout_children = self.nodes[node_id].should_traverse_layout_children();
        if use_layout_children {
            let layout_children = layout_children.as_ref().unwrap();
            for child in layout_children.iter() {
                damage |= self.propagate_damage_flags(*child, damage_for_children);
            }
        } else {
            for child in children.iter() {
                damage |= self.propagate_damage_flags(*child, damage_for_children);
            }
            if let Some(before_id) = self.nodes[node_id].before {
                damage |= self.propagate_damage_flags(before_id, damage_for_children);
            }
            if let Some(after_id) = self.nodes[node_id].after {
                damage |= self.propagate_damage_flags(after_id, damage_for_children);
            }
        }

        let node = &mut self.nodes[node_id];

        // Put children back
        node.children = children;
        *node.layout_children.get_mut() = layout_children;

        if damage.contains(CONSTRUCT_BOX) {
            damage.insert(RestyleDamage::RELAYOUT);
        }

        // Compute damage to propagate to parent
        let damage_for_parent = damage; // & RestyleDamage::RELAYOUT;

        // If the node or any of it's children have been mutated or their layout styles
        // have changed, then we should clear it's layout cache.
        if damage.intersects(ONLY_RELAYOUT | CONSTRUCT_BOX) {
            node.cache.clear();
            if let Some(inline_layout) = node
                .data
                .downcast_element_mut()
                .and_then(|el| el.inline_layout_data.as_mut())
            {
                inline_layout.content_widths = None;
            }
            damage.remove(ONLY_RELAYOUT);
        }

        // Store damage for current node
        node.set_damage(damage);

        // let _is_fc_root = node
        //     .primary_styles()
        //     .map(|s| is_fc_root(&s))
        //     .unwrap_or(false);

        // if damage.contains(CONSTRUCT_BOX) {
        //     // damage_for_parent.insert(CONSTRUCT_FC | CONSTRUCT_DESCENDENT);
        //     damage_for_parent.insert(CONSTRUCT_BOX);
        // }

        // if damage.contains(CONSTRUCT_FC) {
        //     damage_for_parent.insert(CONSTRUCT_DESCENDENT);
        //     // if !is_fc_root {
        //     damage_for_parent.insert(CONSTRUCT_FC);
        //     // }
        // }

        // Propagate damage to parent
        damage_for_parent
    }
}

// #[cfg(feature = "incremental")]
// fn is_fc_root(style: &ComputedValues) -> bool {
//     let display = style.clone_display();
//     let display_inside = display.inside();

//     match display_inside {
//         DisplayInside::Flow => {
//             // Depends on parent context
//             false
//         }

//         DisplayInside::None => true,
//         DisplayInside::FlowRoot => true,
//         DisplayInside::Flex => true,
//         DisplayInside::Grid => true,
//         DisplayInside::Table => true,
//         DisplayInside::TableCell => true,

//         DisplayInside::Contents => false,
//         DisplayInside::TableRowGroup => false,
//         DisplayInside::TableColumn => false,
//         DisplayInside::TableColumnGroup => false,
//         DisplayInside::TableHeaderGroup => false,
//         DisplayInside::TableFooterGroup => false,
//         DisplayInside::TableRow => false,
//     }
// }

pub(crate) fn compute_layout_damage(old: &ComputedValues, new: &ComputedValues) -> RestyleDamage {
    let box_tree_needs_rebuild = || {
        let old_box = old.get_box();
        let new_box = new.get_box();

        if old_box.display != new_box.display
            || old_box.float != new_box.float
            || old_box.position != new_box.position
        {
            return true;
        }

        if old.get_font() != new.get_font() {
            return true;
        }

        if new_box.display.outside() == DisplayOutside::Block
            && new_box.display.inside() == DisplayInside::Flow
        {
            let alignment_establishes_new_block_formatting_context = |style: &ComputedValues| {
                style.get_position().align_content.0.primary() != AlignFlags::NORMAL
            };

            let old_column = old.get_column();
            let new_column = new.get_column();
            if old_box.overflow_x.is_scrollable() != new_box.overflow_x.is_scrollable()
                || old_column.is_multicol() != new_column.is_multicol()
                || old_column.column_span != new_column.column_span
                || alignment_establishes_new_block_formatting_context(old)
                    != alignment_establishes_new_block_formatting_context(new)
            {
                return true;
            }
        }

        if old_box.display.is_list_item() {
            let old_list = old.get_list();
            let new_list = new.get_list();
            if old_list.list_style_position != new_list.list_style_position
                || old_list.list_style_image != new_list.list_style_image
                || (new_list.list_style_image == StyloImage::None
                    && old_list.list_style_type != new_list.list_style_type)
            {
                return true;
            }
        }

        if new.is_pseudo_style() && old.get_counters().content != new.get_counters().content {
            return true;
        }

        false
    };

    let text_shaping_needs_recollect = || {
        if old.clone_direction() != new.clone_direction()
            || old.clone_unicode_bidi() != new.clone_unicode_bidi()
        {
            return true;
        }

        let old_text = old.get_inherited_text();
        let new_text = new.get_inherited_text();
        if !std::ptr::eq(old_text, new_text)
            && (old_text.white_space_collapse != new_text.white_space_collapse
                || old_text.text_transform != new_text.text_transform
                || old_text.word_break != new_text.word_break
                || old_text.overflow_wrap != new_text.overflow_wrap
                || old_text.letter_spacing != new_text.letter_spacing
                || old_text.word_spacing != new_text.word_spacing
                || old_text.text_rendering != new_text.text_rendering)
        {
            return true;
        }

        false
    };

    #[allow(
        clippy::if_same_then_else,
        reason = "these branches will soon be different"
    )]
    if box_tree_needs_rebuild() {
        ALL_DAMAGE
    } else if text_shaping_needs_recollect() {
        ALL_DAMAGE
    } else {
        // This element needs to be laid out again, but does not have any damage to
        // its box. In the future, we will distinguish between types of damage to the
        // fragment as well.
        RestyleDamage::RELAYOUT
    }
}

impl BaseDocument {
    pub(crate) fn invalidate_inline_contexts(&mut self) {
        let scale = self.viewport.scale();

        let font_ctx = &self.font_ctx;
        let layout_ctx = &mut self.layout_ctx;

        for (_, node) in self.nodes.iter_mut() {
            if !(node.flags.contains(NodeFlags::IS_IN_DOCUMENT)) {
                continue;
            }
            let Some(element) = node.data.downcast_element_mut() else {
                continue;
            };

            if element.inline_layout_data.is_some() {
                node.insert_damage(ALL_DAMAGE);
            } else if let Some(input) = element.text_input_data_mut() {
                input.editor.set_scale(scale);
                let mut font_ctx = font_ctx.lock().unwrap();
                input.editor.refresh_layout(&mut font_ctx, layout_ctx);
                node.insert_damage(ONLY_RELAYOUT);
            }
        }
    }

    /// Walk the whole tree, converting styles to layout
    pub fn flush_styles_to_layout(&mut self, node_id: usize) {
        self.flush_subtree(node_id, &mut Vec::new());
    }

    fn flush_subtree(&mut self, node_id: usize, cells: &mut Vec<std::sync::Arc<taffy::Style<style::Atom>>>) {
        let doc_id = self.id();

        // Parent context is invariant across the checks for this node.
        // Only borrow computed styles for the two flex cases needing them.
        let parent = self.nodes[node_id].parent.map(|p| &self.nodes[p]);
        let flex = parent.filter(|p| p.style.display == taffy::Display::Flex);
        let grid = parent.filter(|p| p.style.display == taffy::Display::Grid);
        let ordinary_parent = grid.is_none() && flex.is_none();
        let grid_child = grid.is_some();
        let grid_axes = grid.and_then(|p| {
            let css = p.primary_styles()?;
            Some((css.writing_mode.is_vertical(), !css.writing_mode.is_vertical_lr(),
                css.clone_direction() == style::computed_values::direction::T::Rtl,
                css.get_position().justify_items.computed.0))
        });
        let stretch_grid = grid.is_some_and(|p| p.style.justify_items == Some(taffy::AlignItems::Stretch));
        let centered_block = parent.is_some_and(|p| p.style.display == taffy::Display::Block
            && p.style.justify_items == Some(taffy::AlignItems::Center));
        let baseline = flex.filter(|p| p.style.align_items == Some(taffy::AlignItems::Baseline));
        let absolute_baseline = baseline.and_then(|p| {
            let last = p.primary_styles()?.get_position().align_items.0 == style::values::specified::align::AlignFlags::LAST_BASELINE;
            Some(if last { taffy::AlignItems::End } else { taffy::AlignItems::Start })
        });
        let vertical = flex.filter(|p| matches!(p.style.flex_direction, taffy::FlexDirection::Column | taffy::FlexDirection::ColumnReverse));
        let flex_column = vertical.is_some();
        let column = vertical.is_some_and(|p| p.style.size.height.is_auto());
        let baseline_column = column && baseline.is_some();
        let rtl_column = vertical.is_some_and(|p|
            matches!(p.style.align_items, None | Some(taffy::AlignItems::Stretch))
                && p.primary_styles().is_some_and(|s| s.clone_direction() ==
                    style::properties::longhands::direction::computed_value::T::Rtl));
        let display = {
            let node = self.nodes.get_mut(node_id).unwrap();
            let _damage = node.damage().unwrap_or(ALL_DAMAGE);
            let stylo_element_data = node.stylo_element_data.borrow();
            let primary_styles = stylo_element_data
                .as_ref()
                .and_then(|data| data.styles.get_primary());

            let Some(style) = primary_styles else {
                return;
            };

            // if damage.intersects(RestyleDamage::RELAYOUT | CONSTRUCT_BOX) {
            let mut lowered = stylo_taffy::to_taffy_style(style);
            #[cfg(feature = "headless-pdf")]
            if matches!(node.element_data().and_then(|el| el.image_data()),
                Some(crate::node::ImageData::Intrinsic { .. }))
                || node.element_data().is_some_and(|el| el.name.local.as_ref() == "svg")
            {
                lowered.item_is_replaced = true;
            }
            use style::values::computed::Size as CssSize;
            // Apply paired presentational dimensions before block stretch.
            // An unspecified CSS axis still uses its own HTML hint.
            if ordinary_parent && style.get_box().display.outside() == DisplayOutside::Block
                && let Some(e) = node.element_data().filter(|e| e.name.local.as_ref() == "img")
                && (e.attr(markup5ever::local_name!("src")).is_none() ||
                    (matches!(style.clone_width(), CssSize::Auto) && matches!(style.clone_height(), CssSize::Auto)))
                && let Some(w) = e.attr(markup5ever::local_name!("width")).and_then(|s| s.parse::<u32>().ok())
                && let Some(h) = e.attr(markup5ever::local_name!("height")).and_then(|s| s.parse::<u32>().ok())
            {
                if matches!(style.clone_width(), CssSize::Auto) {
                    lowered.size.width = taffy::style_helpers::length(w as f32);
                }
                if matches!(style.clone_height(), CssSize::Auto) {
                    lowered.size.height = taffy::style_helpers::length(h as f32);
                }
            }
            // Stylo's intrinsic block constraints become AUTO in Taffy.
            // For width-independent text we can resolve them from shaping
            // before the parent reads its child's min/max contribution.
            use style::values::computed::length::MaxSize;
            let pos = style.get_position();
            let min = matches!(pos.min_height, CssSize::MinContent | CssSize::MaxContent | CssSize::FitContent);
            let max = matches!(pos.max_height, MaxSize::MinContent | MaxSize::MaxContent | MaxSize::FitContent);
            if (min || max) && !style.writing_mode.is_vertical() && lowered.aspect_ratio.is_none()
                && node.flags.is_inline_root()
                && let Some(text) = node.data.downcast_element_mut().and_then(|e| e.inline_layout_data.as_mut())
                && !text.text.is_empty() && text.layout.inline_boxes().is_empty()
            {
                let widths = text.content_widths();
                if widths.min == widths.max || style.clone_text_wrap_mode() == style::computed_values::text_wrap_mode::T::Nowrap {
                    let h = text.layout.measure_lines(f32::INFINITY, false).0 / self.viewport.scale();
                    let mut extent = Some(h);
                    if lowered.box_sizing == taffy::BoxSizing::BorderBox {
                        use taffy::MaybeResolve as _;
                        let s = &lowered;
                        for edge in [s.padding.top, s.padding.bottom, s.border.top, s.border.bottom] {
                            extent = extent.zip(edge.maybe_resolve(None, super::resolve_calc_value)).map(|(v, e)| v + e);
                        }
                    }
                    if let Some(v) = extent {
                        if min { lowered.min_size.height = taffy::style_helpers::length(v); }
                        if max { lowered.max_size.height = taffy::style_helpers::length(v); }
                    }
                }
            }
            let grid = lowered.display == taffy::Display::Grid;
            // Taffy lays out physical columns and rows. Exchange the logical
            // grid axes once, leaving physical CSS sizes and padding alone.
            if grid && style.writing_mode.is_vertical() {
                use std::mem::swap;
                use taffy::GridAutoFlow::*;
                let s = &mut lowered;
                swap(&mut s.grid_template_rows,&mut s.grid_template_columns);
                swap(&mut s.grid_template_row_names,&mut s.grid_template_column_names);
                swap(&mut s.grid_auto_rows,&mut s.grid_auto_columns);
                swap(&mut s.gap.width,&mut s.gap.height);
                swap(&mut s.justify_items,&mut s.align_items);
                swap(&mut s.justify_content,&mut s.align_content);
                for area in &mut s.grid_template_areas {
                    swap(&mut area.row_start,&mut area.column_start);
                    swap(&mut area.row_end,&mut area.column_end);
                }
                s.grid_auto_flow = match s.grid_auto_flow {
                    Row => Column, Column => Row, RowDense => ColumnDense, ColumnDense => RowDense,
                };
            }
            if let Some((vertical,rl,rtl,default_justify)) = grid_axes {
                use style::values::specified::align::AlignFlags as F;
                use taffy::AlignItems::{Start,End,Stretch};
                let s = &mut lowered;
                let flags = style.get_position().justify_self.0.0.value();
                let flags = if flags == F::AUTO {default_justify.value()} else {flags};
                let self_rtl = style.clone_direction() == style::computed_values::direction::T::Rtl;
                let reverse = match flags {
                    F::LEFT | F::RIGHT => false,
                    F::SELF_START | F::SELF_END => self_rtl,
                    _ => rtl,
                };
                let flip = |v| match v {
                    Some(Start | AlignItems::FlexStart) => Some(End),
                    Some(End | AlignItems::FlexEnd) => Some(Start),
                    _ => v,
                };
                if reverse && s.position != taffy::Position::Absolute {
                    let justify = s.justify_self.or_else(|| stylo_taffy::convert::item_alignment(flags));
                    s.justify_self = match justify {
                        None | Some(Stretch) if !(if vertical {s.size.height} else {s.size.width}).is_auto() => Some(End),
                        _ => flip(justify),
                    };
                }
                if vertical {
                    std::mem::swap(&mut s.grid_row, &mut s.grid_column);
                    std::mem::swap(&mut s.align_self, &mut s.justify_self);
                    if rl {
                        s.justify_self = match s.justify_self {
                            None | Some(Stretch) if !s.size.width.is_auto() => Some(End),
                            v => flip(v),
                        };
                    }
                }
            }
            let width = style.clone_width();
            // An intrinsic physical width is not eligible for cross-axis stretch.
            if flex_column && style.writing_mode.is_vertical()
                && matches!(width, CssSize::MinContent | CssSize::MaxContent | CssSize::FitContent)
                && matches!(lowered.align_self, None | Some(AlignItems::Stretch))
            {
                lowered.align_self = Some(AlignItems::Start);
            }
            // With explicit inline stretch, height:min-content is measured
            // at the track width. Do not transfer it back into that track.
            if stretch_grid && lowered.aspect_ratio.is_some()
                && matches!(width, CssSize::Auto)
                && matches!(lowered.justify_self, None | Some(AlignItems::Stretch))
                && matches!(style.clone_height(), CssSize::MinContent)
            {
                lowered.aspect_ratio = None;
            }
            if lowered.aspect_ratio.is_some() {
                if centered_block && matches!(width, CssSize::Auto) && lowered.justify_self.is_none()
                    && lowered.margin.left == taffy::style_helpers::zero()
                    && lowered.margin.right == taffy::style_helpers::zero()
                {
                    lowered.justify_self = Some(AlignItems::Center);
                    lowered.margin.left = taffy::style_helpers::auto();
                    lowered.margin.right = taffy::style_helpers::auto();
                }
                // Intrinsic widths are definite for stretch eligibility even
                // though the converter represents them with Dimension::AUTO.
                if matches!(width, CssSize::MinContent | CssSize::MaxContent | CssSize::FitContent) {
                    if matches!(lowered.justify_self, None | Some(AlignItems::Stretch)) {
                        lowered.justify_self = Some(AlignItems::Start);
                    }
                    if column && matches!(lowered.align_self, None | Some(AlignItems::Stretch)) {
                        lowered.align_self = Some(AlignItems::Start);
                    }
                }
            }
            // Chrome print lays out auto-height grids in indefinite
            // column flex flow at their intrinsic track sum. A definite
            // height still constrains the grid and its overflow.
            if column && grid && matches!(style.clone_height(), CssSize::Auto)
                && lowered.flex_basis.is_auto() && lowered.min_size.height.is_auto()
                && !lowered.max_size.height.is_auto()
            {
                lowered.max_size.height = taffy::style_helpers::auto();
            }
            node.flags.set(NodeFlags::INLINE_MIN_CONTENT,
                matches!(width, CssSize::MinContent) && !style.writing_mode.is_vertical()
                && style.clone_direction() == style::computed_values::direction::T::Ltr);
            node.flags.set(NodeFlags::GRID_MAX_CONTENT, grid && matches!(width, CssSize::MaxContent));
            node.flags.set(NodeFlags::GRID_AUTO_RATIO,
                grid && lowered.aspect_ratio.is_some() && matches!(width, CssSize::Auto));
            use style::values::specified::box_::Float;
            let side = style.get_box().clone_float();
            node.flags.set(NodeFlags::AUTO_FLOAT, side.is_floating() && matches!(width, CssSize::Auto));
            node.flags.set(NodeFlags::FLOAT_LEFT, side == Float::Left);
            node.flags.set(NodeFlags::FLOAT_RIGHT, side == Float::Right);
            if matches!(lowered.display, taffy::Display::Flex | taffy::Display::Grid)
                && style.get_position().align_items.0 == style::values::specified::align::AlignFlags::LAST_BASELINE
            {
                // Column flex has a horizontal cross axis. The synthesized
                // last baseline falls back to the end of that axis.
                lowered.align_items = Some(if !grid && matches!(lowered.flex_direction, taffy::FlexDirection::Column | taffy::FlexDirection::ColumnReverse) {
                    taffy::AlignItems::End
                } else { taffy::AlignItems::Baseline });
            }
            if style.get_position().align_self.0.0 == style::values::specified::align::AlignFlags::LAST_BASELINE
                && grid_child && !style.writing_mode.is_vertical()
            {
                // A solitary last-baseline participant aligns at the row end.
                lowered.align_self = Some(taffy::AlignItems::End);
            }
            quantize_padding(&mut lowered.padding);
            if lowered.display == taffy::Display::Flex {
                // Blink converts each fixed gap to LayoutUnit before distributing
                // items. Keep percentages and calc expressions for resolution.
                let gap = &mut lowered.gap;
                quantize_length(&mut gap.width);
                quantize_length(&mut gap.height);
            }
            let width = lowered.size.width.into_raw();
            if width.tag() == taffy::CompactLength::LENGTH_TAG {
                lowered.size.width = taffy::style_helpers::length((width.value() * 64.0).trunc() / 64.0);
            }
            // Resolve the opposing absolute insets on the CSS layout grid
            // before distributing the remaining width among flex children.
            if lowered.position == taffy::Position::Absolute && lowered.align_self.is_none() {
                lowered.align_self = absolute_baseline;
            }
            if lowered.position == taffy::Position::Absolute && lowered.size.width.is_auto() {
                let inset = &mut lowered.inset;
                if !inset.left.is_auto() && !inset.right.is_auto() {
                    for edge in [&mut inset.left, &mut inset.right] {
                        let raw = edge.into_raw();
                        if raw.tag() == taffy::CompactLength::LENGTH_TAG {
                            *edge = taffy::style_helpers::length((raw.value() * 64.0).trunc() / 64.0);
                        }
                    }
                }
            }
            let margin = &mut lowered.margin;
            for edge in [&mut margin.top, &mut margin.bottom, &mut margin.left, &mut margin.right] {
                let raw = edge.into_raw();
                if raw.tag() == taffy::CompactLength::LENGTH_TAG {
                    *edge = taffy::style_helpers::length((raw.value() * 64.0).trunc() / 64.0);
                }
            }
            // Column flex cross-start is on the right in horizontal RTL.
            use style::properties::longhands::direction::computed_value::T as Direction;
            use taffy::{AlignItems, Display, FlexDirection};
            // Taffy rows follow physical x. Horizontal RTL reverses the
            // main axis, including row-reverse and each wrapped line.
            if lowered.display == Display::Flex && style.clone_direction() == Direction::Rtl {
                lowered.flex_direction = match lowered.flex_direction {
                    FlexDirection::Row => FlexDirection::RowReverse,
                    FlexDirection::RowReverse => FlexDirection::Row,
                    column => column,
                };
            }
            if lowered.display == Display::Flex
                && matches!(lowered.flex_direction, FlexDirection::Column | FlexDirection::ColumnReverse)
                && style.clone_direction() == Direction::Rtl
            {
                lowered.align_items = match lowered.align_items {
                    Some(AlignItems::Start | AlignItems::FlexStart) => Some(AlignItems::End),
                    Some(AlignItems::End | AlignItems::FlexEnd) => Some(AlignItems::Start),
                    other => other,
                };
            }
            if rtl_column && !lowered.size.width.is_auto()
                && matches!(lowered.align_self, None | Some(AlignItems::Stretch))
            {
                // A definite cross size makes stretch fall back to cross-start.
                lowered.align_self = Some(AlignItems::End);
            }
            if baseline_column && style.writing_mode.is_vertical() && !style.writing_mode.is_vertical_lr()
                && lowered.align_self.is_none() {
                lowered.align_self = Some(AlignItems::End);
            }
            let cell = cfg!(feature = "headless-pdf")
                && node.element_data().is_some_and(|el| el.name.local.as_ref() == "td");
            node.style.set(lowered, cell.then_some(cells));
            node.display_constructed_as = style.clone_display();
            // }

            // Flush background image from style to dedicated storage on the node
            // TODO: handle multiple background images
            if let Some(elem) = node.data.downcast_element_mut() {
                let style_bgs = &style.get_background().background_image.0;
                let elem_bgs = &mut elem.background_images;

                // No image slots are needed for the initial background.
                // Always process a change away from a loaded image.
                let len = if elem_bgs.is_empty() && style_bgs.len() == 1
                    && matches!(style_bgs[0], StyloImage::None)
                { 0 } else { style_bgs.len() };
                elem_bgs.resize_with(len, || None);

                for idx in 0..len {
                    let background_image = &style_bgs[idx];
                    let new_bg_image = match background_image {
                        StyloImage::Url(ComputedUrl::Valid(new_url)) => {
                            let old_bg_image = elem_bgs[idx].as_ref();
                            let old_bg_image_url = old_bg_image.map(|data| &data.url);
                            if old_bg_image_url.is_some_and(|old_url| **new_url == **old_url) {
                                break;
                            }

                            self.net_provider.fetch(
                                doc_id,
                                Request::get((**new_url).clone()),
                                Box::new(ImageHandler::new(node_id, ImageType::Background(idx))),
                            );

                            let bg_image_data = BackgroundImageData::new(new_url.clone());
                            Some(bg_image_data)
                        }
                        _ => None,
                    };

                    // Element will always exist due to resize_with above
                    elem_bgs[idx] = new_bg_image;
                }
            }

            // In non-incremental mode we unconditionally clear the Taffy cache.
            // In incremental mode this is handled as part of damage propagation.
            if NON_INCREMENTAL {
                node.cache.clear();
                if let Some(inline_layout) = node
                    .data
                    .downcast_element_mut()
                    .and_then(|el| el.inline_layout_data.as_mut())
                {
                    inline_layout.content_widths = None;
                }
            }

            node.style.display
        };

        // If the node has children, then take those children and...
        let children = self.nodes[node_id].layout_children.borrow_mut().take();
        if let Some(mut children) = children {
            // Recursively call flush_styles_to_layout on each child
            for child in children.iter() {
                self.flush_subtree(*child, cells);
            }

            // If the node is a Flexbox or Grid node then sort by css order property
            if matches!(display, taffy::Display::Flex | taffy::Display::Grid) {
                children.sort_by(|left, right| {
                    let left_node = self.nodes.get(*left).unwrap();
                    let right_node = self.nodes.get(*right).unwrap();
                    left_node.order().cmp(&right_node.order())
                });
            }

            // Put children back
            *self.nodes[node_id].layout_children.borrow_mut() = Some(children);

            // Sort paint_children in place
            #[cfg(not(feature = "headless-pdf"))]
            self.nodes[node_id]
                .paint_children
                .borrow_mut()
                .as_mut()
                .unwrap()
                .sort_by(|left, right| {
                    let left_node = self.nodes.get(*left).unwrap();
                    let right_node = self.nodes.get(*right).unwrap();
                    left_node
                        .z_index()
                        .cmp(&right_node.z_index())
                        .then_with(|| {
                            fn position_to_order(pos: Position) -> u8 {
                                match pos {
                                    Position::Static | Position::Relative | Position::Sticky => 0,
                                    Position::Absolute | Position::Fixed => 1,
                                }
                            }
                            let left_position = left_node
                                .primary_styles()
                                .map(|s| position_to_order(s.clone_position()))
                                .unwrap_or(0);
                            let right_position = right_node
                                .primary_styles()
                                .map(|s| position_to_order(s.clone_position()))
                                .unwrap_or(0);

                            left_position.cmp(&right_position)
                        })
                })
        }
    }
}

pub(super) fn quantize_padding(padding: &mut taffy::Rect<taffy::LengthPercentage>) {
    for edge in [&mut padding.left, &mut padding.right, &mut padding.top, &mut padding.bottom] {
        quantize_length(edge);
    }
}

fn quantize_length(edge: &mut taffy::LengthPercentage) {
    let raw = edge.into_raw();
    if raw.tag() == taffy::CompactLength::LENGTH_TAG {
        *edge = taffy::style_helpers::length((raw.value() * 64.0).trunc() / 64.0);
    }
}
