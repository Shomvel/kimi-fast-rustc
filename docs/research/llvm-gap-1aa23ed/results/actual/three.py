import hashlib,itertools,json,os,random,subprocess as sp,time
from pathlib import Path
w=Path('/workspace');r=w/'results';p=r/'actual';p.mkdir(exist_ok=True);arms=('base','main','llvm');os.sched_setaffinity(0,{2});m=json.loads((w/'inputs/suite.json').read_text());h=json.loads((w/'llvm-parity-suite/suite.json').read_text())
def sha(x):return hashlib.sha256(x.read_bytes()).hexdigest()
def rd(x):return json.loads(x.read_text())
primary={a:{} for a in arms}
for a,paths in [('base',['build_screen.json']),('main',['build_actual.json']),('llvm',['build_target.json','build_missingllvm.json'])]:
 for f in paths:
  for n,by in rd(r/f).items():
   if a in by:primary[a][n]=by[a][0]
 assert set(primary[a])==set(m)
hold={a:rd(r/'holdout'/('build-'+a+'.json')) for a in arms}
for a in ['base','main']:assert len(hold[a])==5 and all(v['llvm_valid'] for v in hold[a].values()) and sum(x['lines'] for x in hold[a].values())==1403 and sum(len(x['checksums']) for x in hold[a].values())==16
for a in arms:assert sum(len(x['checksums']) for x in hold[a].values())==16
cases=[('primary',n,'',0) for n in m]+[('holdout',z['name'],mode,k) for z in h['crates'] for mode,k in z['workloads']]
priority=['holdout:unicode-segmentation:graphemes-rev','holdout:base64:decode','primary:semver','primary:serde_json']
def label(case):return ':'.join(str(v) for v in case[:3] if v)
cases.sort(key=lambda z:priority.index(label(z)) if label(z) in priority else 99)
meta={}
for typ,n,mode,k in cases:
 key=label((typ,n,mode));root=w if typ=='primary' else w/'holdout';info=meta[key]={}
 for a in arms:
  elf=root/a/n/'driver';sec=p/'scratch.text';sp.run(['objcopy','-O','binary','-j','.text',elf,sec],check=True);hs=sha(elf)
  want=primary[a][n]['exe_sha256'] if typ=='primary' else hold[a][n]['exe_sha'];assert hs==want
  info[a]={'sha256':hs,'text_sha256':sha(sec),'text_bytes':sec.stat().st_size};sec.unlink()
(p/'elf.json').write_text(json.dumps(meta,indent=1))
for stage in ['pmu','wall']:
 allrows={};dest=p/(stage+'.json')
 for case in cases:
  typ,n,mode,k=case; key=label(case);root=w if typ=='primary' else w/'holdout';d=w/'neutral3'/key;d.mkdir(parents=True,exist_ok=True);fixed=d/'driver';tmp=d/'next';paths={a:root/a/n/'driver' for a in arms}
  expected=m[n]['expected'] if typ=='primary' else hold['llvm'][n]['checksums'][mode]
  def run(a):
   if not fixed.exists() or not paths[a].samefile(fixed):tmp.unlink(missing_ok=True);os.link(paths[a],tmp);os.replace(tmp,fixed)
   assert paths[a].samefile(fixed);args=[str(fixed)]+(['run',mode,str(k)] if mode else []);t=time.perf_counter_ns();s=sp.run(([str(w/'pmu')] if stage=='pmu' else [])+args,cwd=d,text=True,capture_output=True,check=True);dt=time.perf_counter_ns()-t
   if mode:
    z=json.loads(s.stdout);assert z['checksum']==expected and z['iterations']==k and z['workload']==mode;dt=z['elapsed_ns']
   else:assert s.stdout.strip()==expected
   if stage=='wall':return {'wall_ns':dt}
   z=json.loads(s.stderr.split('PMU_JSON=')[-1]);assert z['instructions'] and z['cycles'];return {'instructions':z['instructions'],'cycles':z['cycles']}
  for a in arms:run(a)
  seq=list(itertools.permutations(arms))*3;random.Random(20261210+int(stage=='pmu')).shuffle(seq)
  rows=allrows[key]=[{a:run(a) for a in order} for order in seq];dest.write_text(json.dumps(allrows,indent=1));print(stage,key,'18 checked triples',flush=True)
