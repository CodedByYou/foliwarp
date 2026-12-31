use std::{fs, process::Command};

fn temp_dir() -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "foliwarp-{:?}-{}-{}",
        std::thread::current().id(),
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir(&dir).unwrap();
    dir
}

#[test]
fn renders_a_pdf_and_refuses_to_overwrite_it() {
    let dir = temp_dir();
    fs::write(dir.join("source.html"), "<!doctype html><style>@page{size:A4}</style><div style='height:40px;background:#0b5364'></div>").unwrap();
    let run = || {
        Command::new(env!("CARGO_BIN_EXE_foliwarp"))
            .current_dir(&dir)
            .args(["render", "source.html", "-o", "result.pdf"])
            .output()
            .unwrap()
    };
    let first = run();
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let bytes = fs::read(dir.join("result.pdf")).unwrap();
    assert!(bytes.starts_with(b"%PDF-"));
    let stream = Command::new(env!("CARGO_BIN_EXE_foliwarp"))
        .current_dir(&dir)
        .args(["render", "source.html", "-o", "-"])
        .output()
        .unwrap();
    assert!(stream.status.success());
    assert!(bytes == stream.stdout);
    assert!(!dir.join("-").exists());
    assert!(!run().status.success());
    assert_eq!(fs::read(dir.join("result.pdf")).unwrap(), bytes);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn batch_keeps_documents_separate_and_checks_output_names_before_rendering() {
    let dir = temp_dir();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_foliwarp"))
            .current_dir(&dir)
            .args(["batch", "-o", "."])
            .args(args)
            .output()
            .unwrap()
    };
    fs::write(
        dir.join("a.html"),
        "<div style='height:20px;background:red'></div>",
    )
    .unwrap();
    fs::write(
        dir.join("b.html"),
        "<div style='height:70px;background:blue'></div>",
    )
    .unwrap();
    for args in [
        &["--"][..],
        &["a.html"][..],
        &["--", "a.html", "a.html"][..],
        &["missing.ttf", "--", "a.html"][..],
    ] {
        assert!(!run(args).status.success());
        assert!(!dir.join("a.pdf").exists());
    }
    fs::write(dir.join("existing.pdf"), b"keep").unwrap();
    assert!(!run(&["--", "a.html", "existing.html"]).status.success());
    assert_eq!(fs::read(dir.join("existing.pdf")).unwrap(), b"keep");
    assert!(!dir.join("a.pdf").exists());
    let result = run(&["--", "a.html", "b.html"]);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let first = fs::read(dir.join("a.pdf")).unwrap();
    let second = fs::read(dir.join("b.pdf")).unwrap();
    assert!(first.starts_with(b"%PDF-") && second.starts_with(b"%PDF-"));
    assert_ne!(first, second);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn recoverable_html_errors_stay_quiet_and_render_errors_are_reported() {
    let dir = temp_dir();
    let markup = format!("<!doctype html>\n<div>{}</div>", "</bad>".repeat(1000));
    fs::write(dir.join("source.html"), markup).unwrap();
    for (paged, name) in [(false, "default.pdf"), (true, "paged.pdf")] {
        let run = |input: &str, output: &str, diagnostics: bool| {
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_foliwarp"));
            if paged {
                cmd.arg("--paged-js");
            }
            cmd.env_remove("FOLIWARP_PARSER_DIAGNOSTICS");
            if diagnostics {
                cmd.env("FOLIWARP_PARSER_DIAGNOSTICS", "1");
            }
            cmd.current_dir(&dir)
                .args(["render", input, "-o", output])
                .output()
                .unwrap()
        };
        let failed = run("missing.html", name, false);
        assert!(!failed.status.success());
        assert!(!failed.stderr.is_empty());
        let rendered = run("source.html", name, false);
        assert!(rendered.status.success());
        assert!(rendered.stdout.is_empty());
        assert!(rendered.stderr.is_empty());
        let pdf = fs::read(dir.join(name)).unwrap();
        assert!(pdf.starts_with(b"%PDF-"));

        let diagnosed = format!("debug-{name}");
        let result = run("source.html", &diagnosed, true);
        assert!(result.status.success());
        assert!(result.stdout.is_empty());
        let log = String::from_utf8(result.stderr).unwrap();
        assert!(log.contains("markup line 2:"), "{log}");
        assert!(log.contains("1000 occurrences"), "{log}");
        assert!(log.contains("1000 markup warnings, 0 omitted"), "{log}");
        assert_eq!(log.lines().count(), 2);
        assert_eq!(fs::read(dir.join(diagnosed)).unwrap(), pdf);
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn generated_page_margins_are_valid_documents() {
    let dir = temp_dir();
    let source = r#"<!doctype html><style>
        @page { margin: 60px; @top-left { content: element(banner) } }
        header { position: running(banner); height: 12px; background: red }
        main { height: 20px; background: blue }
    </style><header></header><main></main>"#;
    fs::write(dir.join("source.html"), source).unwrap();
    let render = |name: &str| {
        let result = Command::new(env!("CARGO_BIN_EXE_foliwarp"))
            .env("FOLIWARP_PARSER_DIAGNOSTICS", "1")
            .current_dir(&dir)
            .args(["render", "source.html", "-o", name])
            .output()
            .unwrap();
        assert!(result.status.success());
        assert!(result.stdout.is_empty());
        assert!(result.stderr.is_empty(), "{:?}", result.stderr);
        fs::read(dir.join(name)).unwrap()
    };
    let with_margin = render("margin.pdf");
    fs::write(dir.join("source.html"), source.replace("red", "green")).unwrap();
    assert_ne!(with_margin, render("green.pdf"));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn zero_size_svg_does_not_log_document_contents() {
    let dir = temp_dir();
    let source =
        "<!doctype html><svg width='0' height='0'><title>private-label</title></svg><p>OK</p>";
    fs::write(dir.join("source.html"), source).unwrap();
    for flag in ["0", "1"] {
        let result = Command::new(env!("CARGO_BIN_EXE_foliwarp"))
            .current_dir(&dir)
            .env("FOLIWARP_PARSER_DIAGNOSTICS", flag)
            .args(["render", "source.html", "-o", &format!("{flag}.pdf")])
            .output()
            .unwrap();
        assert!(result.status.success());
        assert!(result.stdout.is_empty());
        let stderr = String::from_utf8(result.stderr).unwrap();
        assert!(!stderr.contains("private-label"));
        assert_eq!(stderr.contains("inline SVG"), flag == "1");
    }
    assert_eq!(
        fs::read(dir.join("0.pdf")).unwrap(),
        fs::read(dir.join("1.pdf")).unwrap()
    );
    fs::remove_dir_all(dir).unwrap();
}
