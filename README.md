# Foliwarp

Render HTML and CSS to PDF in Rust, without launching a browser.

**All 335 pages matched Chrome 159 at four resolutions** in the [preview.8 print benchmark](benchmarks/print/README.md). We compared every pixel using PDFium at 96, 144, 300 and 600 DPI.

Foliwarp builds on [Blitz](https://github.com/DioxusLabs/blitz) and [Fulgur](https://github.com/fulgur-rs/fulgur). Its [Chromium print compatibility layer](docs/print-compatibility.md) applies Chrome’s layout, pagination and painting rules throughout the pipeline. The CLI takes your HTML and fonts and writes a PDF in one process.

[![Foliwarp — Five Pixels. Watch the 72-second film](docs/film.jpg)](https://github.com/CodedByYou/foliwarp/releases/download/v0.1.0/Foliwarp.mp4)

[Watch Five Pixels (MP4)](https://github.com/CodedByYou/foliwarp/releases/download/v0.1.0/Foliwarp.mp4) · [Subtitles](https://github.com/CodedByYou/foliwarp/releases/download/v0.1.0/Foliwarp.srt) · [Example invoice](examples/invoice.html)

## Install

[**npm**](https://www.npmjs.com/package/foliwarp/v/0.1.1-preview.9) · [Node.js 22+ and TypeScript examples](bindings/node/README.md)

```sh
npm install foliwarp@0.1.1-preview.9
```

npm preview.9 installs only the native build for your platform. Keep optional dependencies enabled.

[**NuGet**](https://www.nuget.org/packages/Foliwarp/0.1.1-preview.9) · [.NET 8, .NET 10 and .NET Framework 4.8 examples](bindings/dotnet/README.md)

```sh
dotnet add package Foliwarp --version 0.1.1-preview.9
```

In Visual Studio, enable **Include prerelease** and search for **Foliwarp**. Both packages support native builds for Windows x64, macOS on Apple silicon and GNU/Linux x64 and ARM64. .NET Framework 4.8 requires Windows x64. For a smaller NuGet download, install just one of `Foliwarp.win-x64`, `Foliwarp.osx-arm64`, `Foliwarp.linux-x64` or `Foliwarp.linux-arm64` in place of `Foliwarp`.

## HTML to PDF against Chrome 159

| Input | Pages | Foliwarp median / p95 | Chrome median / p95 |
| --- | ---: | ---: | ---: |
| [Paper & Co. invoice](benchmarks/print/invoice.html) | 1 | 0.128 / 0.186 ms | 28.73 / 33.74 ms |
| 4,301 orders | 101 | 2.77 / 3.34 ms | 233.13 / 254.52 ms |
| 10,000 orders | 233 | 6.08 / 8.79 ms | 620.99 / 685.30 ms |

These are warm, sequential calls on an Apple M5 running Node.js 24.19.0. Each call sends the same HTML to a reused Foliwarp renderer or an open headless Chrome 159.0.8154.113 tab and ends when the PDF is in memory. The invoice has two items. Both order tables use four fixed-layout columns. Other templates, fonts and machines can give different results.

[Reproduce the benchmark](benchmarks/print/README.md) · [First render, CPU, memory and PDF size](benchmarks/print/README.md#first-pdf-and-resource-use) · [Raw timings](benchmarks/print/results/measurements.jsonl) · [Pixel counts](benchmarks/print/results/pixels.csv)

## Reuse a renderer

**Load fonts once per process and font set.** A single renderer can serve concurrent requests. Close or dispose it at shutdown.

```ts
import { FoliwarpRenderer } from 'foliwarp'

// At startup
const renderer = new FoliwarpRenderer({ fonts: ['./Regular.ttf', './Bold.ttf'] })

// For each request
export function renderPdf(html: string) {
  return renderer.renderAsync(html)
}
```

[Node.js lifecycle and PNG examples](bindings/node/README.md) · [Go with cgo](bindings/README.md#go) · [Python](bindings/python/README.md)

## C# and ASP.NET Core

| C# API | Targets | Use it for |
| --- | --- | --- |
| `Render` | .NET 8, .NET 10 and .NET Framework 4.8 | A complete PDF as a byte array |
| `RenderTo` | All three targets | File and synchronous response streams |
| `RenderToAsync` | .NET 8 and .NET 10 | Asynchronous ASP.NET Core delivery |
| `RenderPageImages` | All three targets | One PNG per printed page |
| `RenderImage` | All three targets | All pages stacked in one PNG |

For an ASP.NET Core endpoint using an injected singleton, write to the response directly.

```csharp
response.ContentType = "application/pdf";
await renderer.RenderToAsync(html, response.Body, cancellationToken);
```

For a print preview, choose either per-page PNGs or one stacked image. Both use the document’s print CSS. Each call renders the document independently.

```csharp
var pages = renderer.RenderPageImages(html, dpi: 144);
File.WriteAllBytes("first-page.png", pages[0]);

// Alternatively, save one image of the entire document.
File.WriteAllBytes("document.png", renderer.RenderImage(html));
```

See the [complete C# page image example](bindings/dotnet/README.md#page-images) and [Rust example](examples/page_images.rs). Use separate pages for long documents and keep preview DPI modest.

See [ASP.NET Core setup and load testing](docs/aspnet-core.md), [classic ASP.NET on .NET Framework 4.8](bindings/dotnet/README.md#net-framework-48-with-classic-aspnet) and [batch jobs](bindings/dotnet/README.md#console-and-batch-jobs).

Use `Render(html)` for standard print CSS. For templates that rely on Paged.js conventions, try [`RenderPagedJs(html)`](bindings/dotnet/README.md#paged-media) or pass `--paged-js` before the CLI command. Both paths run without JavaScript.

[Go example](bindings/README.md#go) · [NuGet build](bindings/README.md#build-a-local-nuget-package) · [CLI and binding benchmarks](bindings/BENCHMARKS.md)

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

For pipelines, use `-o -` to write PDF bytes to stdout. Rust callers can use `foliwarp::render_to` for in-memory HTML or `foliwarp::render_file_to` for a [file on disk](docs/memory-streaming.md#file-input). See [streaming and memory](docs/memory-streaming.md#direct-pdf-output-after-paint) for buffering and error handling. For disposable destinations, the Rust and C source builds also support [writing page content during painting](docs/memory-streaming.md#progressive-pdf-output).

## Choosing a font format

**Prefer TTF or OTF for local server fonts** when startup time matters. Foliwarp can read them directly. **Choose WOFF2** when a smaller download or deployment package matters more. If you already have WOFF2 files, load them once at startup and reuse the decoded fonts. WOFF1 is unsupported.

Use the exact font family, version and weights your template was designed for. Changing from a variable font to a static face can change the printed result even at the same nominal weight.

## Reuse fonts across documents

Foliwarp shares the installed font catalog across threads in each process. After installing or replacing a system font, restart the application. On IIS, recycle the application pool that hosts the renderer.

For a set of invoices with the same fonts, use one process. The CLI loads each font once, then renders the inputs in order. Each document keeps its own HTML and images.

```sh
mkdir -p printed
./target/release/foliwarp batch -o printed \
  "/System/Library/Fonts/Supplemental/Arial.ttf" \
  "/System/Library/Fonts/Supplemental/Arial Bold.ttf" \
  -- examples/*.html
```

The directory must exist. Each input gets its own PDF with the same filename stem. Use distinct names. The command stops on the first error and leaves completed PDFs in place.

For a Rust server, build one `AssetBundle` at startup and pass `assets.clone()` to each `render` call. Clones share font bytes. Repeated renders on the same thread with the same bundle also reuse font registration. Replace the bundle when deploying new font files.

```rust
let assets = foliwarp::AssetBundle::from_font_files(["regular.woff2", "bold.woff2"])?;
let first = foliwarp::render(first_html, assets.clone())?;
let second = foliwarp::render(second_html, assets.clone())?;
```

The CLI and `from_font_files` can decompress consecutive WOFF2 files concurrently on up to four threads, including the caller. They register faces in input order. This trades some CPU time and peak memory for faster startup. Use `add_font_file` in a loop when you prefer sequential decoding.

To measure both loaders on your machine, run `cargo run --release --locked --example woff_timing -- fonts/*.woff2`. The example checks that decoded bytes and order match and reports median and p95 load time for 100 paired runs.

See [Memory ownership and lifecycle](docs/memory-ownership.md) for renderer lifetimes, cache limits and concurrent use.

## Writing templates

- Use trusted, self-contained UTF-8 HTML up to 15 MiB, including embedded assets. Render any JavaScript-driven content to static HTML first.
- Preview.9 rejects documents deeper than 64 nested HTML elements, including implicit `html` and `body` elements. This limit applies to the parsed tree. Sibling rows do not add depth. Preview.8 lacks this safeguard.
- Put CSS in a `<style>` block. Set paper size and margins with `@page` and use `break-inside: avoid` for groups such as a signature and its label.
- Supply the fonts used by your design. A different font can change line breaks and pagination. For inline images, use double-quoted sources such as `<img src="data:image/png;base64,…">`.
- Check your own templates before deploying. This is an early release tested on Apple silicon. CSS support and complex page breaks are still evolving.

### Debug malformed templates

The current source build recovers from common markup errors silently. For local debugging, set `FOLIWARP_PARSER_DIAGNOSTICS=1` before starting the CLI or the process hosting the native library. The setting is read once. Each parse groups warnings by their first 256 bytes, writes up to eight examples with line numbers to standard error, and reports total and omitted counts. A render may parse more than one fragment. Messages can contain template text, so leave diagnostics disabled when processing sensitive data. Fatal errors still reach the caller in either mode.

## What Foliwarp adds to Blitz

A fraction of a pixel can push the last word onto another line and send a signature to page two. By the time the PDF writer sees the text, that page break has already happened. That’s why Foliwarp applies Chromium’s print rules throughout the rendering process.

1. **Layout.** Blitz uses Stylo to resolve CSS, Taffy to size and position boxes, and Parley to shape text. Foliwarp’s [layout patches](vendor/blitz-dom/src/layout) adjust how the engine measures tables, positions text and rounds fractional coordinates.
2. **Pagination.** Foliwarp’s [print layout code](vendor/fulgur-blitz/src/pagination_layout.rs) builds on Fulgur to decide where content breaks, which margins carry across a break and where split elements resume on the next page.
3. **PDF output.** The [renderer](vendor/fulgur-blitz/src/render.rs) translates each page’s layout into PDF coordinates and drawing operations. It uses Krilla to write text, images and vector graphics, and Skia for effects such as [box shadows](vendor/fulgur-blitz/src/print_shadow.rs).

Chrome 159 is the [reference for comparison](#what-zero-pixels-means). You don’t need Chromium installed to render a document.

The [Rust API](src/lib.rs) exposes `render(html, assets)`, `AssetBundle` and `Engine`. Build from this workspace so Cargo applies the renderer patches in [Cargo.toml](Cargo.toml). Run `cargo test --release --locked` to check image registration, input validation and the CLI.

## What zero pixels means

In a separate compatibility test, we printed seven [Napkin Canvas documents](https://github.com/rassul-red/napkin-canvas/tree/540dd75773fc2e11c77b47d7dc47c6c49dc617ca/pkg/layout/fixtures/pages) with Chrome 159.0.8154.113 and Foliwarp on Apple silicon. The documents exercise tables, column breaks, grid and inline layout. All 91 pages had identical dimensions, and **zero pixels differed in 1,820 comparisons**.

We compared the two PDFs from each input at four resolutions using PDFium 152 in viewing and print-preview modes, PDFium 153 with default settings, Poppler and Apple Quartz. A change in any RGB channel counted. Each renderer compared the two PDFs independently. Other templates, fonts and viewers can produce different results.

[91-page test details and earlier .NET timings](docs/chrome-159.md) · [CLI, .NET and Go benchmarks](bindings/BENCHMARKS.md)

### Arabic text extraction

Plain `pdftotext` can reverse Arabic letters or move numbers on mixed-direction lines. For Poppler, use `pdftotext -bbox-layout report.pdf report.xhtml` and read the word records. [Reader tests and limitations](docs/preview-8.md#arabic-in-pdf-readers) · [Poppler issue #1942](https://gitlab.freedesktop.org/poppler/poppler/-/work_items/1942)

## License and credits

Original Foliwarp code is available under the [MIT license](LICENSE). Vendored projects retain their own licenses. See [credits and notices](THIRD_PARTY.md) for the renderer, reference projects and film.
