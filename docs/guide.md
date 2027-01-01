# Command line, Rust, fonts and templates

[Back to Foliwarp](../README.md)

- [Command line](#command-line)
- [Rust](#rust)
- [Fonts](#fonts)
- [Writing templates](#writing-templates)
- [Debug malformed templates](#debug-malformed-templates)

## Command line

### Build it

Install Rust 1.95 or newer with Cargo and a native compiler toolchain. On macOS, install the Xcode command line tools. The first build needs network access for crates and Rust-Skia's native libraries. A target without cached Skia binaries may require a source build.

```sh
git clone https://github.com/CodedByYou/foliwarp.git
cd foliwarp
cargo build --release --locked
./target/release/foliwarp --version
```

### Print your first page

This example uses the [sample invoice](../examples/invoice.html) and the Arial files installed on macOS.

```sh
./target/release/foliwarp render examples/invoice.html -o invoice.pdf \
  "/System/Library/Fonts/Supplemental/Arial.ttf" \
  "/System/Library/Fonts/Supplemental/Arial Bold.ttf"
```

Open `invoice.pdf` and look for the signature at the bottom of the page. To try another typeface, change the CSS family in the example and pass its regular and bold font files. Use a fresh output filename for each render. The CLI refuses to overwrite existing files.

Use `-o -` to write the PDF to stdout. For templates that rely on Paged.js conventions, put `--paged-js` before the command. No JavaScript runs either way.

### Print a batch

For a set of invoices with the same fonts, use one process. The CLI loads each font once, then renders the inputs in order. Each document keeps its own HTML and images.

```sh
mkdir -p printed
./target/release/foliwarp batch -o printed \
  "/System/Library/Fonts/Supplemental/Arial.ttf" \
  "/System/Library/Fonts/Supplemental/Arial Bold.ttf" \
  -- examples/*.html
```

The directory must exist. Each input gets its own PDF with the same filename stem. Use distinct names. The command stops on the first error and leaves completed PDFs in place.

## Rust

The [Rust API](../src/lib.rs) exposes `render(html, assets)`, `AssetBundle` and `Engine`. Build from this workspace so Cargo applies the renderer patches in [Cargo.toml](../Cargo.toml).

For a server, build one `AssetBundle` at startup and pass `assets.clone()` to each `render` call. Clones share font bytes. Repeated renders on the same thread with the same bundle also reuse font registration. Replace the bundle when deploying new font files.

```rust
let assets = foliwarp::AssetBundle::from_font_files(["regular.woff2", "bold.woff2"])?;
let first = foliwarp::render(first_html, assets.clone())?;
let second = foliwarp::render(second_html, assets.clone())?;
```

Use `foliwarp::render_to` to write in-memory HTML to a stream or `foliwarp::render_file_to` for a [file on disk](memory-streaming.md#file-input). See [streaming and memory](memory-streaming.md#direct-pdf-output-after-paint) for buffering and error handling. For disposable destinations, the Rust and C source builds also support [writing page content during painting](memory-streaming.md#progressive-pdf-output). For PNGs, see the [page image example](../examples/page_images.rs).

Run `cargo test --release --locked` to check image registration, input validation and the CLI.

## Fonts

Use the exact font family, version and weights your template was designed for. Changing from a variable font to a static face can change the printed result even at the same nominal weight.

### Choosing a font format

**Prefer TTF or OTF for local server fonts** when startup time matters. Foliwarp can read them directly. **Choose WOFF2** when a smaller download or deployment package matters more. If you already have WOFF2 files, load them once at startup and reuse the decoded fonts. WOFF1 is unsupported.

The CLI and `from_font_files` can decompress consecutive WOFF2 files concurrently on up to four threads, including the caller. They register faces in input order. This trades some CPU time and peak memory for faster startup. Use `add_font_file` in a loop when you prefer sequential decoding.

To measure both loaders on your machine, run `cargo run --release --locked --example woff_timing -- fonts/*.woff2`. The example checks that decoded bytes and order match and reports median and p95 load time for 100 paired runs.

### Updating installed fonts

Foliwarp shares the installed font catalog across threads in each process. After installing or replacing a system font, restart the application. On IIS, recycle the application pool that hosts the renderer.

See [memory ownership and lifecycle](memory-ownership.md) for renderer lifetimes, cache limits and concurrent use.

## Writing templates

- Use trusted, self-contained UTF-8 HTML up to 15 MiB, including embedded assets. Render any JavaScript-driven content to static HTML first.
- Keep nesting to 64 elements or fewer, counting `html` and `body` even when you leave them out. Deeper documents return an error, and the renderer can be used again. Sibling rows do not add depth. Preview.8 and earlier do not have this check and can crash on very deep nesting.
- Put CSS in a `<style>` block. Set paper size and margins with `@page` and use `break-inside: avoid` for groups such as a signature and its label.
- Supply the fonts used by your design. A different font can change line breaks and pagination. For inline images, use double-quoted sources such as `<img src="data:image/png;base64,…">`.
- Scope screen-only breakpoints to `@media screen and (max-width: 720px)`. A plain width query applies in print too, and its result depends on [printer settings](print-compatibility.md#responsive-print-widths).
- Check your own templates before deploying. This is an early release and its pixel comparisons ran on Apple silicon. CSS support and complex page breaks are still evolving.

## Debug malformed templates

The renderer recovers from common markup errors silently. For local debugging, set `FOLIWARP_PARSER_DIAGNOSTICS=1` before starting the CLI or the process hosting the native library. The setting is read once. Each parse groups warnings by their first 256 bytes, writes up to eight examples with line numbers to standard error, and reports total and omitted counts. A render may parse more than one fragment. Messages can contain template text, so leave diagnostics disabled when processing sensitive data. Fatal errors still reach the caller in either mode.
