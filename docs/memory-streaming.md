# Streaming and memory

## Direct PDF output after paint

Use `foliwarp::render_to` or `render_to_with_options` with an `io::Write` sink. The C API exposes a synchronous `fw_render_to` callback. The callback consumes borrowed bytes on the calling thread and returns zero to continue. The CLI writes binary data to stdout with `-o -`. Flush caller-owned writers and discard incomplete output after errors. For atomic file publication, write a temporary file and rename it on success.

Foliwarp finishes layout and painting before it starts sending PDF objects to the destination. A late row can require another layout pass. Keeping the draft private lets the renderer retry before a single byte reaches the caller.

For .NET, choose `Render` when the entire PDF must be available to the caller, `RenderTo` for synchronous streams or `RenderToAsync` for ASP.NET Core. A slow consumer can cause the async wrapper to queue data in memory. See [ASP.NET Core delivery](aspnet-core.md) for cancellation, logging and concurrency guidance.

## Measure memory

```sh
cargo run --release --example memory -- 100 Regular.ttf Bold.ttf
cargo run --release --example memory -- --table 2400 8 Regular.ttf
```

Use a fresh process for each input. The example warms the renderer and measures requested Rust allocations, including live caches and output bytes. Measure peak process memory separately to include the native libraries, allocator capacity and application runtime. Use uninstrumented builds for timing.

See [memory ownership](memory-ownership.md) for cache lifetimes and [print compatibility](print-compatibility.md) for layout behavior.
