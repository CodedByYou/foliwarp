//! Intrinsic measurement and ordered CSS fallback using a bundled test face.
use foliwarp::{AssetBundle, render};

fn fonts() -> AssetBundle {
    let mut assets = AssetBundle::new();
    assets
        .add_font_bytes(include_bytes!("../vendor/blitz-dom/assets/moz-bullet-font.otf").to_vec())
        .unwrap();
    assets
}

#[test]
fn an_auto_sized_padded_flex_item_keeps_its_full_text_advance() {
    let assets = fonts();
    let print = |extra: &str| {
        let html = format!(
            "<!doctype html><style>body{{font:12.1px/13px Bullet}}div{{display:flex}}\
             span{{border:1px solid;padding:3px 100px;{extra}}}</style>\
             <div><span>• • • •</span></div>"
        );
        render(&html, assets.clone()).unwrap()
    };
    assert!(print("") == print("white-space:nowrap"));
    assert!(print("width:12px;min-width:0") != print("width:12px;min-width:0;white-space:nowrap"));
}

#[test]
fn registered_coverage_and_order_survive_an_unused_or_missing_family() {
    let assets = fonts();
    let print = |stack: &str| {
        let html = format!("<!doctype html><style>body{{font:18px {stack}}}</style><p>•••</p>");
        render(&html, assets.clone()).unwrap()
    };
    let expected = print("Bullet");
    for stack in [
        "Bullet, sans-serif",
        "Bullet, AbsentFace, serif",
        "AbsentFace, Bullet, serif",
    ] {
        assert!(print(stack) == expected, "{stack}");
    }
}

#[test]
fn fixed_flex_gaps_are_quantized_before_accumulation() {
    for direction in ["row", "column"] {
        let probe = |gap: &str| {
            let html = format!(
                "<!doctype html><style>body{{margin:0}}div{{padding:.5px;display:flex;\
                 flex-direction:{direction};gap:{gap}}}i{{display:block;width:8px;height:8px;\
                 background:green}}</style><div><i></i><i></i><i></i><i></i></div>"
            );
            render(&html, AssetBundle::new()).unwrap()
        };
        // Chrome 159 puts the fourth item at 56.46875px in both directions.
        assert!(probe("8pt") == probe("10.65625px"));
        assert!(probe("8pt") != probe("10.671875px"));
    }
}
