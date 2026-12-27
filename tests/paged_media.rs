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
