import json,statistics as st,math,csv,sys,subprocess,os,hashlib
from pathlib import Path
load=lambda p: [json.loads(r) for r in Path(p).read_text().splitlines()]
rows=load('measurements.jsonl')
if '--final' in sys.argv:
 for row in rows + load('probes.jsonl') + load('preloaded.jsonl'):
  expected={'chrome':'Chrome/159.0.8154.113','foliwarp':'0.1.1-preview.8'}
  if row['version'] != expected[row['engine']]:
   raise SystemExit('Unexpected build: ' + row['version'])
for row in load('preloaded.jsonl'):
 assert row['engine']=='chrome' and row['trial'].startswith('loaded')
 row.update(engine='preloaded',trial='run'+row['trial'][6:])
 rows.append(row)
names=['invoice','table101','orders']
labels=['Paper & Co. invoice','4,301 order rows','10,000 order rows']
pdfs=[1,101,233]
metrics=[]
for idx,name in enumerate(names):
 sources=[subprocess.check_output(['pdftotext','-layout',e+'-'+name+'.pdf','-']) for e in ('chrome','foliwarp')]
 assert sources[0]==sources[1] and sources[0].count(b'\x0c')==pdfs[idx]
 for e in ['foliwarp','chrome','preloaded']:
  g=[r for r in rows if r['engine']==e and r['name']==name]
  hot=[r for r in g if r['trial'].startswith('run')]
  if not hot:continue
  mem=[r['peak']/2**20 for r in g if r['trial'].startswith('mem')]
  cpu=[(r['hostCPU']+r['browserCPU'])/len(r['times']) for r in hot]
  t=[x for r in hot for x in r['times']]
  p95=sorted(t)[math.ceil(.95*len(t))-1]
  cold=[r['cold'] for r in g if r['trial'].startswith(('run','cold'))] if e!='preloaded' else []
  assert max(r['bytes'] for r in hot)-min(r['bytes'] for r in hot)<200
  x=dict(document=labels[idx],pages=pdfs[idx],engine=e,samples=len(t),median_ms=st.median(t),p95_ms=p95,first_ms=st.median(cold) if cold else None,first_n=len(cold),CPU_ms=st.median(cpu),peak_MiB=st.median(mem) if mem else None,bytes=st.median(r['bytes'] for r in hot),serial_pdfs_s=sum(len(r['times']) for r in hot)*1000/sum(r['elapsed'] for r in hot),run_min=min(st.median(r['times']) for r in hot),run_max=max(st.median(r['times']) for r in hot))
  metrics.append(x)
  print(name,e,' '.join(f"{x[k]:.3f}" if x[k] is not None else '-' for k in list(x)[4:]))
if '--final' not in sys.argv: quit()
assert len(rows)==102 and len(metrics)==9
with open('benchmarks.csv','w') as f:
 w=csv.DictWriter(f,fieldnames=list(metrics[0]),lineterminator="\n");w.writeheader();w.writerows(metrics)
differences=[]
for line in Path('differences.txt').read_text().splitlines():
 name,dpi,pages,bad,diff=line.split()
 differences.append([name,int(dpi),int(pages),int(bad),int(diff)])
assert {(name,dpi) for name,dpi,*_ in differences} == {(name,dpi) for name in names for dpi in (96,144,300,600)}
assert all(n == pdfs[names.index(name)] for name,_,n,_,_ in differences)
with open('pixels.csv','w') as f:
 w=csv.writer(f,lineterminator="\n");w.writerow(['fixture','dpi','pages','pages_with_differences','rgb_pixels_changed']);w.writerows(differences)

page=Path('design.html').read_text()
page=page.replace('PLACEHOLDERDATA', json.dumps(metrics)).replace('PLACEHOLDERPIXELS',json.dumps(differences))
Path('report.html').write_text(page)
if any(bad or diff for _,_,_,bad,diff in differences):
 raise SystemExit('Raster differences found, see pixels.csv')
