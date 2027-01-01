<div align="center">

# Foliwarp

**HTML and CSS in. A PDF out. No browser.**

Print invoices, statements and reports from HTML templates. Foliwarp’s Rust engine runs inside your Node.js or .NET application.

[![npm](https://img.shields.io/npm/v/foliwarp?label=npm&color=008f7a)](https://www.npmjs.com/package/foliwarp)
[![NuGet](https://img.shields.io/nuget/vpre/Foliwarp?label=nuget&color=008f7a)](https://www.nuget.org/packages/Foliwarp)
[![MIT license](https://img.shields.io/badge/license-MIT-59636e)](LICENSE)

[Quick start](#quick-start) · [Speed](#speed) · [Pixel check](#every-pixel-checked) · [Limits](#know-before-you-ship) · [Docs](#documentation)

[![Watch The Progress Bar — Foliwarp renders 233 pages in 6.08 ms](docs/film.jpg)](https://github.com/CodedByYou/foliwarp/releases/download/v0.1.1-preview.9/The-Progress-Bar.mp4)

[▶ The Progress Bar · 1:56](https://github.com/CodedByYou/foliwarp/releases/download/v0.1.1-preview.9/The-Progress-Bar.mp4) · [English subtitles](https://github.com/CodedByYou/foliwarp/releases/download/v0.1.1-preview.9/Foliwarp.srt)

</div>

**10,000 orders. 233 pages. 6.08 ms.** Headless Chrome 159 took 620.99 ms to print the same HTML. Both engines were warm, running one job at a time on an Apple M5.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/speed-dark.svg">
  <img src="docs/speed-light.svg" width="800" alt="Median time to PDF, Foliwarp versus Chrome 159. One page took 0.128 vs 28.73 ms, 101 pages took 2.77 vs 233.13 ms, and 233 pages took 6.08 vs 620.99 ms.">
</picture>

Across those three documents, **all 335 pages matched Chrome pixel for pixel** in PDFium at four resolutions. [See the comparisons](#every-pixel-checked) or [run the benchmark](benchmarks/print/README.md).

## Quick start

### Node.js

Use Node.js 22 or newer. Save the example as `invoice.mjs` and run `node invoice.mjs`.

```sh
npm install foliwarp
```

```js
import { writeFile } from 'node:fs/promises'
import { FoliwarpRenderer } from 'foliwarp'

const renderer = new FoliwarpRenderer()

const html = `<!doctype html>
<style>
  @page { size: A4; margin: 20mm }
  body { font-family: Arial }
</style>
<h1>Invoice 001</h1>
<p>One sheet, one pen, one full stop.</p>`

try {
  await writeFile('invoice.pdf', await renderer.renderAsync(html))
} finally {
  renderer.close()
}
```

npm selects the native build for your platform, so keep optional dependencies enabled. Each preview.9 download is under 10 MB. [Node.js and TypeScript guide](bindings/node/README.md)

### .NET

**The Windows x64 NuGet package is 9.30 MB.** Install one package per application. All five packages expose the same C# API.

| Target | NuGet package | Download |
| --- | --- | ---: |
| Windows x64 | [Foliwarp.win-x64](https://www.nuget.org/packages/Foliwarp.win-x64/0.1.1-preview.9) | 9.30 MB |
| Linux x64 | [Foliwarp.linux-x64](https://www.nuget.org/packages/Foliwarp.linux-x64/0.1.1-preview.9) | 8.89 MB |
| Linux ARM64 | [Foliwarp.linux-arm64](https://www.nuget.org/packages/Foliwarp.linux-arm64/0.1.1-preview.9) | 8.19 MB |
| Apple silicon | [Foliwarp.osx-arm64](https://www.nuget.org/packages/Foliwarp.osx-arm64/0.1.1-preview.9) | 7.85 MB |
| All four platforms | [Foliwarp](https://www.nuget.org/packages/Foliwarp/0.1.1-preview.9) | 33.91 MB |

In Visual Studio, select **Include prerelease**, or use the CLI. For a single target, replace `Foliwarp` with the package name above.

```sh
dotnet add package Foliwarp --version 0.1.1-preview.9
```

In a .NET 8 or 10 ASP.NET Core project, put this in `Program.cs` and request `/invoice/123`.

```csharp
using Foliwarp;

var builder = WebApplication.CreateBuilder(args);
builder.Services.AddSingleton(_ => new FoliwarpRenderer());
var app = builder.Build();

app.MapGet("/invoice/{id:int}", async (int id, FoliwarpRenderer renderer,
    HttpResponse response, CancellationToken cancel) =>
{
    response.ContentType = "application/pdf";
    await renderer.RenderToAsync($"<!doctype html><h1>Invoice {id}</h1>", response.Body, cancel);
});

app.Run();
```

The application owns the singleton and disposes it at shutdown. Each request writes its PDF directly to the response. For .NET Framework 4.8 on Windows x64, see the [classic ASP.NET example](bindings/dotnet/README.md#net-framework-48-with-classic-aspnet).

[.NET guide](bindings/dotnet/README.md) · [ASP.NET Core in production](docs/aspnet-core.md)

### Other ways to use Foliwarp

[Command line](docs/guide.md#command-line) · [Rust](docs/guide.md#rust) · [Python](bindings/python/README.md) · [Go](bindings/README.md#go) · [C](bindings/README.md). See each guide for build instructions.

### Reuse the renderer on a server

Create **one renderer per font set** at startup. It can handle concurrent requests. Keep it alive until shutdown, and supply the same font files on every host so a system font substitution won't change a line or page break.

```js
const renderer = new FoliwarpRenderer({ fonts: ['./Regular.ttf', './Bold.ttf'] })
```

```csharp
builder.Services.AddSingleton(_ => new FoliwarpRenderer("Regular.ttf", "Bold.ttf"));
```

## Output options

| You want | Node.js | .NET |
| --- | --- | --- |
| A PDF in memory | `render`, `renderAsync` | `Render` |
| A PDF written straight to a file or web response | — | `RenderTo`, `RenderToAsync` |
| A PDF written into a buffer you reuse | `renderInto` | — |
| One PNG per page | `renderPageImages` | `RenderPageImages` |
| The whole document as one tall PNG | `renderImage` | `RenderImage` |
| Paged.js-compatible styles | `{ pagedJs: true }` | `RenderPagedJs*` methods |

`RenderToAsync` needs .NET 8 or .NET 10. PNGs use the same page layout as the PDF, so they work well as previews. Paged.js support covers [part of its CSS conventions](bindings/dotnet/README.md#paged-media) and runs no scripts.

## Speed

Each pair shows **Foliwarp** / Chrome 159. The timed runs used the [published preview.8 npm package](https://www.npmjs.com/package/foliwarp/v/0.1.1-preview.8). Preview.9 produced byte-identical PDFs for all three inputs.

| | Invoice, 1 page | 4,301 orders, 101 pages | 10,000 orders, 233 pages |
| --- | ---: | ---: | ---: |
| Warm median | **0.128** / 28.73 ms | **2.77** / 233.13 ms | **6.08** / 620.99 ms |
| Warm p95 | **0.186** / 33.74 ms | **3.34** / 254.52 ms | **8.79** / 685.30 ms |
| CPU per PDF | **0.133** / 24.62 ms | **4.04** / 260.37 ms | **9.04** / 726.78 ms |
| Process tree peak | **19.2** / 256.8 MiB | **22.5** / 1,509 MiB | **28.6** / 5,319 MiB |
| PDFs per second, one at a time | **7,252** / 34 | **351** / 4.3 | **149** / 1.6 |
| File size | **31.7** / 58.5 KB | **157** / 174 KB | **344** / 380 KB |

On an Apple M5 with Node.js 24.19.0, we sent fresh HTML and the same fonts to a reused renderer or an open headless Chrome 159.0.8154.113 tab. The timer stopped when the PDF reached Node. It includes browser communication and excludes HTML generation, HTTP and disk writes.

- **Templates.** The [invoice](benchmarks/print/invoice.html) has two items. Both [order tables](benchmarks/print/generate.py) use four fixed-width columns and short labels. Test your own templates before sizing a server.
- **Memory.** We sampled Node and its child processes during repeated renders. The table reports the median of three observed peaks for each workload.
- **Startup.** In an already running Node process, the first invoice took a median of 3.64 ms with a new Foliwarp renderer and 312.60 ms with a fresh browser. [The measurement notes](benchmarks/print/README.md#first-pdf-and-resource-use) include the initial 1.31 s Foliwarp outlier.
- **Six concurrent callers.** In a separate Windows x64 test, one warm renderer on .NET 8 delivered **1,316 PDFs per second** across an equal mix of invoices, receipts, Arabic invoices, credit notes, 1,200-row statements and 10,000-row reports. This was an in-process test, excluding IIS and network time.

[Run it yourself](benchmarks/print/README.md) · [Raw timings](benchmarks/print/results/measurements.jsonl) · [Older CLI, .NET and Go numbers](bindings/BENCHMARKS.md)

## Every pixel checked

One of these invoices came from Chrome. The other came from Foliwarp.

![Two invoices side by side that look exactly the same](docs/twins.png)

<details>
<summary>Which one is Chrome?</summary>
<br>

Chrome is on the left. PDFium rendered the same pixels on both sides at 96, 144, 300 and 600 DPI.

</details>

A fraction of a pixel can push a word onto the next line, and that line can push a signature onto page two. So we print the same HTML with both engines and compare the pages pixel by pixel.

| Test | Pages | Comparisons | Pixels that differ |
| --- | ---: | ---: | ---: |
| [The three documents above](benchmarks/print/README.md#output-checks), drawn with PDFium at 96, 144, 300 and 600 DPI | 335 | 1,340 | **0** |
| [Seven layout documents](docs/chrome-159.md) with tables, columns and grids, at the same resolutions in five PDF viewer setups. Run on an earlier preview | 91 | 1,820 | **0** |

These checks cover the listed documents and viewers. Compare your own templates before you switch.

## Know before you ship

Foliwarp is a **preview**. These are the limits to plan around.

- **Static HTML.** Foliwarp does not execute JavaScript. If a script draws your charts, turn them into HTML or SVG first.
- **Self-contained input.** Put your CSS in a `<style>` block and embed images as `data:` URLs. The HTML input, including embedded assets, is limited to 15 MiB.
- **Nesting limit.** Preview.9 rejects trees deeper than 64 elements, including implicit `html` and `body`. The renderer stays usable after the error. Sibling rows do not increase depth.
- **Trusted templates.** The native renderer runs inside your process. Isolate untrusted HTML in a separate, resource-limited process.
- **CSS support is still growing.** Check page breaks on your longest document. The [template tips](docs/guide.md#writing-templates) help.
- **Arabic text can come out of `pdftotext` in the wrong order.** It looks right on the page. [What works instead](docs/preview-8.md#arabic-in-pdf-readers)

| Platform | Needs |
| --- | --- |
| Windows x64 | [Visual C++ x64 runtime](https://aka.ms/vs/17/release/vc_redist.x64.exe) |
| macOS on Apple silicon | Nothing extra |
| Linux x64 and ARM64 | glibc 2.35 or newer, a recent libstdc++, Fontconfig and FreeType. Alpine is not supported |

.NET Framework 4.8 runs on Windows x64 only.

## How it works

1. **Layout.** Foliwarp builds on [Blitz](https://github.com/DioxusLabs/blitz), using Stylo for CSS, Taffy for box layout and Parley for text. Our [Chromium compatibility layer](docs/print-compatibility.md) adjusts intrinsic sizing, line metrics and fractional positioning before pagination.
2. **Pages.** The [pagination code](vendor/fulgur-blitz/src/pagination_layout.rs), built on [Fulgur](https://github.com/fulgur-rs/fulgur), decides where content breaks and which table headers repeat.
3. **Output.** The [renderer](vendor/fulgur-blitz/src/render.rs) writes the PDF with Krilla. For PNGs, Skia draws the same pages.

Chrome is the reference for our tests. Rendering requires no browser process.

## Documentation

| Guide | What's inside |
| --- | --- |
| [Node.js](bindings/node/README.md) | Setup, every method, system requirements |
| [.NET](bindings/dotnet/README.md) | ASP.NET Core, .NET Framework, streams, page images, batch jobs |
| [ASP.NET Core in production](docs/aspnet-core.md) | Concurrency limits, IIS memory, common traps |
| [Command line, Rust, fonts and templates](docs/guide.md) | Building from source, batches, font formats, debugging templates |
| [Python](bindings/python/README.md) · [Go, C and native builds](bindings/README.md) | Using the native library directly |
| [Streaming](docs/memory-streaming.md) · [Memory and lifetimes](docs/memory-ownership.md) | Large files, buffers, when memory is released |
| [Print compatibility](docs/print-compatibility.md) | The Chrome print rules Foliwarp follows |
| [Preview.9 release notes](https://github.com/CodedByYou/foliwarp/releases/tag/v0.1.1-preview.9) · [Preview.8](docs/preview-8.md) | Package sizes, nesting limits and Arabic text extraction |

## License and credits

Foliwarp's own code is under the [MIT license](LICENSE). It builds on Blitz, Fulgur, Krilla, Taffy, Parley and Skia, which keep their own licenses. [Credits and notices](THIRD_PARTY.md)
