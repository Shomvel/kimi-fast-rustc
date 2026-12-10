use kfrc_cfg_ir::ir::Function;

/// Record the hint before ABI lowering turns the constructor into words or
/// niche bits. A join that returns its argument can represent both variants;
/// only the predecessor supplying a known Err receives the hint.
pub(super) fn mark_err_returns(f: &mut Function) {
    use kfrc_cfg_ir::ir::{Opcode, Terminator, ValueFact, ValueId};
    let (ret, sret) = match f.types.shape(f.return_ty) {
        kfrc_body::TypeShape::PlaceAddress { pointee }
            if f.slots.iter().any(|s| s.is_indirect_ret) =>
        {
            (*pointee, f.param_values.first().copied())
        }
        _ => (f.return_ty, None),
    };
    let Some(err) = f.types.semantic().result_err(ret) else {
        return;
    };
    for bi in 1..f.blocks.len() {
        let block = &f.blocks[bi];
        let value = match &block.term {
            Terminator::Return(Some(v)) if Some(*v) == sret => {
                let Some(&last) = block.insts.iter().rev().find(|&&v| !f.inst(v).is_dead()) else {
                    continue;
                };
                let store = f.inst(last);
                if store.op != Opcode::Store || store.aux != 0 || store.a != v.0 {
                    continue;
                }
                ValueId(store.b)
            }
            Terminator::Return(Some(v)) => *v,
            Terminator::Goto(t) => {
                let dest = &f.blocks[t.block.index()];
                let Terminator::Return(Some(v)) = dest.term else {
                    continue;
                };
                let r = f.inst(v);
                if r.op != Opcode::BlockParam || r.a != t.block.0 {
                    continue;
                }
                let Some(&arg) = f.edge_arg_slice(t.args).get(r.aux as usize) else {
                    continue;
                };
                arg
            }
            _ => continue,
        };
        let mut v = value;
        for _ in 0..4 {
            if f.ty(v) != ret {
                break;
            }
            let rec = f.inst(v);
            if f.fact(v) == ValueFact::KnownVariant(err)
                || (rec.op == Opcode::MakeVariant && rec.aux == err)
            {
                f.blocks[bi].returns_err = true;
                f.blocks[bi].is_cold = true;
                break;
            }
            if rec.op != Opcode::Copy {
                break;
            }
            v = ValueId(rec.a);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kfrc_body::{FunctionAbi, PassMode, RecordedTypes, TypeShape};
    use kfrc_cfg_ir::{alias::AliasDomain, ir::*};

    #[test]
    fn marks_only_the_edge_passing_certified_err_to_a_return_join() {
        let mut types = RecordedTypes::new();
        let ty = types.intern_shape(TypeShape::Adt {
            name: "Result".into(),
        });
        let bool_ty = types.intern_shape(TypeShape::Bool);
        let mut f = Function::new(
            "which",
            FunctionAbi {
                args: vec![PassMode::Direct],
                ret: PassMode::Direct,
                c_variadic: false,
            },
            ty,
            types,
        );
        let [entry, yes, no, join] = [(); 4].map(|_| f.new_block());
        let cond = f.add_param(bool_ty, ValueFact::Unknown, 0);
        let to = |block| JumpTarget {
            block,
            args: RangeU32::EMPTY,
        };
        f.blocks[entry.index()].term = Terminator::Branch {
            cond,
            then_target: to(yes),
            else_target: to(no),
        };
        let result = f.add_block_param(join, ty);
        f.blocks[join.index()].term = Terminator::Return(Some(result));
        for (i, b) in [yes, no].into_iter().enumerate() {
            let v = f.append_inst(
                b,
                InstRec::new(Opcode::MakeVariant, AliasDomain::NONE, i as u32, 0, 0),
                ty,
                ValueFact::Unknown,
            );
            let args = f.push_edge_args(&[v]);
            f.blocks[b.index()].term = Terminator::Goto(JumpTarget { block: join, args });
        }
        mark_err_returns(&mut f);
        assert!(!f.blocks.iter().any(|b| b.is_cold));
        f.types.record_result_err(ty, 1);
        mark_err_returns(&mut f);
        f.analyze_cfg_and_escapes();
        assert_eq!(
            f.blocks.iter().map(|b| b.is_cold).collect::<Vec<_>>(),
            [false, false, true, false]
        );
    }
}
