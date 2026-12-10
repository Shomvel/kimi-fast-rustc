//! Pick an emission order after Wimmer has finished with its loop-contiguous RPO.

use kfrc_body::fx_hash::HashMap;

use crate::mir::{CondCode, MBlock, MInst};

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

// If no lanes matched, a vector scan often just advances to its next chunk.
// Keep this common outer-loop edge adjacent rather than falling through into
// a nested loop that verifies candidate lanes.
fn mask_zero_taken(b: &MBlock) -> Option<bool> {
    let mut ops = b.insts.as_slice();
    if let [prefix @ .., MInst::Jmp { .. }] = ops {
        ops = prefix;
    }
    let [
        prefix @ ..,
        MInst::CmpRI { lhs, imm: 0, .. },
        MInst::Jcc { cc, .. },
    ] = ops
    else {
        return None;
    };
    let taken = match cc {
        CondCode::E => true,
        CondCode::Ne => false,
        _ => return None,
    };
    let mut tested = *lhs;
    for inst in prefix.iter().rev() {
        match *inst {
            MInst::Mov { dst, src }
            | MInst::Mov32 { dst, src }
            | MInst::Movsx {
                dst,
                src,
                src_bits: 32,
            } if dst == tested => tested = src,
            MInst::Simd128Xmm {
                bitmask_dst: Some(dst),
                ..
            }
            | MInst::SimdWideXmm {
                bitmask_dst: Some(dst),
                is_512: false,
                ..
            } if dst == tested => return Some(taken),
            _ => return None,
        }
    }
    None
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
    // Sink only a loop diamond's equality arm when it calls and rejoins the
    // other successor: the usual len == capacity path of grow_one. Other
    // calls (including a hot loop body which happens to call) stay put.
    let mut slow: Vec<_> = blocks.iter().map(|b| b.is_cold || b.is_diverging).collect();
    if !kfrc_cfg_ir::PassEnv::get().is_disabled("call_sink") {
        for (x, b) in blocks.iter().enumerate().filter(|(_, b)| b.loop_depth != 0) {
            let cc = match &b.insts[..] {
                [.., MInst::Jcc { cc, .. }, MInst::Jmp { .. }] | [.., MInst::Jcc { cc, .. }] => *cc,
                _ => continue,
            };
            let [Some(ft), Some(taken)] = next(x) else {
                continue;
            };
            let (c, j) = match cc {
                CondCode::E => (taken, ft),
                CondCode::Ne => (ft, taken),
                _ => continue,
            };
            if c != 0
                && c != j
                && c != x
                && next(c) == [Some(j), None]
                && !slow[x]
                && !slow[j]
                && blocks[c].loop_depth == b.loop_depth
                && blocks[j].loop_depth == b.loop_depth
                && blocks[c]
                    .insts
                    .iter()
                    .any(|i| matches!(i, MInst::CallDirect { .. } | MInst::CallIndirect { .. }))
                && !blocks[c]
                    .insts
                    .iter()
                    .any(|i| matches!(i, MInst::Jcc { .. } | MInst::JumpTable { .. }))
            {
                slow[c] = true;
            }
        }
    }
    let mut order = Vec::with_capacity(n);
    let mut placed = vec![false; n];
    for seed in std::iter::once(0)
        .chain((1..n).filter(|&i| !slow[i]))
        .chain((1..n).filter(|&i| slow[i]))
    {
        if placed[seed] {
            continue;
        }
        let mut i = seed;
        loop {
            order.push(i);
            placed[i] = true;
            let [ft, other] = next(i);
            let latch = if let (Some(a), Some(b)) = (ft, other)
                && !slow[i]
                && blocks[i].loop_depth > 0
                && let Some(taken) = mask_zero_taken(&blocks[i])
                && !kfrc_cfg_ir::PassEnv::get().is_disabled("scan_latch")
            {
                let (zero, hit) = if taken { (b, a) } else { (a, b) };
                let is_latch = matches!(&blocks[zero].insts[..],
                    [MInst::Lea { dst, mem }, MInst::Jmp { .. }]
                        if *dst == mem.base && mem.index.is_none() && mem.disp != 0)
                    && matches!(next(zero), [Some(head), None] if head <= i
                    && (head == i || next(head).contains(&Some(i))))
                    && zero > i
                    && !placed[zero]
                    && !slow[zero]
                    && blocks[zero].loop_depth == blocks[i].loop_depth
                    && blocks[hit].loop_depth >= blocks[i].loop_depth;
                is_latch.then_some(zero)
            } else {
                None
            };
            let best = latch.or_else(|| {
                [other, ft]
                    .into_iter()
                    .flatten()
                    .filter(|&j| j > i && !placed[j] && slow[j] == slow[i])
                    .max_by_key(|&j| blocks[j].loop_depth)
            });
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
