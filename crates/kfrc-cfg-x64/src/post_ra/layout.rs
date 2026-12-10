//! Pick an emission order after Wimmer has finished with its loop-contiguous RPO.

use kfrc_body::fx_hash::HashMap;

use crate::mir::{MBlock, MInst};

fn falls_through(b: &MBlock) -> bool {
    !b.is_diverging
        && !matches!(
            b.insts.last(),
            Some(
                MInst::Jmp { .. }
                    | MInst::Ret { .. }
                    | MInst::Trap
                    | MInst::TailCallDirect { .. }
                    | MInst::JumpTable { .. }
            )
        )
}

/// Follow the hottest outgoing edge to build a fallthrough chain. Prefer the
/// existing fallthrough on ties; a back edge never starts a new chain.
pub(super) fn place(blocks: &mut Vec<MBlock>) {
    let n = blocks.len();
    if n < 3 || !blocks.iter().any(|b| b.loop_depth != 0 || b.is_cold) {
        return;
    }
    let labels: HashMap<_, _> = blocks
        .iter()
        .enumerate()
        .map(|(i, b)| (b.label, i))
        .collect();
    let next = |i: usize| {
        let mut options = [None; 2];
        let insts = &blocks[i].insts[..];
        match insts {
            [
                ..,
                MInst::Jcc { target: taken, .. },
                MInst::Jmp { target: otherwise },
            ] => options = [labels.get(otherwise).copied(), labels.get(taken).copied()],
            [.., MInst::Jmp { target }] => options[0] = labels.get(target).copied(),
            _ if falls_through(&blocks[i]) => {
                options[0] = (i + 1 < n).then_some(i + 1);
                if let Some(MInst::Jcc { target, .. }) = insts.last() {
                    options[1] = labels.get(target).copied();
                }
            }
            _ => {}
        }
        options
    };
    let mut order = Vec::with_capacity(n);
    let mut placed = vec![false; n];
    for seed in std::iter::once(0)
        .chain((1..n).filter(|&i| !blocks[i].is_cold))
        .chain((1..n).filter(|&i| blocks[i].is_cold))
    {
        if placed[seed] {
            continue;
        }
        let mut i = seed;
        loop {
            order.push(i);
            placed[i] = true;
            let [ft, other] = next(i);
            let best = [other, ft]
                .into_iter()
                .flatten()
                .filter(|&j| j > i && !placed[j] && blocks[j].is_cold == blocks[i].is_cold)
                .max_by_key(|&j| blocks[j].loop_depth);
            match best {
                Some(j) => i = j,
                None => break,
            }
        }
    }
    if order.iter().copied().eq(0..n) {
        return;
    }

    // Preserve every implicit edge broken by placement. The ordinary final
    // branch fold can now invert Jcc/Jmp pairs against the new successor.
    for (at, &i) in order.iter().enumerate() {
        if falls_through(&blocks[i]) && i + 1 < n && order.get(at + 1) != Some(&(i + 1)) {
            let target = blocks[i + 1].label;
            blocks[i].insts.push(MInst::Jmp { target });
        }
    }
    let mut pool: Vec<_> = blocks.drain(..).map(Some).collect();
    blocks.extend(order.into_iter().map(|i| pool[i].take().unwrap()));
}
