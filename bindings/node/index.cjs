'use strict'
const path = require('node:path')
// Match the pinned native build without importing two JSON manifests.
const version = '0.1.1-preview.8'
const id = process.platform + '-' + process.arch + (process.platform === 'linux' ? '-gnu' : '')
let create
try {
  switch (id) {
    case 'win32-x64': create = require('@codedbyyou/foliwarp-win32-x64'); break
    case 'darwin-arm64': create = require('@codedbyyou/foliwarp-darwin-arm64'); break
    case 'linux-x64-gnu': create = require('@codedbyyou/foliwarp-linux-x64-gnu'); break
    case 'linux-arm64-gnu': create = require('@codedbyyou/foliwarp-linux-arm64-gnu'); break
    default: throw new Error('Unsupported platform')
  }
  if (create.version !== version) throw new Error('Mismatched Foliwarp prebuild')
} catch (cause) {
  const hint = cause.code === 'MODULE_NOT_FOUND'
    ? 'Run npm install --include=optional on the target platform. Linux requires glibc.'
    : 'Check the native library requirements.'
  throw new Error('Cannot load Foliwarp ' + id + '@' + version + '. ' + hint + ' ' + cause.message, { cause })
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
