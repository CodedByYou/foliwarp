// Run in the installed package's directory with the reference addon beside it.
'use strict'
const {spawnSync} = require('node:child_process')
const {resolve} = require('node:path')
const {performance} = require('node:perf_hooks')
const [font, mode, name] = process.argv.slice(2)
const median = xs => {
  const a = xs.slice().sort((a,b) => a-b)
  return (a[(a.length-1)>>1] + a[a.length>>1])/2
}
if (mode) {
  const fonts = [resolve(font)]
  const source = require('./input.cjs').cases[name]
  const start = performance.now()
  const renderer = mode === 'package' ? new (require('foliwarp').FoliwarpRenderer)({fonts}) : null
  const render = renderer ? s=>renderer.render(s) : require(resolve('baseline.node'))(JSON.stringify(fonts))
  const first = render(source)
  const cold = performance.now()-start
  const iterations = name === 'invoice' ? 180 : 60
  for (let i=0;i<12;i++) render(source)
  const times=[]
  const cpu = process.cpuUsage()
  for(let i=0;i<iterations;i++){
    const t = performance.now()
    const bytes = render(source)
    times.push(performance.now()-t)
    if(bytes.length!==first.length)throw Error('unstable PDF length')
  }
  const cost=process.cpuUsage(cpu)
  const peak=process.resourceUsage().maxRSS/1024
  renderer?.close()
  times.sort((a,b)=>a-b)
  console.log(JSON.stringify({cold,p50:median(times),p95:times[Math.ceil(times.length*.95)-1],
    cpu:(cost.user+cost.system)/(1000*iterations),peak,bytes:first.length,iterations}))
} else {
  const pairs=Number(process.env.PAIRS||12)
  const rows=[]
  for(let i=0;i<pairs;i++)for(const doc of ['invoice','table51','table101']){
    const order = ['reference','package']
    if(i%4===1 || i%4===2)order.reverse()
    for(const variant of order){
      const p=spawnSync(process.execPath,[__filename,font,variant,doc],{encoding:'utf8'})
      if(p.status!==0)throw Error(p.stderr || p.signal)
      rows.push({doc,variant,i,...JSON.parse(p.stdout)})
    }
  }
  require('node:fs').writeFileSync('measurements.json', JSON.stringify(rows,null,2))
  for(const doc of ['invoice','table51','table101']){
    const group=rows.filter(r=>r.doc===doc)
    for(const variant of ['reference','package']){
      const set=group.filter(r=>r.variant===variant)
      const stats={doc,variant,pairs}
      for(const k of ['cold','p50','p95','cpu','peak','bytes']) stats[k]=+median(set.map(r=>r[k])).toFixed(4)
      console.log(JSON.stringify(stats))
    }
  }
}
