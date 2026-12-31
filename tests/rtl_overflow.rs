mod support;
use foliwarp::{AssetBundle, render};

#[test]
fn rtl_overflow_preserves_the_aligned_glyph_origin() {
    let mut fonts = AssetBundle::new();
    fonts
        .add_font_bytes(include_bytes!("../vendor/blitz-dom/assets/moz-bullet-font.otf").to_vec())
        .unwrap();

    // The bullet advances 574/1024 em, or 7.84765625 px here. The right
    // edge stays at 32 px as the box moves through the fit threshold.
    let print = |width: f32| {
        let margin = 32.0 - width;
        let html = format!(
            "<!doctype html><style>@page{{margin:0;size:200px 100px}}\
             body{{margin:0;font:14px Bullet}}\
             div{{direction:rtl;width:{width}px;margin-left:{margin}px}}</style><div>•</div>"
        );
        render(&html, fonts.clone()).unwrap()
    };
    let expected = print(9.0);
    assert!(support::objects(&expected).windows(9).any(|p| p == b"/FontFile"));
    for width in [7.75, 7.8125, 7.84375, 7.859375, 8.0] {
        assert!(print(width) == expected, "shifted at width {width}");
    }
}
