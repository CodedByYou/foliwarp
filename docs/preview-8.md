# Foliwarp 0.1.1-preview.8 candidate

## What changed

* **Arabic copy and search.** When multiple glyphs paint a single source cluster, the writer maps the advancing glyph and records one logical replacement for the run. Mixed lines can now carry the original text across visual runs, including Latin labels and Arabic-Indic digits. The painting order stays unchanged.
* **Large inputs.** Eligible file-backed tables use an incremental reader. The Rust and C APIs also offer [progressive output](memory-streaming.md#progressive-pdf-output) to a discardable destination. A failed render may leave a partial PDF. Use the ordinary API when the response must be atomic.
* **Repeated work.** Shared immutable font resources, stylesheet initialization, table measurement and PDF serialization have changed. Custom fonts and complex CSS continue through the general layout path when a specialization cannot prove eligibility.
* **Packages.** The Node.js binding ships TypeScript declarations. It requires a matching native package. Build the native library and wrapper from the same source revision. Existing .NET streaming methods retain their contract.

## Arabic in PDF readers

PDFs carry both positioned glyphs and semantic information. A character such as an Arabic letter with detached dots may take several glyphs to draw. The writer uses one logical `/ActualText` replacement when the source ranges prove that grouping is safe. A line containing independent links, missing source ranges, non-text objects or separate source buffers stays on the existing run path.

Some TrueType fonts reuse a base outline for multiple letters, then place the dots or vowels separately. When two clusters need different Unicode mappings for that outline, the writer assigns distinct character IDs pointing to the same subset glyph. Their advances and outlines stay identical. The extra mapping is local to that PDF. CFF and Type 3 fonts retain their existing paths.

On macOS, Apple PDFKit, PDFium and Poppler's bounding-box output returned all 11 original strings with the unhinted Noto Sans Arabic 2.013 test font, including “الفاتورة 123 ABC” and “المجموع ١٢٣٤”. Results depend on shaping and reader behavior. A second font version still produced a lam-alef ordering error in PDFKit. Selection can cover the whole replacement span. These checks do not establish PDF/UA compliance. Request tags explicitly in the Rust builder and verify reading order with your target assistive technology.

### Extracting Arabic with stock Poppler

Plain UTF-8 output from `pdftotext` 26.02.0 reorders text that was already stored in logical order. It recovered 6 of these 11 samples on preview.7 and none on this candidate after stripping directional controls. The following [helper](../examples/poppler_text.py) uses Poppler's word records before that extra step. All 11 samples passed through this route.

```sh
python3 examples/poppler_text.py report.pdf > report.txt
```

Use `pdftotext -bbox-layout report.pdf report.xhtml` for the original word boxes. The helper follows geometric line grouping. It cannot infer arbitrary HTML structure or the reading order of unrelated columns. Reversing the stored Unicode to compensate for one reader can break search, digits and combining marks in other readers.

To repeat the integration test, set `FOLIWARP_LIBRARY` to the native renderer, `FOLIWARP_FONT` to IBM Plex Sans Regular and `FOLIWARP_ARABIC_FONT` to the unhinted Noto Sans Arabic Regular 2.013, then run the following from `bindings/python` with Poppler on PATH. On macOS with Swift installed the test also reads each page through PDFKit.

```sh
python3 -m unittest test_foliwarp.BindingTests.test_mixed_rtl_source_and_selection_stay_on_their_page
```

## Scope of verification

The [reproducible print benchmark](../benchmarks/print/README.md) uses original HTML. Its pixel check compares against Chrome 159.0.8154.113 under PDFium. A separate local regression run compared 1,844 inputs to earlier Foliwarp output. Byte-identical files passed directly. Changed PDFs were rasterized with PDFium and Quartz at 96, 144, 300 and 600 DPI. These tests measure appearance. Reading order, tagging, PDF bytes and performance are separate checks.
