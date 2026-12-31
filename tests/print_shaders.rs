//! Independent print geometry probes. No external assets or network requests.
mod support;
use foliwarp::{AssetBundle, render};

fn document(body: &str) -> Vec<u8> {
    let mut assets = AssetBundle::new();
    assets
        .add_font_bytes(include_bytes!("../vendor/blitz-dom/assets/moz-bullet-font.otf").to_vec())
        .unwrap();
    render(
        &format!(
            "<!doctype html><style>@page{{size:A4;margin:12mm}}body{{margin:0}}</style>{body}"
        ),
        assets,
    )
    .unwrap()
}

fn has(pdf: &[u8], token: &[u8]) -> bool {
    support::objects(pdf).windows(token.len()).any(|s| s == token)
}

#[test]
fn transparent_endpoints_preserve_premultiplied_color_on_both_axes() {
    for angle in [0, 90, 180, 270] {
        let ramp = |end: &str| {
            document(&format!(
                "<div style='width:85px;height:33px;background:linear-gradient({angle}deg,#339960,{end})'></div>"
            ))
        };
        let fade = ramp("transparent");
        assert!(has(&fade, b"/SMask"));
        assert!(has(&fade, b"/Subtype /Image"));
        assert!(fade == ramp("rgba(51,153,96,0)"));
        assert!(!has(&ramp("#89a"), b"/SMask"));
    }
}

#[test]
fn fractionally_overhanging_cells_use_a_tile_and_aligned_cells_stay_vector() {
    let table = |width: &str| {
        document(&format!(
            "<style>table{{border-collapse:collapse;table-layout:fixed;width:{width}}}td{{height:21px;padding:0}}tr{{background:linear-gradient(#456,#abc)}}</style><table><tr><td></td><td></td></tr></table>"
        ))
    };
    let partial = table("72.5px");
    assert!(has(&partial, b" 808.16998]"));
    let even = table("100px");
    assert!(has(&even, b"/Shading"));
    assert!(!has(&even, b"/Subtype /Image"));
    // Chrome 159 checks containment before rounding half-pixel columns.
    assert!(!has(&table("101px"), b"/Subtype /Image"));
    assert!(has(&table("101.25px"), b"/Subtype /Image"));
}

#[test]
fn svg_percentage_offsets_measure_all_contours_and_skip_past_the_end() {
    let path = |offset: &str| {
        document(&format!(
            r##"<svg width="220" height="70" style="font:14px Bullet"><defs><path id="line" d="M0 25H80M100 48H220"/></defs><text><textPath href="#line" startOffset="{offset}">••</textPath></text></svg>"##
        ))
    };
    let midpoint = path("50%");
    assert!(midpoint == path("100"));
    assert!(midpoint != path("0"));
    assert!(midpoint != path("250"));
}

#[test]
fn worker_reuse_preserves_color_direction_and_dimensions() {
    let ramp = |angle: u16, color: &str, height: u16| {
        document(&format!(
            "<div style='width:83px;height:{height}px;background:linear-gradient({angle}deg,{color},transparent)'></div>"
        ))
    };
    let first = ramp(90, "#38048a", 21);
    let reverse = ramp(270, "#38048a", 21);
    assert!(first != reverse);
    assert!(first == ramp(90, "#38048a", 21));
    assert!(first != ramp(90, "#8081aa", 21));
    assert!(first != ramp(90, "#38048a", 42));
    assert!(first == ramp(90, "#38048a", 21));
    // Exercise repeat hits on independent workers with the same numbers.
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                assert!(first == ramp(90, "#38048a", 21));
                assert!(reverse == ramp(270, "#38048a", 21));
                assert!(first == ramp(90, "#38048a", 21));
            });
        }
    });
}

#[test]
fn transition_hint_preserves_sub_byte_color_precision() {
    let pdf = document(
        "<div style='height:15px;background:linear-gradient(to right,red,20%,blue)'></div>",
    );
    // First generated stop in Blink's unequal-interval interpolation.
    // An intermediate 8-bit conversion would emit 0.6902 instead.
    assert!(has(&pdf, b"/C1 [0.6885 0 0.3115]"));
    assert!(has(&pdf, b"/C1 [0.5 0 0.5]"));
    assert!(!has(&pdf, b"/Subtype /Image"));
}

#[test]
fn horizontal_fades_share_only_disjoint_rows_and_identical_masks() {
    let ramps = |different_alpha: bool| {
        let mut body = String::new();
        for i in 0..12 {
            let alpha = if different_alpha && i % 2 == 1 {
                "0.5"
            } else {
                "0.25"
            };
            body.push_str(&format!(
                "<div style='height:24px;background:linear-gradient(to right,rgb({i},170,18),rgba(90,10,125,{alpha}))'></div>"
            ));
        }
        document(&body)
    };
    let count = |pdf: &[u8], token: &[u8]| support::objects(pdf).windows(token.len()).filter(|w| *w == token).count();
    let shared = ramps(false);
    // Adjacent rows intersect in their filtering guard. Alternate rows can
    // share a sampled image, and both images reference a single alpha plane.
    assert_eq!(count(&shared, b"/Subtype /Image"), 3);
    assert_eq!(count(&shared, b"/SMask "), 2);
    assert_eq!(count(&shared, b"/DeviceGray"), 1);
    let distinct = ramps(true);
    assert_eq!(count(&distinct, b"/DeviceGray"), 2);
    assert!(shared == ramps(false));
}

#[test]
fn cached_row_paints_match_fresh_workers_after_color_and_geometry_changes() {
    fn rows(width: &str, height: u32, color: &str, count: u32) -> Vec<u8> {
        let mut html = format!(
            "<style>table{{table-layout:fixed;border-collapse:collapse;width:{width}px}}td{{padding:0;height:{height}px}}</style><table>"
        );
        for i in 0..count {
            html.push_str(&format!(
                "<tr style='background:linear-gradient(#2a{i:02x}49,{color})'><td></td><td></td></tr>"
            ));
        }
        html.push_str("</table>");
        document(&html)
    }
    let original = rows("210.25", 17, "#aac", 12);
    for (width, height, color, count) in [
        ("210.25", 17, "#bbc", 12),
        ("212.25", 17, "#aac", 12),
        ("210.25", 19, "#aac", 12),
        ("210.25", 17, "#aac", 40),
    ] {
        let fresh = std::thread::spawn(move || rows(width, height, color, count))
            .join()
            .unwrap();
        assert!(fresh != original);
        assert!(rows(width, height, color, count) == fresh);
        assert!(rows("210.25", 17, "#aac", 12) == original);
    }
}

/// PDFium keeps a gradient where it first drew it, so boxes that repeat the
/// same gradient under their borders each need their own.
#[test]
fn equal_boxes_do_not_share_the_gradients_inside_their_cells() {
    let boxes = |style: &str| {
        let pdf = document(&format!("<style>div{{width:110px;height:60px;margin:5px;{style}}}</style><div></div><div></div><div></div>"));
        let objects = support::objects(&pdf);
        let count = |token: &[u8]| objects.windows(token.len()).filter(|w| *w == token).count();
        (count(b"/PatternType 1"), count(b"/PatternType 2"))
    };
    for gradient in ["linear-gradient(90deg,#c33,#3c6,#36c)", "radial-gradient(#fff,#36c)"] {
        assert_eq!(boxes(&format!("border:1px solid #888;background:{gradient}")), (3, 3));
    }
}

/// A picture without a size covers one CSS pixel per pixel, not one point.
#[test]
fn background_pictures_keep_their_own_size() {
    let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'><rect width='40' height='20' fill='#f00'/></svg>";
    let page = |size: &str| {
        let mut assets = AssetBundle::new();
        assets.add_image("tile.svg", svg.into());
        render(&format!("<!doctype html><style>div{{width:200px;height:100px;background:url(tile.svg) no-repeat{size}}}</style><div></div>"), assets).unwrap()
    };
    assert!(page("") == page(" 0 0/40px 20px"));
    assert!(page("") != page(" 0 0/30px 15px"));
}
