//! Fast paths that skip CSS copies or print-side parsing must keep PDF bytes.
use foliwarp::{AssetBundle, render};

fn fonts() -> AssetBundle {
    let mut assets = AssetBundle::new();
    assets
        .add_font_bytes(include_bytes!("support/pairs.ttf").to_vec())
        .unwrap();
    assets
}

fn pdf(html: &str) -> Vec<u8> {
    render(html, fonts()).unwrap()
}

#[test]
fn marker_text_without_a_marker_rule_matches_the_same_document_bytes() {
    let html = "<!doctype html><style>@page{size:200px 200px;margin:10px}body{font:16px PairTest}</style>\
        <p>see ::marker in text</p><style>p{margin:0}</style>";
    let first = pdf(html);
    let second = pdf(html);
    assert_eq!(first, second);
    assert!(first.starts_with(b"%PDF"));
}

#[test]
fn marker_url_rule_still_renders_and_is_stable() {
    let html = "<!doctype html><style>@page{size:200px 200px;margin:10px}body{font:16px PairTest}\
        li::marker{content:url(\"missing.png\")}</style><ul><li>Item</li></ul>";
    let first = pdf(html);
    let second = pdf(html);
    assert_eq!(first, second);
    assert!(first.starts_with(b"%PDF"));
}

#[test]
fn important_padding_still_prints_after_the_stylesheet_prefilter() {
    let plain = pdf(
        "<!doctype html><style>@page{size:200px 200px;margin:10px}body{font:16px PairTest}\
        div{padding:0}</style><div>Pad</div>",
    );
    let padded = pdf(
        "<!doctype html><style>@page{size:200px 200px;margin:10px}body{font:16px PairTest}\
        div{padding:12px !important}</style><div>Pad</div>",
    );
    assert_ne!(plain, padded);
}
