//! Print jobs with dependencies across page and row boundaries.
use foliwarp::{AssetBundle, Engine};

fn engine(tagged: bool) -> Engine {
    let mut assets = AssetBundle::new();
    assets
        .add_font_bytes(include_bytes!("../vendor/blitz-dom/assets/moz-bullet-font.otf").to_vec())
        .unwrap();
    Engine::builder().assets(assets).tagged(tagged).build()
}

mod support;
use support::visit_packed;

fn packed_pages(pdf: &[u8]) -> usize {
    let mut pages = 0;
    visit_packed(pdf, |object| {
        if object.windows(12).any(|w| w.starts_with(b"/Type /Page") && !w[11].is_ascii_alphabetic()) {
            pages += 1;
        }
    });
    pages
}

#[test]
fn tagged_cells_keep_unique_content_links_across_object_batches() {
    let rows = "<tr><td>•</td><td>▪</td></tr>".repeat(150);
    let html = format!("<!doctype html><html lang='en'><style>@page{{size:500px 5000px}}\
        body{{font:10px/12px Bullet}}</style><table>{rows}</table></html>");
    let renderer = engine(true);
    let pdf = renderer.render(&html).unwrap();
    let mut links = std::collections::HashSet::new();
    visit_packed(&pdf, |body| {
        let obj = String::from_utf8_lossy(body);
        if obj.contains("/S /TD\n") {
            let page = obj.split_once("/Pg ").unwrap().1.split_whitespace().next().unwrap();
            let id = obj.split_once("/K [").unwrap().1.split_once(']').unwrap().0;
            assert!(links.insert((page.parse::<u32>().unwrap(), id.parse::<u32>().unwrap())));
        }
    });
    assert_eq!(links.len(), 300);
}

#[test]
fn an_auto_table_measures_cells_beyond_the_first_128_rows() {
    let renderer = engine(false);
    let first_width = |wide: usize| {
        let mut html = String::from(
            "<!doctype html><style>@page{size:300px 250px;margin:0}td{height:12px;padding:0}</style><table>",
        );
        for row in 1..=130 {
            let width = if row == wide { 150 } else { 20 };
            html.push_str(&format!("<tr><td id='cell{row}'><div style='width:{width}px;height:1px'></div></td><td></td></tr>"));
        }
        html.push_str("</table>");
        let layout = renderer.layout(&html).unwrap();
        let (&first, _) = layout
            .drawables
            .block_styles
            .iter()
            .find(|(_, cell)| cell.id.as_deref().is_some_and(|s| s == "cell1"))
            .unwrap();
        assert!(
            layout
                .geometry
                .values()
                .flat_map(|g| &g.fragments)
                .any(|f| f.page_index > 0)
        );
        layout.geometry[&first].fragments[0].width.to_f32()
    };
    assert!(first_width(129) > first_width(0));
    assert_eq!(first_width(129), first_width(1));
}

#[test]
fn deferred_links_keep_page_slots_across_plain_pages() {
    let html = "<!doctype html><html lang='en'><style>p+p{break-before:page}</style><p><a href='#end'>Go</a></p><p>Middle</p><p id='end'><a href='https://example.org'>End</a></p></html>";
    for tagged in [false, true] {
        let renderer = engine(tagged);
        let pdf = renderer.render(html).unwrap();
        let objects = support::objects(&pdf);
        let contains = |s: &[u8]| objects.windows(s.len()).any(|b| b == s);
        assert!(contains(b"/Count 3"));
        assert!(contains(b"/Annots"));
        assert!(contains(b"https://example.org"));
        assert_eq!(contains(b"/StructTreeRoot"), tagged);
        assert_eq!(pdf, renderer.render(html).unwrap());
    }
}

#[test]
fn repeated_rows_match_the_general_fragmenter_at_sheet_boundaries() {
    let renderer = engine(false);
    for lead in ["19.984375", "20", "20.015625"] {
        let mut html = format!(
            "<!doctype html><style>@page{{size:320px 240px;margin:10px}}body{{margin:0;font:12px/14px sans-serif}}table{{border-collapse:collapse;width:220px}}td,th{{height:20px;padding:0}}tr:nth-child(even){{background:#ded}}</style><div style='height:{lead}px'></div><table><thead><tr><th>A</th><th>B</th></tr></thead><tbody>"
        );
        for row in 1..=137 {
            html.push_str(&format!("<tr><td>{row}</td><td>xx</td></tr>"));
        }
        html.push_str("</tbody></table><p>After</p>");
        // An explicit span of one preserves layout but rejects the compact
        // path after many pages have already been planned.
        let explicit = html.replace("<td>129</td>", "<td colspan='1'>129</td>");
        let pdf = renderer.render(&html).unwrap();
        let reference = renderer.render(&explicit).unwrap();
        assert!(pdf == reference, "different page contents at lead {lead}");
        let layout = renderer.layout(&html).unwrap();
        assert!(layout.geometry.values().any(|g| g.fragments.len() >= 12));
    }
}

#[test]
fn only_auto_tracks_depend_on_a_late_text_run() {
    let renderer = engine(false);
    let width = |mode: &str, wide: usize| {
        let mut html = format!(
            "<!doctype html><style>@page{{size:400px 310px;margin:0}}table{{width:350px;table-layout:{mode};border-collapse:collapse}}td{{font:12px/16px sans-serif;padding:1.5px;border:1px solid red}}</style><table>"
        );
        for row in 1..=140 {
            let label = if row == wide { "••••••••" } else { "•" };
            html.push_str(&format!("<tr><td id='a{row}'>{label}</td><td>•</td></tr>"));
        }
        html.push_str("</table>");
        let layout = renderer.layout(&html).unwrap();
        let (&first, _) = layout
            .drawables
            .block_styles
            .iter()
            .find(|(_, cell)| cell.id.as_deref().is_some_and(|s| s == "a1"))
            .unwrap();
        layout.geometry[&first].fragments[0].width.to_f32()
    };
    assert_eq!(width("fixed", 0), width("fixed", 140));
    assert!(width("auto", 140) > width("auto", 0));
    assert_eq!(width("auto", 140), width("auto", 1));
}

#[test]
fn regular_rows_match_general_grid_on_late_non_text_cells() {
    let renderer = engine(false);
    for mode in ["auto", "fixed"] {
        let mut html = format!(
            "<!doctype html><style>@page{{size:300px 210px;margin:5px}}table{{width:264.25px;table-layout:{mode};border-collapse:collapse}}td{{font:12px/15px sans-serif;padding:1.5px;border-bottom:1px solid blue}}tr:nth-child(3n){{border-top:2px solid green}}td+td{{border-left:3px solid red}}</style><table>"
        );
        for row in 0..141 {
            html.push_str(&format!("<tr><td>{row}</td><td>• • • • • •</td></tr>"));
        }
        html.push_str("</table><p>After</p>");
        // A comment is inert for shaping but disqualifies the last row
        // from the single-text-child path. No earlier row may be committed.
        let general = html.replace(">140</td>", ">140<!--end--></td>");
        assert!(renderer.render(&html).unwrap() == renderer.render(&general).unwrap());
    }
}

#[test]
fn prepared_cell_lines_preserve_mixed_heights_and_hard_breaks() {
    let renderer = engine(false);
    let mut html = String::from(
        "<!doctype html><style>@page{size:310px 202px;margin:6px}table{table-layout:fixed;width:272.5px;border-collapse:collapse}td{font:12px/15.5px sans-serif;padding:2.25px;border:1px solid}td:first-child{text-align:right}td+td{text-align:center;white-space:pre}tr:nth-child(3n) td+td{font-size:17px;line-height:23px}</style><table>",
    );
    for row in 0..60 {
        let label = if row % 7 == 0 { "•\n••" } else { "••" };
        html.push_str(&format!("<tr><td>{row}</td><td>{label}</td></tr>"));
    }
    html.push_str("</table><p>Following block</p>");
    // Leave text and styling unchanged but force full grid placement.
    let general = html.replace(">59</td>", ">59<!--end--></td>");
    assert!(renderer.render(&html).unwrap() == renderer.render(&general).unwrap());
}

#[test]
fn batched_headers_and_last_border_match_the_general_page_breaks() {
    let renderer = engine(false);
    for leading in ["8.984375", "9", "9.015625"] {
        let mut html = format!(
            "<!doctype html><style>@page{{size:310px 202px;margin:6px}}body{{margin:0}}table{{width:272px;table-layout:fixed;border-collapse:collapse}}td,th{{font:12px/16px sans-serif;padding:1px;border:1px solid}}tbody tr:last-child td:last-child{{border-bottom:3px solid}}</style><div style='height:{leading}px'></div><table><thead><tr><th>A</th><th>B</th></tr></thead><tbody>"
        );
        for row in 0..120 {
            html.push_str(&format!("<tr><td>{row}</td><td>•</td></tr>"));
        }
        html.push_str("</tbody></table><p>Following block</p>");
        let general = html.replace("<td>119</td>", "<td colspan='1'>119</td>");
        assert!(renderer.render(&html).unwrap() == renderer.render(&general).unwrap());
    }
}

#[test]
fn shared_table_lines_keep_local_paint_and_alignment() {
    // Identical text in differently sized and colored cells. A comment
    // changes neither the text nor the CSS, but rules out single-child reuse.
    let mut html = String::from(
        "<!doctype html><style>@page{size:360px 312px;margin:7px}table{width:310px;table-layout:fixed;border-collapse:collapse}td{padding:1px;border:1px solid #456;font:12px/14.5px sans-serif}td:first-child{width:84px}td+td{text-align:center}td:last-child{text-align:right}tr:nth-child(2n) td{color:#f00}tr:nth-child(3n) td{color:#00f}tr:nth-child(5n) td{padding-left:6px}tr:nth-child(7n) td{font-size:13px}</style><table>",
    );
    for row in 0..350 {
        html.push_str(&format!(
            "<tr><td>{row}</td><td>••</td><td>••</td><td>••</td></tr>"
        ));
    }
    html.push_str("</table><p>After</p>");
    let general = html.replace("</td>", "<!--end--></td>");
    for tagged in [false, true] {
        let renderer = engine(tagged);
        assert!(
            renderer.render(&html).unwrap() == renderer.render(&general).unwrap(),
            "shared cell paint changed, tagged={tagged}"
        );
    }
}

#[test]
fn terminal_table_replay_matches_complete_layout_including_late_changes() {
    use std::fmt::Write;

    let renderer = engine(false);
    for (rows, mode, late) in [
        (302, "fixed", "A"),
        (303, "auto", "A"),
        (305, "auto", "Wider than anything in the initial window"),
        (304, "fixed", "a long line of many words ".repeat(5).trim()),
        (306, "fixed", "<b>nested</b>"),
    ] {
        let mut html = format!(
            r#"<!doctype html><html><head><style>
            @page {{ size: 480px 390px; margin: 9px }}
            body {{ margin: 0; font-size: 12px; line-height: 1.25 }}
            table {{ width:100%; table-layout:{mode}; border-collapse:collapse }}
            th {{ border-bottom:1px solid blue }}
            td {{ padding:2.5px; border-bottom:1px solid red }}
            tr:nth-child(even) td {{ background-color:#dddddd }}
            td.amount {{ text-align:right }}
            </style></head><body><table><thead><tr>
            <th>Key</th><th>Name</th><th>Units</th><th>Code</th></tr></thead><tbody>"#
        );
        for i in 0..rows {
            let value = if i == 273 { late } else { "A" };
            write!(
                html,
                r#"<tr><td>R{:03}</td><td>{value}</td><td class="amount">100</td><td>B</td></tr>"#,
                i
            )
            .unwrap();
        }
        html.push_str("</tbody></table></body></html>");
        // An equivalent start tag outside the narrow streaming grammar
        // forces the full DOM, layout and fragmentation path.
        let reference = renderer.render(&html.replace("<tbody>", "<tbody >")).unwrap();
        let actual = renderer.render(&html).unwrap();
        assert!(actual == reference, "{mode}, {rows} rows, late value {late}");
    }
}

#[test]
fn shared_cell_lines_survive_changes_of_script_and_pdf_string_escapes() {
    use std::fmt::Write;
    let renderer = engine(false);
    let mut html = String::from(
        r#"<!doctype html><html><head><style>
        @page { size: 600px 265px; margin: 10px }
        body { margin: 0; font-size: 11.5px; line-height: 1.25 }
        table { width: 100%; table-layout: fixed; border-collapse: collapse }
        td { padding: 2px; border-bottom: 1px solid blue }
        td.qty { text-align: right; letter-spacing: .125px }
        tr:nth-child(even) td { color: #456 }
        </style></head><body><table><thead><tr>
        <th>Ref</th><th>Label</th><th>Qty</th><th>Status</th></tr></thead><tbody>"#,
    );
    for i in 0..409 {
        let label = match i {
            369 => "مرحبا",
            370 => "café",
            _ => ["AV", "office", "(ok)", r"x\y"][(i / 2) % 4],
        };
        write!(
            html,
            r#"<tr><td>{i:04}</td><td>{label}</td><td class="qty">{}.50</td><td>OK</td></tr>"#,
            i % 23
        )
        .unwrap();
    }
    html.push_str("</tbody></table></body></html>");
    for input in [html.replace("مرحبا", "ffi").replace("café", "AV"), html] {
        let expected = renderer.render(&input.replace("<tbody>", "<tbody >")).unwrap();
        for _ in 0..2 {
            assert!(renderer.render(&input).unwrap() == expected);
        }
    }
}

#[test]
fn changing_digit_runs_match_full_shaping_with_late_script_changes() {
    use std::fmt::Write;
    // A local face allows running the same test with proportional, tabular,
    // kerned and contextual figures without distributing font files.
    let renderer = if let Some(path) = std::env::var_os("FOLIWARP_TEST_TTF") {
        let mut assets = AssetBundle::new();
        assets.add_font_bytes(std::fs::read(path).unwrap()).unwrap();
        Engine::builder().assets(assets).tagged(false).build()
    } else {
        engine(false)
    };
    for mode in ["auto", "fixed"] {
        let mut html = format!(
            r#"<!doctype html><html><head><style>
            @page {{ size: 640px 410px; margin: 12px }}
            body {{ margin:0; font-size:12px; line-height:1.3 }}
            table {{ width:100%; border-collapse:collapse; table-layout:{mode} }}
            th {{ border-bottom:1px solid blue }}
            td {{ padding:3px; border-bottom:1px solid black }}
            td.num {{ text-align:right }}
            tr:nth-child(even) td {{ color:#256 }}
            </style></head><body><table><thead><tr>
            <th>Ref</th><th>Time</th><th>Units</th><th>Label</th></tr></thead><tbody>"#
        );
        for i in 0..512 {
            write!(
                html,
                r#"<tr><td>R-{:05}</td><td>{:02}:{:02}</td><td class="num">{:03}</td><td>{}</td></tr>"#,
                (i * 137) % 10000,
                (i / 60) % 24,
                i % 60,
                (i * 19) % 1000,
                if i % 7 == 0 { "01" } else { "10" }
            )
            .unwrap();
        }
        html.push_str("</tbody></table></body></html>");
        for input in [html.clone(), html.replace("R-00000", "R-99"), html.replacen("08:28", "١٢:٣٤", 1)] {
            let expected = renderer.render(&input.replace("<tbody>", "<tbody >")).unwrap();
            assert!(renderer.render(&input).unwrap() == expected, "{mode}");
        }
    }
}

#[test]
fn general_table_layout_never_returns_a_truncated_prefix() {
    let renderer = engine(true);
    let rows = "<tr><td>x</td></tr>".repeat(i16::MAX as usize);
    let html = format!("<table><thead><tr><th>Title</th></tr></thead><tbody>{rows}</tbody></table>");
    let error = renderer.render(&html).unwrap_err();
    assert!(error.to_string().contains("32767 rows"), "{error}");
    renderer.render("<p>Still available</p>").unwrap();
}

#[test]
fn broken_image_data_does_not_discard_the_document() {
    let mut assets = AssetBundle::new();
    assets
        .add_font_bytes(include_bytes!("../vendor/blitz-dom/assets/moz-bullet-font.otf").to_vec())
        .unwrap();
    let render = |data: &str| {
        let html = format!(r#"<p>Before</p><img width="32" height="32" src="data:image/{data}"><p>After</p>"#);
        foliwarp::render(&html, assets.clone()).unwrap()
    };
    let gif = render("gif;base64,R0lGODlhAQABAAAAACwAAAAAAQABAAA=");
    let png = render("png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8A=");
    let valid = render("png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC");
    let has_image = |pdf: &[u8]| pdf.windows(15).any(|bytes| bytes == b"/Subtype /Image");
    assert!(!has_image(&gif) && !has_image(&png));
    assert!(has_image(&valid));
}

#[test]
fn table_replay_preserves_row_variants_and_content_around_the_table() {
    use std::fmt::Write;
    let mut assets = AssetBundle::new();
    assets
        .add_font_bytes(include_bytes!("../vendor/blitz-dom/assets/moz-bullet-font.otf").to_vec())
        .unwrap();
    for paged in [false, true] {
        let renderer = Engine::builder().assets(assets.clone()).paged_js(paged).build();
        for n in [247, 300, 321] {
            let mut h = String::from(r#"<!doctype html><html><head><style>
                @page {size:460px 360px; margin:9px}
                body {margin:0; font:12px/1.25 sans-serif}
                /* alternating rows */ table {width:100%;table-layout:fixed;border-collapse:collapse}
                td {padding:2.5px;border-bottom:1px solid red}
                tr:nth-child(even) td {background:#ddd}
                .em {background:#ccc} .em td {color:blue} .num {text-align:right}
                </style></head><body><table class="data" data-category="list">
                <thead><tr><th>Ref</th><th>Name</th><th>Units</th></tr></thead><tbody>"#);
            for i in 0..n {
                let name = if i % 7 == 0 { "" } else { "A&amp;B &#x43; &copy;" };
                let style = if i % 3 == 0 { "num" } else { "value" };
                let row = if i == n - 2 { " class='em'" } else { "" };
                write!(h, r#"<tr{row}><td>{i}</td><td>{name}</td><td class="{style}">10</td></tr>"#).unwrap();
            }
            h.push_str("</tbody>");
            if n == 300 {
                h.push_str("<tfoot><tr><td>Total</td><td>All</td><td>300</td></tr></tfoot>");
            }
            h.push_str("</table><p>End of list</p></body></html>");
            let reference = renderer.render(&h.replace("<tbody>", "<tbody >")).unwrap();
            assert!(reference == renderer.render(&h).unwrap(), "{n} rows, paged={paged}");
        }
    }
}

#[test]
fn paged_replay_crosses_the_signed_row_limit() {
    let mut assets = AssetBundle::new();
    assets
        .add_font_bytes(include_bytes!("../vendor/blitz-dom/assets/moz-bullet-font.otf").to_vec())
        .unwrap();
    let renderer = Engine::builder().assets(assets).tagged(false).paged_js(true).build();
    // A fallback here must fail the grid guard, so equality by fallback
    // cannot conceal a loss of replay eligibility.
    let mut html = String::from(r#"<!doctype html><html><head><style>
        @page {size:400px 400px;margin:0}
        body {margin:0;font:10px/20px sans-serif}
        /* fixed tracks */ table {width:100%;table-layout:fixed;border-collapse:collapse}
        th,td {padding:0;border-bottom:1px solid red} .alt {background:#ddd}
        </style></head><body><table class="data"><thead><tr><th>•</th><th>•</th></tr></thead><tbody>"#);
    html.push_str(&r#"<tr><td>&#8226;</td><td>•</td></tr><tr class="alt"><td class="number">•</td><td>•</td></tr>"#.repeat(16384));
    html.push_str("</tbody></table></body></html>");
    let pdf = renderer.render(&html).unwrap();
    let pages = packed_pages(&pdf);
    // One 21px header leaves space for 18 complete 21px body rows.
    assert_eq!(pages, 32768usize.div_ceil(18));
}

#[test]
fn sink_matches_bytes_across_short_writes_and_never_retries_a_failed_prefix() {
    use std::io::{self, Write};
    struct Partials {
        bytes: Vec<u8>,
        stop_at: usize,
        failed: bool,
    }
    impl Write for Partials {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            assert!(!self.failed, "retried after failure");
            if self.bytes.len() >= self.stop_at {
                self.failed = true;
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            let n = data.len().min(997);
            self.bytes.extend_from_slice(&data[..n]);
            Ok(n)
        }
        fn flush(&mut self) -> io::Result<()> {
            panic!("only the caller may flush")
        }
    }
    let renderer = engine(false);
    let html = format!(
        "<!doctype html><title>Output</title><style>p+p{{break-before:page}}</style>{}",
        "<p>• • •</p>".repeat(960)
    );
    let expected = renderer.render(&html).unwrap();
    assert!(expected.len() > 131072);
    let mut sink = Partials { bytes: Vec::new(), stop_at: 66000, failed: false };
    let err = renderer.render_to(&html, &mut sink).unwrap_err();
    assert!(err.to_string().contains("IO error") && sink.failed);
    assert!(expected.starts_with(&sink.bytes));
    sink.bytes.clear();
    sink.failed = false;
    sink.stop_at = usize::MAX;
    renderer.render_to(&html, &mut sink).unwrap();
    assert!(expected == sink.bytes);
}

#[test]
fn writer_does_not_observe_rejected_layout_or_a_speculative_table() {
    let renderer = engine(true);
    let html = format!("<table>{}</table>", "<tr><td>•</td></tr>".repeat(32768));
    let mut output = Vec::new();
    assert!(renderer.render_to(&html, &mut output).is_err());
    assert!(output.is_empty());
}

#[test]
fn automatic_table_replay_measures_a_wider_value_with_fewer_source_bytes() {
    let renderer = engine(false);
    // The literal pair is wider than the longer source entity. A length
    // probe alone misses it. Force a real replay by exceeding the grid limit.
    let row = "<tr><td>&#8226;</td><td>•</td></tr>";
    let mut html = String::from(r#"<!doctype html><html><head><style>
        @page {size:400px 400px;margin:0}
        body {margin:0;font:10px/20px sans-serif}
        table {width:100%;border-collapse:collapse}
        th,td {padding:0;border-bottom:1px solid red}
        </style></head><body><table><thead><tr><th>•</th><th>•</th></tr></thead><tbody>"#);
    html.push_str(&row.repeat(32768 - 13));
    html.push_str("<tr><td>••</td><td>•</td></tr>");
    html.push_str(&row.repeat(12));
    html.push_str("</tbody></table></body></html>");
    let mut pdf = Vec::new();
    renderer.render_to(&html, &mut pdf).unwrap();
    let pages = packed_pages(&pdf);
    assert_eq!(pages, 32768usize.div_ceil(18));
}

#[test]
fn pipelined_table_matches_serial_layout_after_a_rejected_write() {
    let renderer = engine(false);
    let mut html = String::from(r#"<!doctype html><html><head><style>
        @page {size:400px 400px;margin:0}
        body {margin:0;font:10px/20px sans-serif}
        table {width:100%;table-layout:fixed;border-collapse:collapse}
        th,td {padding:0;border-bottom:1px solid red}
        tr:nth-child(even) td {background:#ddd}
        </style></head><body><table><thead><tr><th>•</th><th>•</th></tr></thead><tbody>"#);
    for i in 0..2400 {
        html.push_str("<tr><td>•</td><td>");
        html.push_str(&"•".repeat(i % 7 + 1));
        html.push_str("</td></tr>");
    }
    html.push_str("</tbody></table></body></html>");
    let reference = renderer.render(&html.replace("<tbody>", "<tbody >")).unwrap();
    assert!(reference.len() > 64 * 1024);
    assert!(renderer.render(&html).unwrap() == reference);
    let mut short = [0u8; 127];
    assert!(renderer.render_to(&html, &mut short.as_mut_slice()).is_err());
    assert!(reference.starts_with(&short));
    let mut out = Vec::new();
    renderer.render_to(&html, &mut out).unwrap();
    assert!(out == reference);
}

#[test]
fn empty_cells_do_not_repeat_the_preview_pages_closing_border() {
    let renderer = engine(false);
    let mut html = String::from(r#"<!doctype html><html><head><style>
        @page {size:400px 390px;margin:15mm 12mm}
        body {margin:0;font:12px/15.5px sans-serif}
        table {width:100%;table-layout:fixed;border-collapse:collapse}
        th,td {padding:4px 6px;border-bottom:0.75px solid #ddd}
        </style></head><body><table><thead><tr><th>••••</th><th>••••</th></tr></thead><tbody>"#);
    // The first empty cell closes a preview page. Its slot later occurs
    // inside pages as well. One in 34 cells is empty.
    for row in 0..512 {
        html.push_str("<tr><td>••••</td><td>");
        if row % 17 != 9 {
            html.push_str("••••");
        }
        html.push_str("</td></tr>");
    }
    html.push_str("</tbody></table></body></html>");
    let general = renderer.render(&html.replace("<tbody>", "<tbody >")).unwrap();
    assert!(renderer.render(&html).unwrap() == general);
    let mut sink = Vec::new();
    renderer.render_to(&html, &mut sink).unwrap();
    assert!(sink == general);
}

#[test]
fn tabular_ink_and_page_counters_match_general_layout() {
    use std::fmt::Write;
    let renderer = if let Some(path) = std::env::var_os("FOLIWARP_TEST_TTF") {
        let mut assets = AssetBundle::new();
        assets.add_font_bytes(std::fs::read(path).unwrap()).unwrap();
        Engine::builder().assets(assets).tagged(false).build()
    } else {
        engine(false)
    };
    let mut html = String::from(
        r#"<!doctype html><html><head><style>
        @page {size:480px 156px; margin:24px;
          @top-left {content:"Batch"}
          @top-right {content:"Sheet " counter(page) " / " counter(pages)}
          @bottom-left {content:counter(page)}
        }
        body {margin:0; font-size:12px; line-height:16.25px}
        table {width:100%; border-collapse:collapse}
        td {padding:1.25px; border-bottom:1px solid #345}
        td.sum {text-align:right}
        tr:nth-child(even) td {background:#eef}
        </style></head><body><table><thead><tr>
        <th>Lot</th><th>Cost</th><th>Units</th></tr></thead><tbody>"#,
    );
    for i in 0..520 {
        let symbol = ["£", "€", "$"][i % 3];
        write!(
            html,
            r#"<tr><td>A{:04}</td><td class="sum">{}{:03}.{:02}</td><td>{:04}</td></tr>"#,
            i,
            symbol,
            i * 7 % 1000,
            i * 9 % 100,
            9999 - i
        )
        .unwrap();
    }
    html.push_str("</tbody></table></body></html>");
    for input in [
        html.clone(),
        html.replace("A0427", "A٤٢٧"),
        html.replace("counter(page)", "counter(page, lower-roman)"),
    ] {
        let general = renderer
            .render(&input.replace("<tbody>", "<tbody >"))
            .unwrap();
        assert!(renderer.render(&input).unwrap() == general);
    }
}

#[test]
fn tagged_table_text_is_linked_to_its_own_cell() {
    let html = "<!doctype html><html lang='en'><style>body{font:14px Bullet}</style>\
        <table><tr><th>•</th><th>▪</th></tr><tr><td>◦</td><td>•</td></tr>\
        <tr><td><p>▪</p><div>•</div></td><td></td></tr></table></html>";
    let bytes = engine(true).render(html).unwrap();
    let bytes = support::objects(&bytes);
    // A tag alone is insufficient. Direct text needs a page and a content ID.
    let pdf = String::from_utf8_lossy(&bytes);
    let mut ids = Vec::new();
    let mut cells = 0;
    let mut nested_text = false;
    for object in pdf.split("endobj") {
        if object.contains("/S /Div\n") && object.contains("/Pg ") {
            nested_text = true;
        }
        if object.contains("/S /TD\n") || object.contains("/S /TH\n") {
            cells += 1;
            let (_, list) = object.split_once("/K [").unwrap();
            let (kids, _) = list.split_once(']').unwrap();
            // The empty cell owns no content. Nested blocks own their marks.
            if kids.is_empty() || kids.ends_with(" R") {
                continue;
            }
            assert!(object.contains("/Pg "));
            ids.push(kids.parse::<u32>().unwrap());
        }
    }
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(cells, 6);
    assert_eq!(ids.len(), 4);
    assert!(nested_text);
    assert!(pdf.contains("/StructParents "));
}

#[test]
fn static_label_substitutions_and_digit_sensitive_context_match_full_layout() {
    use std::fmt::Write;
    let mut assets = AssetBundle::new();
    assets.add_font_bytes(include_bytes!("support/templates.ttf").to_vec()).unwrap();
    let renderer = Engine::builder().assets(assets).tagged(false).build();
    let mut html = String::from(
        "<!doctype html><style>@page{size:590px 430px;margin:12px}body{margin:0;font:13px/18px PairTest}\
         table{width:100%;border-collapse:collapse;table-layout:fixed}td{padding:1px 4px}</style>\
         <table><thead><tr><th>Key</th><th>Ref</th><th>Count</th></tr></thead><tbody>",
    );
    for i in 0..512 {
        let n = (137 * i) % 10000;
        write!(html, "<tr><td>Order {n:04}</td><td>X{n:04}</td><td>{n:04}.11</td></tr>").unwrap();
    }
    html.push_str("</tbody></table>");
    let full = renderer.render(&html.replace("<tbody>", "<tbody >")).unwrap();
    assert!(renderer.render(&html).unwrap() == full);
}

#[test]
fn unpainted_rows_preserve_page_origin_and_live_subset_widths() {
    use std::fmt::Write;
    let mut assets = AssetBundle::new();
    assets.add_font_bytes(include_bytes!("support/binary-pairs.ttf").to_vec()).unwrap();
    let renderer = Engine::builder().assets(assets).tagged(false).build();
    for (size, pad, rule) in [
        ("12", "1", ""),
        ("12", "1.25", "td:last-child{background:#eee}"),
        ("12.3", "1.5", "td:last-child{border-bottom:1px solid}"),
    ] {
        let mut html = format!(
            "<!doctype html><style>@page{{size:800px 920px;margin:20px}}body{{margin:0;font:{size}px/18px PairTest}}\
             table{{width:100%;border-collapse:collapse;table-layout:fixed}}td,th{{padding:{pad}px 4px}}th{{font-weight:400}}{rule}</style>\
             <table><thead><tr><th>Label</th><th>ID</th><th>Total</th></tr></thead><tbody>"
        );
        for i in 0..512 {
            let n = (137 * i) % 10000;
            write!(html, "<tr><td>Order {n:04}</td><td>X{n:04}</td><td>{n:04}.11</td></tr>").unwrap();
        }
        html.push_str("</tbody></table>");
        let full = renderer.render(&html.replace("<tbody>", "<tbody >")).unwrap();
        assert!(renderer.render(&html).unwrap() == full, "size {size}, padding {pad}");
    }
}

#[test]
fn page_worker_preserves_kerned_and_fallback_cells_across_batch_limits() {
    use std::fmt::Write;
    let mut assets = AssetBundle::new();
    assets.add_font_bytes(include_bytes!("support/binary-pairs.ttf").to_vec()).unwrap();
    let renderer = Engine::builder().assets(assets).tagged(false).build();
    // 16+ sheets, including a taller layout with more than 256 runs per
    // page. Alternate kerned labels, PDF string escapes and ordinary runs.
    for (height, rows) in [(520, 600), (840, 800)] {
        let mut html = format!(
            "<!doctype html><style>@page{{size:960px {height}px;margin:20px}}\
             body{{margin:0;font:12px/18px PairTest}}table{{width:100%;border-collapse:collapse;table-layout:fixed}}\
             td,th{{padding:1px 4px}}th{{font-weight:400}}</style>\
             <table><thead><tr><th>Order</th><th>Item</th><th>Units</th><th>Total</th><th>A</th><th>B</th><th>C</th><th>D</th></tr></thead><tbody>"
        );
        for i in 0..rows {
            write!(html, "<tr><td>Sale {i:04}</td><td>(11) Item {i:04}</td><td>Box 111</td><td>{i:04}.00</td><td>12</td><td>25</td><td>34</td><td>56</td></tr>").unwrap();
        }
        html.push_str("</tbody></table>");
        let reference = renderer.render(&html.replace("<tbody>", "<tbody >")).unwrap();
        let pdf = renderer.render(&html).unwrap();
        assert!(packed_pages(&pdf) >= 16);
        assert!(pdf == reference, "page height {height}");
    }
}

#[test]
fn worker_defaults_do_not_mix_author_styles_or_table_modes() {
    let renderer = engine(false);
    let cases = ["", " rules='all'"].map(|attrs| {
        ["red", "blue"].map(|color| {
            let html = format!(
                "<!doctype html><style>td{{background:{color};font:18px Bullet}}</style>\
                 <table{attrs}><tr><td>•</td><td>▪</td></tr></table>"
            );
            let pdf = renderer.render(&html).unwrap();
            (html, pdf)
        })
    });
    assert_ne!(cases[0][0].1, cases[0][1].1);
    std::thread::scope(|scope| {
        for offset in 0..6 {
            let cases = &cases;
            let renderer = &renderer;
            scope.spawn(move || {
                for i in 0..12 {
                    let (html, expected) = &cases[(offset + i) % 2][(offset + i / 2) % 2];
                    assert_eq!(renderer.render(html).unwrap().as_slice(), expected.as_slice());
                }
            });
        }
    });
}

#[test]
fn short_preview_preserves_repeated_headers_and_late_widths() {
    use std::fmt::Write;
    let mut assets = AssetBundle::new();
    assets.add_font_bytes(include_bytes!("support/binary-pairs.ttf").to_vec()).unwrap();
    let renderer = Engine::builder().assets(assets).tagged(false).build();
    for (mode, count) in [("auto", 607), ("fixed", 608)] {
        // One preview fits well inside the first sheet. The full table
        // crosses multiple pages, with a new maximum near the end.
        let mut html = format!(
            "<!doctype html><style>@page{{size:640px 1200px;margin:20px}}\
             body{{margin:0;font:12px/17.25px PairTest}}\
             table{{width:100%;border-collapse:collapse;table-layout:{mode}}}\
             th{{padding:4.25px;background:#348;color:white;border-bottom:1px solid #555}}\
             td{{padding:2px;border-bottom:1px solid #ccc}}\
             tr:nth-child(even) td{{background:#eee}}</style>\
             <p>Intro</p><table><thead><tr><th>ID</th><th>Label</th></tr></thead><tbody>"
        );
        for i in 0..count {
            let label = if i == 281 { "WWWWWWWW" } else if i % 31 == 8 { "" } else { "Wi" };
            write!(html, "<tr><td>{i}</td><td>{label}</td></tr>").unwrap();
        }
        html.push_str("</tbody></table>");
        assert!(html.len() >= 16384);
        let general = renderer.render(&html.replace("<tbody>", "<tbody >")).unwrap();
        assert!(packed_pages(&general) > 2);
        assert!(renderer.render(&html).unwrap() == general);
        let mut bytes = Vec::new();
        renderer.render_to(&html, &mut bytes).unwrap();
        assert!(bytes == general);
    }
}

#[test]
fn ordinary_numeric_cells_match_independent_inline_shapes() {
    use std::fmt::Write;
    // X1 and X2 may trigger contextual substitutions, and 11 can be kerned.
    // Force independent shaping with a neutral inline wrapper in the control.
    let mut html = String::from(
        "<!doctype html><style>@page{size:260px 300px;margin:10px}
        body{margin:0;font:12px/15px PairTest}table{width:100%;border-collapse:collapse}
        td{border-bottom:1px solid #369;padding:2px}tr:nth-child(even) td{color:blue;background:#eee}
        td:last-child{text-align:right}tr:nth-child(7n) td{font-size:13px}</style><table><tbody>",
    );
    for i in 0..60 {
        write!(html, "<tr><td>X{i:02}</td><td>{:02}.11%</td><td>${:02}.75</td></tr>",
            i * 17 % 100, i * 23 % 100).unwrap();
    }
    html.push_str("</tbody></table>");
    let control = html.replace("<td>", "<td><span>").replace("</td>", "</span></td>");
    for face in [
        &include_bytes!("support/pairs.ttf")[..],
        &include_bytes!("support/templates.ttf")[..],
        &include_bytes!("support/binary-pairs.ttf")[..],
    ] {
        let mut assets = AssetBundle::new();
        assets.add_font_bytes(face.to_vec()).unwrap();
        let engine = Engine::builder().assets(assets).tagged(false).build();
        let reference = engine.render(&control).unwrap();
        assert!(packed_pages(&reference) > 1);
        assert!(engine.render(&html).unwrap() == reference);
        let mut streamed = Vec::new();
        engine.render_to(&html, &mut streamed).unwrap();
        assert!(streamed == reference);
    }
}

#[test]
fn initial_print_defaults_follow_the_parsed_tree() {
    let renderer = engine(false);
    let cases = [
        "<table><tr><td>•</td></tr></table>",
        "<table align=center frame=box border=2><caption>•</caption><tr><td>•</td></tr></table>",
        "<details open><summary>•</summary>▪</details><ol><li>•</li></ol>",
        "<table><tr><td><input type=checkbox checked></td></tr></table>",
        "<canvas height=20 width=40></canvas><video></video><audio controls></audio>",
    ];
    for content in cases.iter().chain(cases.iter().rev()) {
        let html = format!(
            "<!doctype html><style>body{{font:14px Bullet}}td{{color:#345}}\
             caption{{color:#456}}</style>{content}"
        );
        // A hidden legacy table requires the complete UA sheet. The visible
        // subtree must have identical defaults before and after switching.
        let before = renderer.render(&html).unwrap();
        let full = renderer.render(&format!(
            "{html}<table style='display:none' rules='all'></table>"
        )).unwrap();
        assert!(before == full, "{content}");
        assert!(renderer.render(&html).unwrap() == before);
    }
}

#[test]
fn print_selectors_observe_siblings_and_keep_classless_inline_breaks() {
    let renderer = engine(false);
    let pages = |selector: &str, inline: &str| {
        // Enough nodes and rules to exercise the selector memo as well as
        // the adjacent-sibling path that cannot use it.
        let padding = "<i></i>".repeat(270);
        let html = format!(
            "<!doctype html><style>@page{{size:320px 320px;margin:0}}\
             body{{margin:0}}div{{height:12px;background:black}}i{{display:none}}\
             .x{{break-before:avoid}}.y{{break-before:avoid}}.z{{break-before:avoid}}\
             .a{{break-after:avoid}}.b{{break-after:avoid}}.c{{break-after:avoid}}\
             .d{{break-after:avoid}}{selector}{{break-before:page}}</style>\
             {padding}<section><div class='start'></div> <!-- gap -->\
             <div class='end'></div> <div {inline}></div> <!-- tail --></section>\
             <section><div></div><div class='end'></div> <!-- tail --></section>"
        );
        packed_pages(&renderer.render(&html).unwrap())
    };
    assert_eq!(pages(".end", ""), 3);
    assert_eq!(pages(".start + .end", ""), 2);
    assert_eq!(pages(".end:last-child", ""), 2);
    assert_eq!(pages(".start + .end:last-child", ""), 1);
    assert_eq!(pages(".unused", "style='break-before:page'"), 2);
}

#[test]
fn incremental_page_segments_preserve_interleaved_annotation_order() {
    use krilla::action::{Action, LinkAction};
    use krilla::annotation::{LinkAnnotation, Target};
    use krilla::geom::Rect;
    use krilla::page::PageSettings;

    fn create(pipeline: bool) -> krilla::Document {
        let mut doc = krilla::Document::new();
        if pipeline {
            doc.pipeline_pages();
        }
        for i in 0..1024 {
            if pipeline && i == 500 {
                doc.pipeline_pages();
            }
            // Distinct dimensions make order observable even on blank pages.
            let settings = PageSettings::from_wh(300. + i as f32, 400.).unwrap();
            let mut page = doc.start_page_with(settings);
            if matches!(i, 0 | 1 | 37 | 512 | 513 | 1023) {
                let rect = Rect::from_ltrb(10., 10., 20., 20.).unwrap();
                let action = LinkAction::new(format!("https://example.org/{i}"));
                let target = Target::Action(Action::Link(action));
                page.add_annotation(LinkAnnotation::new(rect, target).into());
            }
        }
        doc
    }

    let serial = create(false).finish().unwrap();
    assert!(serial == create(true).finish().unwrap());
    let mut streamed = Vec::new();
    create(true).finish_into(&mut streamed).unwrap();
    assert!(serial == streamed);
}

#[test]
fn table_scans_keep_utf8_entities_and_whitespace_at_word_boundaries() {
    let renderer = engine(false);
    let mut html = String::from(r#"<!doctype html><html><head><style>
        @page {size:420px 390px;margin:0}
        body {margin:0;font:10px/20px sans-serif}
        table {width:100%;table-layout:fixed;border-collapse:collapse}
        th,td {padding:0;border-bottom:1px solid red}
        </style></head><body><table><thead><tr><th>•</th><th>•</th></tr></thead><tbody>"#);
    for i in 0..640 {
        html.push_str("<tr><td>");
        html.push_str(&"•".repeat(i % 17 + 1));
        html.push_str(" •</td><td>");
        html.push_str(&"&#8226;".repeat(i % 9 + 1));
        html.push_str("</td></tr>");
    }
    html.push_str("</tbody></table></body></html>");
    for input in [html.clone(), html.replacen(" •</td>", "  •</td>", 1)] {
        let general = renderer.render(&input.replace("<tbody>", "<tbody >")).unwrap();
        let mut bytes = Vec::new();
        renderer.render_to(&input, &mut bytes).unwrap();
        assert!(bytes == general);
    }
}

#[test]
fn progressive_streams_precede_later_destinations_and_keep_stable_ids() {
    use krilla::action::{Action, LinkAction};
    use krilla::annotation::{LinkAnnotation, Target};
    use krilla::geom::Rect;

    fn render(pipeline: bool) -> Vec<u8> {
        let mut doc = krilla::Document::new();
        if pipeline {
            doc.pipeline_pages();
        }
        let mut bytes = Vec::new();
        for i in 0..320 {
            let settings = krilla::page::PageSettings::from_wh(400. + i as f32, 500.).unwrap();
            let mut page = doc.start_page_with(settings);
            if matches!(i, 0 | 1 | 30 | 255 | 319) {
                let rect = Rect::from_ltrb(1., 1., 30., 30.).unwrap();
                let action = LinkAction::new(format!("https://example.org/p/{i}"));
                let target = Target::Action(Action::Link(action));
                page.add_annotation(LinkAnnotation::new(rect, target).into());
            }
            drop(page);
            doc.publish_ready(&mut bytes).unwrap();
            if i == 1 {
                // Both page dictionaries still have pending annotations.
                assert!(bytes.starts_with(b"%PDF-"));
                assert!(bytes.ends_with(b"endstream\nendobj\n\n"));
            }
        }
        doc.finish_into(&mut bytes).unwrap();
        bytes
    }
    let pdf = render(false);
    assert!(pdf == render(true));
    assert_eq!(packed_pages(&pdf), 320);
    assert!(support::objects(&pdf).windows(8).any(|v| v == b"/Annots "));
}

#[test]
fn progressive_table_stops_on_the_first_rejected_write_and_recovers() {
    use std::io::{self, Write};
    struct Reject(usize);
    impl Write for Reject {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0 += 1;
            assert_eq!(self.0, 1, "a published prefix cannot be retried");
            assert!(bytes.starts_with(b"%PDF-"));
            assert!(bytes.windows(9).any(|w| w == b"endstream"));
            assert!(!bytes.ends_with(b"%%EOF"));
            Err(io::ErrorKind::BrokenPipe.into())
        }
        fn flush(&mut self) -> io::Result<()> {
            panic!("caller owns flushing")
        }
    }
    let renderer = engine(false);
    let html = format!("<!doctype html><style>@page{{size:400px 390px;margin:0}}\
        body{{margin:0;font:10px/20px sans-serif}}table{{width:100%;table-layout:fixed;\
        border-collapse:collapse}}td{{padding:0;border-bottom:1px solid red}}</style>\
        <table><tbody>{}</tbody></table>", "<tr><td>•</td><td>••</td></tr>".repeat(1600));
    let mut sink = Reject(0);
    assert!(renderer.render_progressive_to(&html, &mut sink).is_err());
    assert_eq!(sink.0, 1);
    let mut bytes = Vec::new();
    renderer.render_progressive_to(&html, &mut bytes).unwrap();
    assert_eq!(packed_pages(&bytes), packed_pages(&renderer.render(&html).unwrap()));
    assert!(bytes.ends_with(b"%%EOF"));
}

#[test]
fn progressive_output_preserves_tagged_links_and_handles_short_writes() {
    use std::io::{self, Write};
    #[derive(Default)]
    struct Short(Vec<u8>);
    impl Write for Short {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            let n = b.len().min(29);
            self.0.extend_from_slice(&b[..n]);
            Ok(n)
        }
        fn flush(&mut self) -> io::Result<()> {
            panic!("caller owns flushing")
        }
    }
    let html = "<!doctype html><html lang='en'><style>p+p{break-before:page}</style>\
        <p><a href='#end'>Go</a></p><p>Middle</p>\
        <p id='end'><a href='https://example.org'>End</a></p></html>";
    for tagged in [false, true] {
        let renderer = engine(tagged);
        let mut sink = Short::default();
        renderer.render_progressive_to(html, &mut sink).unwrap();
        let objects = support::objects(&sink.0);
        let has = |s: &[u8]| objects.windows(s.len()).any(|w| w == s);
        assert!(has(b"/Count 3") && has(b"/Annots") && has(b"https://example.org"));
        assert_eq!(has(b"/StructTreeRoot"), tagged);
        let mut bytes = Vec::new();
        renderer.render_progressive_to(html, &mut bytes).unwrap();
        assert!(sink.0 == bytes);
    }
}
