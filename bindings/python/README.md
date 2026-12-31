# Foliwarp for Python

Render trusted HTML in process with Python’s standard `ctypes` module. Copy [foliwarp.py](foliwarp.py) beside your script. This is a source binding. It needs the native library and local fonts. There is no Python package to install.

## Get the library

From the repository root, run `cargo build --release --locked -p foliwarp-native` and look in `target/release`. You can also extract the matching native binary from the [Foliwarp preview.7 NuGet archive](https://www.nuget.org/packages/Foliwarp/0.1.1-preview.7) without installing .NET. Download the package, open it as a ZIP and use the file for your Python process architecture.

| Platform | File in the package |
| --- | --- |
| macOS on Apple silicon | `runtimes/osx-arm64/native/libfoliwarp_native.dylib` |
| Windows x64 | `runtimes/win-x64/native/foliwarp_native.dll` |

Use a trusted library path. On Windows install the [Microsoft Visual C++ x64 runtime](https://aka.ms/vs/17/release/vc_redist.x64.exe). Keep the license files and notices with any redistributed library.

On macOS, point all renderers in a process at the same native library file. Loading two separate copies of the dylib can crash the process, even when the copies are identical. To compare builds, start a separate Python process for each one.

## Render a batch

Put the native library, `Regular.ttf` and `Bold.ttf` alongside this example. The fonts must be licensed for your use.

```python
import os
from pathlib import Path
from foliwarp import Renderer

root = Path(__file__).resolve().parent
name = "foliwarp_native.dll" if os.name == "nt" else "libfoliwarp_native.dylib"

# Load fonts once for the batch.
with Renderer(root / "Regular.ttf", root / "Bold.ttf", library=root / name) as pdf:
    for number in (101, 102):
        html = f"<!doctype html><h1>Invoice {number}</h1>"
        (root / f"invoice-{number}.pdf").write_bytes(pdf.render(html))
```

`render` returns independent PDF bytes. Use `pdf.render(html, paged_js=True)` for the supported Paged.js CSS conventions. Neither mode runs JavaScript. The UTF-8 input limit is 15 MiB. Escape untrusted values before inserting them into a template.

In a server, create one renderer per worker process and font set after starting the worker. Concurrent threads can share it. The native call releases the GIL and blocks the calling thread. For asyncio, use `await asyncio.to_thread(pdf.render, html)` with bounded concurrency. Cancelling the wait does not interrupt a native call. Call `pdf.close()` at shutdown. It rejects new requests and waits for in-flight renders. Use a separate process if a native failure must be isolated.

## Test the binding

Set `FOLIWARP_LIBRARY` to the full library path and `FOLIWARP_FONT` to a local font file. From the repository root, run `python -m unittest discover -s bindings/python`. The tests exercise concurrent output, invalid input, recovery and shutdown during an active render.
