//! Chrome 159 printToPDF with preferCSSPageSize and Playwright defaults.
//! The device reports Letter with zero printer margins. vw and vh use the CSS page area.
use foliwarp::{AssetBundle, render};

fn sheet(css: &str) -> Vec<u8> {
    let html = format!(
        r#"<!doctype html><style>
 @page{{size:500px 700px;margin:40px}}
 body{{margin:0}}
 div{{background:red;width:50vw;height:10vh}}
 {css}
 </style><div></div>"#
    );
    render(&html, AssetBundle::new()).unwrap()
}
#[test]
fn sheet_and_printable_area_are_independent() {
    let plain = sheet("");
    let green = sheet("div{background:green}");
    assert_ne!(plain, green);
    assert!(plain == sheet("div{width:210px;height:62px}"));
    for rule in [
        "(min-width:8.5in) and (max-width:816px)",
        "(min-height:11in) and (max-height:1056px)",
        "screen, print and (width > 815px)",
        "(815px < width < 817px)",
        "(width:816px)",
    ] {
        assert!(
            sheet(&format!("@media {rule}{{div{{background:green}}}}")) == green,
            "{rule}"
        );
    }
    for rule in [
        "(max-width:195mm)",
        "(max-height:700px)",
        "screen and (min-width:1px)",
        "(min-width:816.015625px)",
        "(max-height:1055.984375px)",
    ] {
        assert!(
            sheet(&format!("@media {rule}{{div{{background:green}}}}")) == plain,
            "{rule}"
        );
    }
}
#[test]
fn print_queries_keep_the_cascade_and_context() {
    let green = sheet("div{background:green}");
    let query = r#"/* @media(max-width:1px){} */
 :root{--note:"@media (min-width: 800px)"}
 @media print {
   @MEDIA (MIN-WIDTH: 800px) { div {background:green} }
   @media (max-height:800px){div{background:blue}}
 }"#;
    assert!(sheet(query) == green);
    assert!(sheet(&format!("{query}div{{background:red}}")) == sheet(""));
}
