# Foliwarp for Node.js

Render trusted, self-contained HTML and print CSS as PDFs or PNG previews. No browser, JavaScript execution or network resource loading. The package uses a native Node-API addon and includes TypeScript declarations. Use Node 22 or newer.

Install the preview with npm.

```sh
npm install foliwarp@0.1.1-preview.9
```

**Arabic text extraction.** Plain `pdftotext` can reverse Arabic letters or move numbers on mixed-direction lines. If your application depends on text order, test your fonts and readers before upgrading. For Poppler, run `pdftotext -bbox-layout report.pdf report.xhtml` and read the word records. Across 38 Noto Sans Arabic samples, the word records, PDFium and Apple PDFKit recovered all 38 source strings. Plain Poppler 26.02 and 26.12 recovered none. Selection may cover an entire line.

```ts
import { FoliwarpRenderer } from 'foliwarp'
import { writeFile } from 'node:fs/promises'

// Load fonts once per process.
const renderer = new FoliwarpRenderer({ fonts: ['./Regular.ttf'] })
try {
  const html = '<!doctype html><h1>Invoice</h1><p>Paid</p>'
  const pdf = await renderer.renderAsync(html)
  await writeFile('invoice.pdf', pdf)
  const pages = renderer.renderPageImages(html, { dpi: 144 })
  await writeFile('preview.png', pages[0])
} finally {
  renderer.close()
}
```

For HTTP servers keep the renderer alive across requests and close it during shutdown. Already queued renders finish. Limit the queue because each pending job owns its HTML. Async rendering shares Node’s libuv worker pool with other operations. All other render methods are synchronous.

| Method | Result |
| --- | --- |
| `render(html)` | Independent PDF Buffer |
| `renderAsync(html)` | Promise of a PDF Buffer |
| `renderInto(html, buffer)` | Bytes written into a caller-owned Buffer |
| `renderPageImages(html)` | Array of PNG Buffers in page order |
| `renderImage(html)` | One vertically stacked PNG Buffer |

Pass `{ pagedJs: true }` as the last argument to use Paged.js CSS conventions. For PNGs the default is 96 DPI. Prefer separate pages for long jobs. With `renderInto`, discard the partial result after any error. If the error code is `PDF_BUFFER_FULL`, retry with more storage. Keep that storage exclusive until the consumer finishes. HTML is limited to 15 MiB in UTF-8 and 64 nested elements including implicit `html` and `body` elements. Deeper input returns a render error. Sibling rows do not add depth.

### Native dependencies

Starting with npm preview.9, npm installs only the native package for the target OS and CPU. No compiler, browser download or postinstall script is needed.

Keep optional dependencies enabled. In Docker, run `npm ci --include=optional` inside the target image. Copying `node_modules` from a different platform can leave the required binary missing. If you bundle your server, keep `foliwarp` external and deploy its installed dependencies.

| Platform | Requirements |
| --- | --- |
| Windows x64 | x64 Node.js and the [Visual C++ x64 runtime](https://aka.ms/vs/17/release/vc_redist.x64.exe) |
| macOS ARM64 | Apple silicon with native Node.js |
| GNU/Linux x64 or ARM64 | glibc 2.35+, libstdc++ with GLIBCXX_3.4.29, Fontconfig and FreeType |

Alpine/musl is unsupported. Supply the same local fonts for repeatable output. TypeScript applications need Node type declarations.
