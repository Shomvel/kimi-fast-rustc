//! Backend v3 Milestone 5: Lightweight Affine Scalar Evolution (SCEV) Engine
//! (`backend-core-upgrades.md` §2.1).
//!
//! Operates in O(loop_size) on S-IR natural loops to provide a unified affine induction
//! variable, trip count, memory-stride, and alias-disjointness foundation for:
//! 1. SCEV-powered Bounds-Check Elimination (`run_scev_bce`: forward `iv + k` and countdown
//!    loops without heavy full-CFG theorem proving).
//! 2. Cost-driven VPlan Loop Vectorization (`loops/vplan.rs`: unit-stride contiguous
//!    `Load`/`Store` extraction + 1B `AliasDomain` zero-runtime-alias proof).

use kfrc_body::fx_hash::{HashMap, HashSet};
use kfrc_body::{BinaryOp, CastKind, TyId, TypeOracle, TypeShape, UnaryOp};
use kfrc_cfg_ir::PassEnv;
use kfrc_cfg_ir::alias::{AliasDomain, EscapeState, write_may_clobber_read};
use kfrc_cfg_ir::ir::{
    BlockId, DomTree, Function, Opcode, Terminator, ValueFact, ValueId, decode_binop, decode_cast,
    decode_unop,
};

use super::LoopOptStats;

/// Arena index into [`LoopScev::arena`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ScevId(pub u32);

/// Lightweight affine Scalar Evolution expression (`backend-core-upgrades.md` §2.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ScevExpr {
    Const(i64),
    Unknown(ValueId),
    Add(ScevId, ScevId),
    Mul(ScevId, ScevId),
    /// Affine recurrence `{start, +, step}_L` at loop `header`.
    AddRec {
        header: BlockId,
        start: ScevId,
        step: ScevId,
    },
    ZeroExt(ScevId, u8),
    SignExt(ScevId, u8),
}

/// Exact or symbolic loop trip count derived by SCEV.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TripCount {
    /// Statically known exact iteration count.
    KnownConst(u64),
    /// Exact iteration count equals loop-invariant SSA value `n` (e.g. `0..n` step 1).
    Symbolic(ValueId),
    /// Exact iteration count equals `end - start` (step 1, both loop-invariant).
    SymbolicDiff { start: ValueId, end: ValueId },
    /// Could not determine a closed-form trip count.
    Unknown,
}

/// Canonical memory access descriptor extracted by SCEV for VPlan legality & codegen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScevMemAccess {
    pub inst: ValueId,
    pub is_store: bool,
    /// Loop-invariant base pointer (`base_ptr + init_offset + iter * stride_bytes`).
    pub base_ptr: ValueId,
    pub alias: AliasDomain,
    pub elem_ty: TyId,
    pub elem_bytes: u32,
    pub stride_bytes: i64,
    pub init_offset: i64,
    pub is_unit_stride: bool,
}

/// Analyzed affine recurrence and memory access facts for one natural loop.
#[derive(Clone, Debug)]
pub struct LoopScev {
    pub header: BlockId,
    pub preheader: BlockId,
    pub latch: BlockId,
    pub loop_blocks: HashSet<BlockId>,
    pub arena: Vec<ScevExpr>,
    pub value_scev: HashMap<ValueId, ScevId>,
    /// Recognized integer induction variables: `(iv_param, init_val, const_step, next_val)`.
    pub int_ivs: Vec<(ValueId, ValueId, i64, ValueId)>,
    /// Recognized pointer induction variables: `(ptr_param, init_ptr, byte_stride, next_ptr)`.
    pub ptr_ivs: Vec<(ValueId, ValueId, i64, ValueId)>,
    /// Primary counted induction variable `(iv_param, init_val, step, bound_val)` when found.
    pub primary_iv: Option<(ValueId, ValueId, i64, ValueId)>,
    /// Block containing the branch that guards `primary_iv` (`header` or `latch`).
    pub primary_iv_guard_bb: BlockId,
    /// True iff `primary_iv`'s loop-stay condition was `Ne` rather than an ordered `<` / `>`.
    pub primary_iv_guard_is_ne: bool,
    pub trip_count: TripCount,
    pub mem_accesses: Vec<ScevMemAccess>,
    pub loop_escape: EscapeState,
    pub has_call_or_trap: bool,
}

impl LoopScev {
    #[inline]
    pub fn expr(&self, id: ScevId) -> ScevExpr {
        self.arena[id.0 as usize]
    }

    fn intern(&mut self, expr: ScevExpr) -> ScevId {
        if let Some(pos) = self.arena.iter().position(|&e| e == expr) {
            return ScevId(pos as u32);
        }
        let id = ScevId(self.arena.len() as u32);
        self.arena.push(expr);
        id
    }

    fn mk_const(&mut self, c: i64) -> ScevId {
        self.intern(ScevExpr::Const(c))
    }

    fn mk_add(&mut self, a: ScevId, b: ScevId) -> ScevId {
        match (self.expr(a), self.expr(b)) {
            (ScevExpr::Const(x), ScevExpr::Const(y)) => self.mk_const(x.wrapping_add(y)),
            (ScevExpr::Const(0), _) => b,
            (_, ScevExpr::Const(0)) => a,
            (
                ScevExpr::AddRec {
                    header,
                    start,
                    step,
                },
                ScevExpr::Const(_),
            ) => {
                let ns = self.mk_add(start, b);
                self.intern(ScevExpr::AddRec {
                    header,
                    start: ns,
                    step,
                })
            }
            (
                ScevExpr::Const(_),
                ScevExpr::AddRec {
                    header,
                    start,
                    step,
                },
            ) => {
                let ns = self.mk_add(a, start);
                self.intern(ScevExpr::AddRec {
                    header,
                    start: ns,
                    step,
                })
            }
            (
                ScevExpr::AddRec {
                    header: h1,
                    start: s1,
                    step: d1,
                },
                ScevExpr::AddRec {
                    header: h2,
                    start: s2,
                    step: d2,
                },
            ) if h1 == h2 => {
                let ns = self.mk_add(s1, s2);
                let nd = self.mk_add(d1, d2);
                self.intern(ScevExpr::AddRec {
                    header: h1,
                    start: ns,
                    step: nd,
                })
            }
            _ => self.intern(ScevExpr::Add(a, b)),
        }
    }

    fn mk_mul(&mut self, a: ScevId, b: ScevId) -> ScevId {
        match (self.expr(a), self.expr(b)) {
            (ScevExpr::Const(x), ScevExpr::Const(y)) => self.mk_const(x.wrapping_mul(y)),
            (ScevExpr::Const(0), _) | (_, ScevExpr::Const(0)) => self.mk_const(0),
            (ScevExpr::Const(1), _) => b,
            (_, ScevExpr::Const(1)) => a,
            (
                ScevExpr::AddRec {
                    header,
                    start,
                    step,
                },
                ScevExpr::Const(_),
            ) => {
                let ns = self.mk_mul(start, b);
                let nd = self.mk_mul(step, b);
                self.intern(ScevExpr::AddRec {
                    header,
                    start: ns,
                    step: nd,
                })
            }
            (
                ScevExpr::Const(_),
                ScevExpr::AddRec {
                    header,
                    start,
                    step,
                },
            ) => {
                let ns = self.mk_mul(a, start);
                let nd = self.mk_mul(a, step);
                self.intern(ScevExpr::AddRec {
                    header,
                    start: ns,
                    step: nd,
                })
            }
            _ => self.intern(ScevExpr::Mul(a, b)),
        }
    }

    /// Analyze a single-preheader, single-latch natural loop rooted at `header`.
    pub fn analyze(
        func: &Function,
        dom: &DomTree,
        preds: &[Vec<BlockId>],
        header: BlockId,
    ) -> Option<Self> {
        let mut back_preds = Vec::new();
        let mut out_preds = Vec::new();
        for &p in &preds[header.index()] {
            if dom.rpo_pos[p.index()] == u32::MAX {
                continue;
            }
            if dom.dominates(header, p) {
                back_preds.push(p);
            } else {
                out_preds.push(p);
            }
        }
        if back_preds.len() != 1 || out_preds.len() != 1 {
            return None;
        }
        let latch = back_preds[0];
        let preheader = out_preds[0];
        if preheader == header {
            return None;
        }

        // Collect all blocks in the natural loop.
        let mut loop_blocks: HashSet<BlockId> = HashSet::default();
        loop_blocks.insert(header);
        let mut work = vec![latch];
        loop_blocks.insert(latch);
        while let Some(cur) = work.pop() {
            if cur == header {
                continue;
            }
            for &p in &preds[cur.index()] {
                if dom.rpo_pos[p.index()] != u32::MAX
                    && dom.dominates(header, p)
                    && loop_blocks.insert(p)
                {
                    work.push(p);
                }
            }
        }

        // Extract edge argument vectors from `preheader -> header` and `latch -> header`.
        let pre_args = edge_args_to(func, preheader, header)?;
        let back_args = edge_args_to(func, latch, header)?;
        let header_params = &func.blocks[header.index()].params;
        if pre_args.len() != header_params.len() || back_args.len() != header_params.len() {
            return None;
        }

        let mut scev = Self {
            header,
            preheader,
            latch,
            loop_blocks,
            arena: Vec::with_capacity(32),
            value_scev: HashMap::default(),
            int_ivs: Vec::new(),
            ptr_ivs: Vec::new(),
            primary_iv: None,
            primary_iv_guard_bb: header,
            primary_iv_guard_is_ne: false,
            trip_count: TripCount::Unknown,
            mem_accesses: Vec::new(),
            loop_escape: func.blocks[header.index()].escape_in,
            has_call_or_trap: false,
        };

        // 1. Identify affine integer & pointer induction variables among header `BlockParam`s.
        for (i, &bp) in header_params.iter().enumerate() {
            let init_v = pre_args[i];
            let next_v = back_args[i];
            if let Some(step) = match_affine_int_step(func, bp, next_v) {
                let start_s = scev.eval_invariant_val(func, init_v);
                let step_s = scev.mk_const(step);
                let rec_s = scev.intern(ScevExpr::AddRec {
                    header,
                    start: start_s,
                    step: step_s,
                });
                scev.value_scev.insert(bp, rec_s);
                let next_s = scev.mk_add(rec_s, step_s);
                scev.value_scev.insert(next_v, next_s);
                scev.int_ivs.push((bp, init_v, step, next_v));
            } else if let Some(byte_stride) = match_affine_ptr_step(func, bp, next_v) {
                let start_s = scev.eval_invariant_val(func, init_v);
                let step_s = scev.mk_const(byte_stride);
                let rec_s = scev.intern(ScevExpr::AddRec {
                    header,
                    start: start_s,
                    step: step_s,
                });
                scev.value_scev.insert(bp, rec_s);
                let next_s = scev.mk_add(rec_s, step_s);
                scev.value_scev.insert(next_v, next_s);
                scev.ptr_ivs.push((bp, init_v, byte_stride, next_v));
            }
        }

        // 2. Evaluate all loop instructions in RPO order and collect memory accesses.
        let mut def_in_loop: HashSet<ValueId> = HashSet::default();
        for &bb in &dom.rpo {
            if !scev.loop_blocks.contains(&bb) {
                continue;
            }
            for &p in &func.blocks[bb.index()].params {
                def_in_loop.insert(p);
            }
            for &v in &func.blocks[bb.index()].insts {
                if !func.inst(v).is_dead() {
                    def_in_loop.insert(v);
                }
            }
        }

        for &bb in &dom.rpo {
            if !scev.loop_blocks.contains(&bb) {
                continue;
            }
            scev.loop_escape = scev.loop_escape.merge(func.blocks[bb.index()].escape_out);
            for &v in &func.blocks[bb.index()].insts {
                let rec = func.inst(v);
                if rec.is_dead() {
                    continue;
                }
                match rec.op {
                    Opcode::Call
                    | Opcode::CallIndirect
                    | Opcode::InlineAsm
                    | Opcode::BoundsCheck
                    | Opcode::HeapAlloc
                    | Opcode::HeapFree => {
                        scev.has_call_or_trap = true;
                    }
                    Opcode::Load => {
                        let ptr = ValueId(rec.a);
                        let elem_ty = func.ty(v);
                        if let Some(elem_bytes) =
                            func.types.size_align(elem_ty).map(|sa| sa.size as u32)
                            && elem_bytes > 0
                            && let Some((base_ptr, init_offset, stride_bytes)) =
                                scev.analyze_ptr_expr(func, ptr, &def_in_loop, 0)
                        {
                            scev.mem_accesses.push(ScevMemAccess {
                                inst: v,
                                is_store: false,
                                base_ptr,
                                alias: func.memory_access_alias(rec),
                                elem_ty,
                                elem_bytes,
                                stride_bytes,
                                init_offset: init_offset.wrapping_add(i64::from(rec.aux)),
                                is_unit_stride: stride_bytes == i64::from(elem_bytes),
                            });
                        }
                    }
                    Opcode::Store => {
                        let ptr = ValueId(rec.a);
                        let val_ty = func.ty(ValueId(rec.b));
                        if let Some(elem_bytes) =
                            func.types.size_align(val_ty).map(|sa| sa.size as u32)
                            && elem_bytes > 0
                            && let Some((base_ptr, init_offset, stride_bytes)) =
                                scev.analyze_ptr_expr(func, ptr, &def_in_loop, 0)
                        {
                            scev.mem_accesses.push(ScevMemAccess {
                                inst: v,
                                is_store: true,
                                base_ptr,
                                alias: func.memory_access_alias(rec),
                                elem_ty: val_ty,
                                elem_bytes,
                                stride_bytes,
                                init_offset: init_offset.wrapping_add(i64::from(rec.aux)),
                                is_unit_stride: stride_bytes == i64::from(elem_bytes),
                            });
                        }
                    }
                    _ => {
                        let _ = scev.get_or_eval(func, v, 0);
                    }
                }
            }
        }

        // 3. Determine primary counted IV and exact/symbolic TripCount from latch or header exit branch.
        scev.compute_trip_count(func, &def_in_loop);
        Some(scev)
    }

    fn eval_invariant_val(&mut self, func: &Function, v: ValueId) -> ScevId {
        if let Some(c) = const_i64(func, v) {
            self.mk_const(c)
        } else {
            self.intern(ScevExpr::Unknown(v))
        }
    }

    pub fn get_or_eval(&mut self, func: &Function, v: ValueId, depth: u8) -> ScevId {
        if let Some(&id) = self.value_scev.get(&v) {
            return id;
        }
        if depth >= 6 || !v.is_valid() || v.index() >= func.num_insts() {
            return self.intern(ScevExpr::Unknown(v));
        }
        if let Some(c) = const_i64(func, v) {
            let id = self.mk_const(c);
            self.value_scev.insert(v, id);
            return id;
        }
        let rec = func.inst(v);
        let res = match rec.op {
            Opcode::Copy => self.get_or_eval(func, ValueId(rec.a), depth + 1),
            Opcode::BinOp => {
                let op = decode_binop(rec.aux);
                match op {
                    BinaryOp::Add | BinaryOp::AddUnchecked => {
                        let a = self.get_or_eval(func, ValueId(rec.a), depth + 1);
                        let b = self.get_or_eval(func, ValueId(rec.b), depth + 1);
                        self.mk_add(a, b)
                    }
                    BinaryOp::Sub | BinaryOp::SubUnchecked => {
                        let a = self.get_or_eval(func, ValueId(rec.a), depth + 1);
                        if let Some(c) = const_i64(func, ValueId(rec.b)) {
                            let neg = self.mk_const(c.wrapping_neg());
                            self.mk_add(a, neg)
                        } else {
                            self.intern(ScevExpr::Unknown(v))
                        }
                    }
                    BinaryOp::Mul | BinaryOp::MulUnchecked => {
                        let a = self.get_or_eval(func, ValueId(rec.a), depth + 1);
                        let b = self.get_or_eval(func, ValueId(rec.b), depth + 1);
                        self.mk_mul(a, b)
                    }
                    BinaryOp::Shl | BinaryOp::ShlUnchecked => {
                        if let Some(sh) = const_i64(func, ValueId(rec.b))
                            && (0..=6).contains(&sh)
                        {
                            let a = self.get_or_eval(func, ValueId(rec.a), depth + 1);
                            let scale = self.mk_const(1i64 << sh);
                            self.mk_mul(a, scale)
                        } else {
                            self.intern(ScevExpr::Unknown(v))
                        }
                    }
                    _ => self.intern(ScevExpr::Unknown(v)),
                }
            }
            Opcode::Cast => {
                let ck = decode_cast(rec.aux);
                let src = ValueId(rec.a);
                match ck {
                    CastKind::PtrToPtr => self.get_or_eval(func, src, depth + 1),
                    CastKind::IntToInt => {
                        let inner = self.get_or_eval(func, src, depth + 1);
                        let dst_bits = func
                            .types
                            .size_align(func.ty(v))
                            .map_or(64, |sa| (sa.size * 8) as u8);
                        if rec.is_signed() {
                            self.intern(ScevExpr::SignExt(inner, dst_bits))
                        } else {
                            self.intern(ScevExpr::ZeroExt(inner, dst_bits))
                        }
                    }
                    _ => self.intern(ScevExpr::Unknown(v)),
                }
            }
            _ => self.intern(ScevExpr::Unknown(v)),
        };
        self.value_scev.insert(v, res);
        res
    }

    /// Resolve a pointer expression into `(loop_invariant_base_ptr, init_byte_offset, byte_stride)`.
    fn analyze_ptr_expr(
        &mut self,
        func: &Function,
        ptr: ValueId,
        def_in_loop: &HashSet<ValueId>,
        depth: u8,
    ) -> Option<(ValueId, i64, i64)> {
        if depth >= 8 || !ptr.is_valid() || ptr.index() >= func.num_insts() {
            return None;
        }
        // Check if `ptr` is itself a pointer IV!
        for &(piv, init_ptr, stride, _) in &self.ptr_ivs {
            if piv == ptr && !def_in_loop.contains(&init_ptr) {
                return Some((init_ptr, 0, stride));
            }
        }
        if !def_in_loop.contains(&ptr) {
            return Some((ptr, 0, 0));
        }
        let rec = func.inst(ptr);
        match rec.op {
            Opcode::Copy => self.analyze_ptr_expr(func, ValueId(rec.a), def_in_loop, depth + 1),
            Opcode::Cast if decode_cast(rec.aux) == CastKind::PtrToPtr => {
                self.analyze_ptr_expr(func, ValueId(rec.a), def_in_loop, depth + 1)
            }
            Opcode::FieldAddr => {
                let (base, off, stride) =
                    self.analyze_ptr_expr(func, ValueId(rec.a), def_in_loop, depth + 1)?;
                Some((base, off.wrapping_add(i64::from(rec.aux)), stride))
            }
            Opcode::IndexAddr => {
                let (base, off, base_stride) =
                    self.analyze_ptr_expr(func, ValueId(rec.a), def_in_loop, depth + 1)?;
                let idx_s = self.get_or_eval(func, ValueId(rec.b), 0);
                let scale = i64::from(rec.aux);
                let (idx_init, idx_step) = self.const_addrec_parts(idx_s)?;
                Some((
                    base,
                    off.wrapping_add(idx_init.wrapping_mul(scale)),
                    base_stride.wrapping_add(idx_step.wrapping_mul(scale)),
                ))
            }
            Opcode::BinOp if decode_binop(rec.aux) == BinaryOp::Offset => {
                let (base, off, base_stride) =
                    self.analyze_ptr_expr(func, ValueId(rec.a), def_in_loop, depth + 1)?;
                let elem_sz = ptr_pointee_bytes(func, func.ty(ptr));
                let idx_s = self.get_or_eval(func, ValueId(rec.b), 0);
                let (idx_init, idx_step) = self.const_addrec_parts(idx_s)?;
                Some((
                    base,
                    off.wrapping_add(idx_init.wrapping_mul(elem_sz)),
                    base_stride.wrapping_add(idx_step.wrapping_mul(elem_sz)),
                ))
            }
            _ => None,
        }
    }

    /// Extract `(const_init, const_step)` from an `AddRec` or `Const` (peeling `ZeroExt`/`SignExt`).
    pub fn const_addrec_parts(&self, mut id: ScevId) -> Option<(i64, i64)> {
        for _ in 0..4 {
            match self.expr(id) {
                ScevExpr::Const(c) => return Some((c, 0)),
                ScevExpr::AddRec {
                    header,
                    start,
                    step,
                } if header == self.header => {
                    let s = match self.expr(start) {
                        ScevExpr::Const(c) => c,
                        _ => return None,
                    };
                    let d = match self.expr(step) {
                        ScevExpr::Const(c) => c,
                        _ => return None,
                    };
                    return Some((s, d));
                }
                ScevExpr::ZeroExt(inner, _) | ScevExpr::SignExt(inner, _) => id = inner,
                _ => return None,
            }
        }
        None
    }

    fn compute_trip_count(&mut self, func: &Function, def_in_loop: &HashSet<ValueId>) {
        // Inspect the exit branch at either `latch` (rotated do-while) or `header` (while).
        for &ctrl_bb in &[self.latch, self.header] {
            let Terminator::Branch {
                cond,
                then_target,
                else_target,
            } = func.blocks[ctrl_bb.index()].term
            else {
                continue;
            };
            let then_in = self.loop_blocks.contains(&then_target.block);
            let else_in = self.loop_blocks.contains(&else_target.block);
            if then_in == else_in {
                continue;
            }
            let stay_when_true = then_in;
            let crec = func.inst(cond);
            if crec.is_dead() || crec.op != Opcode::BinOp {
                continue;
            }
            let op = decode_binop(crec.aux);
            let lhs = ValueId(crec.a);
            let rhs = ValueId(crec.b);

            // Match `(lhs, rhs)` against `int_ivs` (either `bp` or `next_v`).
            for &(bp, init_v, step, next_v) in &self.int_ivs {
                let uses_iv_lhs = lhs == bp || lhs == next_v;
                let uses_iv_rhs = rhs == bp || rhs == next_v;
                if uses_iv_lhs == uses_iv_rhs {
                    continue;
                }
                let (bound_v, eff_op) = if uses_iv_lhs {
                    (rhs, op)
                } else {
                    (lhs, flip_cmp(op))
                };
                if def_in_loop.contains(&bound_v) {
                    continue;
                }
                let stay_op = if stay_when_true {
                    eff_op
                } else {
                    invert_cmp(eff_op)
                };
                let init_c = const_i64(func, init_v);
                let bound_c = const_i64(func, bound_v);
                if step == 1 && matches!(stay_op, BinaryOp::Lt | BinaryOp::Ne) {
                    self.primary_iv = Some((bp, init_v, step, bound_v));
                    self.primary_iv_guard_bb = ctrl_bb;
                    self.primary_iv_guard_is_ne = stay_op == BinaryOp::Ne;
                    self.trip_count = match (init_c, bound_c) {
                        (Some(s), Some(e)) if e >= s => TripCount::KnownConst((e - s) as u64),
                        (Some(0), None) => TripCount::Symbolic(bound_v),
                        _ => TripCount::SymbolicDiff {
                            start: init_v,
                            end: bound_v,
                        },
                    };
                    return;
                }
                if step > 0 && stay_op == BinaryOp::Lt {
                    self.primary_iv = Some((bp, init_v, step, bound_v));
                    self.primary_iv_guard_bb = ctrl_bb;
                    self.primary_iv_guard_is_ne = false;
                    if let (Some(s), Some(e)) = (init_c, bound_c)
                        && e >= s
                    {
                        let span = (e - s) as u64;
                        let st = step as u64;
                        self.trip_count = TripCount::KnownConst(span.div_ceil(st));
                    }
                    return;
                }
                if step == -1 && matches!(stay_op, BinaryOp::Gt | BinaryOp::Ne) && bound_c == Some(0)
                {
                    self.primary_iv = Some((bp, init_v, step, bound_v));
                    self.primary_iv_guard_bb = ctrl_bb;
                    self.primary_iv_guard_is_ne = stay_op == BinaryOp::Ne;
                    self.trip_count = match init_c {
                        Some(s) if s >= 0 => TripCount::KnownConst(s as u64),
                        _ => TripCount::Symbolic(init_v),
                    };
                    return;
                }
            }
        }
    }

    /// True iff 1-byte `AliasDomain` statically proves EVERY `Store` in the loop is strictly
    /// disjoint from EVERY `Load` and EVERY other `Store` (zero runtime alias checks needed!).
    pub fn proves_zero_runtime_alias(&self) -> bool {
        let stores: Vec<&ScevMemAccess> = self.mem_accesses.iter().filter(|m| m.is_store).collect();
        let loads: Vec<&ScevMemAccess> = self.mem_accesses.iter().filter(|m| !m.is_store).collect();
        if stores.is_empty() && loads.is_empty() {
            return false;
        }
        for (si, st) in stores.iter().enumerate() {
            // Every store must be disjoint from every load unless it is an exact same-location
            // in-place read-modify-write (`dst[i] = dst[i] op ...`).
            for ld in &loads {
                let same_inplace = ld.base_ptr == st.base_ptr
                    && ld.init_offset == st.init_offset
                    && ld.stride_bytes == st.stride_bytes
                    && ld.elem_bytes == st.elem_bytes;
                if !same_inplace && write_may_clobber_read(st.alias, ld.alias, self.loop_escape) {
                    return false;
                }
            }
            for st2 in stores.iter().skip(si + 1) {
                if write_may_clobber_read(st.alias, st2.alias, self.loop_escape) {
                    return false;
                }
            }
        }
        true
    }
}

/// SCEV-powered Bounds-Check Elimination (`backend-core-upgrades.md` §2.1):
/// Eliminates both `Opcode::BoundsCheck(idx, len)` and real rustc MIR `Terminator::Branch`
/// unsigned bounds checks (`idx < len`, `len > idx`, `idx >= len`, `len <= idx`) in affine
/// counted loops when SCEV proves `0 <= idx < len` across every iteration (including `iv + k < len`
/// with wrap-safe `len - m` and countdown `iv - 1 < len` patterns).
///
/// Returns `true` if any `Terminator::Branch` was folded (so callers rebuild `DomTree`/CFG info).
pub(super) fn run_scev_bce(
    func: &mut Function,
    dom: &DomTree,
    semantic: Option<&crate::semantic::SemanticAnalysis>,
    stats: &mut LoopOptStats,
) -> bool {
    let allow_branch_bce = !PassEnv::get().is_disabled("scev_branch_bce");
    let use_sem_bounds = !PassEnv::get().is_disabled("scev_semantic_bounds");
    let sem_vals = if use_sem_bounds {
        semantic.map_or(&[][..], |s| s.vals.as_slice())
    } else {
        &[]
    };
    let sem_dr = if use_sem_bounds {
        semantic.and_then(|s| s.dom_rel.as_ref())
    } else {
        None
    };
    let preds = func.predecessors();
    let mut cfg_changed = false;
    for &header in &dom.rpo {
        let Some(scev) = LoopScev::analyze(func, dom, &preds, header) else {
            continue;
        };
        let Some((iv_bp, iv_init, iv_step, bound_v)) = scev.primary_iv else {
            continue;
        };
        let init_c = const_i64(func, iv_init);
        let iv_init_p = peel_copies(func, iv_init);
        let bound_p = peel_copies(func, bound_v);
        let iv_ty = func.ty(iv_bp);
        let iv_is_unsigned = matches!(
            func.types.shape(iv_ty),
            TypeShape::Int { signed: false, .. }
        );

        // Safe either when:
        // (a) Unrotated `while` loop (`header != latch`) where `header` branches on the loop
        //     condition before any body block (`bb != header`) executes, OR
        // (b) Rotated single-block `do-while` loop (`header == latch`) whose `preheader`
        //     already guards entry (`Terminator::Branch` with one target `header`) so every
        //     iteration enters with `iv` strictly satisfying the loop bound!
        let header_guards_body = scev.header != scev.latch
            && scev.primary_iv_guard_bb == header
            && matches!(
                func.blocks[header.index()].term,
                Terminator::Branch { then_target, else_target, .. }
                    if scev.loop_blocks.contains(&then_target.block)
                        != scev.loop_blocks.contains(&else_target.block)
            );
        let pre_is_guarded = |ph: BlockId| -> bool {
            matches!(
                func.blocks[ph.index()].term,
                Terminator::Branch { then_target, else_target, .. }
                    if (then_target.block == header) != (else_target.block == header)
            ) || (matches!(
                func.blocks[ph.index()].term,
                Terminator::Goto(t) if t.block == header
            ) && preds[ph.index()].len() == 1
                && matches!(
                    func.blocks[preds[ph.index()][0].index()].term,
                    Terminator::Branch { then_target, else_target, .. }
                        if (then_target.block == ph) != (else_target.block == ph)
                ))
        };
        let rotated_do_while = scev.header == scev.latch && pre_is_guarded(scev.preheader);
        if !header_guards_body && !rotated_do_while {
            continue;
        }

        // For MIR `Terminator::Branch` folding on rotated loops, also verify the preheader
        // branch actually checks the induction bound (rather than an unrelated boolean).
        let branch_guard_verified = header_guards_body
            || (rotated_do_while
                && preheader_checks_iv_bound(
                    func,
                    &preds,
                    scev.preheader,
                    header,
                    iv_init_p,
                    bound_p,
                    iv_step,
                    scev.primary_iv_guard_is_ne,
                ));

        let proves_in_bounds = |func: &Function,
                                bb: BlockId,
                                idx: ValueId,
                                len: ValueId,
                                require_nuw: bool|
         -> bool {
            let init_nonneg = init_c.is_some_and(|s| s >= 0)
                || (use_sem_bounds
                    && crate::semantic::SemanticQuery::new(func, sem_vals, sem_dr)
                        .val_facts(iv_init_p, Some(scev.preheader))
                        .smin
                        >= 0);
            let asc_ok = iv_step > 0
                && (!scev.primary_iv_guard_is_ne || (iv_step == 1 && init_c == Some(0)))
                && (scev.primary_iv_guard_is_ne || iv_is_unsigned || init_nonneg);
            // Case 1: Ascending loop guarded by `iv < bound_v` (or `iv != bound_v` from 0) with `bound_v == len`.
            if asc_ok && len == bound_p && idx == iv_bp {
                return true;
            }
            // Case 2: Ascending loop where `idx = iv + k` (`k >= 0`) and `bound_v = len - m` (`m >= k`).
            if asc_ok
                && let Some(k) = match_val_plus_const(func, idx, iv_bp)
                && k >= 0
            {
                let m_opt = if require_nuw {
                    match_val_minus_const_no_underflow(
                        func,
                        bound_p,
                        len,
                        bb,
                        sem_vals,
                        sem_dr,
                        use_sem_bounds,
                    )
                } else {
                    match_val_minus_const(func, bound_p, len)
                };
                if m_opt.is_some_and(|m| m >= k) {
                    return true;
                }
            }
            // Case 3: Countdown loop `{len, +, -1}` guarded by `iv > 0` / `iv != 0` checking `idx = iv - 1 < len`.
            if iv_step == -1
                && iv_init_p == len
                && const_i64(func, bound_p) == Some(0)
                && match_val_minus_const(func, idx, iv_bp) == Some(1)
            {
                return true;
            }
            // Case 4 (Phase U4 `scev_semantic_bounds`): 5D `SemanticQuery` (`[umin, umax]`,
            // `SliceLen`, `DomRelationTable`, `AddUnchecked`) directly proves `idx <u len` at `bb`.
            if use_sem_bounds {
                let exit_rel = sem_dr.and_then(|dr| dr.exit.get(bb.index()));
                let q = if let Some(er) = exit_rel {
                    crate::semantic::SemanticQuery::with_block_rel(func, sem_vals, Some(er))
                } else {
                    crate::semantic::SemanticQuery::new(func, sem_vals, sem_dr)
                };
                if q.provably_lt_u(idx, len, bb) {
                    return true;
                }
            }
            false
        };

        for &bb in &dom.rpo {
            if !scev.loop_blocks.contains(&bb) || (header_guards_body && bb == header) {
                continue;
            }
            let insts_len = func.blocks[bb.index()].insts.len();
            for ii in 0..insts_len {
                let v = func.blocks[bb.index()].insts[ii];
                let rec = func.inst(v);
                if rec.is_dead() || rec.op != Opcode::BoundsCheck {
                    continue;
                }
                let idx = peel_copies(func, ValueId(rec.a));
                let len = peel_copies(func, ValueId(rec.b));
                if proves_in_bounds(func, bb, idx, len, false) {
                    func.mark_dead(v);
                    stats.bounds_checks_eliminated += 1;
                }
            }

            // Real rustc MIR lowers `mir::AssertKind::BoundsCheck` to an unsigned `Terminator::Branch`
            // (never `Opcode::BoundsCheck`). Fold proven-in-bounds branches inside the loop body
            // while never touching the loop's own header/latch backedge branch.
            if allow_branch_bce && branch_guard_verified && iv_is_unsigned {
                let Terminator::Branch {
                    cond,
                    then_target,
                    else_target,
                } = func.blocks[bb.index()].term
                else {
                    continue;
                };
                if then_target.block == header || else_target.block == header {
                    continue;
                }
                if let Some((idx, len, live_is_then)) =
                    match_unsigned_bounds_branch(func, cond, iv_ty)
                    && proves_in_bounds(func, bb, idx, len, true)
                {
                    let live_target = if live_is_then {
                        then_target
                    } else {
                        else_target
                    };
                    func.blocks[bb.index()].term = Terminator::Goto(live_target);
                    stats.bounds_checks_eliminated += 1;
                    cfg_changed = true;
                }
            }
        }
    }
    cfg_changed
}

/// Match an unsigned bounds comparison `cond` (optionally wrapped in `UnaryOp::Not`)
/// returning `(idx, len, live_is_then)` such that `idx < len` guarantees taking
/// `then_target` when `live_is_then` is `true`, or `else_target` when `false`.
fn match_unsigned_bounds_branch(
    func: &Function,
    mut cond: ValueId,
    expected_ty: TyId,
) -> Option<(ValueId, ValueId, bool)> {
    let mut inverted = false;
    for _ in 0..4 {
        cond = peel_copies(func, cond);
        if !cond.is_valid() || cond.index() >= func.num_insts() {
            return None;
        }
        let rec = func.inst(cond);
        if rec.is_dead() {
            return None;
        }
        if rec.op == Opcode::UnaryOp && decode_unop(rec.aux) == UnaryOp::Not {
            inverted = !inverted;
            cond = ValueId(rec.a);
            continue;
        }
        if rec.op != Opcode::BinOp || rec.is_signed() {
            return None;
        }
        let a = peel_copies(func, ValueId(rec.a));
        let b = peel_copies(func, ValueId(rec.b));
        if func.ty(a) != expected_ty || func.ty(b) != expected_ty {
            return None;
        }
        let (idx, len, true_means_in_bounds) = match decode_binop(rec.aux) {
            BinaryOp::Lt => (a, b, true),
            BinaryOp::Gt => (b, a, true),
            BinaryOp::Ge => (a, b, false),
            BinaryOp::Le => (b, a, false),
            _ => return None,
        };
        return Some((idx, len, true_means_in_bounds ^ inverted));
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn match_val_minus_const_no_underflow(
    func: &Function,
    v: ValueId,
    base: ValueId,
    at_bb: BlockId,
    sem_vals: &[crate::semantic::SemanticVal],
    sem_dr: Option<&crate::semantic::DomRelationTable>,
    use_sem_bounds: bool,
) -> Option<i64> {
    let pv = peel_copies(func, v);
    let rec = func.inst(pv);
    if rec.is_dead() || rec.op != Opcode::BinOp {
        return None;
    }
    let op = decode_binop(rec.aux);
    let a = peel_copies(func, ValueId(rec.a));
    let b = peel_copies(func, ValueId(rec.b));
    if matches!(op, BinaryOp::Sub | BinaryOp::SubUnchecked) && a == base {
        let m = const_i64(func, b)?;
        if m < 0 {
            return None;
        }
        let base_min = if use_sem_bounds {
            crate::semantic::SemanticQuery::new(func, sem_vals, sem_dr)
                .val_facts(base, Some(at_bb))
                .umin
                .max(min_unsigned_val(func, base))
        } else {
            min_unsigned_val(func, base)
        };
        if op == BinaryOp::SubUnchecked || base_min >= m as u64 {
            return Some(m);
        }
    }
    None
}

fn min_unsigned_val(func: &Function, v: ValueId) -> u64 {
    match func.fact(v) {
        ValueFact::Const(c) => c,
        ValueFact::UnsignedRange { min, .. } => min,
        _ => 0,
    }
}

#[allow(clippy::too_many_arguments)]
fn preheader_checks_iv_bound(
    func: &Function,
    preds: &[Vec<BlockId>],
    preheader: BlockId,
    header: BlockId,
    iv_init: ValueId,
    bound: ValueId,
    iv_step: i64,
    guard_is_ne: bool,
) -> bool {
    let (guard_bb, enter_bb) = match func.blocks[preheader.index()].term {
        Terminator::Branch {
            then_target,
            else_target,
            ..
        } if (then_target.block == header) != (else_target.block == header) => (preheader, header),
        Terminator::Goto(t) if t.block == header && preds[preheader.index()].len() == 1 => {
            (preds[preheader.index()][0], preheader)
        }
        _ => return false,
    };
    let Terminator::Branch {
        cond,
        then_target,
        else_target,
    } = func.blocks[guard_bb.index()].term
    else {
        return false;
    };
    let enter_on_true = if then_target.block == enter_bb && else_target.block != enter_bb {
        true
    } else if else_target.block == enter_bb && then_target.block != enter_bb {
        false
    } else {
        return false;
    };
    let cond = peel_copies(func, cond);
    let crec = func.inst(cond);
    if crec.is_dead() || crec.op != Opcode::BinOp || crec.is_signed() {
        return false;
    }
    let lhs = peel_copies(func, ValueId(crec.a));
    let rhs = peel_copies(func, ValueId(crec.b));
    let op = decode_binop(crec.aux);
    let eff_op = if lhs == iv_init && rhs == bound {
        op
    } else if rhs == iv_init && lhs == bound {
        flip_cmp(op)
    } else {
        return false;
    };
    let enter_op = if enter_on_true {
        eff_op
    } else {
        invert_cmp(eff_op)
    };
    if iv_step > 0 {
        enter_op == BinaryOp::Lt || (guard_is_ne && enter_op == BinaryOp::Ne)
    } else if iv_step == -1 {
        matches!(enter_op, BinaryOp::Gt | BinaryOp::Ne)
    } else {
        false
    }
}

fn edge_args_to(func: &Function, src: BlockId, dst: BlockId) -> Option<Vec<ValueId>> {
    let mut found = None;
    let mut count = 0usize;
    func.blocks[src.index()].term.for_each_target(|t| {
        if t.block == dst {
            count += 1;
            found = Some(func.edge_arg_slice(t.args).to_vec());
        }
    });
    if count == 1 { found } else { None }
}

pub(crate) fn const_i64(func: &Function, mut v: ValueId) -> Option<i64> {
    for _ in 0..6 {
        if !v.is_valid() || v.index() >= func.num_insts() {
            return None;
        }
        if let ValueFact::Const(c) = func.fact(v) {
            return Some(c as i64);
        }
        let rec = func.inst(v);
        if rec.is_dead() {
            return None;
        }
        match rec.op {
            Opcode::Const => {
                if let kfrc_cfg_ir::ir::ConstData::Scalar(c) = func.consts[rec.aux as usize] {
                    return Some(c as i64);
                }
                return None;
            }
            Opcode::Copy => v = ValueId(rec.a),
            Opcode::BlockParam => {
                // Peek through a single-predecessor BlockParam (common after `run_loop_rotate`,
                // e.g. `bb0 -> bb1(v7=Const(0)) -> bb4 -> bb3(v2)`).
                let target_bb = BlockId(rec.a);
                let param_idx = rec.aux as usize;
                let mut sole_arg: Option<ValueId> = None;
                let mut pred_count = 0usize;
                for blk in &func.blocks {
                    blk.term.for_each_target(|t| {
                        if t.block == target_bb {
                            pred_count += 1;
                            let args = func.edge_arg_slice(t.args);
                            if param_idx < args.len() {
                                sole_arg = Some(args[param_idx]);
                            }
                        }
                    });
                }
                if pred_count == 1
                    && let Some(arg) = sole_arg
                {
                    v = arg;
                } else {
                    return None;
                }
            }
            _ => return None,
        }
    }
    None
}

fn peel_copies(func: &Function, mut v: ValueId) -> ValueId {
    for _ in 0..6 {
        if !v.is_valid() || v.index() >= func.num_insts() {
            break;
        }
        let rec = func.inst(v);
        if rec.op == Opcode::Copy {
            v = ValueId(rec.a);
        } else {
            break;
        }
    }
    v
}

fn match_affine_int_step(func: &Function, bp: ValueId, next_v: ValueId) -> Option<i64> {
    let nv = peel_copies(func, next_v);
    let rec = func.inst(nv);
    if rec.is_dead() || rec.op != Opcode::BinOp {
        return None;
    }
    let op = decode_binop(rec.aux);
    let a = peel_copies(func, ValueId(rec.a));
    let b = peel_copies(func, ValueId(rec.b));
    match op {
        BinaryOp::Add | BinaryOp::AddUnchecked => {
            if a == bp {
                const_i64(func, b)
            } else if b == bp {
                const_i64(func, a)
            } else {
                None
            }
        }
        BinaryOp::Sub | BinaryOp::SubUnchecked => {
            if a == bp {
                const_i64(func, b).map(|c| c.wrapping_neg())
            } else {
                None
            }
        }
        _ => None,
    }
}

fn match_affine_ptr_step(func: &Function, bp: ValueId, next_v: ValueId) -> Option<i64> {
    let nv = peel_copies(func, next_v);
    let rec = func.inst(nv);
    if rec.is_dead() {
        return None;
    }
    match rec.op {
        Opcode::FieldAddr if peel_copies(func, ValueId(rec.a)) == bp => Some(i64::from(rec.aux)),
        Opcode::IndexAddr if peel_copies(func, ValueId(rec.a)) == bp => {
            const_i64(func, ValueId(rec.b)).map(|c| c.wrapping_mul(i64::from(rec.aux)))
        }
        Opcode::BinOp
            if decode_binop(rec.aux) == BinaryOp::Offset
                && peel_copies(func, ValueId(rec.a)) == bp =>
        {
            let elem_sz = ptr_pointee_bytes(func, func.ty(nv));
            const_i64(func, ValueId(rec.b)).map(|c| c.wrapping_mul(elem_sz))
        }
        _ => None,
    }
}

fn match_val_plus_const(func: &Function, v: ValueId, base: ValueId) -> Option<i64> {
    let pv = peel_copies(func, v);
    if pv == base {
        return Some(0);
    }
    let rec = func.inst(pv);
    if !rec.is_dead() && rec.op == Opcode::BinOp {
        let op = decode_binop(rec.aux);
        let a = peel_copies(func, ValueId(rec.a));
        let b = peel_copies(func, ValueId(rec.b));
        if matches!(op, BinaryOp::Add | BinaryOp::AddUnchecked) {
            if a == base {
                return const_i64(func, b);
            }
            if b == base {
                return const_i64(func, a);
            }
        }
    }
    None
}

fn match_val_minus_const(func: &Function, v: ValueId, base: ValueId) -> Option<i64> {
    let pv = peel_copies(func, v);
    let rec = func.inst(pv);
    if !rec.is_dead() && rec.op == Opcode::BinOp {
        let op = decode_binop(rec.aux);
        let a = peel_copies(func, ValueId(rec.a));
        let b = peel_copies(func, ValueId(rec.b));
        if matches!(op, BinaryOp::Sub | BinaryOp::SubUnchecked) && a == base {
            return const_i64(func, b);
        }
        if matches!(op, BinaryOp::Add | BinaryOp::AddUnchecked) {
            if a == base {
                return const_i64(func, b).map(|c| c.wrapping_neg());
            }
            if b == base {
                return const_i64(func, a).map(|c| c.wrapping_neg());
            }
        }
    }
    None
}

fn ptr_pointee_bytes(func: &Function, ptr_ty: TyId) -> i64 {
    let pt = match func.types.shape(ptr_ty) {
        kfrc_body::TypeShape::RawPointer { pointee, .. }
        | kfrc_body::TypeShape::Reference { pointee, .. }
        | kfrc_body::TypeShape::PlaceAddress { pointee } => Some(*pointee),
        _ => None,
    };
    pt.and_then(|p| func.types.size_align(p))
        .map(|sa| sa.size as i64)
        .filter(|&s| s > 0)
        .unwrap_or(1)
}

fn flip_cmp(op: BinaryOp) -> BinaryOp {
    match op {
        BinaryOp::Lt => BinaryOp::Gt,
        BinaryOp::Le => BinaryOp::Ge,
        BinaryOp::Gt => BinaryOp::Lt,
        BinaryOp::Ge => BinaryOp::Le,
        other => other,
    }
}

fn invert_cmp(op: BinaryOp) -> BinaryOp {
    match op {
        BinaryOp::Lt => BinaryOp::Ge,
        BinaryOp::Le => BinaryOp::Gt,
        BinaryOp::Gt => BinaryOp::Le,
        BinaryOp::Ge => BinaryOp::Lt,
        BinaryOp::Eq => BinaryOp::Ne,
        BinaryOp::Ne => BinaryOp::Eq,
        other => other,
    }
}
