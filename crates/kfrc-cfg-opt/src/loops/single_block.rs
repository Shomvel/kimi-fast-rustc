//! Facts shared by rotated, single-block loop transforms. Recognition is
//! read-only: only a selected plan may introduce exit parameters or a guard.
use super::*;
use kfrc_body::{CastKind, TyId};

pub(super) struct Latch {
    pub cond: ValueId,
    pub back: JumpTarget,
    pub exit: JumpTarget,
    back_on_true: bool,
}

impl Latch {
    pub fn read(func: &Function, bb: BlockId) -> Option<Self> {
        let Terminator::Branch {
            cond,
            then_target,
            else_target,
        } = func.blocks[bb.index()].term
        else {
            return None;
        };
        let back_on_true = then_target.block == bb;
        if back_on_true == (else_target.block == bb) {
            return None;
        }
        let (back, exit) = if back_on_true {
            (then_target, else_target)
        } else {
            (else_target, then_target)
        };
        Some(Self {
            cond,
            back,
            exit,
            back_on_true,
        })
    }
}

/// A header entered from exactly one reachable preheader, with one set of
/// carried values. Each pass still chooses its own body budget and IV steps.
pub(super) struct SingleBlock {
    pub latch: Latch,
    pub preheader: BlockId,
    pub initial: Vec<ValueId>,
    pub params: Vec<ValueId>,
    pub carried: Vec<ValueId>,
    pub body: Vec<ValueId>,
}

impl SingleBlock {
    pub fn read(
        func: &Function,
        dom: &DomTree,
        preds: &[Vec<BlockId>],
        bb: BlockId,
    ) -> Option<Self> {
        let latch = Latch::read(func, bb)?;
        let mut outside = preds[bb.index()]
            .iter()
            .copied()
            .filter(|&p| p != bb && dom.rpo_pos[p.index()] != u32::MAX);
        let preheader = outside.next()?;
        let entry_term = &func.blocks[preheader.index()].term;
        if outside.next().is_some()
            || !matches!(entry_term, Terminator::Goto(_) | Terminator::Branch { .. })
        {
            return None;
        }
        let initial = func.edge_arg_slice(entry_term.unique_target(bb)?.args);
        let carried = func.edge_arg_slice(latch.back.args);
        let block = &func.blocks[bb.index()];
        let n = block.params.len();
        if n == 0 || initial.len() != n || carried.len() != n {
            return None;
        }
        let mut body = Vec::new();
        for &v in &block.insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            if matches!(
                rec.op,
                Opcode::Call
                    | Opcode::CallIndirect
                    | Opcode::InlineAsm
                    | Opcode::HeapAlloc
                    | Opcode::HeapFree
                    | Opcode::SlotAddr
                    | Opcode::CopyBytes
                    | Opcode::BoundsCheck
            ) {
                return None;
            }
            body.push(v);
        }
        if body.is_empty() {
            return None;
        }
        Some(Self {
            latch,
            preheader,
            initial: initial.to_vec(),
            params: block.params.clone(),
            carried: carried.to_vec(),
            body,
        })
    }

    pub fn has_simd(&self, func: &Function) -> bool {
        self.body.iter().any(|&v| {
            matches!(
                func.inst(v).op,
                Opcode::VecUnary | Opcode::VecBinOp | Opcode::VecOp3
            )
        })
    }

    pub fn defs(&self) -> HashSet<ValueId> {
        self.params.iter().chain(&self.body).copied().collect()
    }

    /// Match unsigned `next < bound` or the two polarities of an equality
    /// latch. Only a unit step may use equality, in either operand order.
    pub fn induction(
        &self,
        func: &Function,
        defs: &HashSet<ValueId>,
        max_step: u64,
    ) -> Option<(usize, ValueId, u64)> {
        let cmp = func.inst(self.latch.cond);
        if cmp.op != Opcode::BinOp || cmp.is_signed() {
            return None;
        }
        let equality = match (self.latch.back_on_true, decode_binop(cmp.aux)) {
            (true, BinaryOp::Lt) => false,
            (true, BinaryOp::Ne) | (false, BinaryOp::Eq) => true,
            _ => return None,
        };
        let is_word = |ty| {
            func.scalar_int_info(ty) == Some((64, false))
                || (func.types.size_align(ty).is_some_and(|sa| sa.size == 8)
                    && !matches!(func.types.shape(ty), TypeShape::Float { .. }))
        };
        let try_pair = |next, bound| {
            if defs.contains(&bound) || !is_word(func.ty(next)) || !is_word(func.ty(bound)) {
                return None;
            }
            let peeled = peel_ptr_copy(func, next);
            let idx = self
                .carried
                .iter()
                .position(|&a| peel_ptr_copy(func, a) == peeled)?;
            let step = match_iv_step(func, next, self.params[idx])?;
            (step > 0 && step <= max_step && (!equality || step == 1)).then_some((idx, bound, step))
        };
        let (a, b) = (ValueId(cmp.a), ValueId(cmp.b));
        try_pair(a, b).or_else(|| if equality { try_pair(b, a) } else { None })
    }

    /// Keep a rotated entry test intact by splitting only its edge to the loop.
    /// The unsigned lower-bound check protects the subtraction from wrapping.
    pub fn guard(
        &self,
        func: &mut Function,
        index: usize,
        limit: ValueId,
        stride: u64,
        word: TyId,
        boolean: TyId,
    ) -> ChunkGuard {
        let block = if matches!(
            func.blocks[self.preheader.index()].term,
            Terminator::Goto(_)
        ) {
            self.preheader
        } else {
            let g = func.new_block();
            func.blocks[g.index()].loop_depth = func.blocks[self.preheader.index()].loop_depth;
            func.blocks[self.preheader.index()]
                .term
                .retarget(self.latch.back.block, JumpTarget::empty(g));
            g
        };
        let start = as_word(func, block, self.initial[index], word);
        let limit = as_word(func, block, limit, word);
        let step = func.emit_scalar(block, u128::from(stride), word);
        let below = func.emit_binop(block, BinaryOp::Lt, start, limit, boolean);
        let diff = func.emit_binop(block, BinaryOp::Sub, limit, start, word);
        let enough = func.emit_binop(block, BinaryOp::Ge, diff, step, boolean);
        let cond = func.emit_binop(block, BinaryOp::BitAnd, below, enough, boolean);
        ChunkGuard {
            block,
            cond,
            limit,
            step,
        }
    }

    pub fn connect(&self, func: &mut Function, guard: ChunkGuard, fast: BlockId) {
        let args = func.push_edge_args(&self.initial);
        func.blocks[guard.block.index()].term = Terminator::Branch {
            cond: guard.cond,
            then_target: JumpTarget::empty(fast),
            else_target: JumpTarget {
                block: self.latch.back.block,
                args,
            },
        };
    }
}

pub(super) struct ChunkGuard {
    pub block: BlockId,
    pub cond: ValueId,
    pub limit: ValueId,
    pub step: ValueId,
}

pub(super) fn as_word(func: &mut Function, block: BlockId, v: ValueId, word: TyId) -> ValueId {
    if func.scalar_int_info(func.ty(v)) == Some((64, false)) {
        v
    } else {
        func.emit_cast(block, CastKind::Transmute, v, word)
    }
}

impl Latch {
    /// Direct uses must be reached only through the loop exit. Explicit
    /// arguments on the exit edge itself are checked by the selected kernel.
    pub fn live_outs(
        &self,
        func: &Function,
        dom: &DomTree,
        preds: &[Vec<BlockId>],
        defs: &HashSet<ValueId>,
    ) -> Option<Vec<ValueId>> {
        let header = self.back.block;
        let exit = self.exit.block;
        let sole_pred = preds[exit.index()]
            .iter()
            .all(|&p| p == header || dom.rpo_pos[p.index()] == u32::MAX);
        let mut values = Vec::new();
        // Keep first-use order (including outgoing arguments) stable in the ABI of the exit.
        for (i, block) in func.blocks.iter().enumerate() {
            let bb = BlockId(i as u32);
            if bb == header || dom.rpo_pos[i] == u32::MAX {
                continue;
            }
            let mut escapes = false;
            let mut record = |v| {
                if defs.contains(&v) {
                    if !sole_pred || !dom.dominates(exit, bb) {
                        escapes = true;
                    } else if !values.contains(&v) {
                        values.push(v);
                    }
                }
            };
            for &v in &block.insts {
                func.for_each_live_operand(v, &mut record);
            }
            func.for_each_term_operand(&block.term, &mut record);
            if escapes {
                return None;
            }
        }
        Some(values)
    }

    /// Convert previously proved direct uses to exit parameters. Do not
    /// remap the loop's own latch: its arguments are the original definitions.
    pub fn lift(&self, func: &mut Function, values: &[ValueId]) -> JumpTarget {
        let mut exit = self.exit;
        if values.is_empty() {
            return exit;
        }
        let header = self.back.block;
        let mut args = func.edge_arg_slice(exit.args).to_vec();
        let mut replacements = HashMap::default();
        for &v in values {
            replacements.insert(v, func.add_block_param(exit.block, func.ty(v)));
        }
        args.extend_from_slice(values);
        exit.args = func.push_edge_args(&args);
        func.blocks[header.index()].term.retarget(exit.block, exit);
        for i in 0..func.blocks.len() {
            let bb = BlockId(i as u32);
            if bb != header {
                remap_block_operands(func, bb, &replacements);
            }
        }
        exit
    }
}
