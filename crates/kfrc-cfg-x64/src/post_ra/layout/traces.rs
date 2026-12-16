//! After critical edge splitting, a numerically backwards jump can be
//! the middle of an unrolled scan. Follow the actual cycle from its entry
//! rather than using instruction numbers to identify the latch.
use super::{MBlock, MInst};
use crate::mir::CondCode;

const LIMIT: usize = 12;
type Next = [Option<usize>; 2];

// The low half of a wide product is compared with a positive imm32.
// In rejection sampling this excludes at most a 2^-33 fraction of the
// word space. Prefer accepting the sample to entering the retry loop.
fn cutoff(b: &MBlock) -> Option<(i32, bool)> {
    let mut ops = b.insts.as_slice();
    if let [prefix @ .., MInst::Jmp { .. }] = ops {
        ops = prefix;
    }
    match ops {
        [
            ..,
            MInst::MulWide {
                dst_lo,
                signed: false,
                ..
            },
            MInst::CmpRI {
                lhs,
                imm,
                is_32: false,
            },
            MInst::Jcc { cc, .. },
        ] if dst_lo == lhs && *imm > 0 => match cc {
            CondCode::B => Some((*imm, false)),
            CondCode::Ae => Some((*imm, true)),
            _ => None,
        },
        _ => None,
    }
}

pub(super) fn prefer_product_exit(
    blocks: &[MBlock],
    slow: &[bool],
    next: &impl Fn(usize) -> Next,
    order: &mut [usize],
) {
    for pos in 0..order.len() {
        let src = order[pos];
        let depth = blocks[src].loop_depth;
        if depth == 0 || slow[src] {
            continue;
        }
        let Some((bound, taken)) = cutoff(&blocks[src]) else {
            continue;
        };
        let Some(join) = next(src)[usize::from(taken)] else {
            continue;
        };
        // Only move a closed outer-loop continuation across a nearby
        // retry that tests the same threshold. Do not split another trace.
        if slow[join]
            || blocks[join].loop_depth != depth
            || !matches!(blocks[join].insts.last(), Some(MInst::Jmp { .. }))
        {
            continue;
        }
        let tail = &mut order[pos + 1..];
        let Some(n) = tail.iter().take(LIMIT).position(|&b| b == join) else {
            continue;
        };
        if tail[..n].iter().any(|&b| {
            blocks[b].loop_depth > depth && cutoff(&blocks[b]).is_some_and(|(k, _)| k == bound)
        }) {
            tail[..=n].rotate_right(1);
        }
    }
}

fn trace(
    blocks: &[MBlock],
    slow: &[bool],
    next: &impl Fn(usize) -> Next,
    head: usize,
    path: &mut [usize; LIMIT],
) -> Option<usize> {
    let depth = blocks[head].loop_depth;
    let mut i = head;
    let mut exits = 0;
    let mut instructions = 0;
    let mut indexed_steps = 0;
    for k in 0..LIMIT {
        if i == 0 || slow[i] || blocks[i].loop_depth != depth || path[..k].contains(&i) {
            return None;
        }
        let insts = &blocks[i].insts;
        instructions += insts.len();
        if instructions > 96
            || insts.iter().any(|op| {
                matches!(
                    op,
                    MInst::CallDirect { .. } | MInst::CallIndirect { .. } | MInst::JumpTable { .. }
                )
            })
        {
            return None;
        }
        // Repeated indexed reads distinguish an unrolled scan from a
        // retry loop, where the most likely path exits on the first try.
        if indexed_steps < 2
            && insts.iter().any(|op| {
                matches!(op, MInst::Load { mem, .. } | MInst::LoadSx { mem, .. }
                if mem.index.is_some())
            })
        {
            indexed_steps += 1;
        }
        path[k] = i;
        let mut continuation = None;
        for dst in next(i).into_iter().flatten() {
            // An edge split to place parallel copies may inherit the
            // source's depth. Its only possible continuation is the exit.
            let split_exit = blocks[dst].loop_depth == depth
                && blocks[dst].insts.len() <= 4
                && blocks[dst].insts.iter().all(|op| {
                    matches!(
                        op,
                        MInst::Mov { .. }
                            | MInst::Mov32 { .. }
                            | MInst::MovImm { .. }
                            | MInst::Lea { .. }
                            | MInst::Jmp { .. }
                    )
                })
                && matches!(next(dst), [Some(out), None] if blocks[out].loop_depth < depth);
            if slow[dst] || blocks[dst].loop_depth < depth || split_exit {
                exits += 1;
            } else if continuation.replace(dst).is_some() {
                // Two local successors could form a loop diamond.
                return None;
            }
        }
        i = continuation?;
        if i == head {
            return (k >= 2 && exits >= 2 && indexed_steps >= 2).then_some(k + 1);
        }
    }
    None
}

pub(super) fn compact(
    blocks: &[MBlock],
    slow: &[bool],
    next: &impl Fn(usize) -> Next,
    order: &mut [usize],
) {
    if blocks.len() < 5 || !blocks.iter().any(|b| b.loop_depth > 0) {
        return;
    }
    let mut path = [0; LIMIT];
    let mut chains = Vec::new();
    for (pre, b) in blocks.iter().enumerate() {
        for head in next(pre).into_iter().flatten() {
            if blocks[head].loop_depth <= b.loop_depth {
                continue;
            }
            let Some(len) = trace(blocks, slow, next, head, &mut path) else {
                continue;
            };
            if chains.is_empty() {
                chains.resize(blocks.len(), None);
            }
            if path[..len].iter().any(|&v| chains[v].is_some()) {
                continue;
            }
            for k in 0..len {
                chains[path[k]] = Some((head, path[..len].get(k + 1).copied()));
            }
        }
    }
    if chains.is_empty() {
        return;
    }
    // Emit each trace at its header's chosen position. The caller makes
    // broken fallthroughs explicit before moving any blocks.
    let mut out = Vec::with_capacity(order.len());
    for &i in order.iter() {
        match chains[i] {
            None => out.push(i),
            Some((head, _)) if i == head => {
                let mut current = Some(i);
                while let Some(v) = current {
                    out.push(v);
                    current = chains[v].unwrap().1;
                }
            }
            _ => {}
        }
    }
    order.copy_from_slice(&out);
}

#[test]
fn a_retry_cycle_with_one_lookup_keeps_its_existing_layout() {
    use crate::mir::{MemOp, PReg, Reg};
    let next = |i| match i {
        0 => [Some(1), None],
        1 | 2 => [Some(i + 1), Some(4)],
        3 => [Some(1), None],
        _ => [None, None],
    };
    let mut blocks: Vec<_> = (0..5)
        .map(|i| MBlock {
            label: i,
            loop_depth: u16::from((1..=3).contains(&i)),
            is_cold: false,
            is_diverging: false,
            insts: Vec::new(),
        })
        .collect();
    let r = Reg::Phys(PReg::Rax);
    let load = MInst::Load {
        dst: r,
        mem: MemOp {
            base: Reg::Phys(PReg::Rdi),
            index: Some((r, 1)),
            disp: 0,
        },
        bytes: 1,
    };
    for i in [1, 1, 2] {
        let mut order = [0, 1, 4, 2, 3];
        compact(&blocks, &[false; 5], &next, &mut order);
        assert_eq!(order, [0, 1, 4, 2, 3]);
        blocks[i].insts.push(load.clone());
    }
    let mut order = [0, 1, 4, 2, 3];
    compact(&blocks, &[false; 5], &next, &mut order);
    assert_eq!(order, [0, 1, 2, 3, 4]);
}
