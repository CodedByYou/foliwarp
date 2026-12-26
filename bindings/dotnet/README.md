# Foliwarp for .NET

Preview for .NET 10 on Apple silicon (osx-arm64). The package bundles the native renderer. It requires no Chrome process or PDF server.

```csharp
using Foliwarp;

using var renderer = new FoliwarpRenderer("Regular.ttf", "Bold.ttf");
byte[] pdf = renderer.Render(html);
```

Supply trusted, self-contained HTML and paths to your fonts. Construct a renderer once per font set and reuse it across calls. Dispose it at shutdown. Each PDF is a managed copy. The native library runs inside your process, so use process isolation if a native fault must not affect the host.

See [the repository](https://github.com/CodedByYou/foliwarp/tree/main/bindings) for build, local installation and verification steps.
