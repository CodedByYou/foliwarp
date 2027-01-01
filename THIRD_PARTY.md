# Credits and notices

Foliwarp includes modified source from the following projects. Each directory in [vendor](vendor) retains its upstream license files. The root MIT license covers original Foliwarp contributions.

| Project | Use | License |
| --- | --- | --- |
| [Fulgur](https://github.com/fulgur-rs/fulgur) | Document assets, rendering and PDF backend | MIT or Apache-2.0 |
| [Blitz](https://github.com/DioxusLabs/blitz) | HTML parsing, DOM and CSS layout integration | MIT or Apache-2.0 |
| [Taffy](https://github.com/DioxusLabs/taffy) | Box, grid and flex layout | MIT |
| [Parley and Fontique](https://github.com/linebender/parley) | Text layout and font selection | MIT or Apache-2.0 |
| [usvg 0.45.1](https://github.com/linebender/resvg/tree/v0.45.1/crates/usvg) | SVG parsing with local print text-path changes | [MIT](vendor/usvg/LICENSE-MIT) or [Apache-2.0](vendor/usvg/LICENSE-APACHE) |
| [pdf-writer 0.14.0](https://github.com/typst/pdf-writer) | PDF objects and cross-reference offsets with a local output drain | [MIT](vendor/pdf-writer/LICENSE-MIT) or [Apache-2.0](vendor/pdf-writer/LICENSE-APACHE) |
| [Krilla](https://github.com/LaurenzV/krilla) | PDF encoding, font embedding and [SVG output](vendor/krilla-svg) | MIT or Apache-2.0, see [additional notices](vendor/krilla/NOTICE.md) |
| [tiny-skia-path](https://github.com/RazrFalcon/tiny-skia) | Path geometry | BSD-3-Clause |

Blitz includes Mozilla resources. See the [MPL 2.0](licenses/MPL-2.0.txt) and the notices in the source. Krilla includes [ICC profiles](vendor/krilla/icc/LICENSE). [Cargo.lock](Cargo.lock) lists packages used in the build, including Stylo and the Rust bindings to Skia.

## References

Chromium provided the print reference. [Napkin Canvas](https://github.com/rassul-red/napkin-canvas) supplied layout cases for comparisons ([MIT notice](licenses/Napkin-Canvas.txt)).

## The Progress Bar

The [launch film](https://github.com/CodedByYou/foliwarp/releases/download/v0.1.1-preview.9/The-Progress-Bar.mp4), captions and cover image are separate from the software license. The film uses the Paper & Co. benchmark documents.

## Five Pixels (archived)

The film and its still are separate from the software license. The production used [Bloodshot](https://github.com/anomalyco/bloodshot) ([MIT notice](licenses/Bloodshot.txt)) and [Baku](https://github.com/anomalyco/baku). Earth imagery courtesy of Reto Stöckli, NASA Earth Observatory, [Blue Marble Next Generation](https://science.nasa.gov/earth/earth-observatory/blue-marble-next-generation/base-topography-bathymetry/). Narration and original music were generated with Sound.
