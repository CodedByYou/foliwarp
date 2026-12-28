# Foliwarp for .NET

Render trusted, self-contained HTML to a PDF in your application. Foliwarp uses a native Rust renderer and runs without a browser or a separate PDF service.

**Create one renderer per font set and reuse it across requests.** A renderer loads its fonts when constructed. Concurrent calls to `Render(html)` each return an independent `byte[]`. Dispose the renderer when the application shuts down.

**Pixel-perfect parity with Chrome 159 on 91 benchmark pages.** The .NET 10 package on Apple silicon produced PDFs that matched Chrome at 96, 144, 300 and 600 DPI across five rendering configurations. [See the benchmark details](https://github.com/CodedByYou/foliwarp/blob/main/docs/chrome-159.md).

## Choose your API

| Use case | Method | Availability |
| --- | --- | --- |
| Sign a PDF, save a byte array or supply a known content length | `Render` | All three targets |
| Write to a file or a classic ASP.NET response | `RenderTo` | All three targets |
| Write an ASP.NET Core response | `await RenderToAsync` | .NET 8 and .NET 10 |

**New in preview.6** — Smaller native libraries, faster font selection and improved print layout. Foliwarp now accounts for repeated headers and footers when fitting table rows on a page. It also handles responsive print styles, captions and rounded borders more accurately.

**Upgrading from preview.5** — The .NET API is unchanged. Compare page breaks on long tables and responsive templates. For consistent output across machines, supply your font files. Workers that use system fonts cache the font catalog, so restart them after installing fonts.

## Install preview.6 from NuGet.org

```sh
dotnet add package Foliwarp --version 0.1.1-preview.6
```

In Visual Studio, choose **Manage NuGet Packages → Browse**, select **nuget.org**, and search for **Foliwarp**. To see preview versions, check **Include prerelease**. Use PackageReference.

| Target | Supported runtime |
| --- | --- |
| .NET 8 and .NET 10 | Windows x64 or macOS on Apple silicon |
| .NET Framework 4.8 | Windows x64 |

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

Both methods render the full document in native memory, then write synchronously in chunks of at most 64 KiB. They leave the destination open, at its new position, without flushing it. A render error writes no bytes. A destination error can leave partial output and propagates to the caller. Discard that partial document.

On .NET 8 and .NET 10, a stream can consume the native bytes directly through its span overload. On .NET Framework 4.8, each rendering thread reuses a cleared transfer buffer. A destination can still buffer data internally. Choose a stream that accepts synchronous writes. For asynchronous HTTP delivery, use the following async API.

## Async delivery in ASP.NET Core on .NET 8 and .NET 10

The invoice endpoint above writes directly to the response. Use `Results.File(renderer.Render(html), "application/pdf")` when you need the complete PDF as a managed byte array.

Use `RenderPagedJsToAsync` for the paged-media compatibility path. The native render is synchronous. Both methods await output in chunks of at most 64 KiB and leave the stream open. Cancellation can prevent a render or stop delivery, but cannot interrupt a native call. An interrupted response may be incomplete.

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
