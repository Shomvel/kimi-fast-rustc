//! Human-readable IR dumper for `kfrc-cfg` functions.

use std::fmt::Write as _;

use kfrc_body::TypeOracle as _;

use crate::ir::{
    ConstData, Function, JumpTarget, Opcode, Terminator, ValueFact, decode_binop, decode_cast,
    decode_simd_op, decode_unop,
};

pub fn dump_function(func: &Function) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "fn {}({:?}, loops={}) -> {} {{",
        func.symbol,
        func.calling_conv,
        func.has_loops,
        func.types.describe(func.return_ty)
    );
    if !func.param_values.is_empty() {
        let _ = write!(out, "  params:");
        for &p in &func.param_values {
            let _ = write!(
                out,
                " {}: {} [{}]",
                p,
                func.types.describe(func.ty(p)),
                func.inst(p).alias
            );
        }
        out.push('\n');
    }
    for (si, slot) in func.slots.iter().enumerate() {
        let _ = writeln!(
            out,
            "  slot s{si}: {} (size={}, align={}, {})",
            func.types.describe(slot.ty),
            slot.size,
            slot.align,
            slot.alias
        );
    }

    for (bi, block) in func.blocks.iter().enumerate() {
        let _ = write!(out, "  bb{bi}(");
        for (pi, &p) in block.params.iter().enumerate() {
            if pi > 0 {
                out.push_str(", ");
            }
            let _ = write!(out, "{p}: {}", func.types.describe(func.ty(p)));
        }
        let _ = writeln!(
            out,
            "): ; depth={} cold={} esc_in={:#x}/{:#x}",
            block.loop_depth, block.is_cold, block.escape_in.locals, block.escape_in.uniques
        );
        for &v in &block.insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            let _ = write!(
                out,
                "    {v}: {} = ",
                func.types.describe(func.ty(v))
            );
            match rec.op {
                Opcode::Const => match &func.consts[rec.aux as usize] {
                    ConstData::Scalar(c) => {
                        let _ = write!(out, "const {c}");
                    }
                    ConstData::VecZero => {
                        let _ = write!(out, "const vec_zero");
                    }
                    ConstData::ZeroSized => {
                        let _ = write!(out, "const zst");
                    }
                    ConstData::SymbolAddress { symbol, addend } => {
                        let _ = write!(out, "const &{}+{addend}", func.symbols[symbol.index()]);
                    }
                },
                Opcode::BinOp => {
                    let _ = write!(
                        out,
                        "binop.{:?} v{}, v{}",
                        decode_binop(rec.aux),
                        rec.a,
                        rec.b
                    );
                }
                Opcode::CheckedBinOp => {
                    let _ = write!(
                        out,
                        "checked.{:?} v{}, v{}",
                        decode_binop(rec.aux),
                        rec.a,
                        rec.b
                    );
                }
                Opcode::UnaryOp => {
                    let _ = write!(out, "unop.{:?} v{}", decode_unop(rec.aux), rec.a);
                }
                Opcode::Cast => {
                    let _ = write!(out, "cast.{:?} v{}", decode_cast(rec.aux), rec.a);
                }
                Opcode::Select => {
                    let _ = write!(out, "select v{}, v{}, v{}", rec.aux, rec.a, rec.b);
                }
                Opcode::VecUnary => {
                    let _ = write!(out, "vec_unary.{:?} v{}", decode_simd_op(rec.aux), rec.a);
                }
                Opcode::VecBinOp => {
                    let _ = write!(
                        out,
                        "vec_binop.{:?} v{}, v{}",
                        decode_simd_op(rec.aux),
                        rec.a,
                        rec.b
                    );
                }
                Opcode::VecOp3 => {
                    let ops = func.extra_slice(rec.a, rec.b);
                    let _ = write!(out, "vec_op3.{:?}(", decode_simd_op(rec.aux));
                    for (i, &op) in ops.iter().enumerate() {
                        if i > 0 {
                            out.push_str(", ");
                        }
                        let _ = write!(out, "v{op}");
                    }
                    out.push(')');
                }
                Opcode::MakeAggregate => {
                    let _ = write!(out, "make_agg(");
                    for (i, &op) in func.extra_slice(rec.a, rec.b).iter().enumerate() {
                        if i > 0 {
                            out.push_str(", ");
                        }
                        let _ = write!(out, "v{op}");
                    }
                    out.push(')');
                }
                Opcode::Field => {
                    let _ = write!(out, "field.{} v{}", rec.aux, rec.a);
                }
                Opcode::UpdateField => {
                    let _ = write!(out, "update_field.{} v{}, v{}", rec.aux, rec.a, rec.b);
                }
                Opcode::MakeVariant => {
                    let _ = write!(out, "make_variant.{}(", rec.aux);
                    for (i, &op) in func.extra_slice(rec.a, rec.b).iter().enumerate() {
                        if i > 0 {
                            out.push_str(", ");
                        }
                        let _ = write!(out, "v{op}");
                    }
                    out.push(')');
                }
                Opcode::Discriminant => {
                    let _ = write!(out, "discriminant v{}", rec.a);
                }
                Opcode::VariantPayload => {
                    let _ = write!(out, "variant_payload.v{}[{}] v{}", rec.aux, rec.b, rec.a);
                }
                Opcode::MakeSlice => {
                    let _ = write!(out, "make_slice(v{}, v{})", rec.a, rec.b);
                }
                Opcode::SlicePtr => {
                    let _ = write!(out, "slice_ptr v{}", rec.a);
                }
                Opcode::SliceLen => {
                    let _ = write!(out, "slice_len v{}", rec.a);
                }
                Opcode::SlotAddr => {
                    let _ = write!(out, "slot_addr s{}", rec.aux);
                }
                Opcode::FieldAddr => {
                    let _ = write!(out, "field_addr.+{} v{}", rec.aux, rec.a);
                }
                Opcode::IndexAddr => {
                    let _ = write!(out, "index_addr(stride={}) v{}, v{}", rec.aux, rec.a, rec.b);
                }
                Opcode::Load => {
                    let _ = write!(out, "load.+{} v{} [{}]", rec.aux, rec.a, rec.alias);
                }
                Opcode::Store => {
                    let _ = write!(
                        out,
                        "store.+{} v{}, v{} [{}]",
                        rec.aux, rec.a, rec.b, rec.alias
                    );
                }
                Opcode::BoundsCheck => {
                    let _ = write!(out, "bounds_check v{} < v{}", rec.a, rec.b);
                }
                Opcode::HeapAlloc => {
                    let decl = func.heap_alloc_decl(rec.aux);
                    let kind = if decl.zeroed {
                        "heap_alloc_zeroed"
                    } else {
                        "heap_alloc"
                    };
                    let _ = write!(
                        out,
                        "{kind}<{:?}>(size=v{}, align=v{}) [{}]",
                        decl.kind, rec.a, rec.b, rec.alias
                    );
                }
                Opcode::HeapFree => {
                    let ops = func.extra_slice(rec.a, rec.b);
                    if ops.len() >= 3 {
                        let _ = write!(
                            out,
                            "heap_free(v{}, size=v{}, align=v{}) [{}]",
                            ops[0], ops[1], ops[2], rec.alias
                        );
                    } else {
                        let _ = write!(out, "heap_free({ops:?}) [{}]", rec.alias);
                    }
                }
                Opcode::Call => {
                    let callee = &func.callees[rec.aux as usize];
                    let _ = write!(out, "call @{}(", callee.symbol);
                    for (i, &op) in func.extra_slice(rec.a, rec.b).iter().enumerate() {
                        if i > 0 {
                            out.push_str(", ");
                        }
                        let _ = write!(out, "v{op}");
                    }
                    out.push(')');
                }
                Opcode::InlineAsm => {
                    let _ = write!(out, "inline_asm#{}(", rec.aux);
                    for (i, &op) in func.extra_slice(rec.a, rec.b).iter().enumerate() {
                        if i > 0 {
                            out.push_str(", ");
                        }
                        let _ = write!(out, "v{op}");
                    }
                    out.push(')');
                }
                other => {
                    let _ = write!(out, "{other:?}(aux={}, a={}, b={})", rec.aux, rec.a, rec.b);
                }
            }
            let fact = func.fact(v);
            if fact != ValueFact::Unknown {
                let _ = write!(out, "  ; fact={fact:?}");
            }
            let _ = writeln!(out, "  ; uses={}", rec.uses);
        }
        let _ = write!(out, "    ");
        format_term(&mut out, func, &block.term);
        out.push('\n');
    }
    out.push_str("}\n");
    out
}

fn format_target(out: &mut String, func: &Function, t: JumpTarget) {
    let _ = write!(out, "{}", t.block);
    let args = func.edge_arg_slice(t.args);
    if !args.is_empty() {
        out.push('(');
        for (i, &a) in args.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            let _ = write!(out, "{a}");
        }
        out.push(')');
    }
}

fn format_term(out: &mut String, func: &Function, term: &Terminator) {
    match term {
        Terminator::Goto(t) => {
            out.push_str("goto ");
            format_target(out, func, *t);
        }
        Terminator::Branch {
            cond,
            then_target,
            else_target,
        } => {
            let _ = write!(out, "br {cond} ? ");
            format_target(out, func, *then_target);
            out.push_str(" : ");
            format_target(out, func, *else_target);
        }
        Terminator::Switch {
            discriminant,
            cases,
            otherwise,
        } => {
            let _ = write!(out, "switch {discriminant} [");
            for (val, t) in cases {
                let _ = write!(out, "{val} => ");
                format_target(out, func, *t);
                out.push_str(", ");
            }
            out.push_str("_ => ");
            format_target(out, func, *otherwise);
            out.push(']');
        }
        Terminator::Return(Some(v)) => {
            let _ = write!(out, "ret {v}");
        }
        Terminator::Return(None) => {
            out.push_str("ret");
        }
        Terminator::Trap { reason } => {
            let _ = write!(out, "trap({reason:?})");
        }
        Terminator::Unreachable => {
            out.push_str("unreachable");
        }
    }
}
