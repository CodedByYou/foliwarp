# Credits and notices

Foliwarp includes modified source from the following projects. Each directory in [vendor](vendor) retains its upstream license files. The root MIT license covers original Foliwarp contributions.

| Project | Use | License |
| --- | --- | --- |
| [Fulgur](https://github.com/fulgur-rs/fulgur) | Document assets, rendering and PDF backend | MIT or Apache-2.0 |
| [Blitz](https://github.com/DioxusLabs/blitz) | HTML parsing, DOM and CSS layout integration | MIT or Apache-2.0 |
| [Taffy](https://github.com/DioxusLabs/taffy) | Box, grid and flex layout | MIT |
| [Parley and Fontique](https://github.com/linebender/parley) | Text layout and font selection | MIT or Apache-2.0 |
| [Krilla](https://github.com/LaurenzV/krilla) | PDF encoding and font embedding | MIT or Apache-2.0, see [additional notices](vendor/krilla/NOTICE.md) |
| [tiny-skia-path](https://github.com/RazrFalcon/tiny-skia) | Path geometry | BSD-3-Clause |

Blitz includes Mozilla resources. See the [MPL 2.0](licenses/MPL-2.0.txt) and the notices in the source. Krilla includes [ICC profiles](vendor/krilla/icc/LICENSE). [Cargo.lock](Cargo.lock) lists packages used in the build, including Stylo and the Rust bindings to Skia.

## References

Chromium provided the print reference. [Napkin Canvas](https://github.com/rassul-red/napkin-canvas) supplied layout cases for comparisons ([MIT notice](licenses/Napkin-Canvas.txt)). [Blood Browser](https://github.com/context-dot-dev/blood-browser) was a second implementation reference.

## Five Pixels

The film and its still are separate from the software license. The production used [Bloodshot](https://github.com/anomalyco/bloodshot) ([MIT notice](licenses/Bloodshot.txt)) and [Baku](https://github.com/anomalyco/baku). Earth imagery courtesy of Reto Stöckli, NASA Earth Observatory, [Blue Marble Next Generation](https://science.nasa.gov/earth/earth-observatory/blue-marble-next-generation/base-topography-bathymetry/). Narration and original music were generated with Sound.
