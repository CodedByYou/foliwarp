# Foliwarp

Render HTML and CSS to PDF in Rust, without launching a browser. Give the CLI a template and its fonts and it writes a PDF in one process. No browser pool or background service required.

[![Foliwarp — Five Pixels. Watch the 72-second film](docs/film.jpg)](https://github.com/CodedByYou/foliwarp/releases/download/v0.1.0/Foliwarp.mp4)

[Watch Five Pixels (MP4)](https://github.com/CodedByYou/foliwarp/releases/download/v0.1.0/Foliwarp.mp4) · [Subtitles](https://github.com/CodedByYou/foliwarp/releases/download/v0.1.0/Foliwarp.srt) · [Example invoice](examples/invoice.html)

## Print your first page

Install Rust 1.95 or newer with Cargo and a native compiler toolchain. On macOS, install the Xcode command line tools. The first build needs network access for crates and Rust-Skia's native libraries. A target without cached Skia binaries may require a source build.

```sh
git clone https://github.com/CodedByYou/foliwarp.git
cd foliwarp
cargo build --release --locked
./target/release/foliwarp --version
```

Here's the sample invoice on macOS with Arial installed.

```sh
./target/release/foliwarp render examples/invoice.html -o invoice.pdf \
  "/System/Library/Fonts/Supplemental/Arial.ttf" \
  "/System/Library/Fonts/Supplemental/Arial Bold.ttf"
```

Open `invoice.pdf` and look for the signature at the bottom of the page. To try another typeface, change the CSS family in the example and pass its regular and bold font files. Use a fresh output filename for each render. The CLI refuses to overwrite existing files.

## Writing templates

- Use trusted, self-contained UTF-8 HTML up to 15 MiB, including embedded assets. Render any JavaScript-driven content to static HTML first.
- Put CSS in a `<style>` block. Set paper size and margins with `@page` and use `break-inside: avoid` for groups such as a signature and its label.
- Supply the fonts used by your design. A different font can change line breaks and pagination. For inline images, use double-quoted sources such as `<img src="data:image/png;base64,…">`.
- Check your own templates before deploying. This is an early release tested on Apple silicon. CSS support and complex page breaks are still evolving.

## How it works

Foliwarp builds on Fulgur and Blitz. Stylo resolves CSS, Taffy computes box geometry, and Parley shapes and lays out text. The print engine splits content across pages, then writes PDF text, images and vector graphics with Krilla. Skia handles selected paint effects.

The [Rust API](src/lib.rs) exposes `render(html, assets)`, `AssetBundle` and `Engine`. Build from this workspace so Cargo applies the renderer patches in [Cargo.toml](Cargo.toml). Run `cargo test --release --locked` to check image registration, input validation and the CLI.

## What zero pixels means

The film shows a controlled comparison against Chrome 159 using seven public [Napkin Canvas](https://github.com/rassul-red/napkin-canvas) documents. In that run, Poppler rasterized both sets of PDFs at 600 DPI and all 91 pages matched pixel for pixel. That result applies to the tested documents, fonts and rasterizer. Different inputs can produce different results.

## License and credits

Original Foliwarp code is available under the [MIT license](LICENSE). Vendored projects retain their own licenses. See [credits and notices](THIRD_PARTY.md) for the renderer, reference projects and film.
