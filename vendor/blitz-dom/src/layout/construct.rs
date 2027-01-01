use core::str;
use std::sync::Arc;

use markup5ever::{QualName, local_name, ns};
use parley::{
    FontContext, InlineBox, LayoutContext, TreeBuilder, WhiteSpaceCollapse,
};
use slab::Slab;
use style::{
    data::ElementData as StyloElementData,
    selector_parser::RestyleDamage,
    shared_lock::StylesheetGuards,
    values::{
        computed::{Content, ContentItem, Display},
        specified::box_::{DisplayInside, DisplayOutside},
    },
};

use crate::{
    BaseDocument, ElementData, Node, NodeData,
    layout::damage::{CONSTRUCT_BOX, CONSTRUCT_DESCENDENT, CONSTRUCT_FC},
    node::{
        ListItemLayout, ListItemLayoutPosition, Marker, NodeFlags, NodeKind, SpecialElementData,
        TextBrush, TextLayout,
    },
    qual_name, stylo_to_parley,
};

use super::{damage::ALL_DAMAGE, list::collect_list_item_children, table::build_table_context};

const DUMMY_NAME: QualName = qual_name!("div", html);

#[derive(Clone)]
pub(crate) struct ConstructionTask {
    pub(crate) node_id: usize,
    pub(crate) data: ConstructionTaskData,
}

pub(crate) struct ConstructionTaskResult {
    pub(crate) node_id: usize,
    pub(crate) data: ConstructionTaskResultData,
}

#[derive(Clone)]
pub(crate) enum ConstructionTaskData {
    InlineLayout(Box<TextLayout>),
}

pub(crate) enum ConstructionTaskResultData {
    InlineLayout(Box<TextLayout>),
}

fn push_children_and_pseudos(layout_children: &mut Vec<usize>, node: &Node) {
    if let Some(before) = node.before {
        layout_children.push(before);
    }
    layout_children.extend_from_slice(&node.children);
    if let Some(after) = node.after {
        layout_children.push(after);
    }
}

/// Convert a relative line height to an absolute one
fn resolve_line_height(line_height: parley::LineHeight, font_size: f32) -> f32 {
    match line_height {
        parley::LineHeight::FontSizeRelative(relative) => relative * font_size,
        parley::LineHeight::Absolute(absolute) => absolute,
        parley::LineHeight::MetricsRelative(relative) => relative * font_size, //unreachable!(),
    }
}

pub(crate) fn collect_layout_children(
    doc: &mut BaseDocument,
    container_node_id: usize,
    layout_children: &mut Vec<usize>,
    anonymous_block_id: &mut Option<usize>,
) {
    // Reset construction flags
    // TODO: make incremental and only remove this if the element is no longer an inline root
    doc.nodes[container_node_id]
        .flags
        .reset_construction_flags();
    if let Some(element_data) = doc.nodes[container_node_id].element_data_mut() {
        element_data.take_inline_layout();
    }

    flush_pseudo_elements(doc, container_node_id);

    if let Some(el) = doc.nodes[container_node_id].data.downcast_element() {
        // Handle text inputs
        let tag_name = el.name.local.as_ref();
        // A closed menu exposes one option in the box tree. Do not
        // change the DOM or suppress siblings in a list box.
        if tag_name == "select" && el.attr(local_name!("multiple")).is_none()
            && matches!(el.attr(local_name!("size")), None | Some("0" | "1"))
        {
            let mut selected = None;
            for &id in &doc.nodes[container_node_id].children {
                let Some(option) = doc.nodes[id].element_data() else { continue };
                if option.name.local.as_ref() == "optgroup" {
                    selected = None;
                    break;
                }
                if option.name.local.as_ref() == "option"
                    && (selected.is_none() || option.attr(local_name!("selected")).is_some())
                {
                    selected = Some(id);
                }
            }
            if let Some(id) = selected {
                layout_children.push(id);
                return;
            }
        }
        if matches!(tag_name, "input" | "textarea") {
            let type_attr: Option<&str> = doc.nodes[container_node_id]
                .data
                .downcast_element()
                .and_then(|el| el.attr(local_name!("type")));
            if tag_name == "textarea" {
                create_text_editor(doc, container_node_id, true);
                return;
            } else if matches!(
                type_attr,
                None | Some("text" | "password" | "email" | "number" | "search" | "tel" | "url")
            ) {
                create_text_editor(doc, container_node_id, false);
                return;
            } else if matches!(type_attr, Some("checkbox" | "radio")) {
                create_checkbox_input(doc, container_node_id);
                return;
            }
        }

        #[cfg(feature = "svg")]
        if matches!(tag_name, "svg") {
            #[cfg(feature = "headless-pdf")]
            let responsive = [local_name!("width"), local_name!("height")].into_iter()
                .any(|name| el.attr(name).is_some_and(|s| s.ends_with('%')));
            let mut outer_html = String::new();
            #[cfg(feature = "headless-pdf")]
            let viewport = crate::svg_fonts::intrinsic_viewport(
                el.attr(local_name!("width")), el.attr(local_name!("height")), el.attr(local_name!("viewBox")),
            );
            #[cfg(not(feature = "headless-pdf"))]
            let viewport = None;
            doc.nodes[container_node_id].write_outer_with_viewport(&mut outer_html, viewport);

            // HACK: usvg fails to parse SVGs that don't have the SVG xmlns set. So inject it
            // if the generated source doesn't have it.
            if !outer_html.contains("xmlns") {
                outer_html =
                    outer_html.replace("<svg", "<svg xmlns=\"http://www.w3.org/2000/svg\"");
            }

            // Stylo has already matched the document's font rules. When
            // labels inherit the root face unchanged, usvg needs only the
            // font defaults and any SVG-specific paint declarations.
            #[cfg(feature = "headless-pdf")]
            let has_labels = outer_html.contains("<text");
            #[cfg(feature = "headless-pdf")]
            let mut styled_label = false;
            // Remove construction damage from subtree
            doc.iter_subtree_mut(container_node_id, |id: usize, doc: &mut BaseDocument| {
                #[cfg(feature = "headless-pdf")]
                if has_labels && !styled_label && doc.nodes[id].element_data().is_some_and(|e|
                    matches!(e.name.local.as_ref(), "text" | "tspan" | "textPath")) {
                    styled_label = match (doc.nodes[container_node_id].primary_styles(), doc.nodes[id].primary_styles()) {
                        (Some(root), Some(style)) => {
                            root.get_font() != style.get_font()
                                || root.clone_letter_spacing() != style.clone_letter_spacing()
                                || root.clone_word_spacing() != style.clone_word_spacing()
                                || root.clone_text_decoration_line() != style.clone_text_decoration_line()
                                || root.clone_color() != style.clone_color()
                                || root.clone_visibility() != style.clone_visibility()
                                || style.clone_display().is_none()
                        }
                        _ => true,
                    };
                }
                doc.nodes[id].remove_damage(CONSTRUCT_BOX | CONSTRUCT_DESCENDENT | CONSTRUCT_FC);
            });

            #[cfg(feature = "headless-pdf")]
            let image = {
                // A standalone SVG parser cannot see the computed family it
                // inherits from HTML. An explicit inner SVG family still wins.
                let family = doc.nodes[container_node_id].primary_styles().and_then(|style| {
                    use style::values::computed::font::SingleFontFamily;
                    match style.get_font().font_family.families.iter().next()? {
                        SingleFontFamily::FamilyName(name) => Some(name.name.to_string()),
                        _ => None,
                    }
                });
                let font_size = doc.nodes[container_node_id].primary_styles()
                    .map(|s| s.clone_font_size().used_size().px());
                // usvg parses an isolated subtree. Carry author rules for SVG
                // text only, leaving text-free icons on the zero-copy path.
                let mut css = String::new();
                if has_labels {
                    for &id in doc.nodes_to_stylesheet.keys() {
                        let node = &doc.nodes[id];
                        if node.element_data().is_some_and(|e| e.name.local == local_name!("style")) {
                            for &child in &node.children {
                                if let NodeData::Text(t) = &doc.nodes[child].data {
                                    let source = t.content.as_str();
                                    // Mixed stylesheets often contain a very large font
                                    // URL. Forward only parsed style rules to the SVG.
                                    if styled_label && source.contains("@font-face") {
                                        use style::shared_lock::ToCssWithGuard;
                                        use style::stylesheets::{CssRule, StylesheetInDocument};
                                        let sheet = &doc.nodes_to_stylesheet[&id].0;
                                        let guard = doc.guard.read();
                                        for rule in sheet.rules(&guard).iter() {
                                            if matches!(rule, CssRule::Style(_)) {
                                                let rule = rule.to_css_string(&guard);
                                                if css.len() + rule.len() <= 256 * 1024
                                                    && !rule.contains("url(") && !rule.contains("data:") {
                                                    css.push_str(&rule);
                                                    css.push('\n');
                                                }
                                            }
                                        }
                                        break;
                                    }
                                    if !styled_label && !source.contains("fill") && !source.contains("stroke")
                                        && !source.contains("text-anchor") && !source.contains("baseline-shift")
                                        && !source.contains("dominant-baseline") && !source.contains("writing-mode")
                                        && !source.contains("visibility")
                                    {
                                        continue;
                                    }
                                    if css.len() + source.len() <= 256 * 1024
                                        && !source.contains("data:") && !source.contains("url(") {
                                        css.push_str(source);
                                        css.push('\n');
                                    }
                                }
                            }
                        }
                    }
                }
                if responsive {
                    doc.svg_fonts.pending.push((container_node_id, family.clone(), font_size, css.clone()));
                }
                doc.svg_fonts.parse(outer_html.as_bytes(), family, font_size, css)
            };
            #[cfg(not(feature = "headless-pdf"))]
            let image = crate::util::parse_svg(outer_html.as_bytes());
            match image {
                Ok(svg) => {
                    doc.get_node_mut(container_node_id)
                        .unwrap()
                        .element_data_mut()
                        .unwrap()
                        .special_data = SpecialElementData::Image(Box::new(svg.into()));
                }
                Err(err) => {
                    // A zero-size definition container is common. Never dump
                    // the document or embedded images into host process logs.
                    static REPORT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
                    if *REPORT.get_or_init(|| std::env::var_os("FOLIWARP_PARSER_DIAGNOSTICS")
                        .as_deref() == Some(std::ffi::OsStr::new("1"))) {
                        eprintln!("Foliwarp: inline SVG {container_node_id} was skipped ({err})");
                    }
                }
            };
            return;
        }

        //Only ol tags have start and reversed attributes
        let (mut index, reversed) = if tag_name == "ol" {
            (
                el.attr_parsed(local_name!("start"))
                    .map(|start: usize| start - 1)
                    .unwrap_or(0),
                el.attr_parsed(local_name!("reversed")).unwrap_or(false),
            )
        } else {
            (1, false)
        };
        collect_list_item_children(doc, &mut index, reversed, container_node_id);
    }

    // Skip further construction if the node has no children or psuedo-children
    {
        let node = &doc.nodes[container_node_id];
        if node.children.is_empty() && node.before.is_none() && node.after.is_none() {
            return;
        }
    }

    let container_display = doc.nodes[container_node_id].display_style().unwrap_or(
        match doc.nodes[container_node_id].data.kind() {
            NodeKind::AnonymousBlock => Display::Block,
            _ => Display::Inline,
        },
    );

    // An isolated run of non-table children generates one anonymous cell.
    let inside = if container_display.inside() == DisplayInside::Table
        && doc.nodes[container_node_id].children.iter().all(|&id| {
            let d = doc.nodes[id].display_style().unwrap_or(Display::inline());
            matches!(d.outside(), DisplayOutside::Inline | DisplayOutside::Block)
                && matches!(d.inside(),DisplayInside::Flow | DisplayInside::FlowRoot)
        })
    {
        doc.nodes[container_node_id].style.display = taffy::Display::Block;
        DisplayInside::TableCell
    } else { container_display.inside() };

    match inside {
        DisplayInside::None => {}
        DisplayInside::Contents => {
            doc.nodes[container_node_id]
                .remove_damage(CONSTRUCT_BOX | CONSTRUCT_DESCENDENT | CONSTRUCT_FC);
            // Take children array from node to avoid borrow checker issues.
            let children = std::mem::take(&mut doc.nodes[container_node_id].children);

            for child_id in children.iter().copied() {
                collect_layout_children(doc, child_id, layout_children, anonymous_block_id)
            }

            // Put children array back
            doc.nodes[container_node_id].children = children;
        }
        DisplayInside::Flow | DisplayInside::FlowRoot | DisplayInside::TableCell => {
            // TODO: make "all_inline" detection work in the presence of display:contents nodes
            let mut all_block = true;
            let mut all_inline = true;
            let mut has_contents = false;
            for child in doc.nodes[container_node_id]
                .children
                .iter()
                .copied()
                .map(|child_id| &doc.nodes[child_id])
            {
                // Unwraps on Text and SVG nodes
                let display = inline_display(&doc.nodes[container_node_id], child);
                if matches!(display.inside(), DisplayInside::Contents) {
                    has_contents = true;
                } else {
                    match display.outside() {
                        DisplayOutside::None => {}
                        DisplayOutside::Block
                        | DisplayOutside::TableCaption
                        | DisplayOutside::InternalTable => all_inline = false,
                        DisplayOutside::Inline => {
                            all_block = false;

                            // We need the "complex" tree fixing when an inline contains a block
                            if child.is_or_contains_block() {
                                all_inline = false;
                            }
                        }
                    }
                }
            }

            // TODO: fix display:contents
            // Block generated counters on a sheet occupy a full-width
            // block. Centering a shrink-to-fit inline atom rounds twice.
            let owner = &doc.nodes[container_node_id];
            if doc.sheet_counters.is_some() && owner.children.is_empty()
                && owner.before.into_iter().chain(owner.after).any(|id| {
                    doc.nodes[id].primary_styles().is_some_and(|s| {
                        s.clone_display().outside() == DisplayOutside::Block
                            && matches!(&s.get_counters().content, Content::Items(data)
                                if data.items.iter().any(|x| matches!(x, ContentItem::Counter(..))))
                    })
                })
            {
                return push_children_and_pseudos(layout_children, owner);
            }
            if all_inline {
                let existing_layout = doc.nodes[container_node_id]
                    .element_data_mut()
                    .and_then(|el| el.inline_layout_data.take());
                let layout = existing_layout.unwrap_or_else(|| Box::new(TextLayout::new()));

                // Queue node for inline layout construction. Deferring construction of inline layouts to a
                // dedicated phase allows us to multithread the expensive text shaping step.
                doc.deferred_construction_nodes.push(ConstructionTask {
                    node_id: container_node_id,
                    data: ConstructionTaskData::InlineLayout(layout),
                });
                doc.nodes[container_node_id]
                    .flags
                    .insert(NodeFlags::IS_INLINE_ROOT);
                find_inline_layout_embedded_boxes(doc, container_node_id, layout_children);
                return;
            }

            // If the children are either all inline or all block then simply return the regular children
            // as the layout children
            if (all_block | all_inline) & !has_contents {
                return push_children_and_pseudos(layout_children, &doc.nodes[container_node_id]);
            }

            fn block_item_needs_wrap(
                child_node_kind: NodeKind,
                display_outside: DisplayOutside,
            ) -> bool {
                child_node_kind == NodeKind::Text || display_outside == DisplayOutside::Inline
            }
            collect_complex_layout_children(
                doc,
                container_node_id,
                layout_children,
                anonymous_block_id,
                false,
                block_item_needs_wrap,
            );
        }
        DisplayInside::Flex | DisplayInside::Grid => {
            let has_text_node_or_contents = doc.nodes[container_node_id]
                .children
                .iter()
                .copied()
                .map(|child_id| &doc.nodes[child_id])
                .any(|child| {
                    let display = child.display_style().unwrap_or(Display::inline());
                    let node_kind = child.data.kind();
                    display.inside() == DisplayInside::Contents || node_kind == NodeKind::Text
                });

            if !has_text_node_or_contents {
                return push_children_and_pseudos(layout_children, &doc.nodes[container_node_id]);
            }

            fn flex_or_grid_item_needs_wrap(
                child_node_kind: NodeKind,
                _display_outside: DisplayOutside,
            ) -> bool {
                child_node_kind == NodeKind::Text
            }
            collect_complex_layout_children(
                doc,
                container_node_id,
                layout_children,
                anonymous_block_id,
                true,
                flex_or_grid_item_needs_wrap,
            );
        }

        DisplayInside::Table => {
            let (table_context, tlayout_children) = build_table_context(doc, container_node_id);
            #[allow(clippy::arc_with_non_send_sync)]
            let data = SpecialElementData::TableRoot(Arc::new(table_context));
            doc.nodes[container_node_id]
                .flags
                .insert(NodeFlags::IS_TABLE_ROOT);
            doc.nodes[container_node_id]
                .data
                .downcast_element_mut()
                .unwrap()
                .special_data = data;
            if let Some(before) = doc.nodes[container_node_id].before {
                layout_children.push(before);
            }
            layout_children.extend_from_slice(&tlayout_children);
            if let Some(after) = doc.nodes[container_node_id].after {
                layout_children.push(after);
            }
        }

        _ => {
            push_children_and_pseudos(layout_children, &doc.nodes[container_node_id]);
        }
    }
}

fn sheet_counter_index(name: &str) -> Option<usize> {
    match name {
        "page" => Some(0),
        "pages" => Some(1),
        _ => None,
    }
}

impl BaseDocument {
    // Walk the styled DOM before anonymous blocks and table flattening
    // change traversal order. Resets live through following siblings and
    // end on leaving their parent. An increment affects the innermost scope.
    pub(crate) fn collect_sheet_counters(&mut self, root: usize) {
        let mut values = self.sheet_counters.take().unwrap();
        values.clear();
        let mut scopes = [vec![(usize::MAX, 0i32)], vec![(usize::MAX, 0i32)]];
        let mut pending = vec![(root, false)];
        while let Some((id, leaving)) = pending.pop() {
            if leaving {
                for stack in &mut scopes {
                    if stack.last().unwrap().0 == id { stack.pop(); }
                }
                continue;
            }
            let node = &self.nodes[id];
            let Some(css) = node.primary_styles() else { continue };
            if css.clone_display().outside() == style::values::specified::box_::DisplayOutside::None {
                continue;
            }
            let counters = css.get_counters();
            for pair in counters.counter_reset.iter() {
                if let Some(i) = sheet_counter_index(&pair.name.0) {
                    let parent = node.parent.unwrap_or(usize::MAX);
                    if scopes[i].last().unwrap().0 == parent { scopes[i].pop(); }
                    scopes[i].push((parent, pair.value));
                }
            }
            for pair in counters.counter_increment.iter() {
                if let Some(i) = sheet_counter_index(&pair.name.0) {
                    let n = &mut scopes[i].last_mut().unwrap().1;
                    *n = n.saturating_add(pair.value);
                }
            }
            if node.stylo_element_data.borrow().as_ref().is_some_and(|d|
                d.styles.pseudos.as_array().iter().take(2).any(Option::is_some)) {
                values.insert(id, [scopes[0].last().unwrap().1, scopes[1].last().unwrap().1]);
            }
            pending.push((id, true));
            pending.extend(node.children.iter().rev().map(|&id| (id, false)));
        }
        self.sheet_counters = Some(values);
    }
}

fn flush_pseudo_elements(doc: &mut BaseDocument, node_id: usize) {
    let (before_style, after_style, before_node_id, after_node_id) = {
        let node = &doc.nodes[node_id];

        let before_node_id = node.before;
        let after_node_id = node.after;

        // Note: yes these are kinda backwards
        let style_data = node.stylo_element_data.borrow();
        let before_style = style_data
            .as_ref()
            .and_then(|d| d.styles.pseudos.as_array()[1].clone());
        let after_style = style_data
            .as_ref()
            .and_then(|d| d.styles.pseudos.as_array()[0].clone());

        (before_style, after_style, before_node_id, after_node_id)
    };

    fn generated_text(content: &Content, pages: Option<[i32; 2]>) -> Option<std::borrow::Cow<'_, str>> {
        let Content::Items(data) = content else {return None;};
        let items = &data.items[..data.alt_start];
        if let Some(pages) = pages
            && items.iter().any(|i| matches!(i, ContentItem::Counter(..)))
            && items.iter().all(|i| match i {
                ContentItem::String(_) => true,
                ContentItem::Counter(name, style::computed_values::list_style_type::T::Decimal) =>
                    sheet_counter_index(&name.0).is_some(),
                _ => false,
            })
        {
            use std::fmt::Write;
            let mut text = String::new();
            for item in items {
                match item {
                    ContentItem::String(s) => text.push_str(s),
                    ContentItem::Counter(name, _) => {
                        write!(text, "{}", pages[sheet_counter_index(&name.0)?]).ok()?;
                    }
                    _ => return None,
                }
            }
            return Some(std::borrow::Cow::Owned(text));
        }
        let ContentItem::String(first) = items.first()? else {return None;};
        let mut text = std::borrow::Cow::Borrowed(&**first);
        for part in &items[1..] {
            let ContentItem::String(value) = part else {
                // Preserve the old single-literal fallback for mixed types.
                return Some(std::borrow::Cow::Borrowed(&**first));
            };
            text.to_mut().push_str(value);
        }
        Some(text)
    }

    let pages = doc.sheet_counters.as_ref().and_then(|m| m.get(&node_id)).copied();
    // Sync pseudo element
    // TODO: Make incremental
    for (idx, pe_style, pe_node_id) in [
        (1, before_style, before_node_id),
        (0, after_style, after_node_id),
    ] {
        // Delete psuedo element if it exists but shouldn't
        if let (Some(pe_node_id), None) = (pe_node_id, &pe_style) {
            doc.remove_and_drop_pe(pe_node_id);
            let node = &mut doc.nodes[node_id];
            node.set_pe_by_index(idx, None);
            node.insert_damage(ALL_DAMAGE);
        }

        // Create pseudo element if it should exist but doesn't
        if let (None, Some(pe_style)) = (pe_node_id, &pe_style) {
            let new_node_id = doc.create_node(NodeData::AnonymousBlock(ElementData::new(
                DUMMY_NAME,
                Vec::new(),
            )));
            doc.nodes[new_node_id].parent = Some(node_id);
            doc.nodes[new_node_id].layout_parent.set(Some(node_id));

            let content = &pe_style.as_ref().get_counters().content;
            if let Some(value) = generated_text(content, pages) {
                let text_node_id = doc.create_text_node(&value);
                doc.nodes[new_node_id].children.push(text_node_id);
            }

            let mut element_data = StyloElementData::default();
            element_data.styles.primary = Some(pe_style.clone());
            element_data.set_restyled();
            element_data.damage = RestyleDamage::all();
            *doc.nodes[new_node_id].stylo_element_data.borrow_mut() = Some(element_data);

            let node = &mut doc.nodes[node_id];
            node.set_pe_by_index(idx, Some(new_node_id));
            node.insert_damage(ALL_DAMAGE);
        }

        // Else: Update psuedo element
        if let (Some(pe_node_id), Some(pe_style)) = (pe_node_id, pe_style) {
            // A repagination can update the value of a generated counter
            // without changing whether the pseudo-element exists.
            if let Some(value) = generated_text(&pe_style.as_ref().get_counters().content, pages)
                && let [text_id] = doc.nodes[pe_node_id].children.as_slice()
            {
                let text_id = *text_id;
                if let NodeData::Text(text) = &mut doc.nodes[text_id].data
                    && text.content.as_str() != value.as_ref()
                {
                    text.content.clear();
                    text.content.push_str(&value);
                    doc.nodes[text_id].insert_damage(ALL_DAMAGE);
                    doc.nodes[pe_node_id].insert_damage(ALL_DAMAGE);
                    doc.nodes[node_id].insert_damage(ALL_DAMAGE);
                }
            }

            let mut node_styles = doc.nodes[pe_node_id].stylo_element_data.borrow_mut();
            let node_styles = &mut node_styles.as_mut().unwrap();
            node_styles.damage.insert(RestyleDamage::all());
            let primary_styles = &mut node_styles.styles.primary;

            if !std::ptr::eq(&**primary_styles.as_ref().unwrap(), &*pe_style) {
                *primary_styles = Some(pe_style);
                node_styles.set_restyled();
            }
        }
    }
}

// A BR generates a forced break in the anonymous row-flex text
// item. Its blockified computed display must not split that item.
fn text_break(node: &Node) -> bool {
    use style::properties::generated::longhands::position::computed_value::T as Position;
    node.element_data().is_some_and(|e| e.name.local == local_name!("br"))
        && node.primary_styles().is_some_and(|s| s.clone_display().inside() == DisplayInside::Flow
            && !matches!(s.clone_position(), Position::Absolute | Position::Fixed))
}

fn inline_display(parent: &Node, child: &Node) -> Display {
    if parent.is_anonymous() && text_break(child) { Display::inline() }
    else { child.display_style().unwrap_or(Display::inline()) }
}

/// Handles the cases where there are text nodes or inline nodes that need to be wrapped in an anonymous block node
fn collect_complex_layout_children(
    doc: &mut BaseDocument,
    container_node_id: usize,
    layout_children: &mut Vec<usize>,
    anonymous_block_id: &mut Option<usize>,
    hide_whitespace: bool,
    needs_wrap: impl Fn(NodeKind, DisplayOutside) -> bool,
) {
    fn block_is_only_whitespace(doc: &BaseDocument, node_id: usize) -> bool {
        for child_id in doc.nodes[node_id].children.iter().copied() {
            let child = &doc.nodes[child_id];
            if child
                .text_data()
                .is_none_or(|text_data| !text_data.content.chars().all(|c| c.is_ascii_whitespace()))
            {
                return false;
            }
        }

        true
    }

    doc.iter_children_and_pseudos_mut(container_node_id, |child_id, doc| {
        // Get node kind (text, element, comment, etc)
        let child_node_kind = doc.nodes[child_id].data.kind();

        // Get Display style. Default to inline because nodes without styles are probably text nodes
        let contains_block = doc.nodes[child_id].is_or_contains_block();
        let child_display = &doc.nodes[child_id]
            .display_style()
            .unwrap_or(Display::inline());
        let display_inside = child_display.inside();
        let display_outside = if contains_block {
            DisplayOutside::Block
        } else {
            child_display.outside()
        };

        let is_whitespace_node = match &doc.nodes[child_id].data {
            NodeData::Text(data) => data.content.chars().all(|c| c.is_ascii_whitespace()),
            _ => false,
        };

        // Skip comment nodes. Note that we do *not* skip `Display::None` nodes as they may need to be hidden.
        // Taffy knows how to deal with `Display::None` children.
        //
        // Also hide all-whitespace flexbox children as these should be ignored
        if child_node_kind == NodeKind::Comment || (hide_whitespace && is_whitespace_node) {
            // return;
        }
        // Recurse into `Display::Contents` nodes
        else if display_inside == DisplayInside::Contents {
            collect_layout_children(doc, child_id, layout_children, anonymous_block_id)
        }
        // Push nodes that need wrapping into the current "anonymous block container".
        // If there is not an open one then we create one.
        else if needs_wrap(child_node_kind, display_outside) || (hide_whitespace && text_break(&doc.nodes[child_id])
            && doc.nodes[container_node_id].primary_styles().is_some_and(|s|
                // For a multi-column grid a blockified BR would occupy
                // a separate cell and push the next word into a new row.
                // Leave the implicit single-track fragmentation path intact.
                (s.clone_display().inside() == DisplayInside::Grid
                    && stylo_taffy::to_taffy_style(&s).grid_template_columns.len() > 1)
                || (s.clone_display().inside() == DisplayInside::Flex
                    && matches!(s.clone_height(), style::values::computed::Size::Auto)
                    && matches!(s.clone_flex_direction(),
                        style::computed_values::flex_direction::T::Row | style::computed_values::flex_direction::T::RowReverse)))) {
            use style::selector_parser::PseudoElement;

            if anonymous_block_id.is_none() {
                const NAME: QualName = QualName {
                    prefix: None,
                    ns: ns!(html),
                    local: local_name!("div"),
                };
                let node_id =
                    doc.create_node(NodeData::AnonymousBlock(ElementData::new(NAME, Vec::new())));

                // Set style data
                let parent_style = doc.nodes[container_node_id].primary_styles().unwrap();
                let guards = StylesheetGuards {
                    author: &doc.guard.read(),
                    ua_or_user: &doc.ua_guard.read(),
                };
                let style = doc.stylist.style_for_anonymous::<&Node>(
                    &guards,
                    &PseudoElement::ServoAnonymousBox,
                    &parent_style,
                );
                let mut stylo_element_data = StyloElementData {
                    damage: ALL_DAMAGE,
                    ..Default::default()
                };
                drop(parent_style);

                stylo_element_data.styles.primary = Some(style);
                stylo_element_data.set_restyled();
                *doc.nodes[node_id].stylo_element_data.borrow_mut() = Some(stylo_element_data);
                doc.nodes[node_id].parent = Some(container_node_id);
                doc.nodes[node_id]
                    .layout_parent
                    .set(Some(container_node_id));

                layout_children.push(node_id);
                *anonymous_block_id = Some(node_id);
            }

            doc.nodes[anonymous_block_id.unwrap()]
                .children
                .push(child_id);
        }
        // Else push the child directly (and close any open "anonymous block container")
        else {
            // If anonymous block node only contains whitespace then delete it
            if let Some(anon_id) = *anonymous_block_id {
                if block_is_only_whitespace(doc, anon_id) {
                    layout_children.pop();
                    doc.nodes.remove(anon_id);
                    *anonymous_block_id = None;
                }
            }

            *anonymous_block_id = None;
            layout_children.push(child_id);
        }
    });

    // If anonymous block node only contains whitespace then delete it
    if let Some(anon_id) = *anonymous_block_id {
        if block_is_only_whitespace(doc, anon_id) {
            layout_children.pop();
            doc.nodes.remove(anon_id);
            *anonymous_block_id = None;
        }
    }
}

fn create_text_editor(doc: &mut BaseDocument, input_element_id: usize, is_multiline: bool) {
    let node = &mut doc.nodes[input_element_id];
    let parley_style = node
        .primary_styles()
        .as_ref()
        .map(|s| stylo_to_parley::style(node.id, s))
        .unwrap_or_default();

    #[cfg(feature = "headless-pdf")]
    {
        // The interactive editor is not part of the PDF display list. Shape
        // the initial value as ordinary selectable text for static output.
        let data = node.element_data().unwrap();
        let value = if is_multiline {
            node.text_content()
        } else if data.attr(local_name!("type")).is_some_and(|t| t.eq_ignore_ascii_case("password")) {
            "•".repeat(data.attr(local_name!("value")).unwrap_or_default().chars().count())
        } else {
            data.attr(local_name!("value")).unwrap_or_default().to_owned()
        };
        if !value.is_empty() {
            let mut layout = Box::new(TextLayout::new());
            let mut fonts = doc.font_ctx.lock().unwrap();
            let mut builder = doc.layout_ctx.tree_builder(&mut fonts,
                doc.viewport.scale_f64() as f32, true, &parley_style);
            builder.push_text(&value);
            layout.text = builder.build_into(&mut layout.layout);
            layout.layout.use_css_line_formation();
            layout.layout.break_all_lines(None);
            node.flags.insert(NodeFlags::IS_INLINE_ROOT);
            node.element_data_mut().unwrap().inline_layout_data = Some(layout);
        }
    }
    #[cfg(not(feature = "headless-pdf"))]
    if let Some(element) = node.data.downcast_element_mut()
        && !matches!(element.special_data, SpecialElementData::TextInput(_)) {
        let mut text_input_data = crate::node::TextInputData::new(is_multiline);
        let editor = &mut text_input_data.editor;

        editor.set_text(element.attr(local_name!("value")).unwrap_or(" "));
        editor.set_scale(doc.viewport.scale_f64() as f32);
        editor.set_width(None);

        let styles = editor.edit_styles();
        styles.insert(parley::StyleProperty::FontSize(parley_style.font_size));
        styles.insert(parley::StyleProperty::LineHeight(parley_style.line_height));
        styles.insert(parley::StyleProperty::Brush(parley_style.brush));

        editor.refresh_layout(&mut doc.font_ctx.lock().unwrap(), &mut doc.layout_ctx);

        element.special_data = SpecialElementData::TextInput(text_input_data);
    }
}

fn create_checkbox_input(doc: &mut BaseDocument, input_element_id: usize) {
    let node = &mut doc.nodes[input_element_id];

    let element = &mut node.data.downcast_element_mut().unwrap();
    if !matches!(element.special_data, SpecialElementData::CheckboxInput(_)) {
        let checked = element.has_attr(local_name!("checked"));
        element.special_data = SpecialElementData::CheckboxInput(checked);
    }
}

/// Find and return the "layout_children" (inline boxes) for an inline layout
/// without actually constructing the layout. This allows us to defer the expensive
/// construction of the Parley layout (which invokes text shaping) to a paralell phase.
pub(crate) fn find_inline_layout_embedded_boxes(
    doc: &mut BaseDocument,
    inline_context_root_node_id: usize,
    layout_children: &mut Vec<usize>,
) {
    flush_inline_pseudos_recursive(doc, inline_context_root_node_id);

    let root_node = &doc.nodes[inline_context_root_node_id];
    if let Some(before_id) = root_node.before {
        find_inline_layout_embedded_boxes_recursive(
            &doc.nodes,
            inline_context_root_node_id,
            before_id,
            layout_children,
        );
    }
    for child_id in root_node.children.iter().copied() {
        find_inline_layout_embedded_boxes_recursive(
            &doc.nodes,
            inline_context_root_node_id,
            child_id,
            layout_children,
        );
    }
    if let Some(after_id) = root_node.after {
        find_inline_layout_embedded_boxes_recursive(
            &doc.nodes,
            inline_context_root_node_id,
            after_id,
            layout_children,
        );
    }

    fn flush_inline_pseudos_recursive(doc: &mut BaseDocument, node_id: usize) {
        doc.iter_children_mut(node_id, |child_id, doc| {
            flush_pseudo_elements(doc, child_id);
            let display = doc.nodes[node_id]
                .display_style()
                .unwrap_or(Display::inline());
            let do_recurse = match (display.outside(), display.inside()) {
                (DisplayOutside::None, DisplayInside::Contents) => true,
                (DisplayOutside::Inline, DisplayInside::Flow) => true,
                (_, _) => false,
            };
            if do_recurse {
                flush_inline_pseudos_recursive(doc, child_id);
            }
        });
    }

    fn find_inline_layout_embedded_boxes_recursive(
        nodes: &Slab<Node>,
        parent_id: usize,
        node_id: usize,
        layout_children: &mut Vec<usize>,
    ) {
        let node = &nodes[node_id];

        // Set layout_parent for node.
        node.layout_parent.set(Some(parent_id));

        match &node.data {
            NodeData::Element(element_data) | NodeData::AnonymousBlock(element_data) => {
                // if the input type is hidden, hide it
                if *element_data.name.local == *"input" {
                    if let Some("hidden") = element_data.attr(local_name!("type")) {
                        return;
                    }
                }

                let display = inline_display(&nodes[parent_id], node);

                match (display.outside(), display.inside()) {
                    (DisplayOutside::None, DisplayInside::None) => {
                        node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
                    }
                    (DisplayOutside::None, DisplayInside::Contents) => {
                        for child_id in node.children.iter().copied() {
                            node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
                            find_inline_layout_embedded_boxes_recursive(
                                nodes,
                                parent_id,
                                child_id,
                                layout_children,
                            );
                        }
                    }
                    (DisplayOutside::Inline, DisplayInside::Flow) => {
                        let tag_name = &element_data.name.local;

                        if *tag_name == local_name!("img")
                            || *tag_name == local_name!("svg")
                            || *tag_name == local_name!("input")
                            || *tag_name == local_name!("textarea")
                            || *tag_name == local_name!("button")
                        {
                            layout_children.push(node_id);
                        } else if *tag_name == local_name!("br") {
                            node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
                        } else {
                            node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);

                            if let Some(before_id) = node.before {
                                find_inline_layout_embedded_boxes_recursive(
                                    nodes,
                                    node_id,
                                    before_id,
                                    layout_children,
                                );
                            }
                            for child_id in node.children.iter().copied() {
                                find_inline_layout_embedded_boxes_recursive(
                                    nodes,
                                    node_id,
                                    child_id,
                                    layout_children,
                                );
                            }
                            if let Some(after_id) = node.after {
                                find_inline_layout_embedded_boxes_recursive(
                                    nodes,
                                    node_id,
                                    after_id,
                                    layout_children,
                                );
                            }
                        }
                    }
                    // Inline box
                    (_, _) => {
                        layout_children.push(node_id);
                    }
                };
            }
            NodeData::Comment | NodeData::Text(_) => {
                node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
            }
            NodeData::Document => unreachable!(),
        }
    }
}

// A chain of ordinary, non-replaced inline boxes with fixed padding.
// Resolve only fixed horizontal edges. Relative lengths and negative
// margins require the containing block or signed line contributions.
pub fn inline_insets(css: &style::properties::ComputedValues) -> Option<(f32,f32)> {
    use stylo_taffy::convert::{margin, length_percentage, position};
    if position(css.clone_position()) == taffy::Position::Absolute { return None; }
    let pad = css.get_padding();
    let bd = css.get_border();
    let m = css.get_margin();
    let edge = |p:taffy::LengthPercentage, b:f32, m:taffy::LengthPercentageAuto| {
        let (p,m) = (p.into_raw(),m.into_raw());
        if p.tag() != taffy::CompactLength::LENGTH_TAG
            || m.tag() != taffy::CompactLength::LENGTH_TAG || m.value() < 0. { return None; }
        Some(p.value()+b+m.value())
    };
    Some((edge(length_percentage(&pad.padding_left.0),bd.border_left_width.to_f32_px(),margin(&m.margin_left))?,
          edge(length_percentage(&pad.padding_right.0),bd.border_right_width.to_f32_px(),margin(&m.margin_right))?))
}

// Reject generated content, positioned boxes and percentage-dependent edges.
fn empty_inline_width(mut id: usize, nodes: &Slab<Node>) -> Option<f32> {
    let mut width = 0.;
    loop {
        let n = &nodes[id];
        if n.children.len() > 1 || n.children.first().is_some_and(|&id| nodes[id].text_data().is_some()) {
            return None;
        }
        let e = n.element_data()?;
        if n.before.is_some() || n.after.is_some() || n.is_anonymous()
            || matches!(e.name.local.as_ref(), "img"|"br"|"svg"|"input"|"textarea"|"button"|"canvas"|"iframe"|"object"|"video")
        { return None; }
        let d = n.display_style()?;
        if d.outside() != DisplayOutside::Inline || d.inside() != DisplayInside::Flow { return None; }
        let css = n.primary_styles()?;
        if css.writing_mode.is_vertical() { return None; }
        let (open,close) = inline_insets(&css)?;
        width += open + close;
        match n.children.as_slice() {
            [] => return Some(width),
            [child] => id = *child,
            _ => return None,
        }
    }
}

// Empty inline edges before the first hard break still consume
// alignment space, even though no following glyph uses their advance.
pub(super) fn terminal_insets(n: &Node, nodes: &Slab<Node>) -> Option<f32> {
    let (&first,rest) = n.children.split_first()?;
    let t = &nodes[first].text_data()?.content;
    if t.trim().is_empty() || !t.is_ascii() || n.before.is_some() || n.after.is_some() {return None;}
    let mut width = 0.;
    for &id in rest {
        let span = &nodes[id];
        if let Some(text) = span.text_data() {
            if !text.content.trim().is_empty() {return None;}
            continue;
        }
        if span.element_data()?.name.local == local_name!("br") {break;}
        if let [child] = span.children.as_slice()
            && nodes[*child].text_data().is_some_and(|t|t.content.trim().is_empty())
            && span.before.is_none() && span.after.is_none()
            && span.display_style().is_some_and(|d|d.outside()==DisplayOutside::Inline && d.inside()==DisplayInside::Flow)
        {
            let css = span.primary_styles()?;
            if css.writing_mode.is_vertical() || !matches!(stylo_to_parley::white_space_collapse(
                css.get_inherited_text().white_space_collapse),WhiteSpaceCollapse::Collapse) {return None;}
            let (l,r) = inline_insets(&css)?;
            width += l+r;
        } else {
            width += empty_inline_width(id,nodes)?;
        }
    }
    (width > 0.).then_some(width)
}

// Only store unbroken text. Line breaking, alignment and paint still
// belong to each individual node and its actual available width.
// The lifetime is one inline construction pass over a single font context.
#[derive(Default)]
pub(crate) struct PlainRuns {
    strut: Option<(parley::TextStyle<'static, TextBrush>, f32, f32, f32)>,
    // A first occurrence only sets a bit. Unique IDs and prices must not
    // crowd repeated labels out of the bounded shape cache. Collisions
    // can only change admission, never equivalence.
    initial: [u64; 8],
    numeric: Vec<Box<NumericLeaf>>,
    candidates: Option<Box<[u64; 32]>>,
    seen: Vec<u64>,
    runs: std::collections::HashMap<String,
    (parley::TextStyle<'static,TextBrush>,Option<bool>,TextLayout)>,
}

// Each entry contains the last real shape for an ASCII numeric pattern.
// Bounded to this construction pass. A new style, fallback or adjusted pair
// goes through the ordinary shaper before it can contribute any advances.
struct NumericLeaf {
    pattern: [u8; 32],
    style: parley::TextStyle<'static, TextBrush>,
    text: String,
    layout: parley::Layout<TextBrush>,
    digits: Option<parley::Digits>,
}

fn number_pattern(text: &str) -> Option<[u8; 32]> {
    if text.len() > 32 || !text.bytes().all(|b| b.is_ascii_graphic())
        || !text.bytes().any(|b| b.is_ascii_digit()) { return None }
    let mut pattern = [0; 32];
    for (slot, b) in pattern.iter_mut().zip(text.bytes()) {
        *slot = if b.is_ascii_digit() { b'0' } else { b };
    }
    Some(pattern)
}

impl PlainRuns {
    // Compact batches have all their leaves available before shaping. Two
    // passes over a small presence filter avoid copying a unique run while
    // still allowing a label's second occurrence to reuse the first one.
    // A collision can only admit an extra key. Text and style comparisons
    // still decide reuse. Large batches keep their online admission policy.
    pub(crate) fn prepare<'a>(&mut self, leaves: impl Iterator<Item = &'a str>) {
        use std::hash::BuildHasher;
        let mut seen = [0u64; 32];
        let mut candidates = Box::new([0u64; 32]);
        for value in leaves.filter(|v| !v.is_empty() && v.len() <= 256) {
            let hash = self.runs.hasher().hash_one(value) as usize;
            let index = (hash >> 6) & 31;
            let mask = 1u64 << (hash & 63);
            candidates[index] |= seen[index] & mask;
            seen[index] |= mask;
        }
        self.candidates = Some(candidates);
    }

    fn may_repeat(&self, value: &str) -> bool {
        use std::hash::BuildHasher;
        let Some(bits) = &self.candidates else { return true };
        let hash = self.runs.hasher().hash_one(value) as usize;
        bits[(hash >> 6) & 31] & (1u64 << (hash & 63)) != 0
    }
}

pub(crate) fn build_inline_layout_into(
    nodes: &Slab<Node>,
    layout_ctx: &mut LayoutContext<TextBrush>,
    font_ctx: &mut FontContext,
    text_layout: &mut TextLayout,
    scale: f32,
    inline_context_root_node_id: usize,
    mut plain: Option<&mut PlainRuns>,
    // The generated digits were replaced and are ahead of the computed style.
    replaced_digits: bool,
    sheets: Option<&std::collections::HashMap<usize, [i32; 2]>>,
) {
    // Get the inline context's root node's text styles
    let root_node = &nodes[inline_context_root_node_id];
    let root_node_style = root_node.primary_styles().or_else(|| {
        root_node
            .parent
            .and_then(|parent_id| nodes[parent_id].primary_styles())
    });

    let parley_style = root_node_style
        .as_ref()
        .map(|s| stylo_to_parley::style(inline_context_root_node_id, s))
        .unwrap_or_default();

    let root_line_height = resolve_line_height(parley_style.line_height, parley_style.font_size);

    // Create a parley tree builder
    let direction = root_node_style.as_ref().and_then(|s| {
        use style::properties::longhands::unicode_bidi::computed_value::T as UnicodeBidi;
        if s.get_text().clone_unicode_bidi() == UnicodeBidi::Plaintext {
            None
        } else {
            Some(s.clone_direction() == style::computed_values::direction::T::Rtl)
        }
    });

    // Set whitespace collapsing mode
    // Inline construction precedes lowering of the root's Taffy style.
    let min_content = root_node_style.as_ref().is_some_and(|s|
        matches!(s.clone_width(),style::values::computed::Size::MinContent)
        && !s.writing_mode.is_vertical() && s.clone_direction()==style::computed_values::direction::T::Ltr);
    let collapse_mode = root_node_style
        .as_ref()
        .map(|s| s.get_inherited_text().white_space_collapse)
        .map(stylo_to_parley::white_space_collapse)
        .unwrap_or(WhiteSpaceCollapse::Collapse);
    let key = if plain.is_some() && matches!(collapse_mode,WhiteSpaceCollapse::Collapse)
        && root_node.before.is_none() && root_node.after.is_none()
        && root_node.element_data().is_some_and(|e|e.list_item_data.is_none())
        && let [child] = root_node.children.as_slice()
        && let Some(text) = nodes[*child].text_data()
        && !text.content.is_empty() && text.content.len() <= 256
        && root_node_style.as_ref().is_some_and(|s|matches!(s.get_inherited_text().text_transform.case(),style::values::specified::text::TextTransformCase::None))
    {
        Some(text.content.as_str())
    } else { None };
    let numeric = key.and_then(|text| {
        if direction != Some(false) || min_content || parley_style.letter_spacing != 0.
            || plain.as_ref()?.candidates.is_none()
            || root_node.element_data()?.name.local != local_name!("td")
            || !matches!(&parley_style.font_features, parley::FontSettings::List(v) if v.is_empty())
            || !matches!(&parley_style.font_variations, parley::FontSettings::List(v) if v.is_empty())
        { return None; }
        Some((number_pattern(text)?, text))
    });
    let key = key.filter(|value| plain.as_ref().is_some_and(|cache| cache.may_repeat(value)));
    if let Some(key) = key && let Some((saved,dir,run)) = plain.as_deref_mut().and_then(|m|m.runs.get_mut(key)) {
        // Brush IDs select decoration and color after shaping. Rebind the
        // copied run to this node, and compare every shaping input.
        saved.brush = parley_style.brush;
        if *dir == direction && *saved == parley_style {
            *text_layout = run.clone();
            text_layout.layout.set_plain_brush(parley_style.brush);
            return;
        }
    }
    if let Some((pattern, text)) = numeric
        && let Some(leaf) = plain.as_deref_mut().and_then(|cache|
            cache.numeric.iter_mut().find(|leaf| leaf.pattern == pattern))
    {
        leaf.style.brush = parley_style.brush;
        if leaf.style == parley_style && let Some(digits) = leaf.digits.as_mut()
            && digits.substitute_leaf(&leaf.text, text, &mut leaf.layout)
        {
            // Advance the template together with the glyphs.
            leaf.text.clear();
            leaf.text.push_str(text);
            text_layout.text.clone_from(&leaf.text);
            text_layout.layout = leaf.layout.clone();
            text_layout.layout.set_plain_brush(parley_style.brush);
            return;
        }
    }
    let mut builder = layout_ctx.tree_builder(font_ctx, scale, true, &parley_style);
    builder.set_base_direction(direction);
    builder.set_white_space_mode(collapse_mode);

    // Render position-inside list items
    if let Some(ListItemLayout {
        marker,
        position: ListItemLayoutPosition::Inside,
    }) = root_node
        .element_data()
        .and_then(|el| el.list_item_data.as_deref())
    {
        match marker {
            Marker::Char(char) => builder.push_text(&format!("{char} ")),
            Marker::String(str) => builder.push_text(str),
        }
    };

    let mut shifts = None;
    if let Some(before_id) = root_node.before {
        build_inline_layout_recursive(
            &mut builder,
            nodes,
            inline_context_root_node_id,
            before_id,
            collapse_mode,
            root_line_height, (parley_style.font_size, 0.), &mut shifts,
        );
    }
    // A closed empty inline is absent from the glyph stream. Record its
    // horizontal inset at the builder's post-collapse byte offset. Apply
    // it only if further content actually follows on this logical line.
    let mut edges = Vec::new();
    let padded = direction == Some(false) && root_node_style.as_ref().is_some_and(|s| !s.writing_mode.is_vertical()) && matches!(collapse_mode, WhiteSpaceCollapse::Collapse)
        && root_node.children.iter().any(|&i| !nodes[i].children.is_empty())
        && padded_runs(root_node,nodes);
    // Follow successive terminal inline runs up to the edge of an atom.
    // Carry opening edges on the prefix runs. All close edges belong to
    // the last run, followed by one collapsed separator, if present.
    let mut nested = Vec::new();
    let mut separator = false;
    if !padded && direction == Some(false)
        && matches!(collapse_mode, WhiteSpaceCollapse::Collapse)
        && let [..,outer,image] = root_node.children.as_slice()
        && nodes[*image].element_data().is_some_and(|e| e.name.local == local_name!("img"))
        && nodes[*outer].children.len() > 1
    {
        let mut id = *outer;
        let mut close = 0.;
        loop {
            let span = &nodes[id];
            let Some(css) = span.primary_styles() else { break };
            if span.before.is_some() || span.after.is_some() || css.writing_mode.is_vertical()
                || css.clone_direction() != style::computed_values::direction::T::Ltr
                || !span.display_style().is_some_and(|d|d.outside()==DisplayOutside::Inline && d.inside()==DisplayInside::Flow)
                || !matches!(stylo_to_parley::white_space_collapse(
                    css.get_inherited_text().white_space_collapse),WhiteSpaceCollapse::Collapse)
            { break; }
            let style = stylo_taffy::to_taffy_style(&css);
            if style.position == taffy::Position::Absolute { break; }
            let (l,r) = (style.padding.left.into_raw(),style.padding.right.into_raw());
            if l.tag()!=taffy::CompactLength::LENGTH_TAG || r.tag()!=taffy::CompactLength::LENGTH_TAG { break; }
            close += r.value();
            let Some((&first,rest)) = span.children.split_first() else { break };
            let Some(text) = nodes[first].text_data() else { break };
            if !text.content.is_ascii() || text.content.trim().is_empty() { break; }
            match rest {
                [] => {
                    nested.push((id,l.value(),close));
                    separator = text.content.ends_with(char::is_whitespace);
                    break;
                }
                [next] => {
                    nested.push((id,l.value(),0.));
                    id = *next;
                    continue;
                }
                _ => break,
            }
        }
        if nested.last().is_none_or(|&(i,_,_)| nodes[i].children.len()!=1) {
            nested.clear();
        }
    }
    // Consecutive single-child wrappers all open and close on the
    // same run. Keep the separator outside the closing insets.
    let mut wrapped = false;
    if !padded && direction == Some(false)
        && matches!(collapse_mode, WhiteSpaceCollapse::Collapse)
        && let [outer,after] = root_node.children.as_slice()
        && nodes[*after].text_data().is_some_and(|t| !t.content.trim().is_empty() && t.content.is_ascii())
        && nodes[*outer].children.first().is_some_and(|&i|nodes[i].element_data().is_some())
    {
        let (mut open,mut close) = (0.,0.);
        let mut id = *outer;
        loop {
            let span = &nodes[id];
            let [child] = span.children.as_slice() else {break};
            let Some(css) = span.primary_styles() else {break};
            if span.before.is_some() || span.after.is_some() || css.writing_mode.is_vertical()
                || css.clone_direction() != style::computed_values::direction::T::Ltr
                || !span.display_style().is_some_and(|d|d.outside()==DisplayOutside::Inline && d.inside()==DisplayInside::Flow)
                || !matches!(stylo_to_parley::white_space_collapse(
                    css.get_inherited_text().white_space_collapse),WhiteSpaceCollapse::Collapse)
            {break;}
            let Some((l,r)) = inline_insets(&css) else {break};
            open += l;
            close += r;
            if let Some(text) = nodes[*child].text_data() {
                if open+close>0. && text.content.is_ascii() && !text.content.trim().is_empty() {
                    nested.push((id,open*scale,close*scale));
                    separator = text.content.ends_with(char::is_whitespace);
                    wrapped = true;
                }
                break;
            }
            id = *child;
        }
    }
    // An anonymous block can own text inside multiple non-atomic inline
    // ancestors. The innermost brush owns the text, while every enclosing
    // box contributes an edge once, even beside an atomic inline.
    if nested.is_empty() && !padded && (root_node.is_anonymous() || direction == Some(true))
        && matches!(collapse_mode, WhiteSpaceCollapse::Collapse)
        && root_node_style.as_ref().is_some_and(|s| !s.writing_mode.is_vertical())
    {
        for &id in &root_node.children {
            let mut owner = &nodes[id];
            let (mut left,mut right) = (0.,0.);
            while let [child] = owner.children.as_slice() {
                if owner.before.is_some() || owner.after.is_some()
                    || !owner.display_style().is_some_and(|d| d.outside()==DisplayOutside::Inline && d.inside()==DisplayInside::Flow)
                {break;}
                let Some(css) = owner.primary_styles() else {break};
                if css.writing_mode.is_vertical() {break;}
                let Some((l,r)) = inline_insets(&css) else {break};
                left += l;
                right += r;
                if let Some(t) = nodes[*child].text_data() {
                    if left+right>0. && !t.content.trim().is_empty() {
                        nested.push((owner.id,left*scale,right*scale));
                    }
                    break;
                }
                owner=&nodes[*child];
            }
        }
    }
    let intrinsic_spans = min_content && simple_intrinsic_spans(root_node, nodes);
    for (idx,child_id) in root_node.children.iter().copied().enumerate() {
        // Span-local trimming discards an intervening word boundary.
        // Leave one collapsed space in the parent between adjoining runs.
        if separator && idx+1==root_node.children.len() {
            builder.push_text(" ");
        }
        if padded && !intrinsic_spans && idx > 0 {
            let before = &nodes[root_node.children[idx-1]];
            if before.children.first().is_some_and(|&i| nodes[i].text_data()
                .is_some_and(|t| t.content.ends_with(char::is_whitespace)))
                && !nodes[child_id].text_data().is_some_and(|t| t.content.starts_with(char::is_whitespace))
            { builder.push_text(" "); }
        }
        if intrinsic_spans && idx > 0 {
            let before = &nodes[root_node.children[idx-1]];
            let after = &nodes[child_id];
            if nodes[before.children[0]].text_data().is_some_and(|t| t.content.ends_with(char::is_whitespace))
                || nodes[after.children[0]].text_data().is_some_and(|t| t.content.starts_with(char::is_whitespace))
            {
                builder.push_text(" ");
            }
        }
        build_inline_layout_recursive(
            &mut builder,
            nodes,
            inline_context_root_node_id,
            child_id,
            collapse_mode,
            root_line_height, (parley_style.font_size, 0.), &mut shifts,
        );
        if idx + 1 < root_node.children.len() && direction == Some(false)
            && (idx > 0 || nodes[root_node.children[idx+1]].text_data().is_some())
            && let Some(width) = empty_inline_width(child_id, nodes)
            && width > 0.
        {
            edges.push((builder.committed_len(), width * scale));
            builder.resume_after_empty_inline();
        }
    }
    if let Some(after_id) = root_node.after {
        build_inline_layout_recursive(
            &mut builder,
            nodes,
            inline_context_root_node_id,
            after_id,
            collapse_mode,
            root_line_height, (parley_style.font_size, 0.), &mut shifts,
        );
    }

    text_layout.text = builder.build_into(&mut text_layout.layout);
    // An isolated generated run keeps its counter and literal boundaries
    // even when the shaping engine can use a single font throughout.
    // A generated-only inline may sit inside a wrapper with collapsible
    // whitespace on either side. The formatting root then has no pseudo.
    let generated = root_node.before.or(root_node.after).or_else(|| {
        if sheets.is_some() && root_node.parent.is_some_and(|p|
            nodes[p].before == Some(root_node.id) || nodes[p].after == Some(root_node.id))
        {
            return Some(root_node.id);
        }
        let mut children = root_node.children.iter().map(|&id| &nodes[id])
            .filter(|n| n.text_data().is_none_or(|t| !t.content.trim().is_empty()));
        let owner = children.next()?;
        let id = owner.before.or(owner.after)?;
        (children.next().is_none() && owner.children.is_empty()).then_some(id)
    });
    if let Some(id) = generated
        && let Some(style) = nodes[id].primary_styles()
        && let Content::Items(data) = &style.get_counters().content
        && data.alt_start > 1
    {
        let mut start = 0;
        let mut ends = Vec::new();
        for part in &data.items[..data.alt_start] {
            // A generated number is its own text box, even with the same
            // font as the adjacent literals. Preserve its advance boundary.
            if let ContentItem::Counter(name, style::computed_values::list_style_type::T::Decimal) = part
                && let Some(i) = sheet_counter_index(&name.0)
                && let Some(pages) = nodes[id].parent.and_then(|p| sheets?.get(&p))
            {
                let number = pages[i];
                let digits = number.unsigned_abs().checked_ilog10().unwrap_or(0) as usize + 1;
                let end = start + digits + usize::from(number < 0);
                if text_layout.text.get(start..end).and_then(|v| v.parse::<i32>().ok()) != Some(number) {
                    break;
                }
                start = end;
                ends.push(start);
                continue;
            }
            let ContentItem::String(value) = part else {break;};
            let matches = if replaced_digits {
                text_layout.text.get(start..start + value.len())
                    .is_some_and(|text| crate::document::exchanged_digits(value, text).is_some())
            } else {
                text_layout.text[start..].starts_with(&**value)
            };
            if !matches {break;}
            start += value.len();
            ends.push(start);
        }
        if start == text_layout.text.len() && ends.len() == data.alt_start {
            text_layout.layout.snap_generated_advances(&ends,scale);
        }
    }
    text_layout.layout.use_css_line_formation();
    for (offset, width) in edges {
        if text_layout.layout.inline_boxes().iter().any(|b| b.index == offset)
            || text_layout.text.get(offset..).is_some_and(|s|
            s.split('\n').next().is_some_and(|line| !line.trim().is_empty()))
        {
            if offset == 0 && text_layout.layout.inline_boxes().is_empty() {
                // A leading empty inline has no previous cluster.
                let mut start = width;
                text_layout.layout.apply_inline_edges(false, |_| (std::mem::take(&mut start),0.,false));
            } else {
                text_layout.layout.advance_before(offset, width);
            }
        }
    }
    // Resolve fixed inline edges before intrinsic width and line breaking.
    if !nested.is_empty() || padded || (intrinsic_spans && text_layout.layout.inline_boxes().is_empty())
    {
        text_layout.layout.apply_inline_edges((wrapped || padded) && !min_content, |brush| {
            if let Some(&(_,open,close)) = nested.iter().find(|v| v.0==brush.id) {
                return (open,close,true);
            }
            let n = &nodes[brush.id];
            if brush.id == inline_context_root_node_id { return (0.,0.,false); }
            if !padded && n.parent != Some(inline_context_root_node_id)
                && !(root_node.is_anonymous() && root_node.children.contains(&brush.id))
            { return (0.,0.,false); }
            let Some(css) = n.primary_styles() else {return (0.,0.,false)};
            let (left,right) = inline_insets(&css).unwrap_or_default();
            // Collapsing whitespace can change its style ID. Only an
            // authored space inside the box can hang with its closing edge.
            let inside = right > 0. && n.children.last().is_some_and(|id|
                nodes[*id].text_data().is_some_and(|v| v.content.ends_with([' ', '\n', '\t', '\r'])));
            (left*scale,right*scale,inside)
        });
    }
    let baseline_boxes = !text_layout.layout.inline_boxes().is_empty()
        && text_layout.layout.inline_boxes().iter().all(|ibox| {
            nodes[ibox.id as usize].primary_styles().is_some_and(|s| {
                matches!(s.clone_vertical_align(),
                    style::values::generics::box_::VerticalAlign::Keyword(
                        style::values::generics::box_::VerticalAlignKeyword::Baseline))
            })
        });
    if let Some(shifts) = &shifts {
        text_layout.layout.set_baseline_shifts(|brush| {
            shifts.get(&brush.id).copied().unwrap_or(0.) * scale
        });
    }
    if baseline_boxes || shifts.is_some() || (text_layout.layout.inline_boxes().is_empty()
        && (text_layout.layout.has_uniform_fallback() ||
            (text_layout.layout.styles().len() == 1
                && root_node.parent.is_some_and(|id| nodes[id].style.display == taffy::Display::Flex
                && nodes[id].style.align_items == Some(taffy::AlignItems::Baseline))
                && !matches!(parley_style.line_height, parley::LineHeight::MetricsRelative(_))))) {
        // Measure the containing block's font strut independently of its text.
        // Image-only lines otherwise have no shaped run from which to get it.
        // Reuse only the probe's natural metrics. Resolve each root's leading below.
        let cached = plain.as_deref_mut().and_then(|p| p.strut.as_mut())
            .and_then(|(style, factor, baseline, height)| {
                style.brush = parley_style.brush;
                (*factor == scale && *style == parley_style).then_some((*baseline, *height))
            });
        let measured = cached.or_else(|| {
            if scale == 1. && !baseline_boxes
                && !matches!(parley_style.line_height, parley::LineHeight::MetricsRelative(_))
                && let Some(metrics) = layout_ctx.primary_strut(font_ctx, &parley_style, root_line_height)
            {
                if let Some(p) = plain.as_deref_mut() {
                    p.strut = Some((parley_style.clone(), scale, metrics.0, metrics.1));
                }
                return Some(metrics);
            }
            let mut strut = parley::Layout::new();
            let mut builder = layout_ctx.tree_builder(font_ctx, scale, true, &parley_style);
            builder.push_text("x");
            builder.build_into(&mut strut);
            strut.break_all_lines(None);
            let metrics = strut.lines().next()?.metrics().clone();
            if let Some(p) = plain.as_deref_mut() {
                p.strut = Some((parley_style.clone(), scale, metrics.baseline, metrics.line_height));
            }
            Some((metrics.baseline, metrics.line_height))
        });
        if let Some((baseline, natural_height)) = measured {
            let line_height = match parley_style.line_height {
                parley::LineHeight::MetricsRelative(_) => natural_height,
                _ => root_line_height * scale,
            };
            text_layout.layout.set_baseline_strut(baseline, (line_height - baseline).max(0.0));
        }
    }
    if let Some((pattern, text)) = numeric
        && let Some(cache) = plain.as_deref_mut()
        && text_layout.text == text
        && let [style] = text_layout.layout.styles()
        && style.underline.is_none() && style.strikethrough.is_none()
    {
        if let Some(leaf) = cache.numeric.iter_mut().find(|leaf| leaf.pattern == pattern) {
            if leaf.style == parley_style && leaf.digits.is_some() {
                leaf.text.clone_from(&text_layout.text);
                leaf.layout = text_layout.layout.clone();
            }
        } else if cache.numeric.len() < 12 {
            cache.numeric.push(Box::new(NumericLeaf {
                pattern, style: parley_style.clone(), text: text_layout.text.clone(),
                layout: text_layout.layout.clone(),
                digits: parley::Digits::from_leaf(&text_layout.layout),
            }));
        }
    }
    if let (Some(key),Some(cache)) = (key,plain)
        && cache.runs.len() < 2048 && !cache.runs.contains_key(key)
        && let [style] = text_layout.layout.styles()
        && style.underline.is_none() && style.strikethrough.is_none()
        && text_layout.layout.inline_boxes().is_empty()
    {
        if cache.candidates.is_some() {
            text_layout.layout.share_plain();
            cache.runs.insert(key.to_owned(), (parley_style,direction,text_layout.clone()));
            return;
        }
        // Avoid freezing a whole paragraph for a one-off label. The
        // first 128 entries use a small inline filter even on short jobs.
        use std::hash::BuildHasher;
        let hash = cache.runs.hasher().hash_one(key) as usize;
        let seen: &mut [u64] = if cache.runs.len() < 128 {
            &mut cache.initial
        } else {
            if root_node.element_data().is_none_or(|e| e.name.local != local_name!("td")) {
                return;
            }
            if cache.seen.is_empty() {
                cache.seen.resize(1024, 0);
            }
            &mut cache.seen
        };
        let word = &mut seen[(hash >> 6) & (seen.len() - 1)];
        let bit = 1u64 << (hash & 63);
        if *word & bit == 0 {
            *word |= bit;
            return;
        }
        text_layout.layout.share_plain();
        cache.runs.insert(key.to_owned(), (parley_style,direction,text_layout.clone()));
    }
    return;

    fn build_inline_layout_recursive(
        builder: &mut TreeBuilder<TextBrush>,
        nodes: &Slab<Node>,
        parent_id: usize,
        node_id: usize,
        collapse_mode: WhiteSpaceCollapse,
        root_line_height: f32,
        parent_baseline: (f32, f32),
        shifts: &mut Option<std::collections::HashMap<usize, f32>>,
    ) {
        let node = &nodes[node_id];

        // Set layout_parent for node.
        node.layout_parent.set(Some(parent_id));

        // Set whitespace collapsing mode
        let collapse_mode = node
            .primary_styles()
            .map(|s| s.get_inherited_text().white_space_collapse)
            .map(stylo_to_parley::white_space_collapse)
            .unwrap_or(collapse_mode);
        builder.set_white_space_mode(collapse_mode);

        match &node.data {
            NodeData::Element(element_data) | NodeData::AnonymousBlock(element_data) => {
                // if the input type is hidden, hide it
                if *element_data.name.local == *"input" {
                    if let Some("hidden") = element_data.attr(local_name!("type")) {
                        return;
                    }
                }

                let display = inline_display(&nodes[parent_id], node);

                match (display.outside(), display.inside()) {
                    (DisplayOutside::None, DisplayInside::None) => {
                        // node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
                    }
                    (DisplayOutside::None, DisplayInside::Contents) => {
                        for child_id in node.children.iter().copied() {
                            // node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
                            build_inline_layout_recursive(
                                builder,
                                nodes,
                                parent_id,
                                child_id,
                                collapse_mode,
                                root_line_height, parent_baseline, shifts,
                            );
                        }
                    }
                    (DisplayOutside::Inline, DisplayInside::Flow) => {
                        let tag_name = &element_data.name.local;

                        if *tag_name == local_name!("img")
                            || *tag_name == local_name!("svg")
                            || *tag_name == local_name!("input")
                            || *tag_name == local_name!("textarea")
                            || *tag_name == local_name!("button")
                        {
                            builder.push_inline_box(InlineBox {
                                id: node_id as u64,
                                // Overridden by push_inline_box method
                                index: 0,
                                // Width and height are set during layout
                                width: 0.0,
                                height: 0.0,
                            });
                        } else if *tag_name == local_name!("br") {
                            // TODO: update span id for br spans
                            builder.push_style_modification_span(&[]);
                            builder.set_white_space_mode(WhiteSpaceCollapse::Preserve);
                            builder.push_text("\n");
                            builder.pop_style_span();
                            builder.set_white_space_mode(collapse_mode);
                        } else {
                            // node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
                            let mut style = node
                                .primary_styles()
                                .map(|s| stylo_to_parley::style(node.id, &s))
                                .unwrap_or_default();

                            // dbg!(&style);

                            let font_size = style.font_size;

                            // Blink InlineBoxState moves the entire inline subtree.
                            // Division truncates in CSS LayoutUnits before scaling.
                            use style::values::generics::box_::{VerticalAlign, VerticalAlignKeyword};
                            let (parent_size, inherited) = parent_baseline;
                            let shift = inherited + match node.primary_styles().map(|s| s.clone_vertical_align()) {
                                Some(VerticalAlign::Keyword(VerticalAlignKeyword::Sub)) =>
                                    ((parent_size * 64.).round() / 5.).trunc() / 64. + 1.,
                                Some(VerticalAlign::Keyword(VerticalAlignKeyword::Super)) =>
                                    -(((parent_size * 64.).round() / 3.).trunc() / 64. + 1.),
                                _ => 0.,
                            };
                            if shift != 0. {
                                shifts.get_or_insert_with(Default::default).insert(node.id, shift);
                            }

                            // Floor the line-height of the span by the line-height of the inline context
                            // See https://www.w3.org/TR/CSS21/visudet.html#line-height
                            if shift == 0. && !matches!(style.line_height, parley::LineHeight::MetricsRelative(_)) {
                                style.line_height = parley::LineHeight::Absolute(
                                    resolve_line_height(style.line_height, font_size)
                                        .max(root_line_height),
                                );
                            }

                            // dbg!(node_id);
                            // dbg!(&style);

                            // Pass inline isolation to Parley's bidi resolver. Keep
                            // the original DOM and its text in logical order.
                            let isolate = node.primary_styles().and_then(|s| {
                                use style::properties::longhands::unicode_bidi::computed_value::T;
                                if s.get_text().clone_unicode_bidi() != T::Isolate {
                                    return None;
                                }
                                if tag_name.as_ref() == "bdi" && node.attr(local_name!("dir")).is_none() {
                                    Some("\u{2068}")
                                } else if s.clone_direction() == style::computed_values::direction::T::Rtl {
                                    Some("\u{2067}")
                                } else {
                                    Some("\u{2066}")
                                }
                            });
                            builder.push_style_span(style);
                            if let Some(start) = isolate { builder.push_text(start); }

                            if let Some(before_id) = node.before {
                                build_inline_layout_recursive(
                                    builder,
                                    nodes,
                                    node_id,
                                    before_id,
                                    collapse_mode,
                                    root_line_height, (font_size, shift), shifts,
                                );
                            }

                            for child_id in node.children.iter().copied() {
                                build_inline_layout_recursive(
                                    builder,
                                    nodes,
                                    node_id,
                                    child_id,
                                    collapse_mode,
                                    root_line_height, (font_size, shift), shifts,
                                );
                            }
                            if let Some(after_id) = node.after {
                                build_inline_layout_recursive(
                                    builder,
                                    nodes,
                                    node_id,
                                    after_id,
                                    collapse_mode,
                                    root_line_height, (font_size, shift), shifts,
                                );
                            }

                            if isolate.is_some() { builder.push_text("\u{2069}"); }
                            builder.pop_style_span();
                        }
                    }
                    // Inline box
                    (_, _) => {
                        builder.push_inline_box(InlineBox {
                            id: node_id as u64,
                            // Overridden by push_inline_box method
                            index: 0,
                            // Width and height are set during layout
                            width: 0.0,
                            height: 0.0,
                        });
                    }
                };
            }
            NodeData::Text(data) => {
                // node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
                // dbg!(&data.content);
                use style::values::specified::text::TextTransformCase;
                let parent_style = node.parent.and_then(|p| nodes[p].primary_styles());
                let case = parent_style.as_ref().map(|s| s.get_inherited_text().text_transform.case());
                // With pre-line a run of spaces after a preserved segment
                // break cannot, by itself, establish a new line. Keep the
                // break and preserve non-collapsible characters, including NBSP.
                let mut value = data.content.as_str();
                if value.ends_with([' ', '\t']) && parent_style.as_ref().is_some_and(|s|
                    s.get_inherited_text().white_space_collapse ==
                        style::computed_values::white_space_collapse::T::PreserveBreaks)
                {
                    let trimmed = value.trim_end_matches([' ', '\t']);
                    if trimmed.ends_with('\n') { value = trimmed; }
                }
                match case {
                    Some(TextTransformCase::Uppercase) => builder.push_text(&value.to_uppercase()),
                    Some(TextTransformCase::Lowercase) => builder.push_text(&value.to_lowercase()),
                    _ => builder.push_text(value),
                }
            }
            NodeData::Comment => {
                // node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
            }
            NodeData::Document => unreachable!(),
        }
    }
}

// Pure runs of direct, nonempty text spans only. Empty or nested spans,
// bidi and replaced content require a full inline box boundary model.
pub(super) fn has_intrinsic_inline_edges(n: &Node, nodes: &Slab<Node>) -> bool {
    n.children.first().is_some_and(|&id| nodes[id].text_data().is_some())
        && n.children.iter().any(|&id| empty_inline_width(id, nodes).is_some_and(|w| w > 0.))
        && n.children.iter().all(|&id| nodes[id].text_data().is_some() || empty_inline_width(id, nodes).is_some())
}

// A zero-width positioned placeholder keeps its enclosing inline
// open. Only the in-flow insets contribute to line fit. Keep this
// separate from genuinely empty end spans, whose edges may hang.
pub(super) fn positioned_edges(root: &Node, id: usize, nodes: &Slab<Node>) -> Option<(f32,f32)> {
    let child = &nodes[id];
    if child.style.position != taffy::Position::Absolute &&
        !child.element_data().is_some_and(|e| e.name.local == local_name!("img")) {return None;}
    let span = &nodes[child.parent?];
    if span.parent != Some(root.id) || span.children.as_slice() != [id]
        || span.before.is_some() || span.after.is_some()
        || !root.children.last().is_some_and(|&i| i == span.id)
        || !span.display_style().is_some_and(|d| d.outside()==DisplayOutside::Inline && d.inside()==DisplayInside::Flow)
    { return None; }
    let css = span.primary_styles()?;
    if css.writing_mode.is_vertical() || css.clone_direction() != style::computed_values::direction::T::Ltr
        || !matches!(stylo_to_parley::white_space_collapse(
            css.get_inherited_text().white_space_collapse), WhiteSpaceCollapse::Collapse)
    { return None; }
    let style = stylo_taffy::to_taffy_style(&css);
    let (l,r) = (style.padding.left.into_raw(),style.padding.right.into_raw());
    (style.position != taffy::Position::Absolute && l.tag()==taffy::CompactLength::LENGTH_TAG
        && r.tag()==taffy::CompactLength::LENGTH_TAG && l.value()+r.value()>0.)
        .then_some((l.value(),r.value()))
}

// Direct text, single text spans and replaced images. Keep atomic
// formatting, generated content and non-collapsing whitespace out.
pub(super) fn padded_runs(n: &Node, nodes: &Slab<Node>) -> bool {
    // A plain formatting wrapper does not own its children's insets.
    // Only charge edges to a single text leaf and never cross an atom.
    fn spans(n: &Node, nodes: &Slab<Node>, depth: usize) -> Option<bool> {
        let mut occupied = false;
        for &id in &n.children {
            let c = &nodes[id];
            if c.text_data().is_some() { continue; }
            if c.element_data().is_some_and(|e| e.name.local == local_name!("img")) { continue; }
            if c.before.is_some() || c.after.is_some()
                || !c.display_style().is_some_and(|d| d.outside()==DisplayOutside::Inline && d.inside()==DisplayInside::Flow)
            { return None; }
            let css = c.primary_styles()?;
            if css.writing_mode.is_vertical() || !matches!(stylo_to_parley::white_space_collapse(
                css.get_inherited_text().white_space_collapse), WhiteSpaceCollapse::Collapse) {return None;}
            let (left,right) = inline_insets(&css)?;
            if matches!(c.children.as_slice(), [t] if nodes[*t].text_data().is_some_and(|v|
                !v.content.trim().is_empty())) {
                occupied |= left > 0. || right > 0.;
            } else if depth < 8 && !c.children.is_empty() && left == 0. && right == 0. {
                occupied |= spans(c,nodes,depth+1)?;
            } else { return None; }
        }
        Some(occupied)
    }
    spans(n,nodes,0).unwrap_or(false)
}

pub(super) fn simple_intrinsic_spans(n: &Node, nodes: &Slab<Node>) -> bool {
    !n.children.is_empty()
        && n.children.iter().all(|&i| {
            let span = &nodes[i];
            span.element_data().is_some() && span.style.position != taffy::Position::Absolute
                && span.display_style().is_some_and(|d| d.outside()==DisplayOutside::Inline && d.inside()==DisplayInside::Flow)
                && span.before.is_none() && span.after.is_none()
                && span.primary_styles().is_some_and(|s| matches!(
                    stylo_to_parley::white_space_collapse(s.get_inherited_text().white_space_collapse),
                    WhiteSpaceCollapse::Collapse))
                && matches!(span.children.as_slice(), [id] if nodes[*id].text_data().is_some_and(|t|
                    !t.content.trim().is_empty() && t.content.is_ascii()))
        })
}
