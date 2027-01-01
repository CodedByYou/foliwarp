# Foliwarp 0.1.1-preview.8

**Arabic text extraction.** Plain `pdftotext` can reverse Arabic letters or move numbers on mixed-direction lines. If your application depends on text order, test your fonts and readers before upgrading. For Poppler, run `pdftotext -bbox-layout report.pdf report.xhtml` and read the word records. Across 38 Noto Sans Arabic samples, the word records, PDFium and Apple PDFKit recovered all 38 source strings. Plain Poppler 26.02 and 26.12 recovered none. Selection may cover an entire line.

## What changed

* **Arabic copy and search.** When multiple glyphs paint a single source cluster, the writer maps the advancing glyph and records one logical replacement for the run. Mixed lines can now carry the original text across visual runs, including Latin labels and Arabic-Indic digits. The writer serializes logical replacements directly as escaped UTF-16BE strings. It reuses already verified character IDs for contiguous RTL runs on one baseline and keeps the original glyph order and positions.
* **Large inputs.** Eligible file-backed tables use an incremental reader. The Rust and C APIs also offer [progressive output](memory-streaming.md#progressive-pdf-output) to a discardable destination. A failed render may leave a partial PDF. Use the ordinary API when the response must be atomic.
* **Repeated work.** The page compressor reuses the same comparison bytes until it finds a longer match. This preserves the search order and encoded output. Renderers also share immutable font resources. Custom fonts and complex CSS continue through the general layout path when a specialization cannot prove eligibility.
* **Packages.** NuGet and npm include native builds for Windows x64, macOS ARM64 and GNU/Linux x64 and ARM64. The Node.js binding ships TypeScript declarations. The npm tarball includes all four native builds. Build the native library and wrapper from the same source revision. Existing .NET streaming methods retain their contract.

## Arabic in PDF readers

PDFs carry both positioned glyphs and semantic information. A character such as an Arabic letter with detached dots may take several glyphs to draw. The writer uses one logical `/ActualText` replacement when the source ranges prove that grouping is safe. A line containing independent links, missing source ranges, non-text objects or separate source buffers stays on the existing run path.

Some TrueType fonts reuse a base outline for multiple letters, then place the dots or vowels separately. When two clusters need different Unicode mappings for that outline, the writer assigns distinct character IDs pointing to the same subset glyph. Their advances and outlines stay identical. The extra mapping is local to that PDF. CFF and Type 3 fonts retain their existing paths.

The renderer now preserves the source order within each ligature. For example, lam and alef in `سلام` stay together as `لا` whether a font shapes them into one glyph or several. The writer also keeps the original sequence for a standalone RTL ligature. An omitted character breaks the range, so the replacement cannot silently include text that was never printed.

On Apple silicon, the test uses 19 strings with each of two Noto Sans Arabic versions. It covers standalone ligatures, combining marks and mixed lines such as `الفاتورة 123 ABC` and `المجموع ١٢٣٤`.

| Extraction method | 2.009 hinted | 2.013 unhinted |
| --- | ---: | ---: |
| Apple PDFKit | 19/19 | 19/19 |
| PDFium | 19/19 | 19/19 |
| Poppler word records | 19/19 | 19/19 |
| Plain `pdftotext` 26.02.0 | 0/19 | 0/19 |
| Plain `pdftotext` 26.12.0 | 0/19 | 0/19 |

These counts compare exact Unicode strings. Results depend on the font and reader. For example, a separate check of `السلام ABC 45` returned `السلام 45 ABC` in PDFKit on both fonts. Selection may cover a whole replacement span. These checks do not establish PDF/UA compliance. Request tags explicitly in the Rust builder and verify reading order with your target assistive technology.

### Extracting Arabic with stock Poppler

[Poppler issue #1942](https://gitlab.freedesktop.org/poppler/poppler/-/work_items/1942) includes a minimal reproduction.

**Check your extraction pipeline before upgrading.** Plain UTF-8 output from `pdftotext` 26.02.0 and 26.12.0 reorders text already stored in logical order. Even after removing directional controls, the default command returned none of the 19 source strings on either font. An earlier build on 26.02.0 recovered 15 on 2.009 and four on 2.013 with this command. The [Python example](../examples/poppler_text.py) reads the same tool’s word records before the extra direction pass. It recovered all 38 source strings.

```sh
python3 examples/poppler_text.py report.pdf > report.txt
```

Use `pdftotext -bbox-layout report.pdf report.xhtml` for the original word boxes. The example follows geometric line grouping. It cannot infer the reading order of unrelated columns.

### Reproduce the extraction checks

Set `FOLIWARP_LIBRARY` to the native renderer and `FOLIWARP_FONT` to IBM Plex Sans Regular. From the repository root, run the command below with Python, curl and Poppler installed. It downloads both public test fonts into a temporary directory and verifies their SHA-256 digests. Install `pypdfium2` to include PDFium. On macOS with Swift installed, the test also checks PDFKit.

```sh
python3 bindings/python/check_arabic.py --require-plain
```

The optional diagnostic above is expected to fail with the tested Poppler versions. It includes the unmodified `pdftotext` command. It ignores directional embedding controls but compares Arabic letters, marks, digits and spaces in source order. For example, a single ligature with the source `لا` (U+0644 U+0627) comes back as `ال` (U+0627 U+0644). Reversing the replacement text breaks PDFium and Poppler word extraction. Running the script without `--require-plain` is useful for isolating other reader failures.

## Scope of verification

The [reproducible print benchmark](../benchmarks/print/README.md) uses original HTML. Its pixel check compares against Chrome 159.0.8154.113 under PDFium. A separate local regression run compared 1,844 inputs to earlier Foliwarp output. Of these, 1,813 were byte-identical to the previous preview.8 candidate. The other 31 matched visually when rasterized with PDFium, Poppler and Quartz at 96, 144, 300 and 600 DPI. These tests measure appearance. Reading order, tagging, PDF bytes and performance are separate checks.
