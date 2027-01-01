use foliwarp::{AssetBundle, Engine, RenderOptions, render_file_to, render_with_options};
use std::{
    fs,
    io::{self, Write},
};

fn fonts() -> AssetBundle {
    let mut assets = AssetBundle::new();
    assets
        .add_font_bytes(include_bytes!("support/pairs.ttf").to_vec())
        .unwrap();
    assets
}

fn table(layout: &str) -> String {
    let mut html = format!(
        "<!doctype html><style>@page{{size:A4;margin:16mm}}body{{margin:0;font:13px/1.4 PairTest}}table{{border-collapse:collapse;width:100%;table-layout:{layout}}}td,th{{padding:3px;border-bottom:1px solid #abc}}</style><table><thead><tr><th></th><th></th><th></th><th></th></tr></thead><tbody>"
    );
    for i in 0..2048 {
        let class = if i > 1100 { "late" } else { "early" };
        let value = if i == 1937 { "WWWWWWWW" } else { "Wi" };
        html.push_str(&format!("\n<tr class=\"{class}\"><td>{i}</td><td>Test {}</td><td>{value}</td><td>{i}.00</td></tr>",i%13));
    }
    html.push_str("</tbody></table>");
    assert!(html.len() > 128 * 1024);
    html
}

fn temp(label: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!(
        "table-{}-{}-{}.html",
        std::process::id(),
        label,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ))
}

#[test]
fn file_and_memory_replay_match() {
    for layout in ["fixed", "auto"] {
        let path = temp(layout);
        let html = table(layout);
        fs::write(&path, &html).unwrap();
        let expected = render_with_options(&html, fonts(), RenderOptions::default()).unwrap();
        let mut actual = Vec::new();
        if layout == "fixed" {
            let engine = Engine::builder().assets(fonts()).build();
            assert!(
                engine
                    .try_table_file(&fs::File::open(&path).unwrap(), html.len(), &mut actual)
                    .unwrap()
            );
        } else {
            render_file_to(&path, fonts(), RenderOptions::default(), &mut actual).unwrap();
        }
        fs::remove_file(path).unwrap();
        assert!(actual == expected, "{layout} output differs");
    }
}

#[test]
fn file_fallback_is_transactional() {
    let path = temp("general");
    let html = format!("<p>{}example</p>", " ".repeat(140000));
    fs::write(&path, &html).unwrap();
    let mut bytes = Vec::new();
    render_file_to(&path, fonts(), RenderOptions::default(), &mut bytes).unwrap();
    assert!(bytes == render_with_options(&html, fonts(), RenderOptions::default()).unwrap());
    bytes.clear();
    let mut bad = table("fixed").into_bytes();
    bad[149000] = 255;
    fs::write(&path, bad).unwrap();
    assert!(render_file_to(&path, fonts(), RenderOptions::default(), &mut bytes).is_err());
    assert!(bytes.is_empty());
    fs::File::create(&path)
        .unwrap()
        .set_len(foliwarp::MAX_HTML_BYTES as u64 + 1)
        .unwrap();
    assert!(render_file_to(&path, fonts(), RenderOptions::default(), &mut bytes).is_err());
    assert!(bytes.is_empty());
    fs::remove_file(path).unwrap();
}

#[test]
fn failed_output_is_never_retried() {
    struct Broken(usize);
    impl Write for Broken {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            self.0 += 1;
            Err(io::ErrorKind::BrokenPipe.into())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let path = temp("broken");
    fs::write(&path, table("fixed")).unwrap();
    let mut broken = Broken(0);
    assert!(render_file_to(&path, fonts(), RenderOptions::default(), &mut broken).is_err());
    assert_eq!(broken.0, 1);
    fs::remove_file(path).unwrap();
}

#[test]
fn utf8_scalar_can_cross_the_read_boundary() {
    let path = temp("unicode");
    let mut html = table("fixed");
    let origin = html.find("<tbody>").unwrap() + "<tbody>".len();
    let seam = origin + 65536;
    let start = html[..seam].rfind(">Wi<").unwrap() + 1;
    html.replace_range(start..start + 2, "£2");
    html.insert_str(origin, &" ".repeat(seam - 1 - start));
    assert!(!html.is_char_boundary(seam));
    fs::write(&path, &html).unwrap();
    let mut actual = Vec::new();
    let engine = Engine::builder().assets(fonts()).build();
    assert!(
        engine
            .try_table_file(&fs::File::open(&path).unwrap(), html.len(), &mut actual)
            .unwrap()
    );
    assert!(actual == engine.render(&html).unwrap());
    fs::remove_file(path).unwrap();
}

#[test]
fn whitespace_or_markup_after_a_plain_prefix_declines_before_writing() {
    let path = temp("whitespace");
    let engine = Engine::builder().assets(fonts()).build();
    for special in ["  gap", "\tgap", "<b>nested</b>", "\r\ngap"] {
        let html = table("fixed").replace(">WWWWWWWW<", &format!(">WWWWWWWW{special}<"));
        fs::write(&path, &html).unwrap();
        let mut output = Vec::new();
        assert!(
            !engine
                .try_table_file(&fs::File::open(&path).unwrap(), html.len(), &mut output)
                .unwrap()
        );
        assert!(output.is_empty());
    }
    fs::remove_file(path).unwrap();
}
