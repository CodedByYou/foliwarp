'use strict'
const fs=require('node:fs')
const {spawnSync}=require('node:child_process')
const args=process.argv.slice(2)
if(!args[0])throw Error('Choose a new results filename')
const f=fs.openSync(args[0],'wx')
function run(engine,name,n,trial){
 const p=spawnSync(process.execPath,['worker.cjs',engine,name,''+n,trial],{timeout:120000,encoding:'utf8'})
 if(p.status!==0)throw Error(p.stderr+' '+p.signal)
 const r=JSON.parse(p.stdout)
 if(r.peak>0 && r.peak < (engine==='chrome'?90:8)*1048576)throw Error('Incomplete memory sample')
 fs.writeSync(f,JSON.stringify(r)+'\n')
 console.log(engine,name,trial,Math.round(r.cold),n?Math.round(r.elapsed/n*100)/100:'')
}
for(let i=0;i<8;i++){
 const order=i%4===0||i%4===3?['chrome','foliwarp']:['foliwarp','chrome']
 const docs=[['invoice',60],['table101',10],['orders',6]]
 if(i%2)docs.reverse()
 for(const [doc,n] of docs)for(const engine of order)run(engine,doc,n,'run'+i)
}
for(let i=0;i<12;i++)for(const engine of i%2?['chrome','foliwarp']:['foliwarp','chrome'])run(engine,'invoice',0,'cold'+i)
for(let i=0;i<3;i++)for(const doc of ['invoice','table101','orders'])for(const engine of i%2?['chrome','foliwarp']:['foliwarp','chrome'])
 run(engine,doc,doc==='invoice'?40:8,'mem'+i)
fs.closeSync(f)
