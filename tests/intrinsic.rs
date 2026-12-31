mod support;
use foliwarp::{render, AssetBundle};

// Solid 12 by 8 PNG. Include the next block to check normal flow too.
const SOURCE: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAwAAAAICAIAAABChommAAAAFUlEQVR4nGPUmpjOQAgwEVQx7BUBAFdGATKWvQBcAAAAAElFTkSuQmCC";

fn document(attributes: &str, style: &str) -> Vec<u8> {
    let html = format!(
        r#"<!doctype html><html><body><div style="width:360px"><img src="{SOURCE}" {attributes} style="display:block;{style}"></div><div style="height:4px;background:red"></div></body></html>"#
    );
    render(&html, AssetBundle::new()).unwrap()
}

#[test]
fn registered_images_resolve_intrinsic_dimensions_before_layout() {
    let explicit = document("", "width:180px;height:120px");
    assert_ne!(explicit, document("", "display:none"));
    for style in ["width:180px", "width:180px;height:auto", "height:120px", "width:50%"] {
        assert_eq!(document("", style), explicit, "{style}");
    }
    assert_eq!(document("", ""), document("", "width:12px;height:8px"));
    assert_eq!(document(r#"width="180" height="60""#, ""), document("", "width:180px;height:60px"));
}

#[test]
fn explicit_srgb_survives_a_companion_gamma_chunk() {
    // The same RGB pixels with an sRGB intent and legacy gAMA, or gAMA alone.
    let tagged = "iVBORw0KGgoAAAANSUhEUgAAAAwAAAAICAIAAABChommAAAAAXNSR0IArs4c6QAAAARnQU1BAACxjwv8YQUAAAAVSURBVHicY9SamM5ACDARVDHsFQEAV0YBMpa9AFwAAAAASUVORK5CYII=";
    let gamma = "iVBORw0KGgoAAAANSUhEUgAAAAwAAAAICAIAAABChommAAAABGdBTUEAALGPC/xhBQAAABVJREFUeJxj1JqYzkAIMBFUMewVAQBXRgEylr0AXAAAAABJRU5ErkJggg==";
    let has_icc = |base64| {
        let markup = format!(r#"<img src="data:image/png;base64,{base64}">"#);
        let bytes = render(&markup, AssetBundle::new()).unwrap();
        support::objects(&bytes).windows(b"/ICCBased".len()).any(|w| w == b"/ICCBased")
    };
    assert!(has_icc(tagged));
    assert!(!has_icc(gamma));
}
