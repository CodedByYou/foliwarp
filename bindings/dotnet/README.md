# Foliwarp for .NET

Render self-contained HTML directly to PDF. The renderer runs in your process and uses the same Rust engine as the CLI.

| Target | Native runtime in the release package |
| --- | --- |
| .NET Framework 4.8 | Windows x64 |
| .NET 10 | Windows x64, macOS arm64 |

Use PackageReference. For .NET Framework, set the application platform to x64 and turn off Prefer 32-bit. Make sure the application deploys `foliwarp_native.dll` beside the executable. Windows requires the Microsoft Visual C++ x64 runtime. Local source builds include only the native libraries supplied at pack time.

For servers, [keep one renderer per font set](https://github.com/CodedByYou/foliwarp/tree/main/bindings#reuse-a-renderer-on-a-server) and dispose it at shutdown. The short example below disposes it after a single PDF.

```csharp
using Foliwarp;

// One document. For a batch, load fonts once outside the loop.
using (var renderer = new FoliwarpRenderer("Regular.ttf", "Bold.ttf"))
{
    byte[] pdf = renderer.Render(html);
}
```

Use trusted HTML and local font files. Input is limited to 15 MiB of UTF-8. Each PDF is a managed copy. Dispose the renderer after all requests finish. Use process isolation if a native fault must not affect the host.

See [the binding guide](https://github.com/CodedByYou/foliwarp/tree/main/bindings) for installation and verification.
