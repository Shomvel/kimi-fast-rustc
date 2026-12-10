import json,random,statistics as s
from pathlib import Path
w=Path(__file__).resolve().parent;root=w/'results/formal-guarded'
rd=lambda p:json.loads(p.read_text())
wall=rd(root/'wall.json');pmu=rd(root/'pmu.json');elf=rd(root/'elf.json')
def compute(groups):
 agg=lambda z:s.geometric_mean(s.geometric_mean(s.median(d) for d in a) for a in z)
 rng=random.Random(1210);q=s.quantiles([agg([[rng.choices(v,k=len(v)) for v in modes] for modes in groups]) for _ in range(4000)],n=40);return [agg(groups),q[0],q[-1]]
def bad(a):return any(v[0]>1.02 for v in a.values())
stats={};total={};ex={'base':'1aa23ed','guarded':'1519926','llvm':'LLVM 21.1.8'}
for tag,aa,bb in [('guarded/base','guarded','base'),('guarded/llvm','guarded','llvm'),('base/llvm','base','llvm')]:
 stats[tag]={};total[tag]={}
 for k,data in [('wall_ns',wall),('cycles',pmu),('instructions',pmu)]:
  by={t:{} for t in ['primary','holdout']}
  for n,rows in data.items():
   assert len(rows)==18 and all(set(row)=={'base','guarded','llvm'} for row in rows);typ,lib,*_=n.split(':');v=[z[aa][k]/z[bb][k] for z in rows];stats[tag].setdefault(n,{})[k]=compute([[v]]);by[typ].setdefault(lib,[]).append(v)
  for t,g in by.items():total[tag].setdefault(t,{})[k]=compute(list(g.values()))
(w/'stats.json').write_text(json.dumps(dict(total=total,per_item=stats,arms=ex),indent=1))
risk={n:{'over_2':bad(z),'same_elf':elf[n]['base']['sha256']==elf[n]['guarded']['sha256'],'same_text':elf[n]['base']['text_sha256']==elf[n]['guarded']['text_sha256'],'exe_info':{a:{'elf':elf[n][a]['sha256']} for a in ['base','guarded']},'stats':z} for n,z in stats['guarded/base'].items()};(w/'risk.json').write_text(json.dumps(risk,indent=1));print('risk',[(n,[round((v[0]-1)*100,2) for v in z['stats'].values()],z['same_elf'],z['same_text'])for n,z in risk.items() if z['over_2']]);print('aggregate',total['guarded/base'])
