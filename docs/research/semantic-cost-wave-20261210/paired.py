"""Summarize paired runtime observations, keeping the set of workloads fixed."""
import argparse
import json
import random
from pathlib import Path
from statistics import geometric_mean, median, quantiles

def aggregate(groups):
    return geometric_mean(geometric_mean(median(v) for v in modes) for modes in groups)

def summarize(data, key, base, arm, holdout):
    groups = []
    for entry in data.values():
        modes = entry.values() if holdout else [entry]
        groups.append([[row[arm][key] / row[base][key] for row in mode] for mode in modes])
    rng = random.Random(1210)
    observed = aggregate(groups)
    boot = [aggregate([[rng.choices(v, k=len(v)) for v in modes] for modes in groups])
            for _ in range(4000)]
    q = quantiles(boot, n=40)
    return tuple(round((v - 1) * 100, 3) for v in (observed, q[0], q[-1]))

if __name__ == '__main__':
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument('input', type=Path)
    cli.add_argument('key', choices=['wall_ns', 'elapsed_ns', 'cycles', 'instructions'])
    cli.add_argument('arm')
    cli.add_argument('--base', default='base')
    cli.add_argument('--holdout', action='store_true')
    args = cli.parse_args()
    print('percent difference, paired bootstrap 95% interval:',
          summarize(json.loads(args.input.read_text()), args.key, args.base, args.arm, args.holdout))
