'use strict'
const path = require('node:path')
// Match the pinned native build without importing two JSON manifests.
const version = '0.1.1-preview.8'
const id = 'foliwarp-' + process.platform + '-' + process.arch + (process.platform === 'linux' ? '-gnu' : '')
let create
try {
  switch (id) {
    case 'foliwarp-win32-x64':
    case 'foliwarp-darwin-arm64':
    case 'foliwarp-linux-x64-gnu':
    case 'foliwarp-linux-arm64-gnu':
      create = require(path.join(__dirname, 'prebuilds', id.slice('foliwarp-'.length), 'foliwarp.node'))
      if (create.version !== version) throw new Error('Mismatched Foliwarp prebuild')
      break
    default:
      throw new Error('Unsupported platform')
  }
} catch (cause) {
  throw new Error('Cannot load ' + id + '@' + version +
    '. Check the native library requirements. ' + cause.message, { cause })
}

function paged(options) {
  const value = options?.pagedJs ?? false
  if (typeof value !== 'boolean') throw new TypeError('pagedJs must be a boolean')
  return value
}
function resolution(options) {
  const dpi = options?.dpi ?? 96
  if (!Number.isFinite(dpi) || dpi <= 0) throw new RangeError('dpi must be a positive number')
  return dpi
}

class FoliwarpRenderer {
  #native
  constructor({ fonts = [] } = {}) {
    if (!Array.isArray(fonts)) throw new TypeError('fonts must be an array of local paths')
    const paths = Array.from(fonts, font => {
      if (typeof font !== 'string' || !font.length) throw new TypeError('Expected a font path')
      return path.resolve(font)
    })
    this.#native = create(JSON.stringify(paths))
  }
  render(html, options) {
    return options === undefined ? this.#native(html) : this.#native(html, paged(options))
  }
  renderInto(html, buffer, options) {
    if (!Buffer.isBuffer(buffer)) throw new TypeError('Expected a Buffer')
    return this.#native(html, buffer, paged(options))
  }
  async renderAsync(html, options) {
    return this.#native.renderAsync(html, paged(options))
  }
  renderPageImages(html, options) {
    return this.#native.images(html, paged(options), resolution(options), true)
  }
  renderImage(html, options) {
    return this.#native.images(html, paged(options), resolution(options), false)
  }
  close() { this.#native.close() }
}
exports.FoliwarpRenderer = FoliwarpRenderer
