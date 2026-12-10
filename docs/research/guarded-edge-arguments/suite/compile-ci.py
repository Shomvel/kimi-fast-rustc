import json,statistics as s,random
from pathlib import Path
h=Path(__file__).resolve().parent;d=json.loads((h/'top20-baseguarded.json').read_text());primary=json.loads((h/'results/build_formal_guarded.json').read_text())
def calc(groups):
 gm=lambda z:s.geometric_mean(s.median(v) for v in z);rng=random.Random(1210);q=s.quantiles([gm([rng.choices(v,k=len(v)) for v in groups]) for _ in range(4000)],n=40);return [100*(x-1) for x in (gm(groups),q[0],q[-1])]
def comp(x):return x['lib_compile_ns']+x['drv_compile_ns']
g=[[z['guarded']['ns']/z['base']['ns'] for z in rows] for rows in d.values()];t={a:sum(v[0][a]['text'] for v in d.values()) for a in ['base','guarded']};pg=[[comp(x)/comp(y) for x,y in zip(z['guarded'],z['base'])] for z in primary.values()]
j={'text':t,'aggregate_text_pct':100*(t['guarded']/t['base']-1),'top20_compile':calc(g),'primary_compile':calc(pg),'top20_pairs':len(g[0]),'primary_pairs':len(pg[0]),'per_crate':{n:{'text':{a:rows[0][a]['text'] for a in ['base','guarded']},'compile_pct':calc([v])} for (n,rows),v in zip(d.items(),g)}}
(h/'compile.json').write_text(json.dumps(j,indent=1));print({k:v for k,v in j.items() if k!='per_crate'})
