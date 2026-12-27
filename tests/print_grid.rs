use foliwarp::{AssetBundle, render};

fn pdf(css: &str, body: &str) -> Vec<u8> {
    let html = format!(
        "<!doctype html><style>@page{{size:300px 300px;margin:0}}body{{margin:0}}{css}</style>{body}"
    );
    render(&html, AssetBundle::new()).unwrap()
}

#[test]
fn vertical_grid_maps_tracks_and_cells_into_physical_axes() {
    let body = "<div><b></b><i></i></div>";
    let shared =
        "div{display:grid;width:fit-content;background:#ddd}b{background:red}i{background:blue}";
    let vertical =
        "div{writing-mode:vertical-lr;grid:40px 55px/27px 69px}b{grid-area:1/2}i{grid-area:2/1}";
    let physical = "div{grid:27px 69px/40px 55px}b{grid-area:2/1}i{grid-area:1/2}";
    assert_eq!(
        pdf(&format!("{shared}{vertical}"), body),
        pdf(&format!("{shared}{physical}"), body)
    );
    assert_ne!(pdf(&format!("{shared}{vertical}"), body), pdf(shared, body));
}

#[test]
fn self_alignment_uses_item_direction_and_start_uses_container_direction() {
    let body = "<div><b></b></div>";
    let draw = |alignment| {
        pdf(
            &format!(
                "div{{display:grid;grid:50px/120px}}b{{direction:rtl;justify-self:{alignment};width:25px;background:red}}"
            ),
            body,
        )
    };
    assert_eq!(draw("self-start"), draw("end"));
    assert_eq!(draw("self-end"), draw("start"));
    assert_ne!(draw("self-start"), draw("start"));
}

#[test]
fn synthesis_support_does_not_change_string_literals_or_unsupported_values() {
    let paint = |test| {
        pdf(
            &format!(
                "b{{display:block;height:40px;background:red}}@supports ({test}){{b{{background:blue}}}}"
            ),
            "<b></b>",
        )
    };
    let base = paint("font-synthesis-style:bogus");
    assert_eq!(base, paint("font-synthesis-style:200"));
    assert_ne!(base, paint("font-synthesis-style:none"));
    assert_eq!(
        paint("font-synthesis-style:auto"),
        paint("FONT-Synthesis-Style: none")
    );
}

#[test]
fn body_counter_scope_is_distinct_from_the_page_margin() {
    let draw = |reset: &str| {
        pdf(
            &format!(
                "body{{{reset}}}span::before{{content:'Page ' counter(page) ' of ' counter(pages)}}"
            ),
            "<div> <span></span> </div>",
        )
    };
    assert_eq!(draw(""), draw("counter-reset:page 0 pages 0"));
    assert_ne!(draw(""), draw("counter-reset:page 1 pages 2"));
}

#[test]
fn percentage_tracks_are_resolved_before_mirroring() {
    let draw = |side: &str| {
        pdf(
            &format!(
                "section{{width:245.984375px;display:grid;grid-template-columns:{side} auto {side};gap:7px}}i{{height:14px;background:red}}"
            ),
            "<section dir=rtl><i></i><b></b><i></i></section>",
        )
    };
    assert_eq!(draw("32%"), draw("78.703125px"));
    assert_ne!(draw("32%"), draw("33%"));
}
