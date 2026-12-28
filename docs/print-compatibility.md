# What Foliwarp implements

Stylo, the CSS style engine used by Firefox, resolves which declarations apply to an element. For example, a signature might have a particular font, a fixed line height and a request to avoid page breaks. Several more decisions determine whether it fits on the first page of a PDF.

Foliwarp builds on Blitz and Fulgur. The repository carries changes at the stages where those decisions happen.

| Stage | Decisions that affect the printed result | Source |
| --- | --- | --- |
| Layout | Table sizing, grid track contributions, available space and intrinsic dimensions | [Blitz tables](../vendor/blitz-dom/src/layout/table.rs), [Taffy grid](../vendor/taffy/src/compute/grid/track_sizing.rs) |
| Text | Glyph advances, right-to-left placement, baselines, line formation and wrapping | [Parley](../vendor/parley/src/layout/data.rs), [inline layout](../vendor/fulgur-blitz/src/convert/inline_root.rs) |
| Pagination | Print scale, where a box splits, which rows repeat and how content continues on the next sheet | [Fragmentation](../vendor/fulgur-blitz/src/pagination_layout.rs), [columns](../vendor/fulgur-blitz/src/multicol_layout.rs) |
| PDF generation | Page transforms, glyph placement, border paths, clips, image color and alpha | [Print coordinates](../vendor/fulgur-blitz/src/render.rs), [PDF operators](../vendor/krilla/src/content.rs), [images](../vendor/krilla/src/graphics/image.rs) |

A small difference in a glyph advance can move a word onto the next line. That extra line can push the signature onto another sheet. Correcting the final drawing coordinates would leave the page break wrong. This is why the compatibility changes span the layout and PDF libraries.

## Checking a match

Use the same self-contained HTML, fonts, paper size, margins, scale and background settings in Chrome 159 and Foliwarp. Inspect page breaks and glyph origins first. Then rasterize both PDFs with the same viewer settings and resolution and compare the resulting pixels. Repeat with other viewers and resolutions to catch differences in clipping, path precision or font rendering.

A zero difference describes the tested inputs and viewer settings. It does not imply identical PDF bytes, accessibility information, selectable text or support for arbitrary web pages. Chrome is a reference for testing. The renderer runs without it.

## Optional paired font sources

Ordinary font files need no extra configuration. For a trusted pipeline that prepares fonts with an `Fsrc` table, `FOLIWARP_FONT_SOURCE_DIR` can point to an absolute directory of corresponding original fonts. The first two bytes of the table give a big-endian unsigned ID. A nonzero ID selects `<id>.ttf` in that directory for outline generation. The files must share the prepared fonts' glyph numbering. Without a usable source the renderer keeps the supplied font.

Set the directory before starting the process and keep the mapping immutable. Restart to change it. See [glyph outline generation](../vendor/krilla/src/text/type3.rs).

## Responsive print widths

Chrome 159 evaluates width and height queries against the printer's default
page area. It subtracts the printer margins and divides by the print scale
before the author's `@page` size or margins apply. See
[Blink's LayoutView implementation](https://github.com/chromium/chromium/blob/159.0.8154.113/third_party/blink/renderer/core/layout/layout_view.cc#L976-L1005).

The current [print media implementation](../vendor/blitz-dom/src/print_media.rs)
models Playwright's default Letter sheet, zero printer margins and scale 1.
This gives `@media` a width of 816 CSS pixels even when CSS sets the output
paper to A4. The resolved CSS page area still determines `vw` and `vh`.
[The regression test](../tests/print_viewport.rs) checks those values separately.

For example, `@media (max-width: 195mm)` is false under those defaults.
Chrome with A4 printer settings and 10 mm printer margins makes it true.
A4 with zero printer margins makes it false again. Foliwarp does not yet
expose a separate printer profile for these alternate settings.

## Page geometry

Compute the [printable page area](https://github.com/chromium/chromium/blob/159.0.8154.113/third_party/blink/renderer/core/layout/page_border_box_layout_algorithm.cc#L74-L87)
before checking horizontal overflow. A full-width block on CSS A4 with 12 mm side
margins has 704 CSS pixels available in the default profile.

Keep the logical height of an intact paragraph when checking whether its lines,
padding and borders fit. Comparing fractional line heights with a paint-snapped
box can drop padding from the advance to the next block. A block split across
pages requires separate treatment of the trailing edge, as in
[Blink's block layout](https://github.com/chromium/chromium/blob/159.0.8154.113/third_party/blink/renderer/core/layout/block_layout_algorithm.cc#L1349-L1357).
[Standalone probes](../tests/print_geometry.rs) cover print width, fractional
paragraphs and intrinsic SVG sizing.

## Table fragmentation

Foliwarp applies page breaks to the table wrapper so that a forced break
moves the caption with the grid. For collapsed borders, a cell spanning
multiple rows ends at the last row it covers. Each side uses half the
winning border width. The current painter can represent only one winner
and owner per side. Mixed segments still use the fallback layout.
See [Blink's border resolution](https://github.com/chromium/chromium/blob/159.0.8154.113/third_party/blink/renderer/core/layout/table/table_borders.cc#L489-L502).

In tables with a repeated header and naturally sized body rows, a short
trailing footer can repeat on each fragment. The footer must fit within
one quarter of the printable height. Set `tfoot { break-inside: auto }`
to disable this behavior. Explicitly sized rows can carry unused height
onto the next page, so they retain the previous pagination path.
See [Blink's repetition conditions](https://github.com/chromium/chromium/blob/159.0.8154.113/third_party/blink/renderer/core/layout/table/table_layout_algorithm.cc#L1143-L1186)
and [footer placement](https://github.com/chromium/chromium/blob/159.0.8154.113/third_party/blink/renderer/core/layout/table/table_layout_algorithm.cc#L1494-L1541).

When `@page :first` changes the top or bottom margin, a repeating table
uses the next sheet’s available height for subsequent rows. Header and
footer reservations come out of that sheet’s height. A top caption that
moves with its table starts a new rounding origin on the fresh page.
See [Blink’s per-page style resolution](https://github.com/chromium/chromium/blob/159.0.8154.113/third_party/blink/renderer/core/layout/page_container_layout_algorithm.cc#L275)
and [space reserved for repeating groups](https://github.com/chromium/chromium/blob/159.0.8154.113/third_party/blink/renderer/core/layout/table/table_layout_algorithm.cc#L1081-L1084).

## Inline layout and form controls

For `vertical-align: sub` and `super`, the parent font size determines
the shift. Both the glyph position and the space needed above or below
the line change. This also applies to paragraphs split across columns.
See [Blink’s inline baseline calculation](https://github.com/chromium/chromium/blob/159.0.8154.113/third_party/blink/renderer/core/layout/inline/inline_box_state.cc#L1381-L1397).

For reproducible print layouts, declare font families on form controls and
code elements as well as the body. Registering a font makes it available
for selection. It does not override a browser’s default control font.

The default checkbox and radio dimensions follow the Chrome 159 macOS
print measurements. A closed single-select with direct option children
shows the last selected option, or the first when none is selected.
The intrinsic width of longer hidden options, grouped menus, and native
control painting can still differ. Use explicit widths when placement of
adjacent text matters.

## System fonts on long-running workers

When no fonts are registered, each rendering thread discovers installed fonts
on first use and reuses that catalog for subsequent documents and page-margin
boxes. Each document gets a private font context, including any faces from
its own stylesheets. Restart long-running workers after installing fonts.
For reproducible output, register the fonts you need at startup.

On macOS, the renderer can reuse a live PDF face for read-only system font
files up to 4 MiB. This lookup holds weak references and does not extend
the lifetime of the font bytes.

## Optional compression

| Cargo feature | What changes |
| --- | --- |
| Default build | Standard PDF stream compression |
| `compact-streams` | Share page transforms, compact positioned glyphs and Unicode maps, and optimize JPEG entropy coding for shadow masks |
| `compact-pdf` | Apply the same changes and use stronger deflate for large drawing streams |

For the CLI, run `cargo build --release --features compact-streams`.
For the C library, run
`cargo build --release -p foliwarp-native --features foliwarp/compact-streams`.
Substitute `compact-pdf` when reducing file size takes priority over CPU time.

Both options change PDF bytes and may change document IDs. They preserve
the original transforms, glyph positions and decoded image samples. The
writer uses hexadecimal string delimiters to separate adjacent PDF
operators, preserving the precision and order of each text advance.

A compact build caches up to eight small ToUnicode programs per rendering
thread. A hit requires an exact byte match on the complete mapping. The
cache holds the original and compressed mapping data (about 56 KiB maximum
per thread). Changing glyph sets can reduce the benefit.

Shadow masks keep the original DCT coefficients and quantization tables.
The encoder builds Huffman tables for each mask and reuses the encoded
image on a shadow cache hit. If a mask exceeds 2,048 runs of adjacent
equal blocks, the encoder falls back to standard tables. For workloads
with many distinct shadows, measure the first render as well as warm
renders before choosing a compression mode.

## Intrinsic width and fixed flex gaps

When a padded item takes its intrinsic width, keep the measured text advance.
Adding padding and then subtracting it in floating point can lose enough width
to wrap the last word. A constrained item must still wrap normally.

Chrome 159 resolves each fixed flex gap on the 1/64 CSS pixel grid before
adding gaps. With 0.5px of leading padding, three 8px items and three 8pt gaps,
the fourth item starts at 56.46875px. Resolving the sum once would place the item
at 56.5px and can change a painted edge. The [regression tests](../tests/print_fallback.rs)
cover both axes and a neighboring gap value.

## Font discovery

Register the faces used by a template for repeatable results. Foliwarp keeps
the CSS fallback list in order and looks up later families when earlier faces
lack coverage. A generic or unknown name after a registered face can stay
unused for the entire document.

On macOS, primary serif, sans-serif and monospace queries can start with the
standard collections and user font directories. Missing standard files,
other system families and script fallback can trigger full discovery.
Include mixed scripts and emoji in comparisons, both before and after the
renderer has seen documents that require system fonts.

A comparison against an earlier build detects output changes. Compare the
affected element's bounds and local pixels against Chrome as well, even
when the earlier build produced identical bytes.

## Rounded corners in print

Chrome 159 scales overlapping radii together before constructing the border.
For a 144 × 24 CSS pixel box, a 999px radius reduces to 12px. An 80px by
40px radius reduces to 24px by 12px. With a uniform opaque 2px border,
the circular example takes a stroke and the elliptical example fills the
area between the outer and inner ellipses with the even-odd rule.

Keep the curve in CSS coordinates through subdivision. On native pages with
margins, put the content origin in the PDF matrix. After a distinct first
page, subsequent offsets include the first content height once and the
continuation height for each completed continuation. Repeating the first
height can move control points even when the final box bounds appear equal.

The [geometry probes](../tests/print_geometry.rs) cover radius constraints
with and without page margins. For differential testing, inspect the matrix
and cubic operands separately, then compare a crop of each corner and the
whole page. These checks assume matching print scale.

Source references for Chrome 159.0.8154.113 include
[FloatRoundedRect::ConstrainRadii](https://github.com/chromium/chromium/blob/159.0.8154.113/third_party/blink/renderer/platform/geometry/float_rounded_rect.cc),
[GraphicsContext::FillDRRect](https://github.com/chromium/chromium/blob/159.0.8154.113/third_party/blink/renderer/platform/graphics/graphics_context.cc),
[StitchedPageContentRect](https://github.com/chromium/chromium/blob/159.0.8154.113/third_party/blink/renderer/core/layout/pagination_utils.cc)
and [Skia PDF path emission](https://github.com/google/skia/blob/9512aca3e71f1f5b9d8148e3936b43e7213d3c91/src/pdf/SkPDFDevice.cpp).
