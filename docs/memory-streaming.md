# Streaming and memory

## Direct PDF output after paint

Use `foliwarp::render_to` or `render_to_with_options` with an `io::Write` sink. The C API exposes a synchronous `fw_render_to` callback. The callback consumes borrowed bytes on the calling thread and returns zero to continue. The CLI writes binary data to stdout with `-o -`. Flush caller-owned writers and discard incomplete output after errors. For atomic file publication, write a temporary file and rename it on success.

These APIs finish layout and painting before sending PDF objects to the destination. A late row can require another layout pass. Keeping the draft private lets the renderer retry before a single byte reaches the caller.

For .NET, choose `Render` when the entire PDF must be available to the caller, `RenderTo` for synchronous streams or `RenderToAsync` for ASP.NET Core. A slow consumer can cause the async wrapper to queue data in memory. See [ASP.NET Core delivery](aspnet-core.md) for cancellation, logging and concurrency guidance.

## Progressive PDF output

For a long document and a destination you can discard, the Rust source build offers `render_progressive_to(html, assets, options, &mut writer)` and `render_file_progressive_to(path, assets, options, &mut writer)`. The equivalent synchronous C functions are `fw_render_progressive_to` and `fw_render_file_progressive_to`.

On eligible multipage PDFs, the writer sends a complete content stream after painting the following page. It batches later writes and releases completed stream buffers. It reserves object numbers as references appear, so links, fonts and page dictionaries can be finalized later. The index and shared resources still consume memory as a document grows. The PDF needs its final trailer before it can be opened reliably. Single-page jobs and output modes that require deferred serialization may deliver all bytes at the end.

The normal print preset omits accessibility tags. For tagged output, build a Rust engine with `Engine::builder().assets(assets).tagged(true).build()` and call `engine.render_progressive_to(html, &mut writer)`. Check reading order and text extraction separately from visual fidelity. See [tagged tables](print-compatibility.md#reading-order-in-tagged-tables).

**Discard all bytes on failure.** A late table layout rejection after the first write attempt stops the render. If you need a layout retry, start with a fresh destination and call `render_to_with_options` or `render_file_to`. Never append a retry to the partial PDF. For downloads that must support transparent fallback, keep the existing APIs or publish a temporary file only after success.

## File input

For a large HTML file on disk, use the CLI or Rust's `render_file_to(path, assets, options, &mut writer)`. The C equivalent is `fw_render_file_to`. Pass a trusted path and leave the file unchanged until the call returns. The CLI accepts `-o -` to write the PDF to stdout.

For eligible rectangular text tables with an explicit header and body, starting at 128 KiB, the renderer scans in 64 KiB blocks, indexes row positions and styles, and reads the rows needed for sizing and painting. The index grows with the row count. Other documents use the normal buffered reader. The 15 MiB HTML limit applies to both paths. If the HTML is already in memory, use `render_to` directly.

## Measure memory

```sh
cargo run --release --example memory -- 100 Regular.ttf Bold.ttf
cargo run --release --example memory -- --table 2400 8 Regular.ttf
```

Use a fresh process for each input. The example warms the renderer and measures requested Rust allocations, including live caches and output bytes. Measure peak process memory separately to include the native libraries, allocator capacity and application runtime. Use uninstrumented builds for timing.

See [memory ownership](memory-ownership.md) for cache lifetimes and [print compatibility](print-compatibility.md) for layout behavior.
