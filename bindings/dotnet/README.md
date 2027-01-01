# Foliwarp for .NET

Render trusted, self-contained HTML to PDF or PNG in your application. Foliwarp uses a native Rust renderer and runs without a browser or a separate PDF service.

**Create one renderer per font set and reuse it across requests.** A renderer loads its fonts when constructed. Concurrent calls to `Render(html)` each return an independent `byte[]`. Dispose the renderer when the application shuts down.

**Pixel-perfect parity with Chrome 159 on 91 benchmark pages.** The .NET 10 package on Apple silicon produced PDFs that matched Chrome at 96, 144, 300 and 600 DPI across five rendering configurations. [See the benchmark details](https://github.com/CodedByYou/foliwarp/blob/main/docs/chrome-159.md).

## Choose your API

| Use case | Method | Availability |
| --- | --- | --- |
| Sign a PDF, save a byte array or supply a known content length | `Render` | All three targets |
| Write to a file or a classic ASP.NET response | `RenderTo` | All three targets |
| Write an ASP.NET Core response | `await RenderToAsync` | .NET 8 and .NET 10 |
| Get every page as a PNG | `RenderPageImages` | All three targets |
| Get the whole document as one PNG | `RenderImage` | All three targets |

**Page previews** — [Render each printed page as a PNG](#page-images) or stack all pages into one image. The PDF APIs remain available. Large PDFs can start writing during final assembly.

**New in preview.9** — Foliwarp rejects HTML deeper than 64 elements before recursive layout. The count includes implicit `html` and `body` elements. Sibling rows do not increase depth. If rendering raises an HTML nesting error, correct the input and reuse the renderer.

**Arabic text extraction.** Plain `pdftotext` can reverse Arabic letters or move numbers on mixed-direction lines. If your application depends on text order, test your fonts and readers before upgrading. For Poppler, run `pdftotext -bbox-layout report.pdf report.xhtml` and read the word records. Across 38 Noto Sans Arabic samples, the word records, PDFium and Apple PDFKit recovered all 38 source strings. Plain Poppler 26.02 and 26.12 recovered none. Selection may cover an entire line.

**Upgrading from preview.6** — Compare page breaks in long tables, nested columns and documents with running headers. Supply the same font files across machines. On Windows x64, renderers can share read-only pages of uncompressed system fonts. Restart the process or recycle its IIS application pool after updating installed fonts.

## Install preview.9

```sh
dotnet add package Foliwarp --version 0.1.1-preview.9
```

Install **one** package per application. The command above supports all four platforms. For a smaller download on a single platform, replace `Foliwarp` in that command with the matching package below. The namespace and API stay the same.

| Deployment target | Single-platform package |
| --- | --- |
| Windows x64 | `Foliwarp.win-x64` |
| Apple silicon | `Foliwarp.osx-arm64` |
| GNU/Linux x64 | `Foliwarp.linux-x64` |
| GNU/Linux ARM64 | `Foliwarp.linux-arm64` |

In Visual Studio, choose **Manage NuGet Packages → Browse**, select **nuget.org**, and search for **Foliwarp**. To see preview versions, check **Include prerelease**. Use PackageReference.

| Target | Supported runtime |
| --- | --- |
| .NET 8 and .NET 10 | Windows x64, macOS on Apple silicon, or GNU/Linux x64 and ARM64 |
| .NET Framework 4.8 | Windows x64 |

On GNU/Linux, use glibc 2.35 or newer, libstdc++ with GLIBCXX_3.4.29, Fontconfig and FreeType. Alpine Linux with musl is unsupported.

On Windows, install the Microsoft Visual C++ x64 runtime and run the application as x64. For .NET Framework, turn off **Prefer 32-bit**, keep `foliwarp_native.dll` in the application output and use a 64-bit IIS application pool.

## .NET 8 and .NET 10 with ASP.NET Core

Place your fonts in a `Fonts` folder under the content root and include them in deployment. Register a singleton in `Program.cs`. The host disposes it at shutdown. The optional startup render moves first-use work out of the first request.

```csharp
using Foliwarp;

var builder = WebApplication.CreateBuilder(args);
var fonts = Path.Combine(builder.Environment.ContentRootPath, "Fonts");

// Load fonts once for this application process.
builder.Services.AddSingleton(_ => new FoliwarpRenderer(
    Path.Combine(fonts, "Regular.ttf"),
    Path.Combine(fonts, "Bold.ttf")));

var app = builder.Build();

// Optional warm-up before accepting requests.
var pdf = app.Services.GetRequiredService<FoliwarpRenderer>();
_ = pdf.Render("<!doctype html><p>Invoice <b>123</b></p>");

app.MapGet("/invoice/{id:int}", async (int id, FoliwarpRenderer renderer,
    HttpResponse response, CancellationToken cancellationToken) =>
{
    string html = $"<!doctype html><h1>Invoice {id}</h1>";
    response.ContentType = "application/pdf";
    await renderer.RenderToAsync(html, response.Body, cancellationToken);
});

app.Run();
```

### Using a Razor template in a busy API

1. Render the Razor view to a self-contained HTML string with its print CSS and images. Supply the fonts used by the template at startup. Foliwarp does not execute JavaScript.
2. Use `RenderToAsync` for ordinary HTML or `RenderPagedJsToAsync` for supported Paged.js CSS conventions. Keep the renderer shared and the HTML and response stream local to each request.
3. Bound concurrent work and queue length before building large HTML strings. Tune both with representative documents, measuring p95 latency and peak memory. Log response metadata only, so middleware does not buffer the entire PDF.

## .NET Framework 4.8 with classic ASP.NET

Place your fonts in `App_Data/Fonts`. In `Global.asax.cs`, import `Foliwarp` and `System.Web.Hosting`. Add these members to your application class, merging any existing startup and shutdown handlers.

```csharp
public static FoliwarpRenderer Pdf { get; private set; }

protected void Application_Start()
{
    // Load fonts once per application domain.
    Pdf = new FoliwarpRenderer(
        HostingEnvironment.MapPath("~/App_Data/Fonts/Regular.ttf"),
        HostingEnvironment.MapPath("~/App_Data/Fonts/Bold.ttf"));
}

protected void Application_End()
{
    Pdf?.Dispose();
}
```

In a request handler, use the application class name from your project. This example assumes `MvcApplication`.

```csharp
string html = "<!doctype html><h1>Invoice 42</h1>";
byte[] pdf = MvcApplication.Pdf.Render(html);
```

## Writing directly to a stream

For a classic ASP.NET handler with a shared renderer, set the content type before writing. Use one destination per request.

```csharp
Response.ContentType = "application/pdf";
MvcApplication.Pdf.RenderTo(html, Response.OutputStream);
```

For the paged-media compatibility path, use `RenderPagedJsTo` with the same arguments.

```csharp
using var file = File.Create("report.pdf");
renderer.RenderPagedJsTo(html, file);
```

Both methods use the synchronous native writer. Layout and painting finish before delivery starts. Larger PDFs can write object batches without creating one contiguous final native buffer. Each call to the destination writes at most 64 KiB. The stream stays open and the caller controls flushing. Discard partial output after any failure. A stream exception propagates to the caller. Use the matching native library with the `fw_render_to` export.

On .NET 8 and .NET 10, a stream can consume the native bytes directly through its span overload. On .NET Framework 4.8, each rendering thread reuses a cleared transfer buffer. A destination can still buffer data internally. Choose a stream that accepts synchronous writes. For asynchronous HTTP delivery, use the following async API.

## Page images

Use the same print layout for previews and PDFs. Foliwarp draws the pages directly from HTML and CSS. It does not need an intermediate PDF. The following console example works on all three targets.

```csharp
using System.IO;
using Foliwarp;

class Program
{
    static void Main()
    {
        const string html = "<!doctype html><style>@page{size:400px 300px;margin:24px}" +
            "p+p{break-before:page}</style><p>Invoice</p><p>Payment terms</p>";

        using (var renderer = new FoliwarpRenderer())
        {
            // Save two separate page previews.
            var pages = renderer.RenderPageImages(html, dpi: 144);
            for (int i = 0; i < pages.Count; i++)
                File.WriteAllBytes($"page-{i + 1}.png", pages[i]);

            // Alternatively, stack the pages into a single PNG.
            File.WriteAllBytes("document.png", renderer.RenderImage(html, dpi: 144));
        }
    }
}
```

In a web app, inject the singleton renderer shown above. To return a single stacked preview from an ASP.NET Core endpoint, use `Results.File(renderer.RenderImage(html), "image/png")`. Choose just the output you need. Each method performs a separate render.

The default of 96 DPI gives one pixel for each CSS pixel. For the paged-media compatibility path, use `RenderPagedJsPageImages` and `RenderPagedJsImage`.

- **Choose the DPI in your own code.** Doubling it takes four times the memory and work. While a page is drawn it needs four bytes per pixel, about 35 MB for A4 at 300 DPI and 140 MB at 600 DPI. A page over 268 million pixels is refused with an exception.
- **Prefer separate pages for long documents.** The single image is drawn page by page, so it needs little extra memory here. Programs that open it may need all of it at once, and browsers and many viewers refuse very tall images.
- **Handle image errors.** Some PDF effects cannot be drawn by the PNG backend. A failed preview can still have a valid PDF. Test the effects and fonts your templates use.

## Async delivery in ASP.NET Core on .NET 8 and .NET 10

The invoice endpoint above writes directly to the response. Use `Results.File(renderer.Render(html), "application/pdf")` when you need the complete PDF as a managed byte array.

Use `RenderPagedJsToAsync` for the paged-media compatibility path. The native call runs synchronously through layout and paint. Delivery starts during PDF assembly for larger documents. The wrapper uses one asynchronous write at a time, up to 64 KiB per write. A slow reader can cause the unsent remainder to queue in pooled memory. Allow for that memory when choosing a concurrency limit.

The caller owns flushing and closing. Cancellation is checked before rendering and between writes. It cannot interrupt layout or paint. An interrupted response may contain a partial PDF.

**Check your response logger.** Capturing a PDF in a growing `MemoryStream` can defeat streaming even if the logger later omits the body. Choose metadata-only logging before writing the response. [More ASP.NET Core integration pitfalls](https://github.com/CodedByYou/foliwarp/blob/main/docs/aspnet-core.md).

**Check responsive print styles.** With page margins, a width media query can select a narrower layout in Foliwarp than in Chrome. Scope screen-only breakpoints to `@media screen and (max-width: 720px)` and verify the page count with your longest table.

## Console and batch jobs

A `using` block disposes the renderer at the closing brace. Put it **around the whole batch** so every document uses the same loaded fonts. Avoid wrapping a shared server renderer in a per-request `using` block.

```csharp
using (var renderer = new FoliwarpRenderer("Regular.ttf", "Bold.ttf"))
{
    foreach (string path in Directory.EnumerateFiles("Invoices", "*.html"))
    {
        byte[] pdf = renderer.Render(File.ReadAllText(path));
        File.WriteAllBytes(Path.ChangeExtension(path, ".pdf"), pdf);
    }
}
```

This example writes PDFs next to the HTML files and replaces existing PDFs with the same name. HTML including embedded assets is limited to 15 MiB of UTF-8. Supply local font files and use process isolation if a native fault must not affect the host.

## Paged media

Use `renderer.Render(html)` for ordinary print CSS, including `@page` rules. If your template relies on Paged.js conventions such as `.pagedjs_page` selectors, opt in per document on the same renderer.

```csharp
byte[] pdf = renderer.RenderPagedJs(html);
```

This method handles a subset of Paged.js CSS conventions natively. It does not execute JavaScript or Paged.js hooks. Generate any script-dependent content before passing the HTML to Foliwarp.

## Time to a PDF in memory

**2.80 ms median with a reused renderer** across seven documents of 4–20 pages. These are elapsed times on Apple silicon with macOS, .NET 10 and Foliwarp `0.1.1-preview.3`.

| What the timer includes | Samples | Median | p95 |
| --- | ---: | ---: | ---: |
| Render HTML with fonts already loaded | 5,040 | 2.80 ms | 14.52 ms |
| Create a renderer, load four fonts and render | 2,520 | 4.49 ms | 14.94 ms |
| Launch a new process, read HTML, load fonts and render | 210 | 39.64 ms | 52.03 ms |

The first two tests ran inside a running process. All three ended when the PDF bytes were available. For server capacity planning, measure request latency and CPU time per completed request separately. Template generation, queueing and response delivery add work outside `Render(html)`.

The seven public [Napkin Canvas fixtures](https://github.com/rassul-red/napkin-canvas/tree/540dd75773fc2e11c77b47d7dc47c6c49dc617ca/pkg/layout/fixtures/pages) matched Chrome 159.0.8154.113 in all 1,820 page comparisons. We checked RGB pixels with PDFium in three configurations, Poppler and Apple Quartz. These results cover the tested documents, fonts and platform. Check your own templates on your deployment target.

[Source and binding guide](https://github.com/CodedByYou/foliwarp/tree/main/bindings)
