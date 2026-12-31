import { FoliwarpRenderer, type ImageOptions } from 'foliwarp'
const options: ImageOptions = { dpi: 144, pagedJs: true }
const renderer = new FoliwarpRenderer({ fonts: ['Regular.ttf'] })
const pdf: Buffer = renderer.render('<p>hello</p>')
const bytes: number = renderer.renderInto('<p>hello</p>', Buffer.alloc(1024))
const result: Promise<Buffer> = renderer.renderAsync('<p>hello</p>')
const previews: Buffer[] = renderer.renderPageImages('<p>hello</p>', options)
const png: Buffer = renderer.renderImage('<p>hello</p>', options)
// @ts-expect-error The DPI is numeric.
renderer.renderImage('text', {dpi:'96'})
renderer.close()
