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
