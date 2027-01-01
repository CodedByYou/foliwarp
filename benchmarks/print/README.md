# Paper & Co. print benchmark

How long does a server wait for PDF bytes after the HTML is ready? A Node process submits a complete HTML string and receives a PDF buffer. The Foliwarp 0.1.1-preview.8 candidate runs in process. Chrome 159.0.8154.113 runs headless through the DevTools pipe. The same HTML and Arial faces are used for both.

## Warm time per PDF

| Document | Pages | Foliwarp median / p95 | Chrome median / p95 | Chrome print only, median |
| --- | ---: | ---: | ---: | ---: |
| [Paper & Co. invoice](invoice.html) | 1 | 0.125 / 0.139 ms | 26.23 / 27.27 ms | 24.86 ms |
| 4,301 order rows | 101 | 2.71 / 2.81 ms | 222.42 / 229.90 ms | 166.18 ms |
| 10,000 order rows | 233 | 5.70 / 6.07 ms | 571.95 / 600.24 ms | 456.76 ms |

The invoice contains two items, a total and a footer. The [order generator](generate.py) builds a fixed-layout table with four columns, repeated column headers and short labels. Layout complexity and fonts matter. These three documents do not predict performance for a different template.

## First PDF and resource use

| Document | First PDF, ms | CPU per warm PDF, ms | Warm process tree, MiB | PDF bytes |
| --- | ---: | ---: | ---: | ---: |
| Invoice | 3.20 / 264.15 | 0.13 / 29.49 | 19.1 / 256.1 | 31,699 / 58,488 |
| 101 pages | 5.96 / 513.12 | 3.95 / 243.37 | 22.6 / 1,506.8 | 157,352 / 173,893 |
| 233 pages | 9.03 / 908.47 | 8.55 / 649.79 | 28.4 / 5,067.6 | 344,411 / 379,698 |

Foliwarp appears first in each pair. The first-PDF clock starts after Node has loaded the HTML. It includes module loading, font registration or a fresh browser launch and the first render. Filesystem caches were retained.

* Apple M5, macOS 27.0.1, Node 24.19.0. Local, sequential calls with no HTTP, HTML generation or output file writes in the timer.
* Eight process pairs per document, with alternating order. Each process prints once, warms up five more times and measures 60, 10 or 6 calls. Warm medians and nearest-rank p95 pool those calls. First-PDF medians use 20 launches per engine for the invoice and eight per table.
* Foliwarp reuses a renderer. Chrome reuses a tab. Each call submits fresh HTML through the selected API. The browser path includes DevTools transport and base64 decoding. Four extra Chrome runs per document skip HTML submission after loading the page once.
* CPU is the median of the per-process means, combining Node CPU with changes in Chrome process CPU counters. Concurrent native work can use more CPU time than wall time.
* Memory is the median of three sampled peaks after warmup. The macOS sampler sums physical footprint for Node and its descendants approximately every 10 ms during 40 invoice renders or eight table renders. This includes browser processes and memory retained across prints. It can miss short spikes. These figures cannot establish the memory needed by a single new request.

## Output checks

All 335 pages matched in size and RGB pixels at 96, 144, 300 and 600 DPI using PDFium 153.0.7999.0. Poppler's layout-preserving text output matched on the three examples. This result applies to these inputs and rasterizer. It does not establish identical PDF bytes, tags or every viewer's behavior.

[Timing summary](results/benchmarks.csv) · [Pixel counts](results/pixels.csv) · [Raw runs](results/measurements.jsonl) · [Print-only control](results/preloaded.jsonl)

## Reproduce on Apple silicon

Use the pinned Chrome build in the default Applications location and the system Arial regular and bold fonts. Install Node, the Xcode command line tools, Poppler and Python with NumPy and pypdfium2 5.13.0. Run from the repository root on a quiet machine. The script keeps generated HTML, PDFs, native binaries and raw data in a new temporary directory.

```sh
cargo build --locked --release -p foliwarp-native
python3 bindings/notices.py target/release/Notices.txt
out=$(mktemp -d)
node bindings/node/pack.cjs target/release "$out"
cp benchmarks/print/*.{c,cjs,py,sh,html} "$out/"
cd "$out"
npm install --offline --no-audit --no-fund --ignore-scripts ./*.tgz
cc -O2 memory.c -o memory
bash check.sh
node run.cjs measurements.jsonl
node run-preload.cjs preloaded.jsonl
python3 summary.py --final
open report.html
```

The runner refuses to overwrite existing timing logs. The report links to the locally generated PDFs and includes a metric selector. Timings vary with the machine, compiler, thermal state and operating-system load.
