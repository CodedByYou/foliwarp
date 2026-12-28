//! Inline vector charts can request multiple faces, including a fallback
//! inside a single label. Each new document must own its selection state.
use foliwarp::{AssetBundle, render};

fn charts(label: &str) -> Vec<u8> {
    let svg = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="220" height="45">
    <text x="2" y="15" font-family="serif">{label}</text>
    <text x="2" y="35" font-family="sans-serif" font-weight="bold">{label}</text>
    </svg>"#
    );
    let html = format!(
        "<!doctype html><style>body{{margin:0}}</style>{}",
        svg.repeat(4)
    );
    render(&html, AssetBundle::new()).unwrap()
}

#[test]
fn independent_chart_documents_do_not_reuse_label_text() {
    let first = charts("Jan 123");
    let second = charts("Feb 456");
    // Some CI hosts have no system fonts. Label content may be empty
    // there, but labeled renders still need to be deterministic.
    if first != charts("") {
        assert!(first != second);
    }
    assert!(first == charts("Jan 123"));
    assert!(second == charts("Feb 456"));
}
