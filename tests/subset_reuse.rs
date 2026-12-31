mod support;
use foliwarp::{AssetBundle, render};
use std::sync::Barrier;

fn fonts() -> AssetBundle {
    let mut assets = AssetBundle::new();
    assets
        .add_font_bytes(include_bytes!("../vendor/blitz-dom/assets/moz-bullet-font.otf").to_vec())
        .unwrap();
    assets
}

fn print(assets: &AssetBundle, text: &str) -> Vec<u8> {
    let html = format!("<!doctype html><style>body{{font:20px Bullet}}</style>{text}");
    render(&html, assets.clone()).unwrap()
}

#[test]
fn workers_sharing_a_font_keep_glyph_order_and_pdf_mappings_independent() {
    // Separately allocated source bytes keep each reference out of the
    // shared bundle's identity-based program cache.
    let cases = ["•▪◦", "▪•◦", "◦▪•", "◦•▪", "•▪•", "•▪", "•▪▸▾◂◦", "• ▪▸▾◂◦"];
    let expected = cases.map(|text| print(&fonts(), text));
    for (i, pdf) in expected.iter().enumerate() {
        assert!(support::objects(&pdf).windows(9).any(|part| part == b"/FontFile"));
        assert!(support::objects(&pdf).windows(7).any(|part| part == b"/CIDSet"));
        assert!(!expected[..i].contains(pdf));
    }

    let assets = fonts();
    let barrier = Barrier::new(8);
    std::thread::scope(|scope| {
        for worker in 0..8 {
            let (assets, expected, barrier) = (&assets, &expected, &barrier);
            scope.spawn(move || {
                barrier.wait();
                for step in 0..24 {
                    let id = (worker + step) % cases.len();
                    assert_eq!(print(assets, cases[id]), expected[id]);
                }
            });
        }
    });
}
