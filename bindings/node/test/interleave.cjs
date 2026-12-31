// Within-process diagnostic. Both bridges use the same renderer library,
// allocator and event loop. Use bench.cjs for cold costs and peak memory.
'use strict'
const { resolve } = require('node:path')
const assert = require('node:assert/strict')
const { FoliwarpRenderer } = require('foliwarp')
const fonts = [resolve(process.argv[2])]
const direct = require(resolve('baseline.node'))(JSON.stringify(fonts))
const renderer = new FoliwarpRenderer({fonts})
const render = [direct, html => renderer.render(html)]
const median = xs => {
  const a = [...xs].sort((x,y) => x-y)
  return (a[(a.length-1)>>1] + a[a.length>>1]) / 2
}
for (const [doc, html] of Object.entries(require('./input.cjs').cases)) {
  const expected = direct(html)
  for (let i=0; i<12; i++) assert.deepEqual(render[i%2](html), expected)
  const samples = [[],[]]
  const count = doc === 'invoice' ? 600 : 120
  for (let i=0; i<count; i++) {
    for (const index of (i%2 ? [1,0] : [0,1])) {
      const cpu = process.cpuUsage()
      const start = performance.now()
      const pdf = render[index](html)
      const ms = performance.now() - start
      const used = process.cpuUsage(cpu)
      samples[index].push({ms, cpu:(used.user+used.system)/1000})
      assert.deepEqual(pdf, expected)
    }
  }
  const output = {doc, count}
  for (const key of ['ms','cpu']) {
    const [a,b] = samples.map(group=>group.map(row=>row[key]))
    output[key] = {direct:median(a), packaged:median(b), pairedDelta:median(b.map((v,i)=>v-a[i]))}
  }
  console.log(JSON.stringify(output))
}
renderer.close()
