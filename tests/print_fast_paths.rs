mod support;

use foliwarp::{AssetBundle, RenderOptions, render_with_options};

fn render(html: &str) -> Vec<u8> {
    let mut assets = AssetBundle::new();
    assets
        .add_font_bytes(include_bytes!("support/pairs.ttf").to_vec())
        .unwrap();
    render_with_options(html, assets, RenderOptions { paged_js: true }).unwrap()
}

fn same(a: &[u8], b: &[u8]) {
    assert!(
        a == b,
        "PDFs first differ at byte {:?}",
        a.iter().zip(b).position(|(x, y)| x != y)
    );
}

fn numbered(n: usize, rule: &str) -> Vec<u8> {
    render(&format!(
        "<!doctype html><style>@page{{size:300px 300px;margin:10px}}body{{margin:0;font:16px/20px PairTest}}section{{break-after:page}}{rule}</style>{}",
        "<section>Test</section>".repeat(n)
    ))
}

#[test]
fn digit_reuse_and_the_tenth_page_match_literal_counters() {
    for n in [9, 10] {
        let rules: String = (1..=n)
            .map(|i| format!("section:nth-child({i})::before{{content:'Page {i} of {n}'}}"))
            .collect();
        let expected = numbered(n, &rules);
        let actual = numbered(
            n,
            "section::before{content:'Page ' counter(page) ' of ' counter(pages)}",
        );
        let marker = format!("/Count {n}\n");
        assert!(
            support::objects(&actual)
                .windows(marker.len())
                .any(|s| s == marker.as_bytes())
        );
        same(&actual, &expected);
    }
}

#[test]
fn roman_numerals_and_competing_rules_keep_the_cascade() {
    let roman = numbered(3, "section::before{content:counter(page, lower-roman)}");
    same(
        &roman,
        &numbered(
            3,
            "section::before{content:'i'}section:nth-child(2)::before{content:'ii'}section:nth-child(3)::before{content:'iii'}",
        ),
    );
    let both = numbered(
        3,
        "section::before{content:counter(page)}section::before{content:counter(pages)}",
    );
    same(&both, &numbered(3, "section::before{content:'3'}"));
}

#[test]
fn suppressed_nodes_do_not_end_a_named_sheet() {
    let print = |suffix: &str| {
        render(&format!(
            "<!doctype html><style>@page{{size:300px 400px;margin:20px}}body{{font:14px PairTest}}section{{page:other;break-before:page}}</style><article><p>Start</p><section>end</section></article>{suffix}"
        ))
    };
    let two = print("");
    for hidden in [
        "<script></script>",
        "<div hidden></div>",
        "<b style='display:none'>test</b>",
    ] {
        same(&two, &print(hidden));
    }
    for in_flow in [
        "<div>more</div>",
        "<span></span>",
        "<div style='break-before:page;height:0'></div>",
    ] {
        assert!(print(in_flow) != two);
    }
}
