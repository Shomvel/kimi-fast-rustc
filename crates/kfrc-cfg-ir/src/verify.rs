//! Structural, SSA dominance, type/bank, and stage-boundary verifier for `kfrc-cfg`.
//!
//! Enforces all 6 invariant classes across `verify_sir` (L1) and `verify_lir` (L2):
//! 1. Table index, `extra`/`edge_args` slice, `TyId`, and aux-discriminant bounds.
//! 2. CFG & parameter placement (`bb0.params.is_empty()`, `Param`/`BlockParam` never in
//!    `block.insts`, `Param.aux == pi`, `BlockParam.aux == pi && a == bb.0`, unique `Switch` keys).
//! 3. Explicit Bank / `ValueRepr` compatibility (`Copy`, `Return`, edge args, `PackWords`/`ExtractWord`).
//! 4. IEEE-754 `Float` width (`f32`/`f64` only) and fact isolation (no `UnsignedRange`/`NonNull`).
//! 5. `inst_flags` truth (`PINNED` on trapping ops; `Cast` leaves `SIGNED` cleared — L30).
//! 6. L-IR-only gate (`verify_lir_data`): zero `is_sir_only()` opcodes and `simd_legality == Native`.

use std::fmt;

use kfrc_body::fx_hash::HashSet;
use kfrc_body::{BinaryOp, PassMode, SimdOp, TyId, TypeOracle, TypeShape};

use crate::ir::{
    BlockId, DomTree, Function, Opcode, Terminator, ValueFact, ValueId, try_decode_binop,
    try_decode_cast, try_decode_float_intrinsic, try_decode_unop,
};
use crate::stage::{LirFunction, SirFunction};
use crate::target_features::{SimdLegality, simd_legality};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifyError {
    pub block: Option<BlockId>,
    pub value: Option<ValueId>,
    pub message: String,
}

impl fmt::Display for VerifyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(bb) = self.block {
            write!(f, "{bb}: ")?;
        }
        if let Some(v) = self.value {
            write!(f, "{v}: ")?;
        }
        f.write_str(&self.message)
    }
}

impl std::error::Error for VerifyError {}

fn err(block: Option<BlockId>, value: Option<ValueId>, message: impl Into<String>) -> VerifyError {
    VerifyError {
        block,
        value,
        message: message.into(),
    }
}

/// Validate that `ty` is in bounds of `func.types` and uses a supported float width (L20).
fn check_valid_ty(
    func: &Function,
    ty: TyId,
    block: Option<BlockId>,
    value: Option<ValueId>,
) -> Result<(), VerifyError> {
    if (ty.0 as usize) >= func.types.total_len() {
        return Err(err(
            block,
            value,
            format!(
                "TyId {} out of bounds (types.total_len() = {})",
                ty.0,
                func.types.total_len()
            ),
        ));
    }
    if let TypeShape::Float { bits } = func.types.shape(ty)
        && *bits != 32
        && *bits != 64
    {
        return Err(err(block, value, format!("unsupported float width f{bits}")));
    }
    Ok(())
}

/// L41: Validate SSA value replacement compatibility between a target type
/// (`return_ty`, `BlockParam` ty, or `Copy` dst ty) and a source value type.
/// Rejects silent scalar width truncation/widening (`256:u64 -> u8`) and cross-bank
/// mismatches (`Float <-> Int`, `ScalarPair <-> Vec`) without an explicit `Cast`.
fn check_scalar_value_compat(
    func: &Function,
    dst_ty: TyId,
    src_ty: TyId,
    ctx: &str,
    block: BlockId,
    value: ValueId,
) -> Result<(), VerifyError> {
    if dst_ty == src_ty {
        return Ok(());
    }
    let d_vec = func.vec_width_bits(dst_ty);
    let s_vec = func.vec_width_bits(src_ty);
    if d_vec.is_some() || s_vec.is_some() {
        if d_vec != s_vec {
            return Err(err(
                Some(block),
                Some(value),
                format!(
                    "{ctx} vector bank/width mismatch: expected `{}`, got `{}` without explicit Cast",
                    func.types.describe(dst_ty),
                    func.types.describe(src_ty),
                ),
            ));
        }
        return Ok(());
    }
    let d = func.types.shape(dst_ty);
    let s = func.types.shape(src_ty);
    let incompat = match (d, s) {
        (TypeShape::Float { bits: db }, TypeShape::Float { bits: sb }) => db != sb,
        (
            TypeShape::Float { .. },
            TypeShape::Int { .. }
            | TypeShape::Bool
            | TypeShape::Char
            | TypeShape::RawPointer { .. }
            | TypeShape::Reference { .. },
        )
        | (
            TypeShape::Int { .. }
            | TypeShape::Bool
            | TypeShape::Char
            | TypeShape::RawPointer { .. }
            | TypeShape::Reference { .. },
            TypeShape::Float { .. },
        ) => true,
        (TypeShape::Int { width: dw, .. }, TypeShape::Int { width: sw, .. }) => {
            dw.bits(64) != sw.bits(64)
        }
        (TypeShape::Bool, TypeShape::Int { width, .. })
        | (TypeShape::Int { width, .. }, TypeShape::Bool) => width.bits(64) != 8,
        (TypeShape::Char, TypeShape::Int { width, .. })
        | (TypeShape::Int { width, .. }, TypeShape::Char) => width.bits(64) != 32,
        (TypeShape::Bool, TypeShape::Char) | (TypeShape::Char, TypeShape::Bool) => true,
        _ => false,
    };
    if incompat {
        return Err(err(
            Some(block),
            Some(value),
            format!(
                "{ctx} scalar type mismatch: expected `{}`, got `{}` without explicit Cast",
                func.types.describe(dst_ty),
                func.types.describe(src_ty),
            ),
        ));
    }
    Ok(())
}

/// Verify an L1 `SirFunction` (allows S-IR-only opcodes; does not run `simd_legality`
/// target-feature gate so `#[inline(always)]` helpers like `httparse` remain valid before inlining).
pub fn verify_sir(func: &SirFunction) -> Result<(), VerifyError> {
    verify_sir_data(func)
}

/// Verify raw `Function` data against L1 S-IR invariants.
pub fn verify_sir_data(func: &Function) -> Result<(), VerifyError> {
    verify_core(func, false).map(|_| ())
}

/// Verify an L2 `LirFunction` against all L-IR invariants (including zero S-IR-only
/// opcodes and `simd_legality` target-feature gating).
pub fn verify_lir(func: &LirFunction) -> Result<(), VerifyError> {
    verify_lir_data(func)
}

/// Verify raw `Function` data against all L2 L-IR invariants before sealing.
pub fn verify_lir_data(func: &Function) -> Result<(), VerifyError> {
    verify_core(func, true).map(|_| ())
}

/// Verify structural integrity, block-argument arities, and SSA dominance (stage-neutral S-IR check).
pub fn verify_function(func: &Function) -> Result<(), VerifyError> {
    verify_core(func, false).map(|_| ())
}

/// Strict per-pass verifier (`KFRC_VERIFY_EACH_PASS=1`): checks all structural, SSA, type/bank,
/// and table invariants PLUS fresh `DomTree`/CFG metadata consistency (`has_loops`, `deref_args`).
pub fn verify_function_strict(func: &Function) -> Result<(), VerifyError> {
    let dom = verify_core(func, false)?;

    if !func.deref_args.is_empty() && func.deref_args.len() != func.param_values.len() {
        return Err(err(
            Some(BlockId(0)),
            None,
            format!(
                "deref_args length ({}) != param_values length ({})",
                func.deref_args.len(),
                func.param_values.len()
            ),
        ));
    }

    if (func.protected_unique_mask & (1u64 << 63)) != 0 {
        return Err(err(
            Some(BlockId(0)),
            None,
            "protected_unique_mask has bit 63 set (exceeds MAX_TRACKED_UNIQUES = 63)",
        ));
    }

    // Verify `has_loops` consistency against fresh RPO back-edge detection (reusing `dom`).
    let mut actual_has_back_edge = false;
    for &bb in &dom.rpo {
        let bb_pos = dom.rpo_pos[bb.index()];
        func.blocks[bb.index()].term.for_each_target(|t| {
            let t_pos = dom.rpo_pos[t.block.index()];
            if t_pos != u32::MAX && t_pos <= bb_pos {
                actual_has_back_edge = true;
            }
        });
    }
    if actual_has_back_edge && !func.has_loops {
        return Err(err(
            None,
            None,
            "CFG contains a back-edge but Function::has_loops is false",
        ));
    }

    Ok(())
}

fn verify_core(func: &Function, is_lir: bool) -> Result<DomTree, VerifyError> {
    if func.blocks.is_empty() {
        return Err(err(None, None, "function has no basic blocks"));
    }
    let n_insts = func.num_insts();
    if func.insts().len() != func.tys().len() || func.insts().len() != func.facts().len() {
        return Err(err(
            None,
            None,
            "columnar arrays (insts/tys/facts) have mismatched lengths",
        ));
    }
    if func.param_values.len() != func.param_tys.len() {
        return Err(err(
            Some(BlockId(0)),
            None,
            format!(
                "param_values length ({}) != param_tys length ({})",
                func.param_values.len(),
                func.param_tys.len()
            ),
        ));
    }
    if !func.blocks[0].params.is_empty() {
        return Err(err(
            Some(BlockId(0)),
            None,
            "entry block bb0 must not have BlockParams",
        ));
    }
    // Backend v3 S10: Pillar 2 internal calling convention legality gates.
    match func.calling_conv {
        crate::ir::CallingConv::ColdPreserveMost => {
            if !func.is_nounwind {
                return Err(err(
                    Some(BlockId(0)),
                    None,
                    "CallingConv::ColdPreserveMost requires Function::is_nounwind == true (Pillar 6 / S10 gate)",
                ));
            }
            if func.abi.c_variadic {
                return Err(err(
                    Some(BlockId(0)),
                    None,
                    "CallingConv::ColdPreserveMost is forbidden on C variadic functions",
                ));
            }
        }
        crate::ir::CallingConv::WideMultiRegReturn { gprs, xmms } => {
            if gprs > 6 || xmms > 2 || (gprs == 0 && xmms == 0) {
                return Err(err(
                    Some(BlockId(0)),
                    None,
                    format!(
                        "CallingConv::WideMultiRegReturn register budget out of bounds (gprs={gprs}, xmms={xmms}; max 6 GPR + 2 XMM)"
                    ),
                ));
            }
            if func.abi.c_variadic {
                return Err(err(
                    Some(BlockId(0)),
                    None,
                    "CallingConv::WideMultiRegReturn is forbidden on C variadic functions",
                ));
            }
        }
        crate::ir::CallingConv::SysV | crate::ir::CallingConv::DualChannelResult { .. } => {}
    }

    // Map each ValueId -> (defining BlockId, position within block; 0 for entry params).
    let mut def_block = vec![BlockId::NONE; n_insts];
    let mut def_pos = vec![0u32; n_insts];

    check_valid_ty(func, func.return_ty, Some(BlockId(0)), None)?;
    for (pi, &p) in func.param_values.iter().enumerate() {
        if p.index() >= n_insts {
            return Err(err(
                Some(BlockId(0)),
                Some(p),
                "entry parameter ValueId out of bounds",
            ));
        }
        check_valid_ty(func, func.ty(p), Some(BlockId(0)), Some(p))?;
        let rec = func.inst(p);
        if rec.op != Opcode::Param {
            return Err(err(
                Some(BlockId(0)),
                Some(p),
                "entry parameter does not have Opcode::Param",
            ));
        }
        if rec.aux != pi as u32 {
            return Err(err(
                Some(BlockId(0)),
                Some(p),
                format!("entry Param.aux ({}) != parameter index ({pi})", rec.aux),
            ));
        }
        check_float_fact(func, p, BlockId(0))?;
        def_block[p.index()] = BlockId(0);
        def_pos[p.index()] = 0;
    }

    for (bi, block) in func.blocks.iter().enumerate() {
        let bb = BlockId(bi as u32);
        for (pi, &p) in block.params.iter().enumerate() {
            if p.index() >= n_insts {
                return Err(err(Some(bb), Some(p), "block parameter out of bounds"));
            }
            check_valid_ty(func, func.ty(p), Some(bb), Some(p))?;
            let rec = func.inst(p);
            if rec.op != Opcode::BlockParam {
                return Err(err(Some(bb), Some(p), "block param is not Opcode::BlockParam"));
            }
            if rec.aux != pi as u32 || rec.a != bb.0 {
                return Err(err(
                    Some(bb),
                    Some(p),
                    format!(
                        "BlockParam metadata mismatch: aux={} (expected {pi}), block={} (expected {})",
                        rec.aux, rec.a, bb.0
                    ),
                ));
            }
            if def_block[p.index()].is_valid() {
                return Err(err(
                    Some(bb),
                    Some(p),
                    "duplicate definition of block parameter",
                ));
            }
            check_float_fact(func, p, bb)?;
            def_block[p.index()] = bb;
            def_pos[p.index()] = pi as u32 + 1;
        }
        let base = block.params.len() as u32 + 1;
        for (ii, &v) in block.insts.iter().enumerate() {
            if v.index() >= n_insts {
                return Err(err(Some(bb), Some(v), "instruction ValueId out of bounds"));
            }
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            if matches!(rec.op, Opcode::Param | Opcode::BlockParam) {
                return Err(err(
                    Some(bb),
                    Some(v),
                    format!("{:?} must not appear inside block.insts", rec.op),
                ));
            }
            if def_block[v.index()].is_valid() {
                return Err(err(Some(bb), Some(v), "duplicate SSA definition"));
            }
            def_block[v.index()] = bb;
            def_pos[v.index()] = base + ii as u32;
        }
    }

    let dom = DomTree::build(func);

    let check_use = |use_bb: BlockId, use_pos: u32, used: ValueId| -> Result<(), VerifyError> {
        if !used.is_valid() || used.index() >= n_insts {
            return Err(err(
                Some(use_bb),
                Some(used),
                "operand ValueId out of bounds",
            ));
        }
        if func.inst(used).is_dead() {
            return Err(err(
                Some(use_bb),
                Some(used),
                "live instruction uses a dead value",
            ));
        }
        let dbb = def_block[used.index()];
        if !dbb.is_valid() {
            return Err(err(Some(use_bb), Some(used), "use of undefined SSA value"));
        }
        if dbb == use_bb {
            if def_pos[used.index()] >= use_pos {
                return Err(err(
                    Some(use_bb),
                    Some(used),
                    "intra-block use precedes definition",
                ));
            }
        } else if !dom.dominates(dbb, use_bb) {
            return Err(err(
                Some(use_bb),
                Some(used),
                format!("definition in {dbb} does not dominate use in {use_bb}"),
            ));
        }
        Ok(())
    };

    for &bb in &dom.rpo {
        let block = &func.blocks[bb.index()];
        let base = block.params.len() as u32 + 1;
        for (ii, &v) in block.insts.iter().enumerate() {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            let pos = base + ii as u32;

            // Invariant 6: L-IR must contain zero S-IR-only opcodes.
            if is_lir && rec.op.is_sir_only() {
                return Err(err(
                    Some(bb),
                    Some(v),
                    format!("S-IR-only opcode {:?} is forbidden in LirFunction", rec.op),
                ));
            }

            // Invariant 1a: `extra` slice bounds check BEFORE indexing `for_each_operand`.
            if rec.op.uses_extra_slice() {
                let end = (rec.a as usize).checked_add(rec.b as usize);
                if end.is_none_or(|e| e > func.extra.len()) {
                    return Err(err(
                        Some(bb),
                        Some(v),
                        format!(
                            "extra slice [{}..+{}) out of bounds (extra.len() = {})",
                            rec.a,
                            rec.b,
                            func.extra.len()
                        ),
                    ));
                }
            }

            // Invariant 1b & 4: `TyId` bounds, float width, and float fact isolation.
            check_valid_ty(func, func.ty(v), Some(bb), Some(v))?;
            check_float_fact(func, v, bb)?;

            // Invariant 7 (`rust_semantic_lattice_plan.md` §6.2): Never allow Store or CopyBytes
            // to target a read-only `AliasDomain::Frozen` or `READONLY_CONST` domain!
            if matches!(rec.op, Opcode::Store | Opcode::CopyBytes)
                && rec.alias.is_frozen_or_const()
            {
                return Err(err(
                    Some(bb),
                    Some(v),
                    format!(
                        "write opcode {:?} targets read-only AliasDomain {}",
                        rec.op, rec.alias
                    ),
                ));
            }

            // Invariant 1c & 5: Table index bounds, aux discriminants, and `inst_flags`.
            match rec.op {
                Opcode::Const if (rec.aux as usize) >= func.consts.len() => {
                    return Err(err(
                        Some(bb),
                        Some(v),
                        format!("ConstId {} out of bounds ({})", rec.aux, func.consts.len()),
                    ));
                }
                Opcode::SlotAddr | Opcode::StorageLive | Opcode::StorageDead
                    if (rec.aux as usize) >= func.slots.len() =>
                {
                    return Err(err(
                        Some(bb),
                        Some(v),
                        format!("SlotId {} out of bounds ({})", rec.aux, func.slots.len()),
                    ));
                }
                Opcode::SymbolAddr | Opcode::TlsAddr if (rec.aux as usize) >= func.symbols.len() => {
                    return Err(err(
                        Some(bb),
                        Some(v),
                        format!("SymbolId {} out of bounds ({})", rec.aux, func.symbols.len()),
                    ));
                }
                Opcode::Call if (rec.aux as usize) >= func.callees.len() => {
                    return Err(err(
                        Some(bb),
                        Some(v),
                        format!("CalleeId {} out of bounds ({})", rec.aux, func.callees.len()),
                    ));
                }
                Opcode::CallIndirect if (rec.aux as usize) >= func.indirect_abis.len() => {
                    return Err(err(
                        Some(bb),
                        Some(v),
                        format!(
                            "indirect_abis index {} out of bounds ({})",
                            rec.aux,
                            func.indirect_abis.len()
                        ),
                    ));
                }
                Opcode::IntIntrinsic if (rec.aux as usize) >= func.intrinsics.len() => {
                    return Err(err(
                        Some(bb),
                        Some(v),
                        format!(
                            "intrinsics index {} out of bounds ({})",
                            rec.aux,
                            func.intrinsics.len()
                        ),
                    ));
                }
                Opcode::InlineAsm => {
                    if (rec.aux as usize) >= func.inline_asms.len() {
                        return Err(err(
                            Some(bb),
                            Some(v),
                            format!(
                                "InlineAsmId {} out of bounds ({})",
                                rec.aux,
                                func.inline_asms.len()
                            ),
                        ));
                    }
                    if !rec.is_pinned() {
                        return Err(err(Some(bb), Some(v), "InlineAsm must be PINNED"));
                    }
                }
                Opcode::BinOp => {
                    let Some(bop) = try_decode_binop(rec.aux) else {
                        return Err(err(
                            Some(bb),
                            Some(v),
                            format!("invalid BinaryOp discriminant {}", rec.aux),
                        ));
                    };
                    let is_float =
                        matches!(func.types.shape(func.ty(v)), TypeShape::Float { .. });
                    if !is_float
                        && matches!(bop, BinaryOp::Div | BinaryOp::Rem | BinaryOp::DivExact)
                        && !rec.is_pinned()
                    {
                        return Err(err(
                            Some(bb),
                            Some(v),
                            format!("trapping integer BinOp({bop:?}) must be PINNED"),
                        ));
                    }
                }
                Opcode::CheckedBinOp => {
                    if try_decode_binop(rec.aux).is_none() {
                        return Err(err(
                            Some(bb),
                            Some(v),
                            format!("invalid CheckedBinOp discriminant {}", rec.aux),
                        ));
                    }
                }
                Opcode::UnaryOp => {
                    if try_decode_unop(rec.aux).is_none() {
                        return Err(err(
                            Some(bb),
                            Some(v),
                            format!("invalid UnaryOp discriminant {}", rec.aux),
                        ));
                    }
                }
                Opcode::Cast => {
                    if try_decode_cast(rec.aux).is_none() {
                        return Err(err(
                            Some(bb),
                            Some(v),
                            format!("invalid CastKind discriminant {}", rec.aux),
                        ));
                    }
                    if rec.is_signed() {
                        return Err(err(
                            Some(bb),
                            Some(v),
                            "Opcode::Cast must not set inst_flags::SIGNED (L30)",
                        ));
                    }
                }
                Opcode::FloatIntrinsic => {
                    if try_decode_float_intrinsic(rec.aux).is_none() {
                        return Err(err(
                            Some(bb),
                            Some(v),
                            format!("invalid FloatIntrinsic discriminant {}", rec.aux),
                        ));
                    }
                }
                Opcode::BoundsCheck => {
                    if !rec.is_pinned() {
                        return Err(err(
                            Some(bb),
                            Some(v),
                            format!("{:?} must be PINNED", rec.op),
                        ));
                    }
                }
                Opcode::HeapAlloc => {
                    if !rec.is_pinned() {
                        return Err(err(Some(bb), Some(v), "HeapAlloc must be PINNED"));
                    }
                    if rec.aux >= 2 && (rec.aux as usize) >= func.heap_allocs.len() {
                        return Err(err(
                            Some(bb),
                            Some(v),
                            format!(
                                "HeapAlloc aux id {} out of range (heap_allocs len {})",
                                rec.aux,
                                func.heap_allocs.len()
                            ),
                        ));
                    }
                }
                Opcode::HeapFree => {
                    if !rec.is_pinned() {
                        return Err(err(Some(bb), Some(v), "HeapFree must be PINNED"));
                    }
                    if rec.b != 3 {
                        return Err(err(
                            Some(bb),
                            Some(v),
                            format!(
                                "HeapFree requires 3 extra operands [ptr, size, align], got {}",
                                rec.b
                            ),
                        ));
                    }
                }
                _ => {}
            }

            // Check operand dominance before reading operand types.
            let mut op_err = None;
            func.for_each_operand(v, |op| {
                if op_err.is_none()
                    && let Err(e) = check_use(bb, pos, op)
                {
                    op_err = Some(e);
                }
            });
            if let Some(e) = op_err {
                return Err(e);
            }

            // Invariant 3: Bank / ValueRepr contracts.
            match rec.op {
                Opcode::CheckedBinOp
                    if is_lir
                        && matches!(func.scalar_int_info(func.ty(ValueId(rec.a))), Some((128, _))) =>
                {
                    return Err(err(
                        Some(bb),
                        Some(v),
                        "128-bit checked results must be split before instruction selection",
                    ));
                }
                Opcode::Copy => {
                    let src = ValueId(rec.a);
                    check_scalar_value_compat(func, func.ty(v), func.ty(src), "Copy", bb, v)?;
                }
                Opcode::PackWords => {
                    if func.vec_width_bits(func.ty(v)).is_some()
                        || func.vec_width_bits(func.ty(ValueId(rec.a))).is_some()
                        || func.vec_width_bits(func.ty(ValueId(rec.b))).is_some()
                    {
                        return Err(err(
                            Some(bb),
                            Some(v),
                            "PackWords is forbidden on TypeShape::Simd vectors",
                        ));
                    }
                }
                Opcode::ExtractWord => {
                    if func.vec_width_bits(func.ty(v)).is_some()
                        || func.vec_width_bits(func.ty(ValueId(rec.a))).is_some()
                    {
                        return Err(err(
                            Some(bb),
                            Some(v),
                            "ExtractWord is forbidden on TypeShape::Simd vectors",
                        ));
                    }
                }
                Opcode::VecUnary | Opcode::VecBinOp | Opcode::VecOp3 => {
                    let Some(sop) = SimdOp::from_payload(rec.aux) else {
                        return Err(err(
                            Some(bb),
                            Some(v),
                            format!("invalid SimdOp payload {:#x}", rec.aux),
                        ));
                    };
                    let expected = match rec.op {
                        Opcode::VecUnary => 1,
                        Opcode::VecBinOp => 2,
                        Opcode::VecOp3 => 3,
                        _ => unreachable!(),
                    };
                    if sop.arity() != expected {
                        return Err(err(
                            Some(bb),
                            Some(v),
                            format!(
                                "{:?} has SimdOp {:?} with arity {}, expected {}",
                                rec.op,
                                sop,
                                sop.arity(),
                                expected
                            ),
                        ));
                    }
                    if rec.op == Opcode::VecOp3 && rec.b != 3 {
                        return Err(err(
                            Some(bb),
                            Some(v),
                            format!("VecOp3 requires extra slice len == 3, got {}", rec.b),
                        ));
                    }
                    // Invariant 6b: L-IR target-feature legality gate (`simd_legality` +
                    // Backend v3 M5 S6 `BlockFeatureGate` dominance invariant).
                    if is_lir {
                        let first_op = if rec.op == Opcode::VecOp3 {
                            ValueId(func.extra_slice(rec.a, rec.b)[0])
                        } else {
                            ValueId(rec.a)
                        };
                        let width = if matches!(sop, kfrc_body::Simd128Op::Extract128(_)) {
                            func.vec_width_bits(func.ty(first_op)).unwrap_or(256)
                        } else {
                            func.vec_width_bits(func.ty(v))
                                .or_else(|| func.vec_width_bits(func.ty(first_op)))
                                .unwrap_or(128)
                        };
                        let extra_bits = block.required_features;
                        let missing_from_fn = extra_bits & !func.target_features.known_bits();
                        if missing_from_fn != 0 {
                            // S6: A CPUID feature-gated block MUST NOT be the entry block and
                            // MUST be strictly dominated by an `is_feature_guard` block!
                            if bb == BlockId(0) {
                                return Err(err(
                                    Some(bb),
                                    Some(v),
                                    "S6 BlockFeatureGate violation: entry block bb0 cannot require unguarded target features".to_owned(),
                                ));
                            }
                            let mut has_dom_guard = false;
                            let mut cur = dom.idom[bb.index()];
                            let mut steps = 0usize;
                            while cur != BlockId::NONE && steps <= func.blocks.len() {
                                if func.blocks[cur.index()].is_feature_guard {
                                    has_dom_guard = true;
                                    break;
                                }
                                if cur == BlockId(0) {
                                    break;
                                }
                                cur = dom.idom[cur.index()];
                                steps += 1;
                            }
                            if !has_dom_guard {
                                return Err(err(
                                    Some(bb),
                                    Some(v),
                                    format!(
                                        "S6 BlockFeatureGate violation: block requires feature bits {extra_bits:#x} without a dominating feature guard"
                                    ),
                                ));
                            }
                        }
                        let eff_features = if extra_bits == 0 {
                            func.target_features.clone()
                        } else {
                            func.target_features.with_known_bits(extra_bits)
                        };
                        let leg = simd_legality(sop, width, &eff_features);
                        if leg != SimdLegality::Native {
                            return Err(err(
                                Some(bb),
                                Some(v),
                                format!(
                                    "illegal SIMD op {sop:?} at width {width}-bit for target_features ({leg:?})"
                                ),
                            ));
                        }
                    }
                }
                _ => {}
            }
        }

        let term_pos = base + block.insts.len() as u32 + 1;
        match &block.term {
            Terminator::Branch { cond, .. } => check_use(bb, term_pos, *cond)?,
            Terminator::Switch {
                discriminant,
                cases,
                ..
            } => {
                check_use(bb, term_pos, *discriminant)?;
                let mut seen: HashSet<u64> = HashSet::default();
                for &(key, _) in cases {
                    if !seen.insert(key) {
                        return Err(err(
                            Some(bb),
                            None,
                            format!("Switch has duplicate case key {key}"),
                        ));
                    }
                }
            }
            Terminator::Return(Some(v)) => {
                check_use(bb, term_pos, *v)?;
                if !matches!(func.abi.ret, PassMode::Ignore | PassMode::Indirect) {
                    check_scalar_value_compat(
                        func,
                        func.return_ty,
                        func.ty(*v),
                        "Return",
                        bb,
                        *v,
                    )?;
                }
            }
            _ => {}
        }

        let mut target_err = None;
        block.term.for_each_target(|t| {
            if target_err.is_some() {
                return;
            }
            if t.block.index() >= func.blocks.len() {
                target_err = Some(err(
                    Some(bb),
                    None,
                    format!("jump target {} out of bounds", t.block),
                ));
                return;
            }
            let edge_end = (t.args.start as usize).checked_add(t.args.len as usize);
            if edge_end.is_none_or(|e| e > func.edge_args.len()) {
                target_err = Some(err(
                    Some(bb),
                    None,
                    format!(
                        "edge_args range [{}..+{}) out of bounds (edge_args.len() = {})",
                        t.args.start,
                        t.args.len,
                        func.edge_args.len()
                    ),
                ));
                return;
            }
            let expected = func.blocks[t.block.index()].params.len();
            let got = t.args.len as usize;
            if expected != got {
                target_err = Some(err(
                    Some(bb),
                    None,
                    format!("edge {bb} -> {} passes {got} args, expected {expected}", t.block),
                ));
                return;
            }
            let params = &func.blocks[t.block.index()].params;
            for (&arg, &bp) in func.edge_arg_slice(t.args).iter().zip(params.iter()) {
                if let Err(e) = check_use(bb, term_pos, arg) {
                    target_err = Some(e);
                    return;
                }
                if let Err(e) =
                    check_scalar_value_compat(func, func.ty(bp), func.ty(arg), "edge arg", bb, arg)
                {
                    target_err = Some(e);
                    return;
                }
            }
        });
        if let Some(e) = target_err {
            return Err(e);
        }
    }

    Ok(dom)
}

/// Invariant 4: IEEE-754 `Float` values must never carry `UnsignedRange` or `NonNull` facts.
fn check_float_fact(func: &Function, v: ValueId, bb: BlockId) -> Result<(), VerifyError> {
    if matches!(func.types.shape(func.ty(v)), TypeShape::Float { .. })
        && matches!(
            func.fact(v),
            ValueFact::UnsignedRange { .. } | ValueFact::NonNull
        )
    {
        return Err(err(
            Some(bb),
            Some(v),
            format!(
                "Float value carries forbidden integer/pointer fact {:?}",
                func.fact(v)
            ),
        ));
    }
    Ok(())
}
