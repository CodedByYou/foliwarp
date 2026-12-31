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

## Long implicit CSS grids

**GRID-IMPLICIT-01** keeps the auto-placement cursor, track count and
source order wide enough for grids that cross 32,767 and 65,535 items.
Blink uses [wide placement coordinates](https://github.com/chromium/chromium/blob/159.0.8154.113/third_party/blink/renderer/core/layout/grid/grid_placement.h#L45-L73)
and [bounds grid spans separately](https://github.com/chromium/chromium/blob/159.0.8154.113/third_party/blink/renderer/core/style/grid_area.h#L40-L49).

Foliwarp [rebases each placement once](../vendor/taffy/src/compute/grid/track_sizing.rs)
after resolving leading implicit tracks. A track's position in the storage
array is twice its line index because the array also contains gutters.
The [placement tests](../vendor/taffy/src/compute/grid/placement.rs)
check both axes through 65,537 items. The [PDF test](../bindings/python/test_foliwarp.py)
checks every label in order through 40,000 automatic rows.
Explicit CSS line numbers and repeat counts retain their existing limits.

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

### Breaking a row across sheets

For naturally sized cells, reserve enough room below a repeating header
for each cell to start. A long first row can continue on another sheet.
The [row planner](../vendor/fulgur-blitz/src/pagination_layout/rows.rs)
uses the paragraph’s `orphans` and `widows` when choosing line breaks.
If all the text fits but its bottom padding or border would be stranded,
the planner prefers to move the row. A row with `break-inside: avoid`
can move to a fresh sheet once. Oversized content must still make progress.

With nonzero border spacing and an active rowspan, Chrome 159 can
repeat a header on sheets where an oversized avoided row has yet to
start. The planner tracks the spanning cell from its starting position
and bounds the deferral by the page limit. With zero spacing the same
row can start sooner. See the [table section row loop](https://github.com/chromium/chromium/blob/159.0.8154.113/third_party/blink/renderer/core/layout/table/table_section_layout_algorithm.cc#L81-L110)
and the paired spacing tests below.

Painting a split row sometimes needs a taller background or border than
the space occupied by text. The [painter](../vendor/fulgur-blitz/src/render.rs)
uses the original layout fragment to decide which text slices to emit.
This also applies to borderless cells painted directly as paragraphs.
Changing the frame must never suppress a slice or print it twice.

In sequential columns the space after a table’s last row is charged
once, after the final line. A natural-height body block with
`break-after: avoid` can move with the following paragraph’s opening
lines when the block, collapsed margin and required lines fit together
on a fresh sheet. Fixed-height blocks retain the existing break policy.

### Fractional print geometry in Chrome 159

* A heading with `break-after: avoid` reserves the following table header
  and the legal opening of the first row. Include end padding if all text
  fits but the cell edge would cross the break. A continuing rowspan
  consumes inter-row spacing while it is still active. A resumed table
  drops its leading outer spacing and retains the last edge at completion.
  See [Blink’s table fragments](https://github.com/chromium/chromium/blob/159.0.8154.113/third_party/blink/renderer/core/layout/table/table_layout_algorithm.cc#L960-L979).
* The normal column gap uses an integer font size. Preserve explicit gaps
  and distribute fractional track offsets before measuring overflow. Before
  a spanner the initial balance pass includes the strip’s trailing margin.
  See [column balance](https://github.com/chromium/chromium/blob/159.0.8154.113/third_party/blink/renderer/core/layout/column_layout_algorithm.cc#L1755-L1778).
* Measure nested cell text between cumulative [inline positions](https://github.com/chromium/chromium/blob/159.0.8154.113/third_party/blink/renderer/platform/fonts/shaping/shape_result.cc#L2607-L2646).
  A second ceiling on the ink width can change the print scale and the
  number of lines on a sheet. The relative font probe also checks both
  sides of the shaping boundary. Chrome prints `.9em` at 7.4175 pt for
  an 11 px parent and 8.1 pt for a 12 px parent with the test font.

The [pagination tests](../bindings/python/test_random_pagination.py)
include ordinary wrapped rows without spans, header openings, separated
borders and tables followed by columns. Use `FOLIWARP_SEED` to replay a
random run. Count words on each sheet as well as across the document.
Nested blocks with margins, list items and intersecting rowspans can
still give different breaks from Chrome.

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

## PDF compression

| Cargo feature | What changes |
| --- | --- |
| Default build | Compress font programs and character maps, and share compatible page clips and transforms |
| `compact-streams` | Compress cached font programs more densely, compact additional positioned glyphs and optimize JPEG entropy coding for shadow masks |
| `compact-pdf` | Apply the same changes and use stronger deflate for large drawing streams and cacheable font programs |

For the CLI, run `cargo build --release --features compact-streams`.
For the C library, run
`cargo build --release -p foliwarp-native --features foliwarp/compact-streams`.
Substitute `compact-pdf` when reducing file size takes priority over CPU time.

Both options change PDF bytes and may change document IDs. They preserve
the original transforms, glyph positions and decoded image samples. The
writer uses hexadecimal string delimiters to separate adjacent PDF
operators, preserving the precision and order of each text advance.

With stream compression enabled, each rendering thread can reuse up to
32 small character maps. A hit requires an exact match on the full CMap
program after Unicode sequence construction and validation. Raw and
compressed payloads together are capped at 56 KiB per thread. Maps above
4 KiB bypass the cache. A render may need to evict several smaller maps
to fit a new one. Disable stream compression to keep CMaps readable.

The font subset cache holds compressed programs. The default reuses the
fast compressor. For cacheable subsets with at least 16 KiB of embedded
data, `compact-streams` uses deflate level 2 and `compact-pdf` uses level 4.
The encoder runs on a cache miss. Include first renders as well as
steady-state latency when benchmarking. Subsets above the 128 KiB
admission limit keep the fast compressor. Outline bounds use the same
unhinted paths, with one scratch buffer reused across glyphs.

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

## Decorated paragraphs at a page break

A paragraph can fit its last line while the bottom padding or border still
overflows. For plain, auto-height paragraphs that fit on the next sheet,
Foliwarp checks the fractional border box before snapping the frame. A split
keeps the opening inset on the first sheet and the closing inset on the last.
The line count determines where text resumes. Empty space in the first
fragment still paints its background, without consuming any extra lines.

The [boundary tests](../bindings/python/test_foliwarp.py) cover two and four
lines, a 1/64 CSS pixel change in available space, and an explicit request
to avoid a break. These cases use the default widow and orphan counts.
Floats, cloned decorations, inline objects and paragraphs spanning more than
two sheets use their existing pagination paths.

## Shadow mask storage

Generated grayscale JPEG masks often contain identical blocks. For masks
of at least 1 KiB, Foliwarp keeps an outer Flate layer if it saves more
than 32 bytes before the filter declaration. The PDF reader inflates the
original JPEG before decoding it. The cached image holds the selected
encoding. User-supplied JPEG files keep their original handling.

## Line height in generated page margins

For generated text in horizontal page margins, Chrome 159 follows the
root element's line height unless the margin box overrides it. Styling
the document body or ordinary divs should leave those baselines alone.
The temporary markup used by the renderer now passes line height through
from the root to the generated text. Running elements and the optional
Paged.js layout path keep their own styles.

The Python test varies body and div leading independently. It also
compares a root declaration with a direct margin-box declaration.
A single CSS pixel of displacement here repeats on every page.

## Origins after an explicit page break

An empty, zero-height, margin-free block with a forced page break starts
a new coordinate system for in-flow content. The next block keeps its
top margin. Snap its edges and those of intact cells on the first table
fragment relative to the new sheet. The same fractional offset on the
previous sheet must not change the next heading or paragraph. A complete
auto-height text block advances by its snapped block edges. Fragmented
text still uses the space consumed by each fragment.

The Python regression varies the preceding height on either side of
half a CSS pixel in 1/64 px steps. See Blink's
[forced and unforced break rules](https://github.com/chromium/chromium/blob/159.0.8154.113/third_party/blink/renderer/core/layout/fragmentation_utils.h).

## Inline text and registered fonts

Non-ASCII neighbors can share a line with a padded span. Horizontal
insets belong to the inline box. For a simple left-to-right text leaf
with a solid background, derive the painted box from the font ascent,
descent and padding. Carry the vertical snapping residual into the text
origin. The rounded background path supports uniform circular radii
specified as lengths. See Blink's
[inline box geometry](https://github.com/chromium/chromium/blob/159.0.8154.113/third_party/blink/renderer/core/layout/inline/inline_box_state.cc#L576-L581)
and [text origin adjustment](https://github.com/chromium/chromium/blob/159.0.8154.113/third_party/blink/renderer/core/paint/text_fragment_painter.cc#L92-L99).

Foliwarp uses a single unambiguous registered fixed-pitch text family
for generic monospace. This is a font selection policy specific to the
renderer. For reproducible output across engines, explicitly name the
same family in CSS and supply identical font files to each engine.

Font registration reuses the fixed-pitch flag from the existing OpenType
scan and the character map index for the registered face. A second
weight of the same family does not require another coverage check.
To exercise the Python alias test, set `FOLIWARP_MONO_FONT` to a text
font file and `FOLIWARP_MONO_FAMILY` to its family name.

Inline SVG conversion retains a reference to the document's parsed
tree. Mutable access detaches the tree if a reference is still live.
This shares paths within the document without retaining SVG markup
across requests.

## Line breaks and page names

For normal auto-height paragraphs, the first decision is whether the opening
lines fit in the remaining space. The first sheet also has to account for
the body's own vertical offset. The line breaker then reserves the requested
trailing lines when possible. With five lines and both limits set to three,
Chrome 159 keeps three on the first sheet if three or four fit. It moves the
paragraph when only two fit. A fresh sheet must still make progress when even
one requested group exceeds its capacity.

The print style pass reads positive integer `orphans` and `widows` values
and inherits them independently. The default is two for each. This pass
supports a subset of CSS selectors. A named page transition can force a break
between blocks, sequential column flex items or table rows. The cells retain
a row's page constraint when the layout tree omits the row box.

The [geometry tests](../tests/print_geometry.rs) cover inherited limits, named
page margins and constrained RTL blocks. See Chromium 159's
[block layout decisions](https://github.com/chromium/chromium/blob/159.0.8154.113/third_party/blink/renderer/core/layout/block_layout_algorithm.cc#L3279-L3368).

## Cell backgrounds and gradient color

Row groups and rows each provide their own background positioning area. The
painter clips each layer to individual cells so border spacing stays clear.
A fully opaque cell can hide the layers underneath. See Chromium's
[table part painter](https://github.com/chromium/chromium/blob/159.0.8154.113/third_party/blink/renderer/core/paint/table_painters.cc#L883-L909).
Rowspans, continuation clips and gradient color rounding still need separate
pixel checks.

PDF shadings interpolate the color and alpha channels separately. To avoid
darkening a fade to transparent, the renderer supplies the limiting color
at zero opacity and samples nonlinear intervals. In the tested Chrome 159 PDF,
a red-to-blue linear gradient with explicit Oklab interpolation printed like
an sRGB ramp. This is a print compatibility behavior. It does not establish
that the onscreen gradient or every color space will look the same.

## Text and static controls

On macOS, an unspecified serif face can fall back through CoreText when
a script is missing. Explicitly register the target fonts for reproducible
output across platforms. For connected scripts, letter spacing applies to
word separators while the letters stay joined. See Chromium's
[spacing code](https://github.com/chromium/chromium/blob/159.0.8154.113/third_party/blink/renderer/platform/fonts/shaping/shape_result_spacing.cc#L119-L131).
A visually correct mark can still extract at the wrong position. Test the
extracted string including spaces and combining marks alongside a raster check.

The static renderer reads initial control values from HTML. Set the value
attribute on text inputs, put text inside the textarea, and supply checked
attributes on selected toggles. Password values are masked. These controls
print as static content. They do not create interactive PDF fields. Native widget shapes,
intrinsic widths, wrapping and meter appearance may differ from Chrome.
Inline SVG labels can inherit the surrounding font and receive text rules
from embedded styles. The isolated SVG parser supports a subset of document
CSS. Give the SVG explicit dimensions and register any required fonts.

## Justified lines, SVG labels and gradient coordinates

* **RTL line ends.** The text run containing a wrap can put its trailing
  space at the leftmost visual position. Parley excludes this hanging space
  from both justification and its reversal. Chromium likewise computes
  [justification opportunities up to the visible end](https://github.com/chromium/chromium/blob/159.0.8154.113/third_party/blink/renderer/core/layout/inline/justification_utils.cc#L248-L281).
  Differences in PDF span boundaries and fractional glyph origins can remain
  even when a raster comparison is exact.
* **SVG geometry.** With one definite root dimension, a valid viewBox
  supplies the missing ratio, as in [Chromium's SVG sizing](https://github.com/chromium/chromium/blob/159.0.8154.113/third_party/blink/renderer/core/layout/svg/layout_svg_root.cc#L71-L97).
  Percentage-sized roots need the resolved content box before positioning
  their children. Document-local embedded font aliases share the font bytes
  with HTML. Straight horizontal labels can use a single text run. Rotated
  glyphs and text on a path retain individual placement.
* **Gradient paint.** For linear gradients the endpoints are relative to
  the tile. A repeating or mirrored PDF function needs the inverse image of
  the rounded paint bounds in the unit interval coordinate system. See
  [Skia's gradient matrix](https://github.com/google/skia/blob/9512aca3e71f1f5b9d8148e3936b43e7213d3c91/src/pdf/SkPDFGradientShader.cpp#L836-L870).
  Transition hints use [Blink's asymmetric sampling](https://github.com/chromium/chromium/blob/159.0.8154.113/third_party/blink/renderer/core/css/css_gradient_value.cc#L267-L390).
  Colors at intermediate stops still use byte channels. Chrome sometimes
  rasterizes a translucent or tiled gradient. The vector shading and mask
  can produce small channel differences with those images.

## Text paths and gradient boundaries

The print reference for these rules is Chromium 159.0.8154.113. The
independent regression probes live in [print_shaders.rs](../tests/print_shaders.rs).

* **SVG-PATH-01** uses Skia contour lengths for percentage offsets and
  glyph positions. Each text-path fragment advances by its own layout
  width. The continuous tangent and baseline midpoint govern rotation.
  Physical origins use the layout grid. See [Blink path measurement](https://github.com/chromium/chromium/blob/159.0.8154.113/third_party/blink/renderer/platform/geometry/path.cc#L249-L272),
  [text path layout](https://github.com/chromium/chromium/blob/159.0.8154.113/third_party/blink/renderer/core/layout/svg/svg_text_layout_algorithm.cc#L645-L738)
  and [fragment transforms](https://github.com/chromium/chromium/blob/159.0.8154.113/third_party/blink/renderer/core/layout/inline/fragment_item.cc#L738-L780).
  The local usvg print feature implements these steps. Krilla retains
  the rotation in device space until it writes the text matrix. The
  curved-label probe matched at four resolutions in MuPDF. That result
  covers this path and font, without establishing general SVG support.
* **GRADIENT-ALPHA-01** samples axis-aligned, non-repeating linear
  fades in premultiplied color, then separates RGB and alpha for PDF.
  [Skia's shader fallback](https://github.com/google/skia/blob/9512aca3e71f1f5b9d8148e3936b43e7213d3c91/src/pdf/SkPDFShader.cpp#L275-L324)
  works on integer PDF bounds. The local implementation in
  [print_gradient.rs](../vendor/fulgur-blitz/src/print_gradient.rs)
  samples the ramp once. For a horizontal fade, preserve the printable
  height when its device bounds fit the sampling budget. Mapping the
  rounded left bound into shader space and back can leave a positive
  residual. For an opaque leading stop, cover that residual with its
  edge sample. A stretched one-pixel image changed filtering at 96 DPI.
  The horizontal image retains its PDF dimensions while the encoder
  groups nearby placements into 128-row cache bands. Each placement
  keeps its own guarded clip when written to the PDF.
  Unsupported transforms and oversized samples retain vector shading.
  Readers can still differ in soft-mask filtering and color rounding.
* **TABLE-GRADIENT-01** retains a shared positioning area for a row or
  group and paints each eligible cell as a single rectangle. Blink's
  [single-tile decision](https://github.com/chromium/chromium/blob/159.0.8154.113/third_party/blink/renderer/core/paint/box_painter_base.cc#L723-L743)
  checks the [unsnapped destination size](https://github.com/chromium/chromium/blob/159.0.8154.113/third_party/blink/renderer/core/paint/box_painter_base.cc#L820-L856).
  The local table conversion preserves that size and the
  [cell offset within the row or group](https://github.com/chromium/chromium/blob/159.0.8154.113/third_party/blink/renderer/core/paint/table_painters.cc#L883-L909).
  A 101 px fixed table with two equal columns fits one tile. At 101.25 px
  the last cell extends past the tile. Eligible opaque ramps then use a
  repeated picture shader. Map both device bounds through its inverse
  transform before computing the sample scale. Keep the cell clip and
  page transform separate until the PDF rectangle is emitted.
  On the single-tile path, intersect the snapped source rectangle with
  the remaining tile. For example, the right cell in a 72.5 px table
  starts painting at 36 px but has a 36.25 px source offset. A 73 px
  tile leaves 36.75 px of coverage, even though the snapped cell is
  37 px wide.
* **GRADIENT-MATRIX-01** uses the existing print scalar formatter for
  translations on ordinary CSS shading matrices. [Skia writes affine
  matrix scalars](https://github.com/google/skia/blob/9512aca3e71f1f5b9d8148e3936b43e7213d3c91/src/pdf/SkPDFUtils.cpp#L70-L77).
  On the 72.5 px and 72.75 px probes, Poppler at 96 DPI distinguished
  `808.16998` from the shorter `808.17` in the Y translation. The
  operands round to the same f32. Changing that field alone resolved
  the remaining corner pixel in both. Other transforms keep their
  existing serialization.
* **GRADIENT-HINT-02** keeps fractional RGB components through the
  generated stops of an opaque, non-repeating ramp with strictly
  increasing in-range offsets. See [Blink transition hints](https://github.com/chromium/chromium/blob/159.0.8154.113/third_party/blink/renderer/core/css/css_gradient_value.cc#L300-L388).
  For red to blue with a 20% hint, the first generated red channel
  prints as 0.6885. Rounding the channel to a byte first loses this
  precision. Ordinary byte colors retain the existing conversion.

Skia converts premultiplied samples to unassociated RGB before writing
the PDF image and its mask. [Transparent samples use neighboring colors](https://github.com/google/skia/blob/9512aca3e71f1f5b9d8148e3936b43e7213d3c91/src/pdf/SkPDFBitmap.cpp#L59-L91)
to reduce fringes when a reader resizes those channels independently.
The axis-aligned fade implementation performs this conversion on one
scanline before replication.

[Gradient image encoding](../vendor/krilla/src/graphics/gradient_image.rs)
uses PDF Flate streams for repeated rows and opaque clipped patches.
For small patches, sample only the visible part plus a two-pixel guard
band. Omitted pixels are outside the clip. Dense patches above 4,096
pixels use the general compressor. The decoded image is capped at
1,048,576 pixels. Readers may still allocate its full decoded extent.

Each worker retains at most two generated images with up to 16,384
materialized samples and 16 stops apiece, plus one single-pixel clamp
image. Keys include dimensions, sample grid, tile patch or ramp direction,
and stops. No process-wide lock is required. Measure changing colors
separately from repeated renders of a fixed template. A cache hit can
still incur PDF serialization and reader-side decoding costs.

Regression checks include [shader geometry](../tests/print_shaders.rs)
and [independent decompression](../bindings/python/test_foliwarp.py).

The local Chrome 159.0.8154.113 comparison used 96, 144, 300 and
600 DPI. Five focused gradient probes (transparent endpoints, transition
hints, row, header and row group) and fourteen synthetic fixed-table
widths matched exactly in MuPDF, PDFium and Poppler across those four
resolutions. These results apply to the tested inputs and readers.
Small gradient-heavy PDFs can grow even when encoding uses less CPU.
Track PDF bytes and decoded reader cost separately from render latency.

### Sharing clipped horizontal gradient images

**GRADIENT-PACK-01** preserves the device dimensions and transforms of
[Skia's sampled shader](https://github.com/google/skia/blob/9512aca3e71f1f5b9d8148e3936b43e7213d3c91/src/pdf/SkPDFShader.cpp#L275-L324).
During serialization, one RGB image can serve multiple clipped paints
with the same grid dimensions. Append rows in ascending order only
when the new clip, including two samples of filtering support, clears
the previous one. Overlapping bands use separate resources. Keep at
most eight open images and flush them at page completion. PDF handles
stay local to the document.

**GRADIENT-MASK-01** reuses a generated DeviceGray mask only when the
dimensions and encoded 8-bit samples match. Variable opacity within a
packed image keeps an independent alpha row for each band. The
[RGB and alpha planes](https://github.com/google/skia/blob/9512aca3e71f1f5b9d8148e3936b43e7213d3c91/src/pdf/SkPDFBitmap.cpp#L127-L167)
use one standard Flate filter each. Adjacent identical RGB pixels use
a [DEFLATE distance of three](https://www.rfc-editor.org/rfc/rfc1951#section-3.2.5).
The encoder also knows the exact stride to use when copying entire rows.
It updates the Adler checksum for the decoded sequence.

Test file size with changing colors, repeated colors, matching and
varying alpha, and overlapping paints. Test raster fidelity against
both the pre-compression output and the browser reference. Compression
alone cannot correct a difference in the incoming color samples.

### Sampled color stops and table tiles

* **GRADIENT-SAMPLE-02** uses the resolved in-range stops directly for
  axis-aligned, non-repeating fades. Blink selects premultiplied
  interpolation in [Gradient::ResolveSkInterpolation](https://chromium.googlesource.com/chromium/src/+/159.0.8154.82/third_party/blink/renderer/platform/graphics/gradient.cc).
  The PDF shading approximation inserts additional rounded colors to
  emulate this when a reader interpolates RGB and opacity independently.
  Passing those colors to the premultiplying sampler quantized the
  gradient twice. Normalize RGB at zero alpha only on this sampled path.
  Preserve vector handling for unsupported transforms and angles.
* **GRADIENT-COLUMN-01** anchors vertical fades to the device grid
  used by [Skia's fallback shader](https://github.com/google/skia/blob/9512aca3e71f1f5b9d8148e3936b43e7213d3c91/src/pdf/SkPDFShader.cpp#L275-L324).
  Evaluate the guard rows with the same clamped shader as the visible
  samples. A cropped image can have identical interior samples and still
  change reader filtering at both ends. Encode a column as repeated
  colors and alpha values without materializing the rectangle.
* **TABLE-GRADIENT-02** retains Blink's [one-tile containment test](https://chromium.googlesource.com/chromium/src/+/159.0.8154.82/third_party/blink/renderer/core/paint/box_painter_base.cc).
  For a tiled background, preserve its dithered samples, page transform
  and clip. Disjoint guarded patches can share the same device image.
  Emit skipped rows as zero runs. Only copy dither sequences after a
  byte comparison. Dense horizontal ramps use the general compressor
  so it can find matches across scanlines. Never mix a patch with
  a horizontal or vertical fade in one image.

The [binding tests](../bindings/python/test_foliwarp.py) check the
decompressed opacity planes in four directions against Chrome 159
and compare packed table pixels with independently painted rows.

## Reading order in tagged tables

For a tagged PDF, opt in through the Rust builder with
`Engine::builder().assets(assets).tagged(true).build()`. Ordinary print
renders omit the structure tree. Unicode mappings support extraction,
but a successful copy and paste does not verify the reading order.

When text belongs directly to a table header, data cell or div, the
structure element must point to the marked content on the correct page.
Nested paragraphs keep their own content identifiers. A regression test in
`tests/print_lifetimes.rs` covers these distinctions. On a multipage PDF,
check the structure tree in row order, follow the identifiers into the page
streams, then test navigation and repeated headers in a screen reader.
Tagging alone does not establish PDF/UA conformance.

## Headers and counters in pre-paginated HTML

A saved Paged.js document can already contain one sheet per page, including
copies of its headings. Rendering the saved HTML does not execute scripts.
For a generated sheet tree, keep the following properties separate.

* **Positioned table sections.** An absolutely positioned section with
  `display: table` has its own column tracks. It contributes no tracks or
  collapsed edges to the parent table. Include synthetic rows in the grid
  adapter's child count so the placement pass can reach out-of-flow items.
  Blink also [routes out-of-flow descendants separately](https://github.com/chromium/chromium/blob/159.0.8154.113/third_party/blink/renderer/core/layout/table/table_layout_algorithm.cc#L1207-L1218).
* **Generated text.** Resolve decimal `page` and `pages` in the styled DOM
  using the computed resets and increments, including custom properties.
  Preserve the advance boundary between each literal and counter. A block
  pseudo-element on an empty host gets the available block width.
  See [Blink's generated counter text](https://github.com/chromium/chromium/blob/159.0.8154.113/third_party/blink/renderer/core/layout/layout_counter.cc#L83-L102).
  This path covers explicit DOM counters on sheets. Source templates
  continue to obtain their automatic page numbers from pagination.
* **Clipping.** A column box whose percentage height resolves through
  definite ancestors retains the used height from outer layout. Applying
  the same subtraction again can shorten an ancestor's clip and hide a
  footer that still appears in extracted text.

The Python binding tests cover independent header widths, scoped page
increments and a clipped grid with a calculated column height. For visual
checks, compare the rendered page as well as the extracted words.

## Tight line spacing at a page break

A font's ascent and descent can add up to more than the CSS line height.
Blink [applies the leading to the line metrics](https://github.com/chromium/chromium/blob/159.0.8154.113/third_party/blink/renderer/core/layout/inline/inline_box_state.cc#L169-L188)
and [rounds the space above the baseline down](https://github.com/chromium/chromium/blob/159.0.8154.113/third_party/blink/renderer/core/layout/inline/line_utils.cc#L35-L46).
Parley's selection bounds can extend beyond this logical line box.
For horizontal text without sized inline objects, Foliwarp counts the logical
line advances when breaking the paragraph and rebasing subsequent fragments.
See `collect_inline_line_metrics` in [pagination_layout.rs](../vendor/fulgur-blitz/src/pagination_layout.rs).

The Python test `test_negative_leading_uses_line_advance_at_page_breaks`
exercises a 288px first-page space with 24 lines at 12px, then varies the
available height by one pixel. It checks page assignment and reading order
with and without a wrapper.

For cross-platform raster tests, register the same font **file** on both
sides and record its checksum. Two faces with the same name can have
identical outlines and advances but different TrueType hint programs.
Check glyph origins independently of pixel counts. Keep original PDF
scores separate from experiments that change the embedded font data.
