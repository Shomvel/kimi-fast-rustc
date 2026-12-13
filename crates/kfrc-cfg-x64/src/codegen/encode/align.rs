//! Plan hot loop header alignment padding. When `respect_rel8_slack` is false,
//! headers receive full target alignment and any crossing `rel8` branch that overflows
//! is automatically relaxed to `rel32` by the encoder driver; `respect_rel8_slack = true`
//! provides a bounded convergence fallback.
use super::{EncodeCtx, MInst};
use kfrc_body::fx_hash::HashMap;

pub(super) fn plan(
    ctx: &EncodeCtx<'_>,
    max_align: usize,
    respect_rel8_slack: bool,
) -> Option<Vec<u8>> {
    let blocks = &ctx.mfunc.blocks;
    // Explicit assembly alignment is position dependent. Re-encoding with
    // inserted padding could change its own padding and thus the slack.
    if blocks.iter().any(|b| {
        b.insts
            .iter()
            .any(|i| matches!(i, MInst::InlineAsm { align: 2.., .. }))
    }) {
        return None;
    }
    let indices: HashMap<_, _> = blocks
        .iter()
        .enumerate()
        .map(|(i, b)| (b.label, i))
        .collect();
    let offsets: Vec<_> = blocks.iter().map(|b| ctx.label_offsets[&b.label]).collect();
    let mut ends = vec![0usize; blocks.len()];
    for &(at, label, _, long) in &ctx.fixups {
        let Some(&i) = indices.get(&label) else {
            continue;
        };
        if i == 0 || offsets[i] > at || blocks[i].is_cold || blocks[i].loop_depth == 0 {
            continue;
        }
        let src = offsets.partition_point(|&off| off <= at) - 1;
        if !blocks[src].is_cold && blocks[src].loop_depth >= blocks[i].loop_depth {
            ends[i] = ends[i].max(at + if long { 4 } else { 1 });
        }
    }
    let mut headers: Vec<(usize, usize, usize, u8)> = Vec::new(); // block, offset, size, padding limit
    for (i, end) in ends.into_iter().enumerate().filter(|(_, e)| *e != 0) {
        let off = offsets[i];
        // An empty block at the same address must not split the labels.
        let first = offsets.partition_point(|&x| x < off);
        if let Some(last) = headers.last_mut()
            && last.1 == off
        {
            last.2 = last.2.max(end - off);
        } else {
            headers.push((first, off, end - off, 31));
        }
    }
    if headers.is_empty() {
        return None;
    }
    if respect_rel8_slack {
        for &(at, label, _, long) in &ctx.fixups {
            if long {
                continue;
            }
            let to = ctx.label_offsets[&label];
            let lo = headers.partition_point(|h| h.1 <= at.min(to));
            let hi = headers.partition_point(|h| h.1 <= at.max(to));
            if hi == lo {
                continue;
            }
            let disp = to as isize - (at as isize + 1);
            let slack = if to > at { 127 - disp } else { 128 + disp };
            let share = slack as usize / (hi - lo);
            // Each rel8 spans at most 128 distinct header addresses.
            for h in &mut headers[lo..hi] {
                h.3 = h.3.min(share as u8);
            }
        }
    }
    let mut pads = vec![0; blocks.len()];
    let mut added = 0;
    for (i, off, size, limit) in headers {
        let target = if size <= 32 { 32 } else { 16 };
        for alignment in [max_align.min(target), 16] {
            let pad = (off + added).wrapping_neg() & (alignment - 1);
            if pad <= usize::from(limit) {
                pads[i] = pad as u8;
                added += pad;
                break;
            }
        }
    }
    (added != 0).then_some(pads)
}
