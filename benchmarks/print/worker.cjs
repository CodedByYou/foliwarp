'use strict'
const fs = require('node:fs'), path = require('node:path'), os = require('node:os')
const {spawn} = require('node:child_process')
const {once} = require('node:events')
const [engine, name, count, trial] = process.argv.slice(2)
const html=fs.readFileSync(name+'.html','utf8')
const fonts=['Arial.ttf','Arial Bold.ttf'].map(x=>'/System/Library/Fonts/Supplemental/'+x)
const exe='/Applications/Google Chrome.app/Contents/MacOS/Google Chrome'
async function chrome(){
  const dir=fs.mkdtempSync(path.join(os.tmpdir(),'foliwarp-bench-'))
  const child=spawn(exe,['--headless','--disable-gpu','--disable-frame-rate-limit','--disable-extensions','--no-first-run','--disable-background-networking','--disable-sync','--disable-component-update','--no-default-browser-check','--disable-default-apps','--disable-breakpad','--disable-dev-shm-usage','--disable-features=OptimizationHints','--remote-debugging-pipe','--user-data-dir='+dir,'about:blank'],{stdio:['ignore','ignore','pipe','pipe','pipe']})
  let id=0, partial='',error=''
  child.stderr.on('data',chunk=>error=(error+chunk).slice(-1024))
  const waiting=new Map()
  function send(method,params={},sessionId){
    return new Promise((ok,fail)=>{
      waiting.set(++id,{ok,fail})
      child.stdio[3].write(JSON.stringify({method,params,id,sessionId})+'\0')
    })
  }
  child.once('exit',()=>{for(const {fail} of waiting.values())fail(Error(error||'Chrome stopped'))})
  child.stdio[4].setEncoding('utf8').on('data',chunk=>{
    partial+=chunk
    let split
    while((split=partial.indexOf('\0'))>=0){
      const payload=JSON.parse(partial.slice(0,split));partial=partial.slice(split+1)
      const pair=waiting.get(payload.id)
      if(pair) {waiting.delete(payload.id);if(payload.error)pair.fail(Error(JSON.stringify(payload.error)));else pair.ok(payload.result)}
    }
  })
  async function close(){
    if(child.exitCode===null){
      const end=once(child,'exit')
      await send('Browser.close').catch(()=>{})
      await end
    }
    fs.rmSync(dir,{force:true,recursive:true,maxRetries:5,retryDelay:120})
  }
  try{
    const {targetInfos}=await send('Target.getTargets')
    const t=targetInfos.find(x=>x.type==='page') || await send('Target.createTarget',{url:'about:blank'})
    const {sessionId}=await send('Target.attachToTarget',{targetId:t.targetId,flatten:true})
    const page=(m,p)=>send(m,p,sessionId)
    const frameId=(await page('Page.getFrameTree')).frameTree.frame.id
    const version=(await send('Browser.getVersion')).product
    if(!version.includes('159.0.8154.113'))throw Error(version)
    const preloaded=trial.startsWith('loaded')
    if(preloaded)await page('Page.setDocumentContent',{frameId,html})
    return {version,close,async render(){
      if(!preloaded)await page('Page.setDocumentContent',{frameId,html})
      const {data}=await page('Page.printToPDF',{preferCSSPageSize:true,printBackground:true,generateTaggedPDF:false})
      return Buffer.from(data,'base64')
    },async cpu(){
      const {processInfo}=await send('SystemInfo.getProcessInfo')
      return Object.fromEntries(processInfo.map(r=>[r.id,r.cpuTime*1000]))
    }}
  }catch(e){await close();throw e}
}
async function run(){
  const start=performance.now()
  let service
  if(engine==='chrome') service=await chrome()
  else{
    const r=new (require('foliwarp').FoliwarpRenderer)({fonts})
    service={version:require('foliwarp/package.json').version,render:()=>r.render(html),close:()=>r.close(),cpu:()=>({})}
  }
  try{
    const first=await service.render()
    const cold=performance.now()-start
    if(first.subarray(0,5).toString()!=='%PDF-')throw Error('Invalid PDF')
    if(trial==='probe')fs.writeFileSync(engine+'-'+name+'.pdf',first)
    const row={engine,version:service.version,node:process.version,trial,name,cold,bytes:first.length}
    if(!+count){console.log(JSON.stringify(row));return}
    for(let i=0;i<5;i++)await service.render()
    let peak=0, samples=0, watcher
    if(trial.startsWith('mem')){
      watcher=spawn('./memory',[String(process.pid)],{stdio:['ignore','pipe','inherit']})
      let buf=''
      watcher.stdout.on('data',chunk=>{
        const data=(buf+chunk).split('\n');buf=data.pop()
        for(const v of data){samples++;peak=Math.max(peak,+v)}
      })
      await once(watcher.stdout,'data')
    }
    const before=await service.cpu()
    const cpu=process.cpuUsage(),times=[]
    const begin=performance.now()
    for(let i=0;i<+count;i++){
      const t=performance.now()
      const bytes=await service.render()
      times.push(performance.now()-t)
      if(!bytes.length)throw Error('Missing output')
    }
    const elapsed=performance.now()-begin
    const used=process.cpuUsage(cpu)
    const after=await service.cpu()
    if(watcher){
      await new Promise(resolve=>setTimeout(resolve,60))
      watcher.kill()
    }
    const browserCPU=Object.keys(after).reduce((sum,k)=>sum+Math.max(0,after[k]-(before[k]||0)),0)
    if(engine==='chrome' && !browserCPU) throw Error('No browser CPU time')
    if(watcher&&samples===0)throw Error('Missing memory samples')
    console.log(JSON.stringify({...row,times,elapsed,hostCPU:(used.user+used.system)/1000,browserCPU,peak,samples}))
  }finally{await service.close()}
}
run().catch(err=>{console.error(err);process.exitCode=1})
