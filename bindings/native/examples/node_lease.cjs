// A worker can keep one idle destination. Each outstanding response gets
// exclusive backing storage, even if a second render starts before release.
module.exports = function createLeasedRenderer(renderInto, capacity) {
  if (!Number.isSafeInteger(capacity) || capacity <= 0) {
    throw new RangeError('Expected a positive PDF capacity in bytes')
  }
  if (typeof ArrayBuffer.prototype.transfer !== 'function') {
    throw new Error('Buffer reuse requires ArrayBuffer.transfer')
  }
  let idle

  // Keep the input HTML out of the returned closure. Detach all old views
  // before recycling. Never recycle a buffer that the consumer transferred.
  function lease(storage, length) {
    return {
      pdf: storage.subarray(0, length),
      release() {
        if (!storage) return
        const backing = storage.buffer
        storage = undefined
        if (!backing.byteLength) return
        const next = backing.transfer()
        if (!idle) {
          idle = Buffer.from(next)
          idle.fill(0)
        }
      }
    }
  }

  return (html, pagedJs = false) => {
    const storage = idle ?? Buffer.alloc(capacity)
    idle = undefined
    try {
      return lease(storage, renderInto(html, storage, pagedJs))
    } catch (error) {
      // A failed callback may have written a partial PDF.
      storage.fill(0)
      idle = storage
      throw error
    }
  }
}
