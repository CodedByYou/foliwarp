//! Independent geometry probes for Chrome 159 print layout.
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
