use foliwarp::{AssetBundle, MAX_HTML_BYTES, render};
use std::error::Error;
use std::fs::File;
use std::io::{Read, Write};
use std::process::ExitCode;

#[cfg(not(target_arch = "wasm32"))]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

const HELP: &str = "Foliwarp — HTML to PDF

Usage: foliwarp render INPUT.html -o OUTPUT.pdf [FONT ...]
       foliwarp INPUT.html OUTPUT.pdf [FONT ...]
       foliwarp --version

Use trusted, self-contained UTF-8 HTML up to 15 MiB.
Pass the fonts used by the document. Existing files are never overwritten.";

fn run() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args_os().skip(1);
    let first = args.next().ok_or(HELP)?;
    if first == "--help" || first == "-h" {
        println!("{HELP}");
        return Ok(());
    }
    if first == "--version" || first == "-V" {
        println!("foliwarp {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    let input = if first == "render" {
        let path = args.next().ok_or(HELP)?;
        let flag = args.next().ok_or(HELP)?;
        if flag != "-o" && flag != "--output" {
            return Err(HELP.into());
        }
        path
    } else {
        first
    };
    let output = args.next().ok_or(HELP)?;
    let mut html = String::new();
    File::open(&input)
        .map_err(|e| format!("{}: {e}", input.to_string_lossy()))?
        .take(MAX_HTML_BYTES as u64 + 1)
        .read_to_string(&mut html)?;
    let mut assets = AssetBundle::new();
    for font in args {
        assets.add_font_file(font)?;
    }
    let pdf = render(&html, assets)?;
    let mut dest =
        File::create_new(&output).map_err(|e| format!("{}: {e}", output.to_string_lossy()))?;
    dest.write_all(&pdf)?;
    dest.flush()?;
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("foliwarp: {e}");
            ExitCode::FAILURE
        }
    }
}
