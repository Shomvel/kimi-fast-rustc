import hashlib,json,random,statistics as s
from pathlib import Path
here=Path(__file__).resolve().parent;r=here/'results/actual'
read=lambda f:json.loads((r/f).read_text())
raw={'wall_ns':read('wall.json'),'cycles':read('pmu.json'),'instructions':read('pmu.json')};elf=read('elf.json');assert len(elf)==31 and all(len(z)==31 for z in raw.values())
obs={}
def summarize(groups,grouped):
 fix=[list(z) for z in groups.values()]
 def agg(x):return s.geometric_mean(s.geometric_mean(s.median(v) for v in comp) for comp in x)
 rng=random.Random(1210);val=agg(fix);q=s.quantiles([agg([[rng.choices(v,k=len(v)) for v in comp] for comp in fix]) for _ in range(4000)],n=40)
 return [val,q[0],q[-1]]
def item(v):
 rng=random.Random(1210);q=s.quantiles([s.median(rng.choices(v,k=len(v))) for _ in range(4000)],n=40)
 return [s.median(v),q[0],q[-1]]
def fmt(x,percent=True):
 return (f'{(x[0]-1)*100:+.2f}% [{(x[1]-1)*100:+.2f}, {(x[2]-1)*100:+.2f}]' if percent else f'{x[0]:.4f}× [{x[1]:.4f}, {x[2]:.4f}]')
stats={};agg={}
for cmp,aa,bb in [('main_vs_previous','main','base'),('main_vs_llvm','main','llvm'),('previous_vs_llvm','base','llvm')]:
 st=stats[cmp]={};out=agg[cmp]={}
 for k,src in raw.items():
  groups={'primary':{},'holdout':{}}
  for n,rows in src.items():
   assert len(rows)==18 and all(set(r)=={'main','base','llvm'} for r in rows)
   typ,lib,*_=n.split(':');v=[z[aa][k]/z[bb][k] for z in rows];st.setdefault(n,{})[k]=item(v);groups[typ].setdefault(lib,[]).append(v)
  for typ,g in groups.items():out.setdefault(typ,{})[k]=summarize(g,True)
p=here/'stats.json';p.write_text(json.dumps({'ratios':agg,'workloads':stats},indent=1))
threshold=[n for n,z in stats['main_vs_previous'].items() if any(v[0]>1.02 for v in z.values())]
lines=['# KFRC main 1aa23ed vs previous main and LLVM','','Same-VM direct three-arm measurement of c3fa460f44e682baa7b91e2cd18a6311d74d5cc8 (previous main), 1aa23ed7ef7246b90ddef748eb9274a5d7d63839 (new main, exact Git tree shared with #50 head 88eb3f4), and rustc 1.94.1 LLVM 21.1.8. No patches on top of new main. In each phase each workload sees 18 matched triples; all six arm orders occur three times, shuffled. Fixed CPU 2; same executable path, atomically hard-linked to the original inode. Extra profiling, compilation and PMU counting were separate from wall timing; profiler is excluded from these measurements. Median of ratios per workload, geometric mean over workloads within each library then over libraries. Brackets are paired 95% bootstrap intervals (seed 1210, 4,000 resamples; no multiplicity correction). Ratios vs LLVM are absolute ratios, not changes vs previous main.','','| Suite / comparator | Wall | Cycles | Retired instructions |','|---|---:|---:|---:|']
for typ in ('primary','holdout'):
 for cmp in stats:
  z=agg[cmp][typ];lines.append('|'+typ+' / '+cmp+'|'+'|'.join(fmt(z[k],cmp=='main_vs_previous') for k in raw)+'|')
lines+=['','15 original primary drivers compile both library and driver with their designated backend. 5 held libraries use the selected backend for the library and LLVM for the driver; all 16 workloads and 1,403 corpus lines match LLVM. Primary wall is process wall; held wall is checked internal driver time. PMU measures whole process on both suites. All 15 pinned primary driver checksums match. The separate native 100,324-case checked arithmetic and 217-line wide integer oracles match LLVM.','','| Workload | Main/prev wall | Main/prev cycles | Main/prev instructions | Main/LLVM wall | Main/LLVM cycles | Main/LLVM instructions |','|---|---:|---:|---:|---:|---:|---:|']
for n,z in stats['main_vs_previous'].items():
 lines.append('|'+n+'|'+'|'.join([*(fmt(z[k]) for k in raw),*(fmt(stats['main_vs_llvm'][n][k],False) for k in raw)])+'|')
lines+=['','All main-versus-previous point estimates exceeding +2% on any metric: '+(', '.join(threshold) or 'none')+'.']
if (r/'retest.json').exists():
 rt=read('retest.json');assert set(rt)==set(threshold)
 lines+=['','| Flagged workload: independent 48-pair repeat | Wall | Cycles | Retired instructions |','|---|---:|---:|---:|']
 for n,v in rt.items():lines.append('|'+n+'|'+'|'.join(fmt([1+q/100 for q in v['stats']['combined48'][k]]) for k in raw)+'|')
lines+=['','The raw measurements, checksums, text and executable fingerprints are in [results/actual](results/actual). To recompute run `python3 describe.py`.']
(here/'report.md').write_text('\n'.join(lines)+'\n')
print('\n'.join(lines[5:12]));print('flagged',threshold)
