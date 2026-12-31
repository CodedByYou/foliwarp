use foliwarp::{AssetBundle, MAX_HTML_BYTES, RenderOptions, render_with_options};
use std::error::Error;
use std::ffi::OsString;
use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;
use std::process::ExitCode;

#[cfg(not(target_arch = "wasm32"))]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

const HELP: &str = "Foliwarp — HTML to PDF

Usage: foliwarp [--paged-js] render INPUT.html -o OUTPUT.pdf [FONT ...]
       foliwarp INPUT.html OUTPUT.pdf [FONT ...]
       foliwarp [--paged-js] batch -o DIRECTORY [FONT ...] -- INPUT.html [INPUT.html ...]
       foliwarp --version

--paged-js enables the optional Paged.js CSS conventions without executing JavaScript.
Use -o - to stream a single PDF to standard output.
Use trusted, self-contained UTF-8 HTML up to 15 MiB.
Pass the fonts used by the document. Existing files are never overwritten.
Batch loads fonts once and writes one PDF per input to an existing directory.";

fn run() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args_os().skip(1);
    let mut first = args.next().ok_or(HELP)?;
    let options = RenderOptions { paged_js: first == "--paged-js" };
    if options.paged_js { first = args.next().ok_or(HELP)?; }
    if first == "--help" || first == "-h" {
        println!("{HELP}");
        return Ok(());
    }
    if first == "--version" || first == "-V" {
        println!("foliwarp {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if first == "batch" {
        return batch(args, options);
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
    let assets = AssetBundle::from_font_files(args)?;
    print_file(Path::new(&input), Path::new(&output), assets, options)
}

fn batch(mut args: impl Iterator<Item = OsString>, options: RenderOptions) -> Result<(), Box<dyn Error>> {
    let flag = args.next().ok_or(HELP)?;
    if flag != "-o" && flag != "--output" {
        return Err(HELP.into());
    }
    let dir = std::path::PathBuf::from(args.next().ok_or(HELP)?);
    if !dir.is_dir() {
        return Err(format!("{}: expected an existing output directory", dir.display()).into());
    }
    let fonts: Vec<_> = args.by_ref().take_while(|x| x != "--").collect();
    let mut jobs = Vec::new();
    let mut names = std::collections::HashSet::new();
    for input in args {
        let name = Path::new(&input).file_name().ok_or(HELP)?;
        let output = dir.join(name).with_extension("pdf");
        if !names.insert(output.clone()) || output.try_exists()? {
            return Err(format!("{}: duplicate or existing output", output.display()).into());
        }
        jobs.push((input, output));
    }
    if jobs.is_empty() {
        return Err(HELP.into());
    }
    let assets = AssetBundle::from_font_files(fonts)?;
    for (input, output) in jobs {
        // Clones share the font buffers and isolate each document's embedded images.
        print_file(Path::new(&input), &output, assets.clone(), options)?;
    }
    Ok(())
}

fn print_file(input: &Path, output: &Path, assets: AssetBundle, options: RenderOptions) -> Result<(), Box<dyn Error>> {
    let mut html = String::new();
    File::open(input)
        .map_err(|e| format!("{}: {e}", input.display()))?
        .take(MAX_HTML_BYTES as u64 + 1)
        .read_to_string(&mut html)?;
    if output == Path::new("-") {
        let mut stdout = std::io::stdout().lock();
        foliwarp::render_to_with_options(&html, assets, options, &mut stdout)?;
        stdout.flush()?;
        return Ok(());
    }
    let pdf = render_with_options(&html, assets, options).map_err(|e| format!("{}: {e}", input.display()))?;
    let mut dest = File::create_new(output).map_err(|e| format!("{}: {e}", output.display()))?;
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
