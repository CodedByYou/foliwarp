import type { Buffer } from 'node:buffer'

export interface RendererOptions {
  /** Paths are resolved once against the working directory at construction. */
  fonts?: readonly string[]
}
export interface PrintOptions {
  /** Follow Paged.js CSS conventions without executing JavaScript. */
  pagedJs?: boolean
}
export interface ImageOptions extends PrintOptions {
  /** Defaults to 96. Raster memory grows quadratically with DPI. */
  dpi?: number
}
export class FoliwarpRenderer {
  private readonly __native: unknown
  constructor(options?: RendererOptions)
  /** Each result owns its PDF data. */
  render(html: string, options?: PrintOptions): Buffer
  /** Returns bytes written. Discard partial output on any error. */
  renderInto(html: string, buffer: Buffer, options?: PrintOptions): number
  /** Renders on the shared libuv worker pool. Limit concurrent requests. */
  renderAsync(html: string, options?: PrintOptions): Promise<Buffer>
  renderPageImages(html: string, options?: ImageOptions): Buffer[]
  renderImage(html: string, options?: ImageOptions): Buffer
  /** Idempotent. Already queued jobs finish before native storage is released. */
  close(): void
}
