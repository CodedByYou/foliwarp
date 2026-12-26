# Native bindings

The Go and .NET wrappers use the same [Rust library](native/src/lib.rs) and [C ABI](native/include/foliwarp.h). The host loads fonts once. Each call accepts UTF-8 HTML and returns a managed copy of the PDF. There is no browser or HTTP server involved.

This preview was tested on macOS arm64 with Rust 1.100, Go 1.25 and .NET 10. Use trusted templates. A native crash can terminate the host. If a fault must be isolated, run the CLI in a separate process.

## Build the native library

Run these commands from the repository root on Apple silicon with Xcode command line tools installed. The initial Cargo build needs access to the registry and Rust-Skia dependencies.

```sh
cargo build --release --locked -p foliwarp -p foliwarp-native
export REL="$PWD/target/release"
```

This builds the CLI and `libfoliwarp_native.dylib`. Both wrappers check ABI version 1. If you are calling the C API yourself, keep the handle alive through every render and free each output, including error messages, with `fw_buffer_free`.

## .NET 10

Build a local NuGet package. The native library is included for `osx-arm64` only. Use a fresh local package cache when rebuilding the same preview version.

```sh
mkdir -p target/packages
export NUGET_PACKAGES="$(mktemp -d)"
python3 bindings/notices.py target/Dependencies.txt
dotnet pack bindings/dotnet/Foliwarp -c Release \
  -p:Notices="$PWD/target/Dependencies.txt" -o target/packages
dotnet restore bindings/dotnet/Smoke --source "$PWD/target/packages"
dotnet build bindings/dotnet/Smoke -c Release --no-restore
```

To install the package in another .NET 10 project, replace the paths below with the project file and local package directory.

```sh
dotnet add MyApp.csproj package Foliwarp --version 0.1.0-preview.1 --source /path/to/target/packages
```

```csharp
using Foliwarp;

using var renderer = new FoliwarpRenderer("Regular.ttf", "Bold.ttf");
byte[] pdf = renderer.Render(html);
```

Keep the [renderer](dotnet/Foliwarp/FoliwarpRenderer.cs) alive for all requests using the same font set. Dispose it at shutdown. Calls can run concurrently. Invalid input or rendering errors surface as exceptions.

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
