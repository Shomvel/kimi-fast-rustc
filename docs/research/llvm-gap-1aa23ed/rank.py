"""Rank remaining cycle gaps and show instruction counts for the same drivers."""
import json
import math
from pathlib import Path

root = Path(__file__).resolve().parent
stats = json.loads((root / 'stats.json').read_text())
ratios = stats['workloads']['main_vs_llvm']
items = sorted(
    ((name.removeprefix('primary:'), row['cycles'][0], row['instructions'][0])
     for name, row in ratios.items() if name.startswith('primary:')),
    key=lambda item: -item[1],
)
assert len(items) == 15
log_gap = sum(math.log(cycles) for _, cycles, _ in items)
print('| Driver | KFRC / LLVM cycles | KFRC / LLVM retired instructions | Share of net cycle gap¹ |')
print('|---|---:|---:|---:|')
for name, cycles, instructions in items:
    share = math.log(cycles) / log_gap
    print(f'| {name} | {cycles:.3f}× | {instructions:.3f}× | {share:.1%} |')
top_gap = sum(math.log(c) for _, c, _ in items[:3])
print('\n¹ The primary headline weights each driver equally in log space. '
      'Drivers faster than LLVM therefore offset some of the net gap. '
      f'Bringing just the largest three ratios to parity, holding all others fixed, '
      f'would move the suite from {math.exp(log_gap/len(items)):.4f}× to '
      f'{math.exp((log_gap-top_gap)/len(items)):.4f}× LLVM. This is a '
      'counterfactual, not an attribution to any compiler pass.')
