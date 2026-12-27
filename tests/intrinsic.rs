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
