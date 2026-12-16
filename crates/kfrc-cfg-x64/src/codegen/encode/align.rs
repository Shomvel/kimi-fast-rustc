//! Plan hot loop header alignment padding. When `respect_rel8_slack` is false,
//! headers receive full target alignment and any crossing `rel8` branch that overflows
//! is automatically relaxed to `rel32` by the encoder driver; `respect_rel8_slack = true`
//! provides a bounded convergence fallback.
use super::{EncodeCtx, MInst};
use kfrc_body::fx_hash::HashMap;

pub(super) struct Alignment {
    cold: bool,
    pub has_loop: bool,
    vector_loop: bool,
    required: u64,
    aligned_asm: bool,
}

impl Alignment {
    pub fn new(f: &crate::mir::MFunc) -> Self {
        Self {
            cold: f.section_tier == kfrc_body::CodeSectionTier::Cold
                || f.blocks.first().is_some_and(|b| b.is_cold),
            has_loop: false,
            vector_loop: false,
            required: 1,
            aligned_asm: false,
        }
    }

    pub fn observe(&mut self, inst: &MInst, in_loop: bool) {
        match inst {
            MInst::Simd128Xmm { .. } | MInst::SimdWideXmm { .. } | MInst::Vpternlogq512 { .. }
                if in_loop => self.vector_loop = true,
            MInst::InlineAsm { align, .. } if *align > 1 => {
                self.aligned_asm = true;
                self.required = self.required.max(u64::from(*align));
            }
            MInst::LeaTable { align, .. } => self.required = self.required.max(u64::from(*align)),
            _ => {}
        }
    }

    // Aligned assembly has position-dependent length: inserting padding
    // before it can invalidate the branch slack used by the planner.
    pub fn pad_loops(&self) -> bool {
        self.has_loop && !self.cold && !self.aligned_asm
    }

    pub fn preferred(&self, size: usize, scalar: u64, vector: u64) -> u64 {
        let preferred = if self.cold {
            1
        } else if self.vector_loop {
            vector
        } else if self.has_loop {
            scalar
        } else if size <= 32 {
            4
        } else {
            16
        };
        preferred.max(self.required)
    }
}

/// A backward branch in physical layout may just rejoin a diamond in
/// the loop body. Pad only targets of DFS backedges: the source must
/// reach an ancestor on its current path, not a completed sibling.
pub(super) fn loop_headers(succs: &[Vec<usize>]) -> Vec<bool> {
    let mut headers = vec![false; succs.len()];
    let mut entered = vec![false; succs.len()];
    let mut active = vec![false; succs.len()];
    let mut stack = vec![(0, 0)];
    entered[0] = true;
    active[0] = true;
    while let Some((block, next)) = stack.last_mut() {
        let Some(&target) = succs[*block].get(*next) else {
            active[*block] = false;
            stack.pop();
            continue;
        };
        *next += 1;
        if active[target] {
            headers[target] = true;
        } else if !entered[target] {
            entered[target] = true;
            active[target] = true;
            stack.push((target, 0));
        }
    }
    headers
}

/// Intel's JCC mitigation also affects a branch ending exactly at
/// the boundary. The supplied end offset is exclusive.
fn touches_boundary(start: usize, end: usize) -> bool {
    start / 32 != end / 32
}

pub(super) fn plan(
    ctx: &EncodeCtx<'_>,
    headers: Option<&[bool]>,
    max_align: usize,
    respect_rel8_slack: bool,
) -> Option<Vec<u8>> {
    let blocks = &ctx.mfunc.blocks;
    let indices: HashMap<_, _> = blocks
        .iter()
        .enumerate()
        .map(|(i, b)| (b.label, i))
        .collect();
    let offsets: Vec<_> = blocks.iter().map(|b| ctx.label_offsets[&b.label]).collect();
    let mut ends = vec![0usize; blocks.len()];
    let align_latch = !kfrc_cfg_ir::PassEnv::get().is_disabled("x64_align_latch");
    for &(at, label, _, long) in &ctx.fixups {
        let Some(&i) = indices.get(&label) else {
            continue;
        };
        if i == 0 || offsets[i] > at || blocks[i].is_cold || blocks[i].loop_depth == 0 {
            continue;
        }
        if let Some(h) = headers
            && !h[i]
        {
            // A rotated loop may enter at the test, then jump back to an
            // increment immediately before it. Align that repeated entry
            // when its padding cannot execute on the fallthrough path.
            let rotated = align_latch && !blocks[i - 1].falls_through()
                && blocks[i].falls_through() && h.get(i + 1) == Some(&true);
            if !rotated {
                continue;
            }
        }
        let src = offsets.partition_point(|&off| off <= at) - 1;
        if !blocks[src].is_cold && blocks[src].loop_depth >= blocks[i].loop_depth {
            ends[i] = ends[i].max(at + if long { 4 } else { 1 });
        }
    }
    struct Header {
        first: usize,
        offset: usize,
        end: usize,
        limit: u8,
        backedge: Option<(usize, usize)>,
    }
    let mut headers = Vec::new();
    let fuse_align = max_align >= 32 && !ctx.jcc_spans.is_empty()
        && !kfrc_cfg_ir::PassEnv::get().is_disabled("x64_fuse_align");
    // Empty blocks can share the header's address. Group all labels at
    // that address, reusing the end-offset scratch space as a reverse map.
    let mut first = 0;
    while first < offsets.len() {
        let offset = offsets[first];
        let mut next = first + 1;
        let mut end = ends[first];
        while next < offsets.len() && offsets[next] == offset {
            end = end.max(ends[next]);
            next += 1;
        }
        if end != 0 {
            if fuse_align {
                ends[first..next].fill(headers.len() + 1);
            }
            headers.push(Header { first, offset, end, limit: 31, backedge: None });
        }
        first = next;
    }
    if fuse_align {
        // Spans are recorded in emission order: the last eligible jump
        // wins. Visit each once, even for functions with many tiny loops.
        let header_ids = ends;
        for &(start, end, label) in &ctx.jcc_spans {
            let Some(&i) = indices.get(&label) else { continue };
            if let Some(id) = header_ids[i].checked_sub(1) {
                let h = &mut headers[id];
                if start >= h.offset && end <= h.end && end.saturating_sub(start) <= 15 {
                    h.backedge = Some((start, end));
                }
            }
        }
    }
    if respect_rel8_slack {
        for &(at, label, _, long) in &ctx.fixups {
            if long {
                continue;
            }
            let to = ctx.label_offsets[&label];
            let lo = headers.partition_point(|h| h.offset <= at.min(to));
            let hi = headers.partition_point(|h| h.offset <= at.max(to));
            if hi == lo {
                continue;
            }
            let disp = to as isize - (at as isize + 1);
            let slack = if to > at { 127 - disp } else { 128 + disp };
            let share = slack as usize / (hi - lo);
            // Each rel8 spans at most 128 distinct header addresses.
            for h in &mut headers[lo..hi] {
                h.limit = h.limit.min(share as u8);
            }
        }
    }
    let mut pads = vec![0; blocks.len()];
    let mut added = 0;
    let move_padding = !respect_rel8_slack
        && !kfrc_cfg_ir::PassEnv::get().is_disabled("x64_skip_padding");
    let bound_padding = !kfrc_cfg_ir::PassEnv::get().is_disabled("x64_bound_padding");
    let mut previous_header = None;
    for Header { first: i, offset: off, end, mut limit, backedge } in headers {
        // A fallthrough preheader otherwise executes all padding on entry.
        // If it is itself entered only by branches, put the NOPs before its
        // label. Do not move a prior header, split co-located labels, or
        // change the insertion point during the rel8-slack fallback.
        let mut place = i;
        if i > 0 && blocks[i - 1].falls_through() {
            if move_padding && i >= 2 && !blocks[i - 2].falls_through()
                && previous_header != Some(i - 1) && offsets[i - 2] != offsets[i - 1]
            {
                place -= 1;
            } else if bound_padding && blocks[i - 1].loop_depth > 0 {
                // An outer loop repeatedly pays for this inner-loop entry.
                // The encoder emits up to nine bytes in a single NOP.
                limit = limit.min(9);
            }
        }
        previous_header = Some(i);
        let target = if end - off <= 32 { 32 } else { 16 };
        for alignment in [max_align.min(target), 16] {
            let mut pad = (off + added).wrapping_neg() & (alignment - 1);
            if pad <= usize::from(limit) {
                // The opposite 16-byte phase can require *less* padding
                // than a 32-byte header. Only choose it with a known base.
                if let Some((ps, pe)) = backedge {
                    let other = pad ^ 16;
                    if other <= usize::from(limit)
                        && touches_boundary(ps + added + pad, pe + added + pad)
                        && !touches_boundary(ps + added + other, pe + added + other)
                    {
                        pad = other;
                    }
                }
                pads[place] = pad as u8;
                added += pad;
                break;
            }
        }
    }
    if added != 0 {
        return Some(pads);
    }
    // Even a non-header join can split both a backwards branch and
    // the first instruction it jumps to. With no header pads shifting
    // offsets, move both into the next fetch window at once.
    if max_align >= 32
        && !respect_rel8_slack
        && !kfrc_cfg_ir::PassEnv::get().is_disabled("x64_join_boundary")
    {
        for &(start, end, label) in &ctx.jcc_spans {
            if !touches_boundary(start, end) {
                continue;
            }
            let Some(&i) = indices.get(&label) else { continue };
            let at = offsets[i];
            let pad = at.wrapping_neg() & 31;
            if i > 0
                && at < start
                && (1..=3).contains(&pad)
                && !blocks[i].is_cold
                && blocks[i].loop_depth != 0
                && !blocks[i - 1].falls_through()
                && offsets[i - 1] != at
                && !touches_boundary(start + pad, end + pad)
            {
                pads[i] = pad as u8;
                return Some(pads);
            }
        }
    }
    None
}
