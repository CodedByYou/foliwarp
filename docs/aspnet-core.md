# Serving PDFs from ASP.NET Core

The source build adds .NET 8 alongside .NET 10 and .NET Framework 4.8. The asynchronous output methods are available on .NET 8 and .NET 10. The published 0.1.1-preview.3 package predates these changes.

## Write to the response

Register one renderer per font set. DI owns its lifetime. A request owns its HTML and destination. Deploy the fonts with the app.

```csharp
using Foliwarp;

var builder = WebApplication.CreateBuilder(args);
var fonts = Path.Combine(builder.Environment.ContentRootPath, "Fonts");
builder.Services.AddSingleton(_ => new FoliwarpRenderer(
    Path.Combine(fonts, "Regular.ttf"),
    Path.Combine(fonts, "Bold.ttf")));

var app = builder.Build();
app.MapGet("/invoices/{id:int}.pdf", async (int id, FoliwarpRenderer renderer,
    HttpResponse response, CancellationToken cancellationToken) =>
{
    string html = $"<!doctype html><h1>Invoice {id}</h1>";
    response.ContentType = "application/pdf";
    await renderer.RenderToAsync(html, response.Body, cancellationToken);
});
app.Run();
```

For templates using supported Paged.js CSS conventions, call `RenderPagedJsToAsync` instead. Neither path runs JavaScript. Render trusted templates and escape dynamic values.

The native call runs synchronously and produces one complete PDF. The wrapper then awaits each write of up to 64 KiB, with one pooled transfer buffer per active transfer. It clears that buffer on return. The native PDF stays live until delivery finishes or fails. The method leaves the stream open and does not flush it. ASP.NET Core completes the response. Avoid wrapping the call in `Task.Run` or enabling synchronous HTTP writes.

## Common traps

**The logger captures the entire response.** A middleware that swaps `Response.Body` for a `MemoryStream` has already committed to buffering by the time it decides to omit the PDF from the log. A growing stream may allocate several backing arrays. Streaming into that buffer can allocate more than returning the PDF as one array.

Choose metadata-only logging before the first write. For example, attach a marker to PDF endpoints with `.WithMetadata(new PdfResponse())` and put this branch in your existing response logger after routing. Define `sealed class PdfResponse { }` alongside your endpoint types. Keep authentication, authorization and request redaction in place.

```csharp
if (context.GetEndpoint()?.Metadata.GetMetadata<PdfResponse>() is not null)
{
    var start = System.Diagnostics.Stopwatch.GetTimestamp();
    await next(context);
    logger.LogInformation("PDF {Status} in {ElapsedMs} ms, length {Length}",
        context.Response.StatusCode,
        System.Diagnostics.Stopwatch.GetElapsedTime(start).TotalMilliseconds,
        context.Response.ContentLength);
    return;
}
// Existing response capture for other endpoints follows here.
```

A streamed response can have an unknown length. Leave it unknown or count bytes as they pass through. Do not read the body back just to measure it. Check downstream middleware and proxies for additional buffering. If you need a full array for signing, retries or a known length, use `Render` or `RenderPagedJs` and avoid creating another copy with `ToArray()`.

**The queue holds complete HTML strings.** Limit active work before building large views. Queuing an identifier usually costs less than queuing HTML with inlined CSS and embedded images. Bound both queue depth and wait time. A singleton supports overlapping calls. Each call still consumes CPU and memory, and a slow client can retain a completed native PDF. Measure with realistic concurrency and slow readers.

**A disconnect happens mid-document.** Pass the request cancellation token. Cancellation before rendering skips the native call. Cancellation during native work takes effect at delivery. An I/O error or cancellation can leave a partial PDF. Once headers are sent, abort a failed response rather than appending an error body. Dispose the singleton only at shutdown.

**A high memory reading looks like a leak.** Measure allocated bytes per response, garbage collections, worker resident memory and CPU time separately. Compare fresh workers with the same input mix and concurrency. Repeat with metadata-only logging. Include a warm phase and observe the trend over time. A smaller allocation rate can coexist with a similar working set. Avoid forcing collections in a request handler.

See [memory ownership](memory-ownership.md) for the native buffer lifetime and [binding examples](../bindings/dotnet/README.md) for classic ASP.NET.

## When fewer allocations leave a larger working set

In an isolated ASP.NET Core test, the streaming endpoint allocated less per request and triggered fewer collections, yet its process retained more resident memory under server GC. Changing only the test host to workstation GC reduced that working set. Treat that as a reason to measure both modes on your workload. Foliwarp leaves GC policy to the host.

For a controlled comparison, use separate processes, the same runtime and fonts, and identical shuffled requests. Keep the mix of small and large PDFs fixed. Compare array output and async writes, each with and without response capture. Hash complete responses against known-good output. Record p95 latency, CPU time per PDF, managed allocations per PDF, GC counts and resident memory. A change that improves one metric can make another worse.

## Input buffering experiment

This branch reuses a cleared, exclusive transfer buffer for UTF-8 input up to 128 KiB on .NET 8 and .NET 10. The native call sees only the encoded bytes. The wrapper returns the input buffer before awaiting response writes. Larger templates keep the existing exact-size allocation. This change preserves the 15 MiB input limit and does not cache report content.

For IIS tests, check the active GC mode inside the worker, use a separate application pool for each run, and repeat the tests in reverse order. Compare the same allocation strategy with both GC modes before adopting a host-wide change. In a short experiment, a reduced allocation rate can simply postpone the first collection.
