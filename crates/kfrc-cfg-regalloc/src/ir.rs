// Ported from 0xtlt/forge (https://github.com/0xtlt/forge), crates/forge-codegen.
// Licensed under MIT OR Apache-2.0.

//! Linear-scan register allocation with live-range splitting.
//!
//! The algorithm follows Wimmer & Franz, *Linear Scan Register Allocation on
//! SSA Form* (CGO 2010), simplified:
//!
//! * **Input** ([`RaFunc`]): machine instructions in their final linear
//!   order, grouped in blocks, each with register [`Operand`]s. Virtual
//!   registers are in SSA form (one definition each). Control-flow joins use
//!   block parameters: a block with exactly one successor may pass
//!   arguments to that successor's parameters. Physical-register operands
//!   (ABI constraints) are allowed but must be block-local: a preg is defined
//!   and used within one block (or used at the entry block before being
//!   defined, for incoming arguments).
//! * **Positions**: instruction `i` reads its uses at position `2i` and
//!   writes its defs at `2i+1` (early defs at `2i`). Moves inserted by the
//!   allocator live in the *gap* before instruction `i` (between `2i-1` and
//!   `2i`).
//! * **Liveness**: per-vreg path exploration from uses to the definition
//!   (SSA makes this output-sensitive: no per-block bit vectors).
//! * **Allocation**: intervals (lists of ranges with holes) are processed by
//!   start position. A free register is taken for the whole interval when
//!   possible (move hints first, caller-saved before callee-saved);
//!   otherwise the interval is split where the register stops being free.
//!   When no register is free, the interval whose next use is farthest away
//!   (around a loop: on its next turn) is split and spilled. Every use gets a register; spilled pieces are
//!   reloaded by moves before their next use.
//!   A piece whose next use is in a loop that begins after the place where
//!   it lost its register starts at the header of the outermost such loop,
//!   so that edge resolution reloads it on the edges entering the loop and
//!   not on every turn. It only takes a register that is free through the
//!   loop: it evicts nothing, and otherwise waits in its slot for the use.
//! * **Resolution**: moves between split pieces inside blocks, data-flow
//!   resolution on CFG edges (including block-parameter moves), and one
//!   spill store right after each spilled value's definition (later stores
//!   to its slot are redundant in SSA and elided). Moves at one gap form a
//!   parallel move that is sequentialized with one scratch location.
//!   A spilled block parameter and its spilled arguments share one slot
//!   when their live ranges allow it: the edge then moves nothing, and a
//!   parameter defined in a register is stored on the edges that do not
//!   already have it in the slot instead of at the block start (a value
//!   that waits in memory around a loop costs no store per turn).
//!   A value with a slot is sent back to it where its
//!   register only costs reloads: between two uses far apart in the linear
//!   order, when the blocks in between are entered from places where it
//!   is in the slot, and after its last use (see `trim_reloads`).
//!   Once spill placement is settled, pieces can change registers to elide
//!   copies at instructions, split boundaries, and CFG edges.
//! * **Vector values** (`Vec128`/`Vec256`/`Vec512`): allocated in the float bank
//!   together with `Float` values, but the [`RegEnv::partially_saved`]
//!   registers count as clobbered by every call for them (e.g. AArch64
//!   preserves only the low 64 bits of v8-v15), their spill slots are 16
//!   bytes, and 128-bit parallel-move cycles are broken through a 16-byte
//!   spill slot instead of [`Loc::Scratch`]. Every [`Edit`] carries the class
//!   of the value it moves.
//!
//! The ISA must split critical edges: on an edge `P -> S`, either `P` has a
//! single successor (moves go before `P`'s terminator) or `S` has a single
//! predecessor (moves go at the start of `S`).

pub use crate::moves::Loc;
use crate::reg::*;

/// The register file description the allocator works with.
#[derive(Clone, Debug)]
pub struct RegEnv {
    /// Adjacent single-unit spill moves can be encoded as one load/store pair.
    pub has_pair_ldst: bool,
    /// Allocatable registers per bank ([`RegClass::bank`]), in preference
    /// order. Put caller-saved registers first.
    pub allocatable: [Vec<PReg>; RegClass::NUM_BANKS],
    /// Callee-saved registers (using one costs a save/restore).
    pub callee_saved: PRegSet,
    /// Callee-saved registers that calls preserve only partially (the low
    /// bits): for vector (`Vec128`/`Vec256`/`Vec512`) values they count as clobbered by
    /// every instruction with a clobber set.
    pub partially_saved: PRegSet,
}

/// Instruction flag: a register-to-register copy `Def(dst), Use(src)`.
pub const INST_IS_MOVE: u8 = 1;
/// Instruction flag: operand 0 (a `Def`) prefers the register of operand 1
/// (a `Use`), e.g. a destructive two-address instruction that otherwise
/// needs a copy first (AArch64 `ins`, `bsl`). Only a hint.
pub const INST_REUSE_HINT: u8 = 2;
/// Instruction flag, with [`INST_REUSE_HINT`]: the operation commutes, so
/// operand 0 may as well take the register of operand 2 (the ISA then
/// swaps the two inputs instead of copying).
pub const INST_REUSE_COMMUTES: u8 = 8;
/// Instruction flag, on the terminator of a block whose last call may
/// unwind: the successors after the first are entered from that call, not
/// from the end of the block.
pub const INST_UNWINDS: u8 = 4;
pub const NO_CLOBBER: u16 = u16::MAX;

#[derive(Copy, Clone, Debug, Default)]
pub struct RaInst {
    pub op_start: u32,
    pub op_len: u16,
    pub flags: u8,
    /// Index into [`RaFunc::clobbers`], or [`NO_CLOBBER`].
    pub clobber: u16,
}

#[derive(Copy, Clone, Debug, Default)]
pub struct RaBlock {
    pub inst_start: u32,
    pub inst_end: u32,
    pub succ_start: u32,
    pub succ_len: u32,
    pub param_start: u32,
    pub param_len: u32,
    pub arg_start: u32,
    pub arg_len: u32,
}

/// Allocator input. Build it with the helper methods; it is reusable.
#[derive(Default, Debug)]
pub struct RaFunc {
    pub insts: Vec<RaInst>,
    pub operands: Vec<Operand>,
    pub blocks: Vec<RaBlock>,
    pub succs: Vec<u32>,
    pub params: Vec<VReg>,
    pub args: Vec<VReg>,
    pub vreg_class: Vec<RegClass>,
    pub clobbers: Vec<PRegSet>,
    /// Vregs whose (single) definition can be recomputed anywhere, e.g. a
    /// constant: spilled pieces become [`Loc::Remat`] instead of a stack
    /// slot. Indexed by vreg; missing entries mean `false`.
    pub remat: Vec<bool>,
    /// Vregs defined by a cheap, pure, flag-preserving 1-input op (e.g.
    /// `AddImm(base, imm)` / `Lea(base, off)`), storing the base [`VReg`].
    /// `VReg(u32::MAX)` or missing entries mean not a 1-input remat candidate.
    /// When spilled, reloads where `base` is live in a register become
    /// [`Loc::RematBase`] instead of stack reloads, and the spill store/slot
    /// is omitted if every reload rematerializes.
    pub remat_base: Vec<VReg>,
    /// Per-block coldness flags (e.g., panic/error/unlikely slow paths).
    /// Indexed by block; missing entries or an empty vec mean `false`.
    pub block_cold: Vec<bool>,
    /// Optional PGO execution counts per block (from `Function::pgo_block_counts`).
    /// Indexed by block; empty when no PGO profile applies.
    pub block_pgo: Vec<u64>,
}

impl RaFunc {
    pub fn clear(&mut self) {
        self.insts.clear();
        self.operands.clear();
        self.blocks.clear();
        self.succs.clear();
        self.params.clear();
        self.args.clear();
        self.vreg_class.clear();
        self.clobbers.clear();
        self.remat.clear();
        self.remat_base.clear();
        self.block_cold.clear();
        self.block_pgo.clear();
    }
    pub fn new_vreg(&mut self, class: RegClass) -> VReg {
        let v = VReg(self.vreg_class.len() as u32);
        self.vreg_class.push(class);
        v
    }
    /// Starts a new block (blocks must be added in linear order).
    pub fn begin_block(&mut self) {
        let n = self.insts.len() as u32;
        self.blocks.push(RaBlock {
            inst_start: n,
            inst_end: n,
            succ_start: self.succs.len() as u32,
            succ_len: 0,
            param_start: self.params.len() as u32,
            param_len: 0,
            arg_start: self.args.len() as u32,
            arg_len: 0,
        });
    }
    pub fn add_param(&mut self, v: VReg) {
        self.params.push(v);
        self.blocks.last_mut().unwrap().param_len += 1;
    }
    /// Adds an instruction whose operands were pushed onto `operands` since
    /// `op_start`.
    pub fn add_inst(&mut self, op_start: u32, flags: u8, clobber: u16) {
        let op_len = (self.operands.len() as u32 - op_start) as u16;
        self.insts.push(RaInst { op_start, op_len, flags, clobber });
        self.blocks.last_mut().unwrap().inst_end = self.insts.len() as u32;
    }
    pub fn add_succ(&mut self, b: u32) {
        self.succs.push(b);
        self.blocks.last_mut().unwrap().succ_len += 1;
    }
    pub fn add_arg(&mut self, v: VReg) {
        self.args.push(v);
        self.blocks.last_mut().unwrap().arg_len += 1;
    }
    pub fn add_clobber_set(&mut self, s: PRegSet) -> u16 {
        if let Some(i) = self.clobbers.iter().position(|c| *c == s) {
            return i as u16;
        }
        self.clobbers.push(s);
        (self.clobbers.len() - 1) as u16
    }
    #[inline]
    pub fn inst_operands(&self, i: usize) -> &[Operand] {
        let ri = &self.insts[i];
        &self.operands[ri.op_start as usize..ri.op_start as usize + ri.op_len as usize]
    }
    #[inline]
    pub fn block_succs(&self, b: usize) -> &[u32] {
        let bl = &self.blocks[b];
        &self.succs[bl.succ_start as usize..(bl.succ_start + bl.succ_len) as usize]
    }
    #[inline]
    pub fn block_params(&self, b: usize) -> &[VReg] {
        let bl = &self.blocks[b];
        &self.params[bl.param_start as usize..(bl.param_start + bl.param_len) as usize]
    }
    #[inline]
    pub fn block_args(&self, b: usize) -> &[VReg] {
        let bl = &self.blocks[b];
        &self.args[bl.arg_start as usize..(bl.arg_start + bl.arg_len) as usize]
    }
    #[inline]
    pub fn is_block_cold(&self, b: usize) -> bool {
        self.block_cold.get(b).copied().unwrap_or(false)
    }
}

/// A move inserted by the allocator before instruction `gap`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Edit {
    pub gap: u32,
    pub from: Loc,
    pub to: Loc,
    /// Class of the moved value (how many bits to copy).
    pub class: RegClass,
}

#[derive(Default, Debug)]
pub struct RaOutput {
    /// Physical register of every operand (parallel to [`RaFunc::operands`]).
    pub allocs: Vec<PReg>,
    /// Moves, sorted by gap; within a gap, execute in order.
    pub edits: Vec<Edit>,
    /// Size of the spill area in 8-byte units (see [`Loc::Stack`]).
    pub num_spill_slots: u32,
    /// Every physical register assigned to some virtual register.
    pub used: PRegSet,
    /// `(vreg, def_inst)` for pure rematerializable definitions (`remat` or
    /// `remat_base`) whose defining register value is never read (all uses
    /// were rematerialized and no spill store, transfer, or reload-forward
    /// reads the defining piece).
    pub dead_remat_defs: Vec<(u32, u32)>,
}

// ---------------------------------------------------------------------------

pub(crate) const NONE: u32 = u32::MAX;
pub(crate) const NO_REG: u8 = u8::MAX;
/// `vreg_hot_flags` bit: vreg is a loop-header parameter, live-in to a loop
/// header, or defined in a loop header and live-out into the loop body.
pub(crate) const VREG_LOOP_CARRIED: u8 = 1;
/// `vreg_hot_flags` bit: vreg has at least one register use in a loop header.
pub(crate) const VREG_USED_IN_HEADER: u8 = 2;
/// Marks a fixed register (in the low byte) among copy affinities.
pub(crate) const PREG_TAG: u32 = 1 << 31;
/// How many affinities of a vreg (and of each neighbour, for the second
/// step) [`RegAllocator::affinity_hints`] looks at: keeps it linear.
pub(crate) const MAX_HINT_NEIGHBORS: usize = 24;
/// How much more a copy to or from a fixed register weighs, among the
/// copies [`RegAllocator::affinity_hints`] tries to save, than one between
/// two vregs.
pub(crate) const FIXED_AFFINITY: u64 = 4;

/// Maximum scaled PGO block weight in [`RegAllocator::block_weight`].
/// Bounded so sums and `2 * w` across thousands of blocks never overflow `u32`.
pub const MAX_PGO_BLOCK_WEIGHT: u32 = 16_384;

/// Maps a raw 64-bit PGO block execution count to an overflow-safe `u32` weight
/// in `0..=MAX_PGO_BLOCK_WEIGHT`, preserving `0` for cold blocks, exact ratios
/// for small counts, and strict order-of-magnitude monotonicity up to `u64::MAX`.
#[inline]
pub fn scale_pgo_weight(cnt: u64, max_cnt: u64) -> u32 {
    if cnt == 0 || max_cnt == 0 {
        return 0;
    }
    if max_cnt <= u64::from(MAX_PGO_BLOCK_WEIGHT) {
        return (cnt as u32).max(1);
    }
    let lin = ((u128::from(cnt) * 16_128) / u128::from(max_cnt)) as u32;
    let log = cnt.ilog2() * 4 + 1;
    lin.saturating_add(log).clamp(1, MAX_PGO_BLOCK_WEIGHT)
}

/// (register, slot, class of the value): the register holds the slot's
/// contents. `REMAT | v` in place of a slot: it holds what [`Loc::Remat`]
/// of vreg `v` computes. `regs` is a bitmask of the registers present in

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct Range {
    pub(crate) from: u32,
    pub(crate) to: u32,
}

#[derive(Copy, Clone)]
pub(crate) struct FixedCopy {
    pub(crate) reg: PReg,
    pub(crate) range: Range,
}

/// A use position: `pos << 1 | needs_reg`.
pub(crate) type UsePos = u32;

#[derive(Clone, Debug)]
pub(crate) struct Interval {
    pub(crate) vreg: u32,
    pub(crate) class: RegClass,
    pub(crate) ranges: Vec<Range>,
    /// This piece's part of the allocator's use-position table.
    pub(crate) use_range: std::ops::Range<u32>,
    pub(crate) reg: u8,
    pub(crate) spilled: bool,
    /// Not 0: the piece starts at a loop header only to be reloaded outside
    /// the loop, which ends here. It takes a register that is free up to
    /// there (or to its own end) and otherwise waits in its slot for its
    /// first use, as it would have without the loop: it evicts nothing.
    pub(crate) lazy_until: u32,
    /// While active or inactive: the index of the first range ending after
    /// the current position, where scans of `ranges` start. Only a hint,
    /// checked before use (see [`seek_hint`]).
    pub(crate) scan: u32,
}

impl Interval {
    #[inline]
    pub(crate) fn start(&self) -> u32 {
        self.ranges[0].from
    }
    #[inline]
    pub(crate) fn end(&self) -> u32 {
        self.ranges[self.ranges.len() - 1].to
    }
    #[inline]
    pub(crate) fn covers(&self, pos: u32) -> bool {
        if self.ranges.len() == 1 {
            let r = self.ranges[0];
            return r.from <= pos && pos < r.to;
        }
        let k = self.ranges.partition_point(|r| r.to <= pos);
        k < self.ranges.len() && self.ranges[k].from <= pos
    }
    #[inline]
    pub(crate) fn uses<'a>(&self, uses: &'a [UsePos]) -> &'a [UsePos] {
        &uses[self.use_range.start as usize..self.use_range.end as usize]
    }
    /// First use needing a register at or after `from`.
    #[inline]
    pub(crate) fn next_reg_use(&self, uses: &[UsePos], from: u32) -> Option<u32> {
        self.uses(uses).iter().find(|&&u| u & 1 != 0 && (u >> 1) >= from).map(|&u| u >> 1)
    }
}

/// First position `>= from` covered by both range lists.
#[inline]
pub(crate) fn next_intersection(a: &[Range], b: &[Range], from: u32) -> Option<u32> {
    next_intersection_below(a, b, from, u32::MAX)
}

/// [`next_intersection`] when only a result below `limit` matters (the
/// caller keeps a minimum that is already `limit`): `None` as soon as no
/// intersection before `limit` remains possible.
#[inline]
pub(crate) fn next_intersection_below(a: &[Range], b: &[Range], from: u32, limit: u32) -> Option<u32> {
    next_intersection_hinted(a, 0, b, from, limit)
}

/// [`next_intersection_below`], starting the search in `a` at the hint `ia`.
#[inline]
pub(crate) fn next_intersection_hinted(a: &[Range], ia: u32, b: &[Range], from: u32, limit: u32) -> Option<u32> {
    if limit <= from {
        return None;
    }
    if b.len() == 1 {
        let y = b[0];
        let lim = y.to.min(limit);
        let start = from.max(y.from);
        if start >= lim {
            return None;
        }
        let i = seek_hint(a, ia, start);
        if i < a.len() {
            let lo = a[i].from.max(start);
            if lo < lim {
                return Some(lo);
            }
        }
        return None;
    }
    let mut i = seek_hint(a, ia, from);
    let mut j = seek_range(b, 0, from);
    while i < a.len() && j < b.len() {
        let (x, y) = (a[i], b[j]);
        // Every later intersection lies in a range at or after `i` and `j`.
        let lo = x.from.max(y.from).max(from);
        if lo >= limit {
            return None;
        }
        if lo < x.to && lo < y.to {
            return Some(lo);
        }
        // The ranges that end before the other list's current range starts
        // cannot meet it or anything after it.
        if x.to <= y.to {
            i = seek_range(a, i + 1, y.from)
        } else {
            j = seek_range(b, j + 1, x.from)
        }
    }
    None
}

/// The first index of a range ending after `pos`, searched from `hint`
/// when no range before it ends after `pos` (from the start otherwise).
#[inline]
pub(crate) fn seek_hint(a: &[Range], hint: u32, pos: u32) -> usize {
    let mut i = (hint as usize).min(a.len());
    if i > 0 && a[i - 1].to > pos {
        i = 0;
    }
    seek_range(a, i, pos)
}

/// The first index `>= i` of a range ending after `pos` (`len` if none),
/// by galloping: usually the next one, and a long run costs a logarithm.
#[inline]
pub(crate) fn seek_range(a: &[Range], i: usize, pos: u32) -> usize {
    if i >= a.len() || a[i].to > pos {
        return i;
    }
    // a[lo].to <= pos
    let (mut lo, mut step) = (i, 1);
    loop {
        let hi = lo + step;
        if hi >= a.len() || a[hi].to > pos {
            let hi = hi.min(a.len());
            return lo + 1 + a[lo + 1..hi].partition_point(|r| r.to <= pos);
        }
        lo = hi;
        step *= 2;
    }
}

/// Puts the stores into spill slots first and the reloads last, each in
/// slot order: neighbouring slots end up next to each other, where an ISA
/// with pair instructions does two moves at once. The moves were one
/// parallel move: a store reads a register that no earlier move wrote, a
/// reload writes one that no later move reads. Only a slot that is both
/// read and written here fixes an order, and then nothing is changed.
pub(crate) fn order_spill_moves(m: &mut [(Loc, Loc, RegClass)]) {
    let kind = |x: &(Loc, Loc, RegClass)| match (x.0, x.1) {
        _ if x.2.slot_units() > 1 => (1, 0),
        (Loc::Reg(_), Loc::Stack(s)) => (0, s),
        (Loc::Stack(s), Loc::Reg(_)) => (2, s),
        _ => (1, 0),
    };
    if m.iter().filter(|x| kind(x).0 != 1).count() < 2 {
        return;
    }
    let reads_written = m.iter().any(|a| matches!(a.0, Loc::Stack(_)) && m.iter().any(|b| b.1 == a.0));
    if reads_written {
        return;
    }
    m.sort_by_key(kind);
}

/// A move between allocated pieces, before choosing their final registers.
#[derive(Copy, Clone)]
pub(crate) struct Transfer {
    pub(crate) gap: u32,
    pub(crate) phase: u8,
    /// NONE for a reload from the destination value's slot at block entry.
    pub(crate) from: u32,
    pub(crate) to: u32,
}


#[derive(Copy, Clone)]
pub(crate) struct ActiveEntry {
    pub(crate) id: u32,
    pub(crate) cur_to: u32,
    pub(crate) reg: u8,
    pub(crate) single: bool,
}

/// Compact inactive-interval entry kept inline so `allocate_bank` and
/// `try_alloc_free` avoid dereferencing `self.intervals` on non-overlapping
/// inactive intervals.
#[derive(Copy, Clone)]
pub(crate) struct InactiveEntry {
    pub(crate) id: u32,
    pub(crate) next_from: u32,
    pub(crate) reg: u8,
}


pub(crate) type RawEdit = (u32, u8, Loc, Loc, RegClass);
