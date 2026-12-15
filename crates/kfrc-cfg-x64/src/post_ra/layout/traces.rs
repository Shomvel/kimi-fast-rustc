//! After critical edge splitting, a numerically backwards jump can be
//! the middle of an unrolled scan. Follow the actual cycle from its entry
//! rather than using instruction numbers to identify the latch.
use super::{MBlock, MInst};

const LIMIT: usize = 12;
type Next = [Option<usize>; 2];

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
            return (k >= 2 && exits >= 2).then_some(k + 1);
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
