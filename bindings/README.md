# Native bindings

The [Node.js](node/README.md), Go, [Python](python/README.md) and .NET wrappers use the same [Rust library](native/src/lib.rs) and [C ABI](native/include/foliwarp.h). The host loads fonts once. Each call accepts UTF-8 HTML. The .NET wrapper also supports writing PDF batches to a stream. See [ASP.NET Core delivery and common pitfalls](../docs/aspnet-core.md). There is no browser or HTTP server involved.

Use trusted templates. A native crash can terminate the host. If a fault must be isolated, run the CLI in a separate process.

## Build the native library

Run these commands from the repository root on Apple silicon with Xcode command line tools installed or on Ubuntu 24.04 x64 or ARM64 with a C/C++ toolchain, pkg-config, libfontconfig1-dev and libfreetype-dev. The initial Cargo build needs access to the registry and Rust-Skia dependencies.

```sh
cargo build --release --locked -p foliwarp -p foliwarp-native
export REL="$PWD/target/release"
```

This builds the CLI and `libfoliwarp_native.dylib` on macOS or `libfoliwarp_native.so` on Linux. All four wrappers check ABI version 1. If you are calling the C API yourself, keep the handle alive through every render and free each output, including error messages, with `fw_buffer_free`.

### Sharing fonts across native handles

Prefer one long-lived renderer per font set. If an application needs several live handles in the same process, a custom native build can share identical font programs across those handles.

```sh
cargo build --release --locked -p foliwarp-native --features shared-file-fonts
```

This experimental feature is off by default. Each handle still reads and validates its font files at creation. A new handle can reuse a live font allocation when the decoded bytes match exactly at the same position in the font list. This applies to the first 16 positions and owned programs up to 4 MiB each. Mapped Windows system fonts stay on their existing path.

The lookup keeps weak references. It does not keep font programs alive or lock the rendering path. Concurrent loads can miss a reuse. Existing handles keep their original fonts when a file changes. Create a new handle to pick up the change.

## Node.js and TypeScript

Use the [Node.js binding](node/README.md) for applications. The native Linux builds target glibc 2.35+ and a C++ runtime with GLIBCXX_3.4.29. Install Fontconfig and FreeType. Alpine/musl requires a separate build.

The [native Linux workflow](../.github/workflows/linux-native.yml) builds the CLI and shared library on each architecture. It tests the installed npm tarballs, the Python and Go wrappers and a local .NET package. The [Windows workflow](../.github/workflows/node-windows.yml) builds the x64 addon with MSVC, verifies the released DLL by SHA-256, and tests the same prebuild on Node 22 and 24. To package an existing macOS or Linux release build for Node, run the following commands with a Node installation that includes development headers.

```sh
python3 bindings/notices.py "$REL/Notices.txt" "$(rustc -vV | awk '/^host:/ {print $2}')"
node bindings/node/pack.cjs "$REL" "$PWD/target/node-packages"
```

Install both local tarballs from a clean output directory for the current platform.

```sh
npm install --offline --ignore-scripts /path/to/node-packages/*.tgz
```

For an npm release, extract each native tarball into its own directory. Run `node bindings/node/bundle.cjs staging mac/package win/package linux-x64/package linux-arm64/package` with the four matching directories, then run `npm pack` inside the new staging directory. Publish the four scoped native packages first. Verify their exact versions and install the staged wrapper against the registry before publishing it. The wrapper version can advance independently of the pinned native version. On Windows use an x64 MSVC developer shell with `NODE_SDK` set to the node-gyp directory containing `include/node` and `x64/node.lib`. Pass the folder containing `foliwarp_native.dll` and `Notices.txt` to the same packing script.

For .NET packaging, pass `LinuxX64Dir` and/or `LinuxArm64Dir` to `dotnet pack` with the directories containing the matching shared libraries. Include all target notices.

## Node-API buffer example

The optional [Node-API example](native/examples/node_buffer.c) builds a synchronous addon for trusted templates. Use it on a worker thread for a server. Build it from the repository root after the native library. This example assumes Apple silicon and a Node installation with headers next to the bin directory.

```sh
cc -O3 -bundle -undefined dynamic_lookup -Wl,-rpath,@loader_path \
  -I"$(dirname "$(command -v node)")/../include/node" -Ibindings/native/include \
  bindings/native/examples/node_buffer.c "$REL/libfoliwarp_native.dylib" \
  -o "$REL/into.node"
node bindings/native/examples/node_buffer.test.cjs "$REL/into.node" /path/to/Regular.ttf
```

```js
const create = require(process.env.REL + '/into.node')
const renderInto = create(JSON.stringify(['/absolute/path/Regular.ttf']))
const pdf = renderInto('<p>Invoice 123</p>') // Independent Buffer
```

Use this form when a response may outlive the next render. Pass `true` as the second argument for Paged.js conventions. The native sink grows while the PDF is written, then exposes exactly the completed bytes. The renderer remembers only a size hint. Runtimes that prohibit external buffers receive a copy. Treat the returned bytes as owned by the response until the transport finishes.

For a bounded destination, pass a writable buffer. This also lets you reuse an allocation across sequential requests.

```js
const storage = Buffer.alloc(2 * 1024 * 1024)
const used = renderInto('<p>Invoice 123</p>', storage)
const view = storage.subarray(0, used)
```

Pass `true` as the third argument for Paged.js conventions. Only the returned prefix belongs to this document. The view aliases storage. Wait for the last consumer, including pending asynchronous writes, before reusing the buffer. Use separate storage for concurrent responses. Copy with `Buffer.from(pdf)` if independent ownership is required. The renderer is released when its function is collected. On `PDF_BUFFER_FULL`, discard the partial result and retry with a larger destination within your application's budget.

For overlapping responses on Node versions with `ArrayBuffer.transfer`, the [lease helper](native/examples/node_lease.cjs) gives each outstanding response its own buffer. It keeps one cleared spare per renderer function. Set a capacity that fits your reports. Limit simultaneous responses separately.

```js
const leased = require('./bindings/native/examples/node_lease.cjs')
const render = leased(renderInto, 2 * 1024 * 1024)

async function sendReport(html, send) {
  const result = render(html)
  try {
    await send(result.pdf) // Resolve only once the transport is done with the bytes.
  } finally {
    result.release()
  }
}
```

Release detaches all views of the backing buffer. Copy before releasing if a consumer needs to retain the PDF. If you transfer the backing buffer to another worker, that worker takes ownership and the helper skips reuse. A full destination raises `PDF_BUFFER_FULL` and the helper discards the partial output.

## Choose a .NET build

Foliwarp supports byte arrays and synchronous stream delivery on .NET 8, .NET 10 and .NET Framework 4.8. Use asynchronous writes on .NET 8 and .NET 10 for ASP.NET Core.

### Install preview.9

In Visual Studio, right-click the project and choose **Manage NuGet Packages**. Open **Browse**, select **nuget.org**, check **Include prerelease**, then search for [Foliwarp](https://www.nuget.org/packages/Foliwarp/0.1.1-preview.9) and install `0.1.1-preview.9`. Use PackageReference.

```sh
dotnet add package Foliwarp --version 0.1.1-preview.9
```

You can also add the package reference directly to your project file.

```xml
<ItemGroup>
  <PackageReference Include="Foliwarp" Version="0.1.1-preview.9" />
</ItemGroup>
```

Windows applications need the [Microsoft Visual C++ x64 runtime](https://aka.ms/vs/17/release/vc_redist.x64.exe) and an x64 process. On a clean Windows Server installation, missing `MSVCP140.dll` or `VCRUNTIME140.dll` can cause `0x8007007E` even when `foliwarp_native.dll` is present. Set Platform target to x64 and disable Prefer 32-bit. The .NET Framework target copies `foliwarp_native.dll` beside the executable. Keep it there during deployment. The package for .NET 8 and .NET 10 also supports macOS on Apple silicon.

The [Framework smoke app](dotnet/FrameworkSmoke/Program.cs) exercises concurrent rendering, disposal and the 15 MiB UTF-8 limit. To run it with the release package, use the .NET 10 SDK and .NET Framework 4.8 targeting pack on Windows.

```powershell
dotnet build bindings/dotnet/FrameworkSmoke -c Release --source https://api.nuget.org/v3/index.json
.\bindings\dotnet\FrameworkSmoke\bin\Release\net48\FrameworkSmoke.exe
```

## Testing the stream APIs from source

The StreamSmoke project references the wrapper source and supports net48, net8.0 and net10.0. It checks multi-write output, concurrent calls, reentrant writes, caller ownership, validation, disposal and recovery from write failures. Build the native library first. On Windows x64, run the following from the repository root.

```powershell
dotnet build bindings/dotnet/StreamSmoke -c Release
foreach ($tfm in 'net48','net8.0','net10.0') {
    $dir = "bindings/dotnet/StreamSmoke/bin/Release/$tfm"
    Copy-Item target/release/foliwarp_native.dll $dir
    & "$dir/StreamSmoke.exe" "$env:WINDIR/Fonts/arial.ttf"
    if ($LASTEXITCODE) { exit $LASTEXITCODE }
}
```

## Build a local NuGet package

Use the .NET 10 SDK to build the multi-target package, even when the consuming application targets .NET 8. Build the native renderer for the deployment platform first. The package includes only the native libraries available at pack time. The commands below give local builds a separate version. For a new build of the same checkout, pass a fresh version such as `-p:PackageVersion=0.1.1-preview.9.local.2` to `dotnet pack` and install that version to avoid a stale NuGet cache.

Keep local verification packages private. Native binaries can embed absolute source and dependency paths. Before distributing a package, build in a clean checkout, remap private build paths and inspect the unpacked libraries and license notices.

From the repository root on macOS with Apple silicon, run the following commands.

```sh
cargo build --release --locked -p foliwarp-native
mkdir -p target/packages
python3 bindings/notices.py target/Dependencies.txt
dotnet pack bindings/dotnet/Foliwarp -c Release -p:PackageVersion=0.1.1-preview.9.local.1 \
  -p:Notices="$PWD/target/Dependencies.txt" -o target/packages
dotnet add /path/to/MyApp.csproj package Foliwarp \
  --version 0.1.1-preview.9.local.1 --source "$PWD/target/packages"
```

On Windows x64, use PowerShell from the repository root with Rust, the MSVC build tools, Python and the .NET 10 SDK installed.

```powershell
cargo build --release --locked -p foliwarp-native
New-Item -ItemType Directory -Force target/packages | Out-Null
python bindings/notices.py target/Dependencies.txt x86_64-pc-windows-msvc
dotnet pack bindings/dotnet/Foliwarp -c Release -p:PackageVersion=0.1.1-preview.9.local.1 "-p:Notices=$PWD/target/Dependencies.txt" -o target/packages
dotnet add C:/path/to/MyApp.csproj package Foliwarp --version 0.1.1-preview.9.local.1 --source "$PWD/target/packages"
```

Replace the application path in the last command. If the application needs other feeds, add the package folder as a local NuGet source alongside the existing sources and select the local version. Keep that source available for later restores. To pack both platforms from a Mac, also pass `-p:WindowsNativeDir=/path/to/windows/release` with the corresponding Windows x64 build. For [ASP.NET Core](../docs/aspnet-core.md), use a singleton. For a one-off job, a scoped renderer is enough.

```csharp
using Foliwarp;

// One document. For a server, use the singleton example below.
using var renderer = new FoliwarpRenderer("Regular.ttf", "Bold.ttf");
byte[] pdf = renderer.Render(html);
```

Keep the [renderer](dotnet/Foliwarp/FoliwarpRenderer.cs) alive for all requests using the same font set. Dispose it at shutdown. Calls can run concurrently. Invalid input or rendering errors surface as exceptions.

## Reuse a renderer on a server

Keep one renderer per font set per application process. The constructor reads the fonts. Calls to `Render` can overlap and each returns its own managed PDF. A `using` block disposes the renderer at the end of the block, even if an exception occurs. Putting that block inside a request handler reloads the fonts for every request. Already returned PDF bytes stay valid after disposal.

For local template debugging, start the host with `FOLIWARP_PARSER_DIAGNOSTICS=1`. The native library reads this process-wide setting once, groups repeated warnings and writes at most eight examples plus a count summary per parse to standard error. Leave it unset on production servers because warnings can include template text.

### ASP.NET Core

Register the renderer through a singleton factory. The host owns the instance and disposes it at shutdown. The factory runs on first use. To move the first render out of the request path, render a small representative document during startup.

```csharp
using Foliwarp;

var builder = WebApplication.CreateBuilder(args);
var fonts = Path.Combine(builder.Environment.ContentRootPath, "Fonts");

// Load fonts once per application process.
builder.Services.AddSingleton(_ => new FoliwarpRenderer(
    Path.Combine(fonts, "Regular.ttf"),
    Path.Combine(fonts, "Bold.ttf")));

var app = builder.Build();
// Optional warm-up before accepting requests.
var renderer = app.Services.GetRequiredService<FoliwarpRenderer>();
_ = renderer.Render("<!doctype html><p>Invoice <b>123</b></p>");
app.Run();
```

Inject `FoliwarpRenderer` into your controller and call `renderer.Render(html)`. Leave disposal to the host.

### ASP.NET on .NET Framework 4.8

For classic ASP.NET, put these members inside your `Global.asax.cs` application class. Import `Foliwarp` and `System.Web.Hosting`. Merge the bodies into any existing lifecycle handlers.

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

If your application class is named `MvcApplication`, call `MvcApplication.Pdf.Render(html)` from a request. Each IIS worker or restarted application domain initializes its own renderer. For a console job, put one `using` block around the whole batch.

## Go

The [Go package](go/foliwarp.go) requires cgo and the native library at link time and runtime. The following development commands use an absolute library location. For deployment, ship the native library with the app and set an appropriate runtime search path.

```sh
export CGO_ENABLED=1
export CGO_LDFLAGS="-L$REL -Wl,-rpath,$REL"
go test -race ./bindings/go
go build -o target/go-check ./bindings/go/cmd/check
```

```go
import fw "github.com/CodedByYou/foliwarp/bindings/go"

func printInvoice(html string) ([]byte, error) {
    renderer, err := fw.New("Regular.ttf", "Bold.ttf")
    if err != nil {
        return nil, err
    }
    defer renderer.Close()
    return renderer.Render(html)
}
```

For a server, move `fw.New` to startup and reuse the renderer across goroutines. Close waits for active renders and rejects new calls. The returned slice belongs to Go.

## Reproduce the comparison

After building the CLI, the package consumer and the Go check command, run the following on a Mac with the Arial regular and bold supplemental fonts installed.

```sh
python3 bindings/compare.py
```

The script writes `target/comparison.json`. It uses the public invoice example with unique invoice numbers and a second version with 64 rows. The .NET test app consumes the NuGet package through a package reference. Both wrappers compare every timed PDF byte for byte with CLI output.

See [measured results and methodology](BENCHMARKS.md) for the difference between starting a process, batching files, and calling a warm renderer.
