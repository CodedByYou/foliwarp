use std::{fs, process::Command};

#[test]
fn renders_a_pdf_and_refuses_to_overwrite_it() {
    let dir = std::env::temp_dir().join(format!(
        "foliwarp-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir(&dir).unwrap();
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
