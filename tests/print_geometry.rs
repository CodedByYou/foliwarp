//! Independent geometry probes for Chrome 159 print layout.
mod support;
use foliwarp::{AssetBundle, render};

fn page(html: &str) -> Vec<u8> {
    render(html, AssetBundle::new()).unwrap()
}

#[test]
fn fractional_margins_do_not_shrink_the_print_area_twice() {
    let probe = |width: &str| {
        page(&format!(
            "<!doctype html><style>@page{{size:A4;margin:15mm 12mm}}body{{margin:0}}div{{height:10px;background:green;width:{width}}}</style><div></div>"
        ))
    };
    let full = probe("100%");
    assert!(full == probe("704px"));
    assert!(full != probe("703px"));
}

#[test]
fn auto_svg_in_a_wider_block_preserves_its_intrinsic_size() {
    let probe = |width: &str| {
        page(&format!(
            r#"<!doctype html><style>svg{{display:block;max-width:100%;height:auto;{width}}}</style>
        <div style="width:300px"><svg width="180" height="90" viewBox="0 0 180 90"><rect width="180" height="90" fill="red"/></svg><div style="height:10px;background:blue"></div></div>"#
        ))
    };
    let auto = probe("");
    assert!(auto == probe("width:180px"));
    assert!(auto != probe("width:300px"));
}

#[test]
fn intact_paragraphs_keep_vertical_insets_between_siblings() {
    let probe = |inside: &str| {
        page(&format!(
            "<!doctype html><style>@page{{size:A4;margin:10mm}}body{{margin:0;font:13px/19.328125px serif}}div{{margin-bottom:8px;padding:6px 10px;background:#ffa;break-inside:{inside}}}</style>{}",
            "<div><br><br></div>".repeat(10)
        ))
    };
    assert!(probe("auto") == probe("avoid"));
}

#[test]
fn oversized_radii_use_the_same_curves_as_their_constrained_values() {
    for margin in ["0", "17px 21px"] {
        let probe = |radius: &str| {
            page(&format!(
                "<!doctype html><style>@page{{size:A4;margin:{margin}}}\
                 body{{margin:0;padding:183px 31px}}div{{width:144px;height:24px;\
                 box-sizing:border-box;background:#187963;border:2px solid #002348;\
                 border-radius:{radius}}}</style><div></div>"
            ))
        };
        assert!(probe("999px") == probe("12px"));
        assert!(probe("80px / 40px") == probe("24px / 12px"));
        assert!(probe("12px") != probe("11px"));
        assert!(probe("12px") != probe("24px / 12px"));
    }
}

#[test]
fn section_and_row_fills_are_clipped_to_cells() {
    let print = |target: &str| {
        page(&format!(
            "<!doctype html><style>table{{border-spacing:7px}}td{{width:18px;height:12px}}         {target}{{background:#407050}}</style><table><tbody><tr><td></td><td></td></tr></tbody></table>"
        ))
    };
    let cells = print("td");
    assert!(cells != print("tfoot"));
    assert!(cells == print("tr"));
    assert!(cells == print("tbody"));
    assert!(cells == print("tbody,td"));
}

#[test]
fn named_page_breaks_preserve_the_top_margin() {
    let print = |forced: &str| {
        page(&format!(
            "<!doctype html><style>@page{{size:A5;margin:12mm}}@page appendix{{size:200mm 110mm}}         body{{margin:0}}div{{background:green;height:24px;margin-top:13px}}         .mid{{page:appendix}}{forced}</style><div></div><div class=mid></div><div></div>"
        ))
    };
    let implicit = print("");
    assert!(implicit == print("div+div{break-before:page}"));
    assert_eq!(
        support::objects(&implicit)
            .windows(11)
            .filter(|s| *s == b"/Type /Page")
            .count(),
        4
    );
}

#[test]
fn static_controls_preserve_state_and_hide_passwords() {
    let control =
        |ty: &str, flag: &str| page(&format!("<!doctype html><input type='{ty}' {flag}>"));
    for ty in ["checkbox", "radio"] {
        assert!(control(ty, "checked") != control(ty, ""));
    }
    assert!(control("password", "value='secret'") == control("password", "value='hidden'"));
}

#[test]
fn transparent_stop_preserves_the_adjacent_color() {
    let fade = |end: &str| {
        page(&format!(
            "<!doctype html><div style='height:8px;background:linear-gradient(45deg,#238,{end})'></div>"
        ))
    };
    assert!(fade("transparent") == fade("rgba(34,51,136,0)"));
    assert!(fade("transparent") != fade("red"));
}

#[test]
fn explicit_linear_interpolation_keeps_the_print_shading() {
    let ramp = |dir: &str| {
        page(&format!(
            "<!doctype html><div style='height:30px;background:linear-gradient({dir},red,blue)'></div>"
        ))
    };
    assert!(ramp("to left") == ramp("in srgb to left"));
    assert!(ramp("to left") == ramp("to left in oklab"));
    assert!(ramp("to left") != ramp("to right"));
}

#[test]
fn inherited_orphans_change_the_break_before_a_paragraph() {
    let pages = |minimum: u8| {
        let mut fonts = AssetBundle::new();
        fonts
            .add_font_bytes(
                include_bytes!("../vendor/blitz-dom/assets/moz-bullet-font.otf").to_vec(),
            )
            .unwrap();
        let pdf = render(&format!(
            "<!doctype html><style>@page{{size:200px 120px;margin:0}}body{{margin:0;orphans:{minimum};font:12px/20px Bullet}}            div{{height:70px;background:blue}}p{{margin:0}}</style><div></div><p>•<br>•<br>•<br>•</p><div></div>"
        ), fonts).unwrap();
        support::objects(&pdf).windows(11).filter(|s| *s == b"/Type /Page").count() - 1
    };
    assert_eq!(pages(2), 2);
    assert_eq!(pages(3), 3);
}

#[test]
fn rtl_constrained_blocks_resolve_against_inline_start() {
    let print = |style: &str| {
        page(&format!(
            "<!doctype html><html dir=rtl><style>@page{{size:320px 240px;margin:0}}body{{margin:0}}         div{{height:24px;background:green;{style}}}</style><div></div>"
        ))
    };
    let right = print("width:100px;margin-left:auto");
    assert!(right == print("width:100px"));
    assert!(right == print("max-width:100px"));
    assert!(right != print("width:100px;margin-right:auto"));
}

#[test]
fn a_single_dimension_uses_the_view_box_ratio() {
    let draw = |dimensions: &str| {
        page(&format!(
            r#"<!doctype html><style>svg{{display:block}}</style>
        <svg {dimensions} viewBox="0 0 40 12"><rect width="40" height="12" fill="navy"/></svg>
        <div style="height:4px;background:orange"></div>"#
        ))
    };
    let reference = draw("width=160 height=48");
    assert!(draw("width=160") == reference);
    assert!(draw("height=48") == reference);
}

#[test]
fn midpoint_gradient_hint_is_linear_in_print() {
    let draw = |stops: &str| {
        page(&format!(
            "<!doctype html><div style='width:180px;height:18px;background:linear-gradient(90deg,{stops})'></div>"
        ))
    };
    assert!(draw("red,50%,blue") == draw("red,blue"));
    assert!(draw("red,25%,blue") != draw("red,blue"));
}

// Inspect the PDF operands before rasterization. These probes use a single
// page and no image streams, so only the page stream contains a transform.
fn page_operators(pdf: &[u8]) -> String {
    use std::io::Read;
    let marker = b"stream\n";
    for (offset, _) in pdf.windows(marker.len()).enumerate().filter(|(_, w)| *w == marker) {
        let mut ops = Vec::new();
        let input = &pdf[offset + marker.len()..];
        if flate2::read::ZlibDecoder::new(input).read_to_end(&mut ops).is_ok()
            && ops.windows(4).any(|op| op == b" cm\n")
        {
            return String::from_utf8_lossy(&ops).into_owned();
        }
    }
    panic!("missing page content stream")
}

#[test]
fn lower_right_border_start_preserves_fractional_print_clip() {
    let pdf = page("<!doctype html><style>@page{size:A4;margin:20mm}body{margin:0}\
        div{height:40px;border-bottom:3px solid teal}</style><div></div>");
    let ops = page_operators(&pdf);
    // The printed CSS border rounds outward to 643px. The page area
    // retains its fractional width in the 300 DPI device coordinate space.
    let clip = ops.find("237.5 237.5 2007.959 3035.498 re\nW*").unwrap();
    let edge = ops.find("0 40 643 3 re").unwrap();
    assert!(clip < edge);
}

#[test]
fn integral_custom_paper_keeps_kerned_cell_positions_in_css_units() {
    let mut assets = AssetBundle::new();
    assets.add_font_bytes(include_bytes!("support/pairs.ttf").to_vec()).unwrap();
    let html = "<!doctype html><style>@page{size:640px 800px;margin:20px}\
        body{margin:0;font:12px/18px PairTest}table{border-collapse:collapse}\
        td{padding:1px 4px}</style><table><tr><td>110</td></tr></table>";
    let ops = page_operators(&render(html, assets).unwrap());
    assert!(ops.contains("3.125 0 0 3.125 62.5 62.5 cm"));
    assert!(ops.contains("12 Tf"));
    // PairTest kerns 11 by -140 units. Re-anchor the second digit instead
    // of relying on a reader's interpretation of fractional CID widths.
    assert!(ops.contains("5.519989 0 Td"));
}

#[test]
fn underline_skips_the_descender_in_css_units() {
    // In this 1000 UPEM face the stem spans [0, 200] and advances are 600.
    // Only p descends through the underline. Allow 0.1 em padding per side.
    let draw = |size: f32, text: &str| {
        let mut assets = AssetBundle::new();
        assets.add_font_bytes(include_bytes!("support/underline.ttf").to_vec()).unwrap();
        let html = format!(
            "<!doctype html><style>@page{{size:300px 200px;margin:0}}\
             body{{margin:0;font:{size}px/32px InkProbe;text-decoration:underline}}</style>{text}"
        );
        page_operators(&render(&html, assets).unwrap())
    };
    for size in [12.5, 20.0] {
        let plain = draw(size, "AAA");
        let cut = draw(size, "ApA");
        assert_eq!(cut.matches("W*").count(), plain.matches("W*").count() + 1);
        let xs: Vec<f32> = cut.lines().filter_map(|line| {
            let (coords, op) = line.rsplit_once(' ')?;
            matches!(op, "l" | "m").then(|| coords.split_once(' ')?.0.parse().ok())?
        }).collect();
        for x in [0.5, 0.9] {
            let edge = x * size * 0.75;
            assert!(xs.iter().any(|v| (v - edge).abs() < 0.00001), "{cut}");
        }
    }
}
