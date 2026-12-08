use crate::allocator::RegAllocator;
use crate::ir::*;
use crate::post_edits::{after_invoking_call, block_edits};
use crate::reg::*;

/// Maps a slot width in 8-byte units (`1 | 2 | 4 | 8`) to its 4-bucket index (`0..4`).
#[inline]
pub(crate) fn bucket_of_units(units: u8) -> usize {
    match units {
        1 => 0,
        2 => 1,
        4 => 2,
        8 => 3,
        _ => unreachable!("unsupported spill slot width {units}"),
    }
}

/// Spill-slot coloring across 4 width buckets (`1u`, `2u`, `4u`, `8u`).
/// Renumbers the spill slots the final moves still use, without gaps, and
/// gives two slots of one width that are never needed at once the same
/// place in the frame.
pub(crate) fn color_spill_slots(f: &RaFunc, block_weight: &[u32], out: &mut RaOutput) {
    const MAX_CELLS: usize = 1024;
    const MAX_WORDS: usize = 1 << 17;
    const MAX_ROUNDS: usize = 16;
    let nslots = out.num_spill_slots as usize;
    if nslots == 0 {
        return;
    }
    // Slots still in use, by their first unit: 1, 2, 4, or 8 units.
    let mut width = vec![0u8; nslots];
    for e in &out.edits {
        for l in [e.from, e.to] {
            if let Loc::Stack(s) = l {
                let n = e.class.slot_units() as u8;
                let w = &mut width[s as usize];
                debug_assert!(*w == 0 || *w == n, "slot {s} used with two widths ({w} vs {n})");
                *w = (*w).max(n);
            }
        }
    }
    let cells: Vec<u32> = (0..nslots as u32).filter(|&s| width[s as usize] != 0).collect();
    let nc = cells.len();
    let mut cell_of = vec![NONE; nslots];
    for (c, &s) in cells.iter().enumerate() {
        cell_of[s as usize] = c as u32;
    }
    let bucket = |c: usize| bucket_of_units(width[cells[c] as usize]);
    let cell = |l: Loc| match l {
        Loc::Stack(s) => Some(cell_of[s as usize] as usize),
        _ => None,
    };
    let w = nc.div_ceil(64);
    let nb = f.blocks.len();
    let mut interfere = if nc > 1 && nc <= MAX_CELLS && nb * w <= MAX_WORDS {
        let ranges = block_edits(f, &out.edits);
        slot_interference(f, &out.edits, &ranges, nc, cell, MAX_ROUNDS)
    } else {
        None
    };
    // The place of every cell, in units of its width bucket.
    let mut place = vec![NONE; nc];
    let mut used = [0u32; 4];
    if let Some(interfere) = &mut interfere {
        place_slots(f, block_weight, &out.edits, interfere, &bucket, &cell, &mut place, &mut used);
    } else {
        for c in 0..nc {
            let u = &mut used[bucket(c)];
            place[c] = *u;
            *u += 1;
        }
    }
    let mut bucket_start = [0u32; 4];
    let mut cursor = 0u32;
    for b in 0..4 {
        if b >= 1 && used[b] != 0 {
            cursor = cursor.next_multiple_of(2);
        }
        bucket_start[b] = cursor;
        cursor += RegClass::BUCKET_UNITS[b] * used[b];
    }
    for e in &mut out.edits {
        for l in [&mut e.from, &mut e.to] {
            if let Some(c) = cell(*l) {
                let b = bucket(c);
                *l = Loc::Stack(bucket_start[b] + RegClass::BUCKET_UNITS[b] * place[c]);
            }
        }
    }
    out.edits.retain(|e| e.from != e.to);
    out.num_spill_slots = cursor;
    sort_spill_runs(&mut out.edits);
}

/// The slots (as `cell` numbers the `nc` of them) that interfere, as a
/// symmetric bit matrix. `None` when liveness did not settle in `rounds`.
pub(crate) fn slot_interference(f: &RaFunc, edits: &[Edit], ranges: &[(u32, u32)], nc: usize, cell: impl Fn(Loc) -> Option<usize>, rounds: usize) -> Option<Vec<u64>> {
    let nb = f.blocks.len();
    let w = nc.div_ceil(64);
    let set = |s: &mut [u64], c: usize| s[c / 64] |= 1 << (c % 64);
    let mut live_in = vec![0u64; nb * w];
    let mut defs = vec![0u64; nb * w];
    for b in 0..nb {
        let (u, d) = (&mut live_in[b * w..(b + 1) * w], &mut defs[b * w..(b + 1) * w]);
        let tail = after_invoking_call(f, b).unwrap_or(u32::MAX);
        for e in &edits[ranges[b].0 as usize..ranges[b].1 as usize] {
            if let Some(c) = cell(e.from)
                && d[c / 64] >> (c % 64) & 1 == 0
            {
                set(u, c);
            }
            // (A store after an invoking call is not made on the unwind edge.)
            if let Some(c) = cell(e.to)
                && e.gap < tail
            {
                set(d, c);
            }
        }
    }
    let mut settled = false;
    for _ in 0..rounds {
        let mut changed = false;
        for b in (0..nb).rev() {
            for k in 0..w {
                let live = f.block_succs(b).iter().fold(0, |l, &s| l | live_in[s as usize * w + k]);
                let v = live_in[b * w + k] | (live & !defs[b * w + k]);
                changed |= v != live_in[b * w + k];
                live_in[b * w + k] = v;
            }
        }
        if !changed {
            settled = true;
            break;
        }
    }
    if !settled {
        return None;
    }
    let mut interfere = vec![0u64; nc * w];
    let mut live = vec![0u64; w];
    for b in 0..nb {
        if ranges[b].0 == ranges[b].1 {
            continue;
        }
        live.fill(0);
        for &s in f.block_succs(b) {
            for k in 0..w {
                live[k] |= live_in[s as usize * w + k];
            }
        }
        let tail = after_invoking_call(f, b).unwrap_or(u32::MAX);
        for e in edits[ranges[b].0 as usize..ranges[b].1 as usize].iter().rev() {
            let from = cell(e.from);
            if let Some(c) = cell(e.to) {
                for k in 0..w {
                    let copied = from.filter(|s| s / 64 == k).map_or(0, |s| 1 << (s % 64));
                    interfere[c * w + k] |= live[k] & !copied;
                }
                if e.gap < tail {
                    live[c / 64] &= !(1 << (c % 64));
                }
            }
            if let Some(c) = from {
                set(&mut live, c);
            }
        }
    }
    for c in 0..nc {
        interfere[c * w + c / 64] &= !(1 << (c % 64));
        for k in 0..w {
            let mut bits = interfere[c * w + k];
            while bits != 0 {
                let d = 64 * k + bits.trailing_zeros() as usize;
                bits &= bits - 1;
                set(&mut interfere[d * w..(d + 1) * w], c);
            }
        }
    }
    Some(interfere)
}

/// Chooses the places of [`color_spill_slots`]: `place` per cell, `used`
/// per width how many there are.
#[allow(clippy::too_many_arguments)]
pub(crate) fn place_slots(
    f: &RaFunc,
    block_weight: &[u32],
    edits: &[Edit],
    interfere: &[u64],
    bucket: &impl Fn(usize) -> usize,
    cell: &impl Fn(Loc) -> Option<usize>,
    place: &mut [u32],
    used: &mut [u32; 4],
) {
    let nc = place.len();
    let w = nc.div_ceil(64);
    // How often each slot is moved, the slots moved together, and the
    // moves from slot to slot.
    let mut weight = vec![0u32; nc];
    let mut want: Vec<(u32, u32, u32)> = Vec::new();
    let mut copies: Vec<(usize, usize)> = Vec::new();
    let mut run: Vec<u32> = Vec::new();
    let mut b = 0;
    let mut k = 0;
    while k < edits.len() {
        let e = edits[k];
        while b + 1 < f.blocks.len() && e.gap >= f.blocks[b].inst_end {
            b += 1;
        }
        let at = block_weight.get(b).copied().unwrap_or(1);
        let n = spill_run(&edits[k..]);
        for e in &edits[k..k + n] {
            let (from, to) = (cell(e.from), cell(e.to));
            for c in [from, to].into_iter().flatten() {
                weight[c] = weight[c].saturating_add(at);
            }
            if let (Some(x), Some(y)) = (from, to)
                && bucket(x) == bucket(y)
            {
                copies.push((x, y));
            }
        }
        if n > 1 {
            // Two by two, starting with the neighbours there are.
            run.clear();
            let one = |e: &Edit| cell(e.from).or(cell(e.to)).unwrap() as u32;
            let slot = |e: &Edit| match (e.from, e.to) {
                (Loc::Stack(s), _) | (_, Loc::Stack(s)) => s,
                _ => NONE,
            };
            let mut i = k;
            while i < k + n {
                if i + 1 < k + n && slot(&edits[i]).abs_diff(slot(&edits[i + 1])) == 1 {
                    let (x, y) = (one(&edits[i]), one(&edits[i + 1]));
                    want.push((x.min(y), x.max(y), at));
                    i += 2;
                } else {
                    run.push(one(&edits[i]));
                    i += 1;
                }
            }
            for p in run.as_chunks::<2>().0.iter().filter(|p| p[0] != p[1]) {
                want.push((p[0].min(p[1]), p[0].max(p[1]), at));
            }
        }
        k += n;
    }
    copies.sort_unstable();
    copies.dedup();
    copies.truncate(256);
    want.sort_unstable();
    want.dedup_by(|x, y| {
        let same = (x.0, x.1) == (y.0, y.1);
        if same {
            y.2 = y.2.saturating_add(x.2);
        }
        same
    });
    want.sort_unstable_by(|x, y| y.2.cmp(&x.2).then(x.cmp(y)));

    // Per cell, the places its neighbours took.
    let mut blocked = vec![0u64; nc * w];
    let free = |c: usize, at: u32, blocked: &[u64]| blocked[c * w + at as usize / 64] >> (at % 64) & 1 == 0;
    let mut todo: Vec<usize> = Vec::new();
    let mut put = |c: usize, at: u32, place: &mut [u32], used: &mut [u32; 4], blocked: &mut [u64]| {
        let cb = bucket(c);
        let u = &mut used[cb];
        *u = (*u).max(at + 1);
        todo.push(c);
        while let Some(c) = todo.pop() {
            if place[c] != NONE || !free(c, at, blocked) {
                continue;
            }
            place[c] = at;
            for k in 0..w {
                let mut bits = interfere[c * w + k];
                while bits != 0 {
                    let d = 64 * k + bits.trailing_zeros() as usize;
                    bits &= bits - 1;
                    if bucket(d) == cb {
                        blocked[d * w + at as usize / 64] |= 1 << (at % 64);
                    }
                }
            }
            // A slot it is moved to or from (within the same width bucket) goes to the same place.
            for &(x, y) in &copies {
                if x == c || y == c {
                    let other = x ^ y ^ c;
                    if bucket(other) == cb {
                        todo.push(other);
                    }
                }
            }
        }
    };
    for &(x, y, _) in &want {
        let (x, y) = (x as usize, y as usize);
        debug_assert!(bucket(x) == 0 && bucket(y) == 0, "want pairing is bucket 0 (8B) only");
        match (place[x], place[y]) {
            (NONE, NONE) => {
                let n = used[0];
                // (The place at `n` is new: free for anything.)
                let found = (0..n).find_map(|p| {
                    let fits = |a: usize, b: usize| free(a, p, &blocked) && (p + 1 == n || free(b, p + 1, &blocked));
                    if fits(x, y) {
                        Some((p, p + 1))
                    } else if fits(y, x) {
                        Some((p + 1, p))
                    } else {
                        None
                    }
                });
                let (px, py) = found.unwrap_or((n, n + 1));
                put(x, px, place, used, &mut blocked);
                if place[y] == NONE && (py >= n || free(y, py, &blocked)) {
                    put(y, py, place, used, &mut blocked);
                }
            }
            (NONE, p) | (p, NONE) => {
                let c = if place[x] == NONE { x } else { y };
                let at = [Some(p + 1), p.checked_sub(1)].into_iter().flatten().find(|&q| q >= used[0] || free(c, q, &blocked));
                if let Some(q) = at {
                    put(c, q, place, used, &mut blocked);
                }
            }
            _ => {}
        }
    }
    let mut order: Vec<usize> = (0..nc).collect();
    order.sort_by_key(|&c| std::cmp::Reverse(weight[c]));
    for c in order {
        if place[c] != NONE {
            continue;
        }
        let n = used[bucket(c)];
        let at = (0..n).find(|&p| free(c, p, &blocked)).unwrap_or(n);
        put(c, at, place, used, &mut blocked);
    }
}

/// How many of the first `edits` are 8-byte stores of one bank, or 8-byte
/// reloads of one bank, in one gap (1 for anything else).
pub(crate) fn spill_run(edits: &[Edit]) -> usize {
    let kind = |e: &Edit| match (e.from, e.to) {
        _ if e.class.slot_units() != 1 => None,
        (Loc::Reg(_), Loc::Stack(_)) => Some((e.gap, true, e.class.bank())),
        (Loc::Stack(_), Loc::Reg(_)) => Some((e.gap, false, e.class.bank())),
        _ => None,
    };
    let Some(first) = edits.first().and_then(kind) else { return 1 };
    edits.iter().take_while(|e| kind(e) == Some(first)).count()
}

/// Puts consecutive stores, and consecutive reloads, in slot order (see
/// [`order_spill_moves`]). Moves of one kind do not read what others of it
/// write; only two to one place keep their order.
pub(crate) fn sort_spill_runs(edits: &mut [Edit]) {
    let mut k = 0;
    while k < edits.len() {
        let n = spill_run(&edits[k..]);
        let run = &mut edits[k..k + n];
        k += n;
        if n < 2 || (1..n).any(|i| run[..i].iter().any(|e| e.to == run[i].to)) {
            continue;
        }
        run.sort_by_key(|e| match (e.from, e.to) {
            (Loc::Stack(s), _) | (_, Loc::Stack(s)) => s,
            _ => NONE,
        });
    }
}


impl RegAllocator {
    /// Do the live ranges of two vregs intersect? (Taken to when there are
    /// too many pieces to look at.)
    pub(crate) fn vregs_interfere(&self, x: u32, y: u32) -> bool {
        let kx = &self.child_order[self.child_start[x as usize] as usize..self.child_start[x as usize + 1] as usize];
        let ky = &self.child_order[self.child_start[y as usize] as usize..self.child_start[y as usize + 1] as usize];
        if kx.len() * ky.len() > 256 {
            return true;
        }
        kx.iter().any(|&a| ky.iter().any(|&b| next_intersection(&self.intervals[a as usize].ranges, &self.intervals[b as usize].ranges, 0).is_some()))
    }

    /// Gives a spilled block parameter and its spilled arguments one spill
    /// slot when their live ranges allow it (no vreg of one slot is live
    /// together with one of the other): the move on the edge is then no
    /// move, instead of a load and a store per turn of a loop for a value
    /// that only waits in memory.
    pub(crate) fn share_slots(&mut self, f: &RaFunc) {
        let mut members: Vec<Vec<u32>> = Vec::new();
        for p in 0..f.blocks.len() {
            let pb = &f.blocks[p];
            if pb.arg_len == 0 {
                continue;
            }
            let s = f.succs[pb.succ_start as usize];
            for (&a, &par) in f.block_args(p).iter().zip(f.block_params(s as usize)) {
                let (sa, sp) = (self.spill_slot[a.index()], self.spill_slot[par.index()]);
                if sa == NONE || sp == NONE || sa == sp || f.vreg_class[a.index()].slot_units() != f.vreg_class[par.index()].slot_units() {
                    continue;
                }
                if members.is_empty() {
                    members.resize(self.num_slots as usize, Vec::new());
                    for (v, &sl) in self.spill_slot.iter().enumerate() {
                        if sl != NONE {
                            members[sl as usize].push(v as u32);
                        }
                    }
                }
                let (ma, mp) = (&members[sa as usize], &members[sp as usize]);
                if ma.len() * mp.len() > 16 || ma.iter().any(|&x| mp.iter().any(|&y| self.vregs_interfere(x, y))) {
                    continue;
                }
                let moved = std::mem::take(&mut members[sa as usize]);
                for &x in &moved {
                    self.spill_slot[x as usize] = sp;
                }
                members[sp as usize].extend(moved);
            }
        }
    }


    /// Renumbers the 8-byte spill slots so that two slots reloaded together
    /// (or stored together) are neighbours, which `order_spill_moves` then
    /// puts side by side: one `ldp` / `stp` where the ISA has them. Slots
    /// are numbered as values happen to be spilled; which ones are read
    /// together is only known here. The reloads of each gap are taken two
    /// by two in slot order, the stores likewise; the pairs wanted most
    /// often get two neighbouring units. 16-byte slots stay where they are.
    pub(crate) fn pair_slots(&mut self) {
        let n = self.num_slots as usize;
        if n < 3 {
            return;
        }
        let mut want: Vec<(u32, u32)> = Vec::new();
        let mut wide: Vec<(u32, u32)> = Vec::new();
        let mut group: Vec<(u8, u32)> = Vec::new();
        let mut k = 0;
        while k < self.raw_edits.len() {
            let (gap, phase) = (self.raw_edits[k].0, self.raw_edits[k].1);
            group.clear();
            while k < self.raw_edits.len() && self.raw_edits[k].0 == gap && self.raw_edits[k].1 == phase {
                let (_, _, from, to, class) = self.raw_edits[k];
                k += 1;
                if class.slot_units() > 1 {
                    let units = class.slot_units();
                    for l in [from, to] {
                        if let Loc::Stack(s) = l {
                            wide.push((s, units));
                        }
                    }
                    continue;
                }
                match (from, to) {
                    (Loc::Stack(s), Loc::Reg(_)) => group.push((class.bank() as u8, s)),
                    (Loc::Reg(_), Loc::Stack(s)) => group.push((2 + class.bank() as u8, s)),
                    _ => {}
                }
            }
            if group.len() < 2 {
                continue;
            }
            group.sort_unstable();
            group.dedup();
            let mut i = 0;
            while i + 1 < group.len() {
                if group[i].0 == group[i + 1].0 {
                    want.push((group[i].1, group[i + 1].1));
                    i += 2;
                } else {
                    i += 1;
                }
            }
        }
        if want.iter().all(|&(a, b)| a + 1 == b) {
            return;
        }
        // Most wanted first.
        want.sort_unstable();
        let mut counted: Vec<(u32, u32, u32)> = Vec::new();
        for &(a, b) in &want {
            match counted.last_mut() {
                Some(c) if c.1 == a && c.2 == b => c.0 += 1,
                _ => counted.push((1, a, b)),
            }
        }
        counted.sort_unstable_by(|x, y| y.0.cmp(&x.0).then(x.cmp(y)));
        let mut mate = vec![NONE; n];
        for &(_, a, b) in &counted {
            if mate[a as usize] == NONE && mate[b as usize] == NONE {
                mate[a as usize] = b;
                mate[b as usize] = a;
            }
        }
        // The units that are not part of a multi-unit vector slot, in order, are
        // given to the 8-byte slots: each with its mate right after it.
        let mut new = vec![NONE; n];
        for &(s, units) in &wide {
            for u in s..s + units {
                if (u as usize) < n {
                    new[u as usize] = u;
                }
            }
        }
        let cells: Vec<u32> = (0..n as u32).filter(|&u| new[u as usize] == NONE).collect();
        let mut next = 0;
        for a in 0..n {
            if new[a] != NONE {
                continue;
            }
            new[a] = cells[next];
            next += 1;
            let b = mate[a];
            if b != NONE && new[b as usize] == NONE {
                new[b as usize] = cells[next];
                next += 1;
            }
        }
        for e in &mut self.raw_edits {
            if e.4.slot_units() > 1 {
                continue;
            }
            for l in [&mut e.2, &mut e.3] {
                if let Loc::Stack(s) = l {
                    *s = new[*s as usize];
                }
            }
        }
    }

}
