'use strict'
const assert = require('node:assert/strict')
const { FoliwarpRenderer } = require('foliwarp')
// An offline install of the two local tarballs must exercise the same loader
// as a registry install. Never ship a second copy inside the JS package.
const fs = require('node:fs')
const path = require('node:path')
const wrapper = path.dirname(require.resolve('foliwarp'))
const manifest = require('foliwarp/package.json')
const target = process.platform + '-' + process.arch + (process.platform === 'linux' ? '-gnu' : '')
const native = '@codedbyyou/foliwarp-' + target
assert.equal(fs.existsSync(path.join(wrapper, 'prebuilds')), false)
const fromWrapper = require('node:module').createRequire(require.resolve('foliwarp'))
assert.equal(fromWrapper(native).version, manifest.optionalDependencies[native])
const { cases } = require('./input.cjs')
const { execFileSync } = require('node:child_process')
const { resolve } = require('node:path')
// The Windows runner can have both Xpdf and Poppler on PATH.
const tool = name => process.env.POPPLER_BIN
  ? resolve(process.env.POPPLER_BIN, name + (process.platform === 'win32' ? '.exe' : ''))
  : name
const font = resolve(process.argv[2])
const fonts = [font]
const hash = bytes => require('node:crypto').createHash('sha256').update(bytes).digest('hex')
const fingerprints = {}
const old = require(resolve('baseline.node'))(JSON.stringify(fonts))
const png = b => {
  assert.equal(b.readUInt32BE(0), 0x89504e47)
  return [b.readUInt32BE(16), b.readUInt32BE(20)]
}
async function main() {
  const esm = await import('foliwarp')
  assert.equal(esm.FoliwarpRenderer, FoliwarpRenderer)
  assert.throws(() => new FoliwarpRenderer({fonts:[font+'.missing']}))
  const r = new FoliwarpRenderer({fonts})
  // Count the parsed tree (including the implicit html/body pair), not
  // substrings. Errors must leave this same renderer usable.
  const sample = '<p>Ready</p>'
  const initial = r.render(sample)
  const deep = '<div>'.repeat(1024) + 'nested'
  assert.throws(() => r.render(deep), /HTML nesting/)
  await assert.rejects(r.renderAsync(deep), /HTML nesting/)
  assert.throws(() => r.renderPageImages(deep), /HTML nesting/)
  assert.throws(() => r.renderImage(deep, {pagedJs: true}), /HTML nesting/)
  assert.throws(() => r.render('<div>'.repeat(63) + 'x'), /HTML nesting/)
  assert.ok(r.render('<div>'.repeat(62) + 'x').length)
  assert.ok(r.render('<!--' + deep + '-->' + '<div></div>'.repeat(256) + sample).length)
  assert.deepEqual(r.render(sample), initial)
  const html = '<!doctype html><style>@page{size:400px 300px;margin:24px}section{break-after:page}</style><section>Page 1</section><p>Page 2</p>'
  // The compatibility path can handle forced breaks differently. Compare
  // both images and PDF page counts to the previous native implementation.
  const adjacent = '<style>@page{size:400px 300px;margin:24px}p+p{break-before:page}</style><p>A</p><p>B</p>'
  for (const pagedJs of [false,true]) {
    const reference = old(adjacent,pagedJs)
    assert.deepEqual(r.render(adjacent,{pagedJs}),reference)
    const info = execFileSync(tool('pdfinfo'),['-'],{input:reference}).toString()
    assert.equal(r.renderPageImages(adjacent,{pagedJs}).length, Number(info.match(/Pages:\s+(\d+)/)[1]))
  }
  const pages = r.renderPageImages(html,{dpi:144})
  assert.deepEqual(pages.map(png), [[600,450],[600,450]])
  assert.deepEqual(png(r.renderImage(html)), [400,600])
  assert.deepEqual(r.renderPageImages(html,{pagedJs:true}).map(png), [[400,300],[400,300]])
  assert.throws(() => r.renderImage(html,{dpi:NaN}),RangeError)
  assert.throws(() => r.render(''))
  assert.throws(() => r.renderInto(html,Buffer.alloc(1)),{code:'PDF_BUFFER_FULL'})
  assert.throws(() => r.render('x'.repeat(15*1024*1024+1)))
  await assert.rejects(r.renderAsync(''))
  // Check both sides of the short-input threshold, including embedded NUL,
  // replacement characters and a string that fills three bytes per unit.
  for (const units of [255, 256, 257, 4096]) {
    const end = ' مرحبا 😀 \0 \ud800 x \udc00</p>'
    const mixed = '<p>' + '界'.repeat(units - 3 - end.length) + end
    const expected = old(mixed)
    assert.deepEqual(r.render(mixed), expected)
    assert.deepEqual(await r.renderAsync(mixed), expected)
    const dense = '界'.repeat(units)
    assert.deepEqual(r.render(dense), old(dense))
  }
  // At the byte limit, leave a four-byte scalar across the end of the
  // read window. Truncation must never turn an oversized string into a PDF.
  const limit = 15 * 1024 * 1024
  const first = '<p>Large ↗</p><!--', trailer = '-->'
  const large = first + 'x'.repeat(limit - Buffer.byteLength(first + trailer + '😀')) + '😀' + trailer
  assert.equal(Buffer.byteLength(large), limit)
  const kept = r.render(large)
  assert.deepEqual(kept, old(large))
  assert.deepEqual(await r.renderAsync(large), kept)
  for (const extra of ['x', '界', '😀', 'x😀', '😀😀']) {
    assert.throws(() => r.render(large + extra), /15 MiB/)
  }
  await assert.rejects(r.renderAsync(large + '😀'), /15 MiB/)
  assert.deepEqual(r.render(large), kept)
  // Under the JS string length limit but over the UTF-8 byte limit.
  assert.throws(() => r.render('界'.repeat(5*1024*1024+1)), /15 MiB/)
  for (const [name, source] of Object.entries(cases)) {
    const expected = old(source)
    assert.deepEqual(r.render(source),expected)
    assert.deepEqual(await r.renderAsync(source),expected)
    const target = Buffer.alloc(expected.length + 32, 21)
    assert.equal(r.renderInto(source,target.subarray(16,-16)),expected.length)
    assert.deepEqual(target.subarray(16,-16),expected)
    assert.equal(target[15],21)
    assert.equal(target.at(-16),21)
    const info = execFileSync(tool('pdfinfo'),['-'],{input:expected}).toString()
    const count = Number(info.match(/Pages:\s+(\d+)/)[1])
    fingerprints[name] = hash(expected)
    if (name.startsWith('table')) {
      const text = execFileSync(tool('pdftotext'),['-','-'],{input:expected}).toString()
      const labels = Array.from(text.matchAll(/Order\s+(\d+)/g), match => Number(match[1]))
      assert.equal(labels.length, name === 'table51' ? 2151 : 4301)
      assert(labels.every((id,i)=>id===i), 'missing or reordered rows')
    }
    console.log(name, count, 'pages,',expected.length,'bytes')
    assert.equal(count, {invoice:1,table51:51,table101:101}[name])
  }
  fingerprints.previews = pages.map(hash)
  require('node:fs').writeFileSync('fingerprints.json', JSON.stringify(fingerprints, null, 2))
  // Synthetic, portable pages for comparison across host architectures.
  // Every face is supplied explicitly, including the heading.
  if (process.env.FOLIWARP_TEST_PDF_DIR) {
    const fs = require('node:fs')
    const dir = process.env.FOLIWARP_TEST_PDF_DIR
    fs.mkdirSync(dir, {recursive:true})
    for (const [id, source] of Object.entries(cases)) {
      const html = source.replace('sans-serif', JSON.stringify(process.env.FOLIWARP_TEST_FAMILY || 'DejaVu Sans'))
      const pdf = r.render(html)
      assert.deepEqual(pdf, old(html))
      fs.writeFileSync(resolve(dir,id+'.pdf'), pdf)
    }
  }
  const queue = Array.from({length:64}, (_,i) => {
    const doc = '<p>Record '+ i +' مرحبا Ω 中文 😀</p>'
    const pagedJs = !!(i%2)
    const expected = old(doc,pagedJs)
    return r.renderAsync(doc,{pagedJs}).then(b=>assert.deepEqual(b,expected))
  })
  const last = r.render(html)
  r.close()
  r.close()
  assert.throws(()=>r.render(html),{code:'ERR_FOLIWARP_CLOSED'})
  await assert.rejects(r.renderAsync(html),{code:'ERR_FOLIWARP_CLOSED'})
  assert.throws(()=>r.renderImage(html),{code:'ERR_FOLIWARP_CLOSED'})
  if(global.gc)global.gc()
  await Promise.all(queue)
  assert.deepEqual(last,old(html))
  console.log('PASS sync, async, BYOB, PNG, error recovery and 64 concurrent renders')
}
main().catch(e=>{ console.error(e.message.slice(0,500)); process.exitCode=1 })
