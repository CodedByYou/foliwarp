mod support;
use foliwarp::{AssetBundle, RenderOptions, render, render_with_options};

fn document(css: &str, body: &str) -> String {
    format!(
        "<!doctype html><html><head><style>@page{{size:400px 400px;margin:40px}}body{{margin:0}}div,section{{background:red;height:24px}}{css}</style></head><body>{body}</body></html>"
    )
}

#[test]
fn generated_margin_variables_require_opt_in() {
    let body = "<div></div>";
    let plain = document("", body);
    let extension = document("@page{--pagedjs-margin-top:90px!important}", body);
    let css = document("@page{margin-top:90px}", body);
    let native = |html| render(html, AssetBundle::new()).unwrap();
    let compat = |html| {
        render_with_options(html, AssetBundle::new(), RenderOptions { paged_js: true }).unwrap()
    };
    assert_eq!(native(&extension), native(&plain));
    assert_ne!(compat(&extension), compat(&plain));
    assert_eq!(compat(&extension), compat(&css));
    assert_eq!(native(&extension), native(&plain));
}

#[test]
fn named_page_moves_its_own_block() {
    let body = "<div></div><section></section>";
    let base = "section{page:appendix;break-before:page}";
    let source = document(base, body);
    let named = document(&format!("{base}@page appendix{{margin-top:80px}}"), body);
    let other = document(&format!("{base}@page unused{{margin-top:80px}}"), body);
    let native = |html| render(html, AssetBundle::new()).unwrap();
    assert_ne!(native(&named), native(&source));
    assert_eq!(native(&other), native(&source));
}

#[test]
fn running_layout_relational_rule_only_matches_ancestors() {
    let body = "<section class='host'><span><b class='flag'></b></span></section><section class='host'></section>";
    let paint = |css| render_with_options(&document(css,body), AssetBundle::new(), RenderOptions { paged_js: true }).unwrap();
    let actual = paint(".host { &:has(.flag) {background:blue} }");
    assert_eq!(actual, paint(".host:first-child {background:blue}"));
    assert_ne!(actual, paint(".host {background:blue}"));
    assert_ne!(actual, paint(""));
}

#[test]
fn equal_row_subgrid_uses_parent_gutter_unless_overridden() {
    let body = "<article><main><div></div><div></div></main></article>";
    let paint = |rule| {
        let css = format!("article{{display:grid;row-gap:8px;grid-template-rows:24px 24px}} main{{display:grid;grid-row:span 2;{rule}}}");
        render_with_options(&document(&css,body), AssetBundle::new(), RenderOptions { paged_js: true }).unwrap()
    };
    assert_eq!(paint("grid-template-rows:subgrid"),paint("row-gap:8px"));
    assert_eq!(paint("grid-template-rows:subgrid;row-gap:4px"),paint("row-gap:4px"));
    assert_ne!(paint("grid-template-rows:subgrid"),paint("row-gap:0"));
}

#[test]
fn nested_print_styles_do_not_leak_between_documents() {
    let paint = |color| {
        let css = format!(
            "/*{}*/ @page {{ @top-center {{ content:element(banner) }} }}
             header {{position:running(banner);background:{color};height:16px;width:40px}}
             .body {{background:{color}}}",
            "style ".repeat(100)
        );
        let html = document(&css, "<header></header><section class='body'></section>");
        render_with_options(&html, AssetBundle::new(), RenderOptions { paged_js: true }).unwrap()
    };
    let a = paint("blue");
    let b = paint("yellow");
    assert_ne!(a,b);
    for _ in 0..3 {
        assert_eq!(a,paint("blue"));
        assert_eq!(b,paint("yellow"));
    }
}

fn repeated_heading(intro: f32, color: &str, middle: f32, last: f32) -> Vec<u8> {
    let html = format!(
        r#"<!doctype html><style>
        @page {{size:400px 400px;margin:40px}}
        body {{margin:0}} .intro {{height:{intro}px}}
        .heading {{height:24.296875px;background:{color}}}
        .item {{height:216px;margin-top:4px;background:blue;break-inside:avoid}}
        .pagedjs_page:not(:first-child) .pagedjs_page_content > div {{padding-top:{middle}px}}
        .pagedjs_page:last-child .pagedjs_page_content > div {{padding-top:{last}px}}
        </style><div class="intro"></div><section data-repeat-container="true">
        <div class="heading" data-repeat-element="true"></div>
        <div class="item"></div><div class="item"></div><div class="item"></div></section>"#
    );
    render_with_options(&html, AssetBundle::new(), RenderOptions { paged_js: true }).unwrap()
}

#[test]
fn repeated_heading_respects_middle_and_last_sheet_padding() {
    let paint = |middle, last| repeated_heading(55.5, "red", middle, last);
    let original = paint(0., 0.);
    assert!(original != paint(1., 0.));
    assert!(original != paint(0., 1.));
    // 24.296875 + 4 + .25 rounds to 29, and with 2.5 it rounds to 31.
    assert!(paint(0.25, 2.5) == paint(1., 3.));
    assert!(original == paint(0.125, 0.125));
}

#[test]
fn first_sheet_rounding_does_not_move_later_sheets() {
    // Moving the unpainted heading across a half-pixel boundary changes
    // its snapped height from 25 to 24. Its CSS height and the first
    // painted item's snapped top stay constant. Exercise both padding
    // values so a spare pixel cannot mask a missing wrapper inset.
    let step = 1. / 64.;
    for padding in [0., 1.] {
        let paint = |intro| repeated_heading(intro, "transparent", padding, padding);
        let expected = paint(55.5);
        for intro in [55.5 - step, 55.5 + step] {
            assert!(paint(intro) == expected, "shift at {intro}px with {padding}px padding");
        }
    }
}

#[test]
fn bottom_aligned_text_keeps_its_sheet_origin_across_upstream_changes() {
    let mut fonts = AssetBundle::new();
    fonts
        .add_font_bytes(include_bytes!("../vendor/blitz-dom/assets/moz-bullet-font.otf").to_vec())
        .unwrap();
    let print = |height: f32| {
        let html = format!(
            r#"<!doctype html><style>
            @page {{size:400px 400px;margin:40.34375px 40px 40.296875px}}
            @page:first {{margin-top:40px}}
            body {{margin:0;font:10px/13px Bullet}}
            .cover {{height:260px}}
            .item {{height:{height}px;break-inside:avoid}}
            .pagedjs_page:last-child article {{
                display:flex;flex-direction:column;height:calc(100% - 5.625px)
            }}
            footer {{margin-top:auto;display:grid;padding-top:16px}}
            .empty {{height:15.59375px}}
            </style><article><div class="cover"></div><div class="item"></div>
            <footer><div><div class="empty"></div><div>•</div></div></footer></article>"#
        );
        render_with_options(&html, fonts.clone(), RenderOptions { paged_js: true }).unwrap()
    };
    // The auto margin absorbs the difference. On the second sheet the
    // text origin is 301.375px, which only snaps to 302 with its page phase.
    let expected = print(110.);
    assert!(support::objects(&expected).windows(9).any(|p| p == b"/FontFile"));
    for h in [110.5, 110.625, 110.75, 110.875] {
        assert!(print(h) == expected, "footer moved at {h}px");
    }
}

#[test]
fn reused_inline_rules_still_follow_each_documents_source_order() {
    let rule = |name| format!(
        "<style>/*{}*/header{{position:running({name})}}</style>",
        "style ".repeat(100)
    );
    let banner = rule("banner");
    let other = rule("other");
    let paint = |first: &str, second: &str| {
        let html = format!(
            "<!doctype html><style>@page{{size:400px 400px;margin:40px;\
             @top-center{{content:element(banner)}}}}body{{margin:0}}\
             header{{height:16px;width:48px;background:blue}}</style>\
             {first}{second}<header></header><main style='height:80px'></main>"
        );
        render_with_options(&html, AssetBundle::new(), RenderOptions { paged_js: true }).unwrap()
    };
    let visible = paint("", &banner);
    let absent = paint("", &other);
    assert!(visible != absent);
    for _ in 0..3 {
        assert!(paint(&other, &banner) == visible);
        assert!(paint(&banner, &other) == absent);
    }
}

#[test]
fn trailing_page_breaks_open_a_sheet_only_for_following_content() {
    let a = "<div class='cut'>A</div>";
    for (body, pages) in [
        (format!("<main>{a}</main>"), 1),
        (format!("<main><section>{a}</section></main>"), 1),
        (format!("<main>{a}{a}{a}</main>"), 3),
        (format!("<main>{a}</main><p>Next</p>"), 2),
        (format!("<main><section>{a}</section><p>Next</p></main>"), 2),
        (format!("<main><section class='cut'>{a}</section><p>Next</p></main>"), 2),
        (format!("<main class='cut'>{a}</main><p>Next</p>"), 2),
        (format!("<main>{a}<div class='cut'></div></main>"), 2),
        (format!("<main>{a}<div style='height:12px;background:blue'></div></main>"), 2),
    ] {
        let html = format!(
            "<!doctype html><style>@page{{size:400px 400px;margin:0}}body,p{{margin:0}}.cut{{height:200px;background:red;break-after:page}}</style>{body}"
        );
        for paged_js in [false, true] {
            let pdf = render_with_options(&html, AssetBundle::new(), RenderOptions { paged_js }).unwrap();
            let count = format!("/Count {pages}\n");
            assert!(
                support::objects(&pdf).windows(count.len()).any(|w| w == count.as_bytes()),
                "expected {pages} sheets for {body}, paged_js={paged_js}"
            );
        }
    }
}

#[test]
fn generated_sheets_already_contain_the_continuation_margin() {
    let css = ".pagedjs_page:not(:first-child){--pagedjs-margin-top:170px!important}";
    let page = "<div class='pagedjs_page'><div class='pagedjs_sheet'><div>A</div><div>B</div></div></div>";
    let sheets = format!("<div class='pagedjs_pages'>{page}{page}</div>");
    let print = |body: &str, rule: &str| {
        let html = format!(
            "<!doctype html><style>@page{{size:400px 400px;margin:0}}body{{margin:0}}.pagedjs_page{{height:360px;break-after:page}}.pagedjs_sheet>div,section{{height:180px;background:red}}{rule}</style>{body}"
        );
        render_with_options(&html, AssetBundle::new(), RenderOptions { paged_js: true }).unwrap()
    };
    let actual = print(&sheets, css);
    assert!(actual == print(&sheets, ""));
    assert!(support::objects(&actual).windows(9).any(|w| w == b"/Count 2\n"));

    // A source template may use selectors, a page number or a page class
    // without containing generated sheets. Its margin still applies.
    let raw = "<main data-page-number='1'><section></section><section></section><section></section><section></section></main>";
    assert!(print(raw, css) != print(raw, ""));
}

#[test]
fn empty_margin_histories_preserve_counters_on_later_pages() {
    let paint = |content: &str, extra: &str| {
        let rules = format!("@page{{@bottom-center{{content:{content}}}}}{extra}");
        let html = document(&rules, "<section></section><section style='break-before:page'></section>");
        render(&html, AssetBundle::new()).unwrap()
    };
    let expected = paint("counter(page)", "");
    assert_ne!(expected, paint("none", ""));
    for css in ["", ".a{display:none}", ".b{display: none}.a{display:none}"] {
        assert!(expected == paint("string(unset-name) counter(page)", css));
    }
}
