use crate::units::F32Units;

fn nested_offset(offset: f32) -> f32 {
    use taffy::{AvailableSpace, Position, Rect, Size, Style, TaffyTree};
    use taffy::style_helpers::length;
    let mut tree = TaffyTree::<()>::new();
    let style = Style { position: Position::Absolute, inset: Rect { left:length(offset),top:length(offset),right:taffy::style_helpers::auto(),bottom:taffy::style_helpers::auto() }, size:Size{width:length(20.0_f32),height:length(20.0_f32)},..Default::default() };
    let child = tree.new_leaf(style.clone()).unwrap();
    let parent = tree.new_with_children(style, &[child]).unwrap();
    let root = tree.new_with_children(Style {size:Size{width:length(100.0_f32),height:length(100.0_f32)},..Default::default()}, &[parent]).unwrap();
    tree.compute_layout(root, Size{width:AvailableSpace::Definite(100.0),height:AvailableSpace::Definite(100.0)}).unwrap();
    tree.layout(parent).unwrap().location.x + tree.layout(child).unwrap().location.x
}

#[test]
fn nested_fractional_offsets_snap_at_the_absolute_edge() {
    assert_eq!(nested_offset(0.4), 1.0);
    assert_eq!(nested_offset(-0.4), -1.0);
}

fn test_document(html: &str) -> blitz_html::HtmlDocument {
    crate::blitz_adapter::parse_and_layout(html,400.0.as_px(),600.0.as_px(),&[crate::test_fonts::noto_sans_regular_ttf()],false)
}

fn find<'a>(doc:&'a blitz_dom::BaseDocument,id:usize,wanted:&str)->Option<&'a blitz_dom::Node>{
    let node=doc.get_node(id)?;
    if node.element_data().is_some_and(|e|crate::blitz_adapter::get_attr(e,"id")==Some(wanted)){return Some(node);}
    node.children.iter().find_map(|&child|find(doc,child,wanted))
}

#[test]
fn normal_line_height_uses_the_supplied_font_metrics() {
    let doc=test_document("<html><body style=\"font-family:'Noto Sans';font-size:20px\"><p id='normal' style='margin:0;line-height:normal'>Text</p><p id='explicit' style='margin:0;line-height:1.2'>Text</p></body></html>");
    let root=doc.root_node().id;
    let normal=find(&doc,root,"normal").unwrap().final_layout.size.height;
    let explicit=find(&doc,root,"explicit").unwrap().final_layout.size.height;
    assert!(normal>explicit+2.0,"normal={normal}, explicit={explicit}");
    assert!((explicit-24.0).abs()<1.1);
}

#[test]
fn inline_blocks_use_their_internal_text_baseline() {
    let doc=test_document("<html><body style=\"font-family:'Noto Sans';font-size:20px;line-height:1\"><span id='line'><i id='icon' style='display:inline-block;width:30px;height:30px;line-height:30px'>i</i> text</span></body></html>");
    let node=find(&doc,doc.root_node().id,"icon").unwrap();
    assert!(node.unrounded_layout.location.y.abs()<0.1,"inline box y={}",node.unrounded_layout.location.y);
}

fn table_document(collapse:&str, extra:&str)->blitz_html::HtmlDocument {
    test_document(&format!("<style>table{{border-collapse:{collapse};width:200px}}td{{border:1px solid red;padding:12px;line-height:20px}}{extra}</style><table id='table'><tr><td id='a'>A</td><td id='b'>B</td></tr><tr><td id='c'>C</td><td id='d'>D</td></tr></table>"))
}

#[test]
fn collapsed_edges_reserve_half_width_and_have_one_painter() {
    let doc=table_document("collapse", "");
    let root=doc.root_node().id;
    let a=find(&doc,root,"a").unwrap();
    let b=find(&doc,root,"b").unwrap();
    assert!((a.unrounded_layout.border.right-0.5).abs()<0.01);
    assert!((b.unrounded_layout.border.left-0.5).abs()<0.01);
    let ae=a.collapsed_borders.as_ref().unwrap()[1];
    let be=b.collapsed_borders.as_ref().unwrap()[3];
    assert_eq!(ae.0,1.0);assert_eq!(be.0,1.0);
    assert_ne!(ae.3,be.3,"shared edges must not double-paint translucent colors");
    let separate=table_document("separate","");
    assert!(find(&separate,separate.root_node().id,"a").unwrap().collapsed_borders.is_none());
    assert!(a.unrounded_layout.size.height < find(&separate,separate.root_node().id,"a").unwrap().unrounded_layout.size.height);
}

#[test]
fn collapsed_conflicts_choose_width_then_style_and_respect_hidden() {
    let doc=table_document("collapse","#b{border-left:3px dashed blue}");
    let a=find(&doc,doc.root_node().id,"a").unwrap().collapsed_borders.as_ref().unwrap()[1];
    assert_eq!(a.0,3.0);assert_eq!(a.1,style::values::specified::BorderStyle::Dashed);
    assert_eq!(a.2.components.2,1.0);
    let doc=table_document("collapse","#a{border-right:3px solid red}#b{border-left:1px hidden}");
    assert_eq!(find(&doc,doc.root_node().id,"a").unwrap().collapsed_borders.as_ref().unwrap()[1].0,0.0);
}

#[test]
fn layout_units_prevent_fractional_ancestor_rounding_flip() {
    use taffy::{AvailableSpace,Position,Size,Style,TaffyTree,Rect};
    use taffy::style_helpers::{length,auto};
    let mut tree=TaffyTree::<()>::new();
    let mut child=tree.new_leaf(Style{size:Size{width:length(9.448819_f32),height:length(9.826772_f32)},..Default::default()}).unwrap();
    let leaf=child;
    for offset in [186.84253_f32,27.871916,97.020996,37.795277] {
        let parent=tree.new_with_children(Style{position:Position::Absolute,inset:Rect{top:length(offset),left:auto(),right:auto(),bottom:auto()},..Default::default()},&[child]).unwrap();
        child=parent;
    }
    let root=tree.new_with_children(Style::default(),&[child]).unwrap();
    tree.compute_layout(root,Size{width:AvailableSpace::Definite(800.0),height:AvailableSpace::Definite(1000.0)}).unwrap();
    assert_eq!(tree.layout(leaf).unwrap().size.height,10.0);
}

#[test]
fn css_direction_controls_mixed_number_and_latin_paragraphs() {
    let doc=test_document("<div id='rtl' style='direction:rtl'>&#x661; ONE</div><div id='ltr' style='direction:ltr'>&#x661; ONE</div><div id='plain' style='direction:rtl;unicode-bidi:plaintext'>&#x661; ONE</div><div id='again' style='direction:ltr'>123 ABC</div>");
    for (id,expected) in [("rtl",true),("ltr",false),("plain",false),("again",false)] {
        let node=find(&doc,doc.root_node().id,id).unwrap();
        let layout=&node.element_data().unwrap().inline_layout_data.as_ref().unwrap().layout;
        assert_eq!(layout.is_rtl(),expected,"paragraph {id}");
    }
}

#[test]
fn print_media_and_rtl_grid_follow_the_document() {
    let doc = test_document(r#"<html dir="rtl"><style>
        @media screen { #flag { height: 90px } }
        @media print { #flag { height: 12px } }
        table { table-layout: fixed; width: 300px; border-collapse: collapse }
        td { border: 1px solid gray }
        </style><div id="flag"></div><table>
        <tr><td id="a">A</td><td id="b">B</td><td>C</td></tr>
        <tr><td>D</td><td id="spanning" colspan="2">E</td></tr>
        </table></html>"#);
    let get = |id: &str| find(&doc,doc.root_node().id,id).unwrap();
    assert_eq!(get("flag").final_layout.size.height,12.0);
    assert!(get("a").final_layout.location.x > get("b").final_layout.location.x);
    assert!(get("spanning").collapsed_borders.is_some());
    assert!(get("spanning").final_layout.size.width > 195.0);
}

#[test]
fn last_element_resets_page_break_even_with_trailing_comment() {
    use crate::column_css::{build_column_style_table,parse_stylesheet};
    use crate::draw_primitives::BreakAfter;
    let doc = test_document("<main><section id='a'>1</section><section id='b'>2</section> <!--tail--> </main>");
    let rules = parse_stylesheet("section{break-after:page}section:last-child{break-after:auto}");
    let table = build_column_style_table(&doc, &rules);
    let after = |id: &str| table[&find(&doc,doc.root_node().id,id).unwrap().id].break_after;
    assert_eq!(after("a"),Some(BreakAfter::Page));
    assert_eq!(after("b"),Some(BreakAfter::Auto));
}

#[test]
fn cloned_insets_follow_each_print_fragment() {
    use crate::pagination_layout::run_pass_with_break_styles;
    let mut doc = test_document(r#"<style>
      body{margin:0} section{height: 90px}
      @media print {main{padding:12px 0 18px;box-decoration-break:clone}}
      section+section{break-before:page}
    </style><main><section id="one"></section><section id="two"></section></main>"#);
    let styles = crate::blitz_adapter::extract_column_style_table(&doc, &[]);
    let geometry = run_pass_with_break_styles(&mut doc, 150.0.as_px(), &styles);
    for (page, id) in ["one", "two"].iter().enumerate() {
        let node = find(&doc, doc.root_node().id, id).unwrap();
        let part = &geometry[&node.id].fragments[0];
        assert_eq!(part.page_index, page as u32);
        assert_eq!(part.y.to_f32(), 12.0);
    }
}

#[test]
fn numeric_hyphens_allow_soft_breaks_without_editing_text() {
    let doc = test_document("<p id='date' style='width:70px;font-family:Noto Sans;font-size:16px'>2026-12-15</p>");
    let p = find(&doc, doc.root_node().id, "date").unwrap();
    let layout = &p.element_data().unwrap().inline_layout_data.as_ref().unwrap().layout;
    assert_eq!(layout.lines().count(), 2);
}

#[test]
fn ltr_bdi_in_rtl_keeps_phone_segments_together() {
    let doc = test_document(r#"<div id="line" dir="rtl" style="font-family:Noto Sans">AB <bdi dir="ltr">+123 456 789</bdi> CD</div>"#);
    let line = find(&doc, doc.root_node().id, "line").unwrap();
    let data = line.element_data().unwrap().inline_layout_data.as_ref().unwrap();
    assert!(data.layout.is_rtl());
    let mut digits = String::new();
    for line in data.layout.lines() {
        for run in line.runs() {
            for cluster in run.visual_clusters() {
                digits.extend(data.text[cluster.text_range()].chars().filter(|c| c.is_ascii_digit()));
            }
        }
    }
    assert_eq!(digits, "123456789");
}

#[test]
fn trailing_break_ends_the_line_without_adding_an_empty_row() {
    let doc = test_document("<body style='font-family:Noto Sans'><p id='a'>One<br></p><p id='b'>One<br>Two</p></body>");
    for (name, lines) in [("a", 1), ("b", 2)] {
        let p = find(&doc, doc.root_node().id, name).unwrap();
        let data = p.element_data().unwrap().inline_layout_data.as_ref().unwrap();
        assert_eq!(data.layout.lines().count(), lines, "{name}: {:?}", data.text);
    }
}

#[test]
fn uppercasing_precedes_text_measurement() {
    let doc = test_document("<p id='a' style='text-transform:uppercase'>Date</p>");
    let p = find(&doc, doc.root_node().id, "a").unwrap();
    let data = p.element_data().unwrap().inline_layout_data.as_ref().unwrap();
    assert_eq!(data.text, "DATE");
}

#[test]
fn rtl_column_cross_start_respects_definite_child_width() {
    let doc = test_document(r#"<div dir="rtl" style="display:flex;flex-direction:column;width:170px">
        <div id="child" style="width:40px;height:10px"></div></div>"#);
    let child = find(&doc, doc.root_node().id, "child").unwrap();
    assert_eq!(child.final_layout.location.x, 130.0);
}

#[test]
fn repeated_inline_styles_detach_on_both_property_mutations() {
    let mut doc = test_document(
        "<div id='a' style='width:17px'></div><div id='b' style='width:17px'></div>\
         <div id='c' style='width:17px'></div>"
    );
    let [a, b, c] = ["a", "b", "c"].map(|id| find(&doc, doc.root_node().id, id).unwrap().id);
    let block = |doc: &blitz_html::HtmlDocument, id| {
        doc.get_node(id).unwrap().element_data().unwrap().style_attribute.clone().unwrap()
    };
    let original = block(&doc, c);
    assert!(std::ptr::eq(&*original, &*block(&doc, a)));
    doc.set_style_property(a, "color", "red");
    doc.remove_style_property(b, "width");
    let read = doc.guard().read();
    assert_eq!(block(&doc, a).read_with(&read).len(), 2);
    assert!(block(&doc, b).read_with(&read).is_empty());
    assert_eq!(original.read_with(&read).len(), 1);
    assert!(std::ptr::eq(&*original, &*block(&doc, c)));
}
