# Foliwarp 0.1.1-preview.8 candidate

## What changed

* **Arabic copy and search.** When multiple glyphs paint a single source cluster, the writer maps the advancing glyph and records one logical replacement for the run. Mixed lines can now carry the original text across visual runs, including Latin labels and Arabic-Indic digits. The painting order stays unchanged.
* **Large inputs.** Eligible file-backed tables use an incremental reader. The Rust and C APIs also offer [progressive output](memory-streaming.md#progressive-pdf-output) to a discardable destination. A failed render may leave a partial PDF. Use the ordinary API when the response must be atomic.
* **Repeated work.** Shared immutable font resources, stylesheet initialization, table measurement and PDF serialization have changed. Custom fonts and complex CSS continue through the general layout path when a specialization cannot prove eligibility.
* **Packages.** The Node.js binding ships TypeScript declarations. It requires a matching native package. Build the native library and wrapper from the same source revision. Existing .NET streaming methods retain their contract.

## Arabic in PDF readers

PDFs carry both positioned glyphs and semantic information. A character such as an Arabic letter with detached dots may take several glyphs to draw. The writer uses one logical `/ActualText` replacement when the source ranges prove that grouping is safe. A line containing independent links, missing source ranges, non-text objects or separate source buffers stays on the existing run path.

On the Apple silicon test host, PDFium and Poppler's bounding-box output returned the original strings for all 11 focused examples, including “الفاتورة 123 ABC” and “المجموع ١٢٣٤”. Selection can cover the whole replacement span. Apple PDFKit returned the same text as the previous build on all 11 examples, including incorrect letters or marks on nine. Avoid relying on PDFKit alone for Arabic extraction. This does not establish PDF/UA compliance. Request tags explicitly in the Rust builder and verify reading order with your target assistive technology.

Poppler 26.02.0 applies another direction pass in plain UTF-8 output. For extraction pipelines, use the word records before this pass.

```sh
pdftotext -bbox-layout report.pdf report.xhtml
python3 examples/poppler_text.py report.pdf > report.txt
```

The [example](../examples/poppler_text.py) uses the same Poppler command and preserves spaces inside each replacement. It follows Poppler's geometric line grouping. It cannot reconstruct arbitrary HTML structure or infer the intended order of unrelated columns. Avoid reversing Arabic strings by hand. That can corrupt numbers, punctuation and vowel marks.

To repeat the integration test, set `FOLIWARP_LIBRARY` to the native renderer, `FOLIWARP_FONT` to IBM Plex Sans Regular and `FOLIWARP_ARABIC_FONT` to Noto Sans Arabic Regular, then run the following from `bindings/python` with Poppler on PATH.

```sh
python3 -m unittest test_foliwarp.BindingTests.test_mixed_rtl_source_and_selection_stay_on_their_page
```

## Scope of verification

The [reproducible print benchmark](../benchmarks/print/README.md) uses original HTML. Its pixel check compares against Chrome 159.0.8154.113 under PDFium. A separate local regression run compared 1,844 inputs to earlier Foliwarp output. Byte-identical files passed directly. Changed PDFs were rasterized with PDFium and Quartz at 96, 144, 300 and 600 DPI. These tests measure appearance. Reading order, tagging, PDF bytes and performance are separate checks.
