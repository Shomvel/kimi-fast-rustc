import json,statistics as s,random
from pathlib import Path
here=Path(__file__).resolve().parent
d=json.loads((here/'top20-basemain.json').read_text());assert len(d)==20
counts={a:sum(rows[0][a]['text'] for rows in d.values()) for a in ('main','base')}
r=[]
for n,rows in d.items():
 assert len(rows)==5 and all(len({z[a]['text'] for z in rows})==1 for a in ('main','base'))
 r.append([z['main']['ns']/z['base']['ns'] for z in rows])
rng=random.Random(1210);ds=[]
def gm(groups):return s.geometric_mean(s.median(v) for v in groups)
for _ in range(4000):ds.append(gm([rng.choices(z,k=len(z)) for z in r]))
q=s.quantiles(ds,n=40);ci=[100*(x-1) for x in (gm(r),q[0],q[-1])]
st={'base':'c3fa460f44e682baa7b91e2cd18a6311d74d5cc8','main':'1aa23ed7ef7246b90ddef748eb9274a5d7d63839','paired_per_library':5,'sum_text':counts,'sum_text_pct':100*(counts['main']/counts['base']-1),'compile_pct':ci};(here/'top20.json').write_text(json.dumps(st,indent=1))
lines=['# Top20 library compilation and size','','Five alternating same-VM pairs per crate, independent of runtime measurement. Each arm compiles the source using the same input libraries and host macros. Runtime includes rustc process wall clock and excludes shell setup. Size = summed executable object sections of the produced rlibs across 20 crates, zero-size entries included. Time = per-crate paired ratio median then equal-weight geometric mean, paired bootstrap CI.','',f"Library text bytes: {counts['base']:,} → {counts['main']:,} ({st['sum_text_pct']:+.3f}%). Compile time {ci[0]:+.2f}% [{ci[1]:+.2f}, {ci[2]:+.2f}].",'','| Library | Previous text | Main text | Compile time change |','|---|---:|---:|---:|']
for (n,rows),z in zip(d.items(),r):lines.append(f"|{n}|{rows[0]['base']['text']}|{rows[0]['main']['text']}|{(s.median(z)-1)*100:+.2f}%|")
(here/'top20.md').write_text('\n'.join(lines)+'\n');print(lines[4])
