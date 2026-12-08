//! Fast structural and SSA dominance verifier for `kfrc-cfg` functions.

use std::fmt;

use kfrc_body::{PassMode, SimdOp, TyId, TypeOracle, TypeShape};

use crate::ir::{BlockId, DomTree, Function, Opcode, Terminator, ValueId};

/// L41: Validate scalar SSA value replacement compatibility between a target type
/// (`return_ty`, `BlockParam` ty, or `Copy` dst ty) and a source value type.
/// Rejects silent scalar width truncation/widening (`256:u64 -> u8`) and cross-bank
/// scalar mismatches (`Float <-> Int/Bool/Char/Ptr`) without an explicit `Cast`.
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
    let d = func.types.shape(dst_ty);
    let s = func.types.shape(src_ty);
    let d_vec = func.vec_width_bits(dst_ty);
    let s_vec = func.vec_width_bits(src_ty);
    if d_vec.is_some() || s_vec.is_some() {
        if d_vec != s_vec {
            return Err(VerifyError {
                block: Some(block),
                value: Some(value),
                message: format!(
                    "{ctx} vector bank/width mismatch: expected `{}`, got `{}` without explicit Cast",
                    func.types.describe(dst_ty),
                    func.types.describe(src_ty),
                ),
            });
        }
        return Ok(());
    }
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
        (
            TypeShape::Int { width: dw, .. },
            TypeShape::Int { width: sw, .. },
        ) => dw.bits(64) != sw.bits(64),
        (TypeShape::Bool, TypeShape::Int { width, .. })
        | (TypeShape::Int { width, .. }, TypeShape::Bool) => width.bits(64) != 8,
        (TypeShape::Char, TypeShape::Int { width, .. })
        | (TypeShape::Int { width, .. }, TypeShape::Char) => width.bits(64) != 32,
        (TypeShape::Bool, TypeShape::Char) | (TypeShape::Char, TypeShape::Bool) => true,
        _ => false,
    };
    if incompat {
        return Err(VerifyError {
            block: Some(block),
            value: Some(value),
            message: format!(
                "{ctx} scalar type mismatch: expected `{}`, got `{}` without explicit Cast",
                func.types.describe(dst_ty),
                func.types.describe(src_ty),
            ),
        });
    }
    Ok(())
}

/// L20: Reject unsupported floating-point widths (`f16`, `f128`).
fn check_supported_ty(
    func: &Function,
    ty: TyId,
    block: Option<BlockId>,
    value: Option<ValueId>,
) -> Result<(), VerifyError> {
    if let TypeShape::Float { bits } = func.types.shape(ty)
        && *bits != 32
        && *bits != 64
    {
        return Err(VerifyError {
            block,
            value,
            message: format!("unsupported float width f{bits}"),
        });
    }
    Ok(())
}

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

/// Verify structural integrity, block-argument arities, and SSA dominance.
pub fn verify_function(func: &Function) -> Result<(), VerifyError> {
    verify_function_with_dom(func).map(|_| ())
}

fn verify_function_with_dom(func: &Function) -> Result<DomTree, VerifyError> {
    if func.blocks.is_empty() {
        return Err(VerifyError {
            block: None,
            value: None,
            message: "function has no basic blocks".into(),
        });
    }
    if func.insts.len() != func.tys.len() || func.insts.len() != func.facts.len() {
        return Err(VerifyError {
            block: None,
            value: None,
            message: "columnar arrays (insts/tys/facts) have mismatched lengths".into(),
        });
    }

    // Map each ValueId -> (defining BlockId, position within block; 0 for entry params/block params).
    let mut def_block = vec![BlockId::NONE; func.insts.len()];
    let mut def_pos = vec![0u32; func.insts.len()];

    check_supported_ty(func, func.return_ty, Some(BlockId(0)), None)?;
    for &p in &func.param_values {
        if p.index() >= func.insts.len() {
            return Err(VerifyError {
                block: Some(BlockId(0)),
                value: Some(p),
                message: "entry parameter ValueId out of bounds".into(),
            });
        }
        check_supported_ty(func, func.ty(p), Some(BlockId(0)), Some(p))?;
        if func.insts[p.index()].op != Opcode::Param {
            return Err(VerifyError {
                block: Some(BlockId(0)),
                value: Some(p),
                message: "entry parameter does not have Opcode::Param".into(),
            });
        }
        def_block[p.index()] = BlockId(0);
        def_pos[p.index()] = 0;
    }

    for (bi, block) in func.blocks.iter().enumerate() {
        let bb = BlockId(bi as u32);
        for (pi, &p) in block.params.iter().enumerate() {
            if p.index() >= func.insts.len() {
                return Err(VerifyError {
                    block: Some(bb),
                    value: Some(p),
                    message: "block parameter out of bounds".into(),
                });
            }
            if func.insts[p.index()].op != Opcode::BlockParam {
                return Err(VerifyError {
                    block: Some(bb),
                    value: Some(p),
                    message: "block param is not Opcode::BlockParam".into(),
                });
            }
            if def_block[p.index()].is_valid() {
                return Err(VerifyError {
                    block: Some(bb),
                    value: Some(p),
                    message: "duplicate definition of block parameter".into(),
                });
            }
            def_block[p.index()] = bb;
            def_pos[p.index()] = pi as u32 + 1;
        }
        let base = block.params.len() as u32 + 1;
        for (ii, &v) in block.insts.iter().enumerate() {
            if v.index() >= func.insts.len() {
                return Err(VerifyError {
                    block: Some(bb),
                    value: Some(v),
                    message: "instruction ValueId out of bounds".into(),
                });
            }
            if func.insts[v.index()].is_dead() {
                continue;
            }
            if def_block[v.index()].is_valid() {
                return Err(VerifyError {
                    block: Some(bb),
                    value: Some(v),
                    message: "duplicate SSA definition".into(),
                });
            }
            def_block[v.index()] = bb;
            def_pos[v.index()] = base + ii as u32;
        }
    }

    let dom = DomTree::build(func);

    let check_use = |use_bb: BlockId, use_pos: u32, used: ValueId| -> Result<(), VerifyError> {
        if !used.is_valid() || used.index() >= func.insts.len() {
            return Err(VerifyError {
                block: Some(use_bb),
                value: Some(used),
                message: "operand ValueId out of bounds".into(),
            });
        }
        if func.insts[used.index()].is_dead() {
            return Err(VerifyError {
                block: Some(use_bb),
                value: Some(used),
                message: "live instruction uses a dead value".into(),
            });
        }
        let dbb = def_block[used.index()];
        if !dbb.is_valid() {
            return Err(VerifyError {
                block: Some(use_bb),
                value: Some(used),
                message: "use of undefined SSA value".into(),
            });
        }
        if dbb == use_bb {
            if def_pos[used.index()] >= use_pos {
                return Err(VerifyError {
                    block: Some(use_bb),
                    value: Some(used),
                    message: "intra-block use precedes definition".into(),
                });
            }
        } else if !dom.dominates(dbb, use_bb) {
            return Err(VerifyError {
                block: Some(use_bb),
                value: Some(used),
                message: format!("definition in {dbb} does not dominate use in {use_bb}"),
            });
        }
        Ok(())
    };

    for &bb in &dom.rpo {
        let block = &func.blocks[bb.index()];
        let base = block.params.len() as u32 + 1;
        for (ii, &v) in block.insts.iter().enumerate() {
            let rec = func.insts[v.index()];
            if rec.is_dead() {
                continue;
            }
            let pos = base + ii as u32;
            check_supported_ty(func, func.ty(v), Some(bb), Some(v))?;
            if rec.op == Opcode::Copy {
                let src = ValueId(rec.a);
                check_use(bb, pos, src)?;
                check_scalar_value_compat(func, func.ty(v), func.ty(src), "Copy", bb, v)?;
            }
            if matches!(rec.op, Opcode::VecUnary | Opcode::VecBinOp | Opcode::VecOp3) {
                let Some(sop) = SimdOp::from_payload(rec.aux) else {
                    return Err(VerifyError {
                        block: Some(bb),
                        value: Some(v),
                        message: format!("invalid SimdOp payload {:#x}", rec.aux),
                    });
                };
                let expected = match rec.op {
                    Opcode::VecUnary => 1,
                    Opcode::VecBinOp => 2,
                    Opcode::VecOp3 => 3,
                    _ => unreachable!(),
                };
                if sop.arity() != expected {
                    return Err(VerifyError {
                        block: Some(bb),
                        value: Some(v),
                        message: format!(
                            "{:?} has SimdOp {:?} with arity {}, expected {}",
                            rec.op,
                            sop,
                            sop.arity(),
                            expected
                        ),
                    });
                }
                if rec.op == Opcode::VecOp3 && rec.b != 3 {
                    return Err(VerifyError {
                        block: Some(bb),
                        value: Some(v),
                        message: format!("VecOp3 requires extra slice len == 3, got {}", rec.b),
                    });
                }
            }
            let mut err = None;
            func.for_each_operand(v, |op| {
                if err.is_none()
                    && let Err(e) = check_use(bb, pos, op)
                {
                    err = Some(e);
                }
            });
            if let Some(e) = err {
                return Err(e);
            }
        }

        let term_pos = base + block.insts.len() as u32 + 1;
        match &block.term {
            Terminator::Branch { cond, .. } => check_use(bb, term_pos, *cond)?,
            Terminator::Switch { discriminant, .. } => check_use(bb, term_pos, *discriminant)?,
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
                target_err = Some(VerifyError {
                    block: Some(bb),
                    value: None,
                    message: format!("jump target {} out of bounds", t.block),
                });
                return;
            }
            let expected = func.blocks[t.block.index()].params.len();
            let got = t.args.len as usize;
            if expected != got {
                target_err = Some(VerifyError {
                    block: Some(bb),
                    value: None,
                    message: format!(
                        "edge {bb} -> {} passes {got} args, expected {expected}",
                        t.block
                    ),
                });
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

/// Strict per-pass verifier (`KFRC_VERIFY_EACH_PASS=1`): checks structural & SSA dominance
/// invariants PLUS fresh `DomTree`/CFG metadata consistency (back-edge `has_loops`, `deref_args`
/// length, callee/slot/const indices).
pub fn verify_function_strict(func: &Function) -> Result<(), VerifyError> {
    let dom = verify_function_with_dom(func)?;

    if !func.deref_args.is_empty() && func.deref_args.len() != func.param_values.len() {
        return Err(VerifyError {
            block: Some(BlockId(0)),
            value: None,
            message: format!(
                "deref_args length ({}) != param_values length ({})",
                func.deref_args.len(),
                func.param_values.len()
            ),
        });
    }

    // Verify all table indices (`ConstId`, `SlotId`, `CalleeId`) are in bounds for live insts.
    for (bi, block) in func.blocks.iter().enumerate() {
        let bb = BlockId(bi as u32);
        for &v in &block.insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::Const if (rec.aux as usize) >= func.consts.len() => {
                    return Err(VerifyError {
                        block: Some(bb),
                        value: Some(v),
                        message: format!("ConstId {} out of bounds ({})", rec.aux, func.consts.len()),
                    });
                }
                Opcode::SlotAddr if (rec.aux as usize) >= func.slots.len() => {
                    return Err(VerifyError {
                        block: Some(bb),
                        value: Some(v),
                        message: format!("SlotId {} out of bounds ({})", rec.aux, func.slots.len()),
                    });
                }
                Opcode::Call if (rec.aux as usize) >= func.callees.len() => {
                    return Err(VerifyError {
                        block: Some(bb),
                        value: Some(v),
                        message: format!("CalleeId {} out of bounds ({})", rec.aux, func.callees.len()),
                    });
                }
                Opcode::InlineAsm if (rec.aux as usize) >= func.inline_asms.len() => {
                    return Err(VerifyError {
                        block: Some(bb),
                        value: Some(v),
                        message: format!(
                            "InlineAsmId {} out of bounds ({})",
                            rec.aux,
                            func.inline_asms.len()
                        ),
                    });
                }
                _ => {}
            }
        }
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
        return Err(VerifyError {
            block: None,
            value: None,
            message: "CFG contains a back-edge but Function::has_loops is false".into(),
        });
    }

    Ok(())
}
