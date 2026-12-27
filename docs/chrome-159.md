# Chrome 159 print benchmark

**91 of 91 pages matched at every tested resolution.** Across 1,820 comparisons, no RGB channel differed at any pixel. Page counts and dimensions also matched. This is a result for seven public documents on macOS. It does not establish compatibility with every HTML document, font or PDF viewer.

## What matched

Each cell shows exact pages out of 91. For each comparison the same rasterizer rendered the Chrome and Foliwarp PDFs at the same resolution. We checked full pages without cropping, masking or a color tolerance.

| Rendering configuration | 96 DPI | 144 DPI | 300 DPI | 600 DPI |
| --- | ---: | ---: | ---: | ---: |
| PDFium 152.0.7947.0 · view | 91/91 | 91/91 | 91/91 | 91/91 |
| PDFium 152.0.7947.0 · print preview | 91/91 | 91/91 | 91/91 | 91/91 |
| PDFium 153.0.7999.0 · default | 91/91 | 91/91 | 91/91 | 91/91 |
| Poppler 26.02.0 | 91/91 | 91/91 | 91/91 | 91/91 |
| Apple Quartz | 91/91 | 91/91 | 91/91 | 91/91 |

The five configurations cover three rasterizer families. We also compared 17,344 alphanumeric character origins from PDFium by page, character and position rounded to 1/64 CSS pixel. All matched. This check does not evaluate reading order, tagging or accessibility.

## Time per document

Each table reports elapsed milliseconds for a complete document. We ran the two benchmarks separately. Differences between tables include run conditions and build differences, so they cannot isolate the cost of the .NET wrapper.

**Reused** measures a call after the renderer has loaded its fonts and rendered each document once. **Fresh** adds renderer creation and loading the font files in a running process. Both include returning the PDF bytes. Neither includes process startup, reading the HTML, writing the PDF, disposal or checking the result. Chrome supplied the reference output only.

### .NET 10 · Foliwarp 0.1.1-preview.3

The .NET benchmark used a local build of [the 0.1.1-preview.3 package](https://www.nuget.org/packages/Foliwarp/0.1.1-preview.3) with the same macOS native library as the release and called `FoliwarpRenderer.Render(html)`. Every output matched the corresponding PDF from the parity run byte for byte.

| Document | Pages | Reused median | Reused p95 | Fresh median | Fresh p95 |
| --- | ---: | ---: | ---: | ---: | ---: |
| [old-tables](https://github.com/rassul-red/napkin-canvas/blob/540dd75773fc2e11c77b47d7dc47c6c49dc617ca/pkg/layout/fixtures/pages/old-tables.html) | 20 | 14.457 | 14.955 | 14.870 | 15.446 |
| [colspans](https://github.com/rassul-red/napkin-canvas/blob/540dd75773fc2e11c77b47d7dc47c6c49dc617ca/pkg/layout/fixtures/pages/colspans.html) | 10 | 4.235 | 4.385 | 4.491 | 4.689 |
| [column-edges](https://github.com/rassul-red/napkin-canvas/blob/540dd75773fc2e11c77b47d7dc47c6c49dc617ca/pkg/layout/fixtures/pages/column-edges.html) | 20 | 8.834 | 9.128 | 9.183 | 9.589 |
| [ratio-items](https://github.com/rassul-red/napkin-canvas/blob/540dd75773fc2e11c77b47d7dc47c6c49dc617ca/pkg/layout/fixtures/pages/ratio-items.html) | 13 | 2.798 | 2.910 | 3.055 | 3.244 |
| [table-spare](https://github.com/rassul-red/napkin-canvas/blob/540dd75773fc2e11c77b47d7dc47c6c49dc617ca/pkg/layout/fixtures/pages/table-spare.html) | 13 | 1.937 | 2.030 | 2.176 | 2.310 |
| [empty-ends](https://github.com/rassul-red/napkin-canvas/blob/540dd75773fc2e11c77b47d7dc47c6c49dc617ca/pkg/layout/fixtures/pages/empty-ends.html) | 4 | 1.260 | 1.347 | 1.501 | 1.623 |
| [leftovers8](https://github.com/rassul-red/napkin-canvas/blob/540dd75773fc2e11c77b47d7dc47c6c49dc617ca/pkg/layout/fixtures/pages/leftovers8.html) | 11 | 2.599 | 2.722 | 6.192 | 6.753 |
| **All documents** | 91 | 2.801 | 14.517 | 4.491 | 14.939 |

**Starting a new .NET 10 process** took **39.64 ms median** and **52.03 ms p95** from app launch to the first PDF in memory. This separate test included reading the HTML, loading fonts and rendering one document per process. It used 210 launches on the same Mac with normal OS file caching. We ran each document 30 times in shuffled order. A parent process timed each launch until the console app signaled that the byte array was ready. We then checked the PDF against the reference bytes. All 210 matched. The test excludes writing the PDF and shutting down the process.

### Native API · development build

This run used the native C API directly. Its Apple silicon development binary had SHA-256 `e1da5b85a2db296d9f0525b000e9fd052b9aae0b7a2218c81e6dc2c10a067641`. The timings here apply to that build.

| Document | Pages | Reused median | Reused p95 | Fresh median | Fresh p95 |
| --- | ---: | ---: | ---: | ---: | ---: |
| [old-tables](https://github.com/rassul-red/napkin-canvas/blob/540dd75773fc2e11c77b47d7dc47c6c49dc617ca/pkg/layout/fixtures/pages/old-tables.html) | 20 | 14.783 | 19.639 | 15.418 | 18.760 |
| [colspans](https://github.com/rassul-red/napkin-canvas/blob/540dd75773fc2e11c77b47d7dc47c6c49dc617ca/pkg/layout/fixtures/pages/colspans.html) | 10 | 4.343 | 5.802 | 4.859 | 6.016 |
| [column-edges](https://github.com/rassul-red/napkin-canvas/blob/540dd75773fc2e11c77b47d7dc47c6c49dc617ca/pkg/layout/fixtures/pages/column-edges.html) | 20 | 9.081 | 12.689 | 9.683 | 12.101 |
| [ratio-items](https://github.com/rassul-red/napkin-canvas/blob/540dd75773fc2e11c77b47d7dc47c6c49dc617ca/pkg/layout/fixtures/pages/ratio-items.html) | 13 | 2.898 | 3.626 | 3.391 | 4.161 |
| [table-spare](https://github.com/rassul-red/napkin-canvas/blob/540dd75773fc2e11c77b47d7dc47c6c49dc617ca/pkg/layout/fixtures/pages/table-spare.html) | 13 | 2.009 | 2.643 | 2.441 | 3.001 |
| [empty-ends](https://github.com/rassul-red/napkin-canvas/blob/540dd75773fc2e11c77b47d7dc47c6c49dc617ca/pkg/layout/fixtures/pages/empty-ends.html) | 4 | 1.334 | 1.711 | 1.818 | 2.363 |
| [leftovers8](https://github.com/rassul-red/napkin-canvas/blob/540dd75773fc2e11c77b47d7dc47c6c49dc617ca/pkg/layout/fixtures/pages/leftovers8.html) | 11 | 2.698 | 3.562 | 6.523 | 8.110 |
| **All documents** | 91 | 2.970 | 15.000 | 4.879 | 15.726 |

The native run measured 14.95 ms of process CPU at p95 with reuse and 18.57 ms with fresh renderers. Median peak resident memory was 78.29 MiB across four processes after 28 renders each, including the Python benchmark host.

## Test setup

1. Use the seven linked [Napkin Canvas fixtures](https://github.com/rassul-red/napkin-canvas/tree/540dd75773fc2e11c77b47d7dc47c6c49dc617ca/pkg/layout/fixtures/pages) and append `<style>@page{size:A4;margin:0}</style>` to each file. See the [MIT notice](../licenses/Napkin-Canvas.txt).
2. Print the same HTML with [Chrome 159.0.8154.113](https://github.com/chromium/chromium/tree/d5259508ce2741a8a95a777bc5322901f84ffbf2) and Foliwarp on Apple silicon running macOS 27.0.1. Chrome used an 800 × 600 viewport, device scale factor 1, background printing and CSS page sizes. Page scripts and network requests were disabled. Foliwarp used local Arial regular, bold, italic and bold italic fonts.
3. Rasterize each pair using the settings in the first table. Check dimensions before comparing pixels. PDFium 152 used extra flags `3` for viewing and `2051` for print preview. PDFium 153 used default flags. Poppler emitted RGB PPM. Quartz used white sRGB bitmaps.
4. For each timing table, run 12 processes with shuffled document order. In each process, measure 60 reused and 30 fresh renders per input. This yields 5,040 reused and 2,520 fresh samples per build. The overall rows pool individual renders across the seven documents. The native test alternated call order with a previous build. All observations were retained.

[Back to Foliwarp](../README.md) · [How the compatibility layer works](print-compatibility.md) · [.NET usage](../bindings/dotnet/README.md)
