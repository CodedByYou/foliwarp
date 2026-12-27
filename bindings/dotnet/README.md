# Foliwarp for .NET

Render self-contained HTML directly to PDF. The renderer runs in your process and uses the same Rust engine as the CLI.

## Install

In Visual Studio, right-click the project and choose **Manage NuGet Packages**. Open **Browse**, select **nuget.org**, check **Include prerelease**, then search for [Foliwarp](https://www.nuget.org/packages/Foliwarp/0.1.1-preview.2) and install `0.1.1-preview.2`.

```sh
dotnet add package Foliwarp --version 0.1.1-preview.2
```

| Target | Native runtime in the release package |
| --- | --- |
| .NET Framework 4.8 | Windows x64 |
| .NET 10 | Windows x64, macOS arm64 |

Use PackageReference. For .NET Framework, set the application platform to x64 and turn off Prefer 32-bit. Make sure the application deploys `foliwarp_native.dll` beside the executable. Windows requires the Microsoft Visual C++ x64 runtime. Local source builds include only the native libraries supplied at pack time.

## Render an invoice

Supply the paths to your own fonts. The example writes a PDF to the current directory.

```csharp
using System.IO;
using Foliwarp;

// Load fonts once for this job.
using (var renderer = new FoliwarpRenderer("Regular.ttf", "Bold.ttf"))
{
    string html = "<!doctype html><h1>Invoice 42</h1><p>Paid in full.</p>";
    File.WriteAllBytes("invoice.pdf", renderer.Render(html));
}
```

## Reuse the renderer on a server

The example above disposes the renderer when the block ends. In a server, create one renderer per font set and share it across concurrent requests. In ASP.NET Core, register it through a singleton factory so the host disposes it at shutdown.

```csharp
// Load fonts once per process when the renderer is first requested.
builder.Services.AddSingleton(_ => new FoliwarpRenderer("Regular.ttf", "Bold.ttf"));
```

In classic ASP.NET, create it in `Application_Start` and dispose it in `Application_End`. See the [full examples for both frameworks](https://github.com/CodedByYou/foliwarp/tree/main/bindings#reuse-a-renderer-on-a-server).

Use trusted HTML and local font files. Input is limited to 15 MiB of UTF-8. Each PDF is a managed copy. Dispose the renderer after all requests finish. Use process isolation if a native fault must not affect the host.

See [the binding guide](https://github.com/CodedByYou/foliwarp/tree/main/bindings) for installation and verification.
