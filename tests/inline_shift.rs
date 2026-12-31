//! A baseline shift changes both the glyph position and following line.
mod support;
use foliwarp::{AssetBundle, render};

#[test]
fn inline_baselines_follow_the_parent_font_in_normal_and_column_flow() {
    let mut assets = AssetBundle::new();
    assets
        .add_font_bytes(include_bytes!("../vendor/blitz-dom/assets/moz-bullet-font.otf").to_vec())
        .unwrap();

    for columns in ["", "columns:2"] {
        let print = |markup: &str| {
            let html = format!(
                "<!doctype html><style>@page{{margin:0;size:320px 240px}}\
                 body{{margin:0;font:12px/1.45 Bullet}}div{{{columns}}}\
                 p{{margin:0}}sub,sup,span{{font-size:10px}}</style>\
                 <div><p>•<br>•{markup}•<br>•</p><p>•<br>•</p></div>"
            );
            render(&html, assets.clone()).unwrap()
        };
        let baseline = print("<span>•</span>");
        let raised = print("<sup>•</sup>");
        let lowered = print("<sub>•</sub>");
        assert!(raised != baseline && lowered != baseline && raised != lowered);
        assert!(raised == print("<span style='vertical-align:super'>•</span>"));
        assert!(lowered == print("<span style='vertical-align:sub'>•</span>"));
        assert!(baseline == print("<sup style='vertical-align:baseline'>•</sup>"));
    }
}

#[test]
fn closed_menu_exposes_the_selected_option_only() {
    let mut assets = AssetBundle::new();
    assets
        .add_font_bytes(include_bytes!("../vendor/blitz-dom/assets/moz-bullet-font.otf").to_vec())
        .unwrap();
    let print = |options: &str| {
        let html = format!(
            "<!doctype html><style>body,select{{font-family:Bullet}}</style>\
             <div>•<select>{options}</select>•</div>"
        );
        render(&html, assets.clone()).unwrap()
    };
    let first = print("<option>•</option>");
    let second = print("<option>••</option>");
    assert!(first != second);
    assert!(print("<option>•</option><option selected>••</option>") == second);
    assert!(print("<option>•</option><option>••</option>") == first);
}

#[test]
fn repeated_groups_use_the_current_sheets_content_height() {
    let mut assets = AssetBundle::new();
    assets
        .add_font_bytes(include_bytes!("../vendor/blitz-dom/assets/moz-bullet-font.otf").to_vec())
        .unwrap();
    // Chrome 159 fits 14 body rows on the tall sheet and 12 on the
    // short sheet. Both reserve a 24px header and a 24px footer.
    for (cover, later) in [(0, 50), (50, 0)] {
        for (rows, pages) in [(26, 2), (27, 3)] {
            let html = format!(
                "<!doctype html><style>@page{{size:480px 400px;margin:{later}px 0 0}}\
                 @page :first{{margin-top:{cover}px}}body{{margin:0;font:12px/16px Bullet}}\
                 table{{border-collapse:collapse;width:100%}}thead,tfoot,tr{{break-inside:avoid}}\
                 td{{padding:4px 0;line-height:16px}}</style>\
                 <table><thead><tr><td>•</td></tr></thead><tbody>{}</tbody>\
                 <tfoot><tr><td>•</td></tr></tfoot></table>",
                "<tr><td>•</td></tr>".repeat(rows)
            );
            let pdf = render(&html, assets.clone()).unwrap();
            let marker = format!("/Count {pages}\n");
            assert!(
                support::objects(&pdf).windows(marker.len()).any(|s| s == marker.as_bytes()),
                "{rows} rows with cover margin {cover}"
            );
        }
    }
}
