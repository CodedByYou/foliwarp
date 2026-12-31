# Serving PDFs from ASP.NET Core

Install [Foliwarp 0.1.1-preview.7](https://www.nuget.org/packages/Foliwarp/0.1.1-preview.7) for .NET 8, .NET 10 or .NET Framework 4.8. The async methods require .NET 8 or .NET 10.

If your existing `Render` endpoint meets its latency and memory targets, keep it. Switch to `RenderToAsync` when the client needs a download and you can avoid storing a managed copy of the PDF.

## Write to the response

Register one renderer per font set. DI owns its lifetime. A request owns its HTML and destination. Deploy the fonts with the app.

```csharp
using Foliwarp;
using Microsoft.AspNetCore.RateLimiting;
using System.Threading.RateLimiting;

var builder = WebApplication.CreateBuilder(args);
var fonts = Path.Combine(builder.Environment.ContentRootPath, "Fonts");
builder.Services.AddSingleton(_ => new FoliwarpRenderer(
    Path.Combine(fonts, "Regular.ttf"),
    Path.Combine(fonts, "Bold.ttf")));

// Example limits for a shared web server. Tune them with your own reports.
builder.Services.AddRateLimiter(options =>
{
    options.RejectionStatusCode = StatusCodes.Status503ServiceUnavailable;
    options.AddConcurrencyLimiter("pdf", limit =>
    {
        limit.PermitLimit = 3;
        limit.QueueLimit = 6;
        limit.QueueProcessingOrder = QueueProcessingOrder.OldestFirst;
    });
});

var app = builder.Build();
app.UseRouting();
app.UseRateLimiter();
app.MapGet("/invoices/{id:int}.pdf", async (int id, FoliwarpRenderer renderer,
    HttpResponse response, CancellationToken cancellationToken) =>
{
    string html = $"<!doctype html><h1>Invoice {id}</h1>";
    response.ContentType = "application/pdf";
    await renderer.RenderToAsync(html, response.Body, cancellationToken);
}).RequireRateLimiting("pdf");
app.Run();
```

For templates using supported Paged.js CSS conventions, call `RenderPagedJsToAsync` instead. Neither path runs JavaScript. Render trusted templates and escape dynamic values.

In preview.7, layout and paint run synchronously before the first write. For larger jobs the native writer delivers batches during final assembly. The wrapper copies each borrowed slice into exclusive pooled memory, awaits at most one response write at a time and clears each rental after use. A write is at most 64 KiB. Slow clients can queue the unsent remainder in memory. The wrapper leaves the stream open and ASP.NET Core completes the response. Avoid wrapping the call in `Task.Run` or enabling synchronous HTTP writes.

Preview.6 held the completed native PDF through delivery.

## Choosing a concurrency limit

The sample lets three requests enter the PDF endpoint at a time, queues up to six more and returns HTTP 503 when both are full. These limits apply per application process. Admission happens before building the HTML. Slow downloads also occupy a permit. Set a request timeout that leaves room for queueing and delivery.

| What you see | What to try |
| --- | --- |
| Requests rarely queue and p95 meets your goal | Keep the current limit and the shared renderer. |
| Requests queue while the host has CPU and memory to spare | Increase active requests in small steps. Compare three, six and eight with the same input mix. |
| Throughput flattens while p95 or other endpoints get worse | Return to the previous limit. Check time spent waiting separately from rendering. |
| Response capture allocates a full PDF | Log metadata only on PDF routes before raising concurrency. |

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

**The queue holds complete HTML strings.** Limit active work before building large views. Queuing an identifier usually costs less than queuing HTML with inlined CSS and embedded images. Bound both queue depth and wait time. A singleton supports overlapping calls. Each call still consumes CPU and memory, and a slow client can retain pending output. Measure with realistic concurrency and slow readers.

**A disconnect happens mid-document.** Pass the request cancellation token. Cancellation before rendering skips the native call. Cancellation during layout or paint takes effect at delivery. Later checks run between batches. An I/O error or cancellation can leave a partial PDF. Once headers are sent, abort a failed response rather than appending an error body. Dispose the singleton only at shutdown.

**A high memory reading looks like a leak.** Measure allocated bytes per response, garbage collections, worker resident memory and CPU time separately. Compare fresh workers with the same input mix and concurrency. Repeat with metadata-only logging. Include a warm phase and observe the trend over time. A smaller allocation rate can coexist with a similar working set. Avoid forcing collections in a request handler.

See [memory ownership](memory-ownership.md) for the native buffer lifetime and [binding examples](../bindings/dotnet/README.md) for classic ASP.NET.

## When fewer allocations leave a larger working set

In an isolated ASP.NET Core test, the streaming endpoint allocated less per request and triggered fewer collections, yet its process retained more resident memory under server GC. Changing only the test host to workstation GC reduced that working set. Treat that as a reason to measure both modes on your workload. Foliwarp leaves GC policy to the host.

For a controlled comparison, use separate processes, the same runtime and fonts, and identical shuffled requests. Keep the mix of small and large PDFs fixed. Compare array output and async writes, each with and without response capture. Hash complete responses against known-good output. Record p95 latency, CPU time per PDF, managed allocations per PDF, GC counts and resident memory. A change that improves one metric can make another worse.

## IIS and memory after a burst

Check the whole application. A worker can release temporary buffers and still keep memory for the next request. Fonts, the runtime, native allocator and idle threads all contribute. An idle worker may settle above its cold startup footprint. Disposing the renderer after every request reloads fonts and does not guarantee lower resident memory.

1. Measure a warm baseline after rendering at least one of each report.
2. Repeat a fixed load, wait for active requests to reach zero, then sample the same worker at 5, 30, 60 and 120 seconds. Record its PID so a recycle cannot masquerade as recovery.
3. Repeat the cycle. Compare idle working set, private bytes, live managed heap after normal collections, thread count and errors. If the idle baseline keeps rising at constant load, investigate retained objects and native allocations separately.

For a shared IIS host, test workstation GC when resident memory matters. Compare it with the current configuration before deploying. Server GC may be better at higher concurrency. To try workstation GC in a test application, add the following property to the **host** project, republish and start a fresh worker.

```xml
<PropertyGroup>
  <ServerGarbageCollection>false</ServerGarbageCollection>
</PropertyGroup>
```

Verify the effective setting with `System.Runtime.GCSettings.IsServerGC`. Use `true` in the project for the server GC comparison. The choice applies to all managed code in that process. Foliwarp does not change the host setting.

## Input buffering

Foliwarp reuses a cleared, exclusive transfer buffer for UTF-8 input up to 128 KiB on .NET 8 and .NET 10. The native call sees only the encoded bytes. The wrapper returns the input buffer when the native call returns, even if a response write is pending. Larger templates keep the existing exact-size allocation. This change preserves the 15 MiB input limit and does not cache report content.

For IIS tests, check the active GC mode inside the worker, use a separate application pool for each run, and repeat the tests in reverse order. Compare the same allocation strategy with both GC modes before adopting a host-wide change. In a short experiment, a reduced allocation rate can simply postpone the first collection.
