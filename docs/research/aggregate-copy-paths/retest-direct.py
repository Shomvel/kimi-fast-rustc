import json,statistics as s,random,os,subprocess as sp,hashlib,time
from pathlib import Path
w=Path('/workspace');r=w/'results';cases=json.loads(Path('/tmp/risk-direct.json').read_text()); inputs=json.loads((w/'inputs/suite.json').read_text());held={a:json.loads((r/'holdout'/('build-'+a+'.json')).read_text()) for a in ('base','direct')};man=json.loads((w/'llvm-parity-suite/suite.json').read_text())
os.sched_setaffinity(0,{2}); summary={}
def stat(v):
 rng=random.Random(1210);q=s.quantiles([s.median(rng.choices(v,k=len(v))) for _ in range(4000)],n=40)
 return [100*(x-1) for x in [s.median(v),q[0],q[-1]]]
for case,data in cases.items():
 if not data['over_2']:continue
 typ,n,*mode=case.split(':');m=mode[0] if mode else ''
 directory=w/'neutral'/case;directory.mkdir(exist_ok=True,parents=True);fixed=directory/'driver';tmp=directory/'next'
 root=w if typ=='primary' else w/'holdout';actual={a:root/a/n/'driver' for a in ('base','direct')}
 assert all(hashlib.sha256(y.read_bytes()).hexdigest()==data['exe_info'][a]['elf'] for a,y in actual.items())
 args=[]
 if mode:
  ct=next(k for c in man['crates'] if c['name']==n for name,k in c['workloads'] if name==m);args=['run',m,str(ct)];expected=held['base'][n]['checksums'][m];assert expected==held['direct'][n]['checksums'][m]
 else:expected=inputs[n]['expected']
 def sample(a,pmu):
  if not fixed.exists() or not actual[a].samefile(fixed):tmp.unlink(missing_ok=True);os.link(actual[a],tmp);os.replace(tmp,fixed)
  assert actual[a].samefile(fixed);t=time.perf_counter_ns()
  out=sp.run(([str(w/'pmu')] if pmu else [])+[str(fixed),*args],cwd=directory,check=True,text=True,capture_output=True);dt=time.perf_counter_ns()-t
  if mode:
   payload=json.loads(out.stdout);assert payload['checksum']==expected and payload['iterations']==ct and payload['workload']==m;dt=payload['elapsed_ns']
  else:assert out.stdout.strip()==expected
  if pmu:
   counters=json.loads(out.stderr.split('PMU_JSON=')[-1]);assert counters['cycles'] and counters['instructions'];return counters
  return {'wall_ns':dt}
 records={}
 for pmu in (False,True):
  rows=[];[sample(a,pmu) for a in actual]
  for idx in range(2):
   order=[list(actual),list(reversed(actual))]*12;random.Random(12102026+idx+50*pmu).shuffle(order)
   for pair in order:rows.append({a:sample(a,pmu) for a in pair})
  records['pmu' if pmu else 'wall']=rows
 x={'stats':{},'data':records,'path':str(fixed),'expected':expected}
 for label,g in [('first24',slice(0,24)),('second24',slice(24,48)),('combined48',slice(0,48))]:
  x['stats'][label]={k:stat([row['direct'][k]/row['base'][k] for row in records['wall' if k=='wall_ns' else 'pmu'][g]]) for k in ('wall_ns','cycles','instructions')}
 summary[case]=x
 (r/'formal-direct/retest.json').write_text(json.dumps(summary,indent=1));print(case,x['stats']['combined48'],flush=True)
(r/'formal-direct/retest.json').write_text(json.dumps(summary,indent=1))
