use super::*;
use kfrc_body::{FunctionAbi, IntegerWidth, PassMode, RecordedTypes, SizeAlign, TypeShape};
use kfrc_cfg_ir::{
    eval::{EvalValue, eval_function},
    ir::{JumpTarget, StackSlotDecl, inst_flags},
    verify::verify_function,
};

fn fixture() -> Function {
    let mut types = RecordedTypes::new();
    let byte = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W8,
            signed: false,
        },
        Some(SizeAlign { size: 1, align: 1 }),
    );
    let word = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let bit = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    let unit = types.intern_shape(TypeShape::Unit);
    let mut f = Function::new(
        "first_nonzero",
        FunctionAbi {
            args: vec![PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        word,
        types,
    );
    let x = f.add_param(word, ValueFact::Unknown, 0);
    let [entry, pre, h, body, hit, miss] = [(); 6].map(|_| f.new_block());
    let local = AliasDomain::local(0);
    let slot = f.add_slot(StackSlotDecl {
        ty: word,
        size: 8,
        align: 8,
        alias: local,
        is_indirect_ret: false,
    });
    let addr = f.append_inst(
        entry,
        InstRec::new(Opcode::SlotAddr, local, slot.0, 0, 0),
        word,
        ValueFact::Unknown,
    );
    let limit = f.append_inst(
        entry,
        InstRec::new(Opcode::FieldAddr, local, 8, addr.0, 0),
        word,
        ValueFact::Unknown,
    );
    let [zero, one, eight] =
        [0, 1, 8].map(|x| crate::reducers::emit_scalar_const(&mut f, entry, x, word));
    let z = crate::reducers::emit_scalar_const(&mut f, entry, 0, byte);
    let [ptr, index] = [(); 2].map(|_| f.add_block_param(h, word));
    let edge = |block| JumpTarget {
        block,
        args: Default::default(),
    };
    let branch = |cond, y, n| Terminator::Branch {
        cond,
        then_target: edge(y),
        else_target: edge(n),
    };
    let op = |f: &mut Function, block, code, a: ValueId, b: ValueId, ty| {
        f.append_inst(
            block,
            InstRec::binop(code, false, a.0, b.0),
            ty,
            ValueFact::Unknown,
        )
    };
    let empty = op(&mut f, entry, BinaryOp::Eq, x, zero, bit);
    f.set_term(entry, branch(empty, miss, pre));
    f.append_inst(
        pre,
        InstRec::new(Opcode::Store, local, 0, addr.0, x.0),
        unit,
        ValueFact::Unknown,
    );
    let args = f.push_edge_args(&[addr, zero]);
    f.set_term(pre, Terminator::Goto(JumpTarget { block: h, args }));
    let cond = op(&mut f, h, BinaryOp::Eq, ptr, limit, bit);
    f.set_term(h, branch(cond, miss, body));
    let p = f.append_inst(
        body,
        InstRec::new(Opcode::FieldAddr, local, 1, ptr.0, 0),
        word,
        ValueFact::Unknown,
    );
    let x = f.append_inst(
        body,
        InstRec::new(Opcode::Load, local, 0, ptr.0, 0),
        byte,
        ValueFact::Unknown,
    );
    let n = op(&mut f, body, BinaryOp::Add, index, one, word);
    let yes = op(&mut f, body, BinaryOp::Ne, x, z, bit);
    let args = f.push_edge_args(&[p, n]);
    f.set_term(
        body,
        Terminator::Branch {
            cond: yes,
            then_target: edge(hit),
            else_target: JumpTarget { block: h, args },
        },
    );
    f.set_term(hit, Terminator::Return(Some(index)));
    f.set_term(miss, Terminator::Return(Some(eight)));
    f.analyze_cfg_and_uses();
    f
}

#[test]
fn first_nonzero_byte_matches_a_linear_scan() {
    let before = fixture();
    let mut after = before.clone();
    assert!(fold(&mut after));
    super::super::post_lir::lir_cleanup(&mut after);
    crate::forward::cleanup_layout_cfg(&mut after);
    after.analyze_cfg_and_uses();
    assert!(!after.has_loops);
    let mut inputs = vec![0u64];
    for i in 0..8 {
        for x in 1..=255u64 {
            inputs.push(x << (8 * i));
            inputs.push((x << (8 * i)) | (1 << 63));
        }
    }
    for g in [&before, &after] {
        verify_function(g).unwrap();
        for &x in &inputs {
            let expect = x.to_le_bytes().iter().position(|&b| b != 0).unwrap_or(8) as u64;
            assert_eq!(
                eval_function(g, &[EvalValue::Scalar(x)], &Default::default())
                    .unwrap()
                    .value,
                EvalValue::Scalar(expect)
            );
        }
    }
}

#[test]
fn reject_ambiguous_ranges_nonprogress_and_live_outs() {
    for case in 0..12 {
        let mut f = fixture();
        let limit = f.blocks[0].insts[1];
        let store = f.blocks[1].insts[0];
        let [p, v, n, test] = f.blocks[3].insts[..].try_into().unwrap();
        let ptr = f.blocks[2].params[0];
        let zero = f.blocks[0].insts[2];
        match case {
            0 => f.inst_mut(limit).aux = 7,
            1 => f.inst_mut(store).aux = 1,
            2 => f.inst_mut(p).aux = 2,
            3 => f.inst_mut(n).b = zero.0,
            4 => f.inst_mut(v).flags |= inst_flags::PINNED,
            5 => f.inst_mut(v).aux = 1,
            6 => f.set_term(BlockId(4), Terminator::Return(Some(ptr))),
            7 => f.set_term(BlockId(4), Terminator::Return(Some(n))),
            8 => f.inst_mut(test).aux = kfrc_cfg_ir::ir::encode_binop(BinaryOp::Eq),
            9 => f.blocks[3].required_features = 1,
            10 => f.inst_mut(store).b = zero.0,
            _ => {
                if let Terminator::Branch {
                    then_target,
                    else_target,
                    ..
                } = &mut f.blocks[0].term
                {
                    std::mem::swap(then_target, else_target);
                }
            }
        }
        assert!(!fold(&mut f), "{case}");
    }
}

// Reproduce the instruction vectors after a tagged pair was forwarded
// and its now-dead stores and lifetime markers were retired in place.
#[test]
fn skip_tombstones_but_preserve_live_guards_and_effects() {
    for case in 0..6 {
        let mut f = fixture();
        let [pre, h, body, ok] = [1, 2, 3, 4].map(BlockId);
        let cond = f.blocks[h.index()].insts[0];
        let store = f.blocks[pre.index()].insts[0];
        let unit = f.ty(store);
        let marker = InstRec::new(Opcode::StorageLive, AliasDomain::NONE, 0, 0, 0);
        let copy = f.inst(store);
        for (b, r) in [(pre, marker), (h, marker), (body, copy)] {
            let v = f.append_inst(b, r, unit, ValueFact::Unknown);
            if b != pre {
                f.blocks[b.index()].insts.rotate_right(1);
            }
            if !(case == 1 && b == h || case == 2 && b == body || case == 3 && b == pre) {
                f.mark_dead(v);
            }
        }
        let Terminator::Branch {
            else_target: edge, ..
        } = f.blocks[body.index()].term
        else {
            panic!()
        };
        let args = f.edge_arg_slice(edge.args).to_vec();
        let next = args
            .iter()
            .map(|&v| {
                f.append_inst(
                    body,
                    InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, v.0, 0),
                    f.ty(v),
                    ValueFact::Unknown,
                )
            })
            .collect::<Vec<_>>();
        let args = f.push_edge_args(&next);
        let Terminator::Branch { else_target, .. } = &mut f.blocks[body.index()].term else {
            panic!()
        };
        else_target.args = args;
        let dead = f.new_block();
        f.set_term(dead, Terminator::Goto(JumpTarget { block: h, args }));
        if case == 4 {
            f.set_term(ok, Terminator::Return(Some(cond)));
        }
        if case == 5 {
            f.inst_mut(next[0]).flags |= inst_flags::PINNED;
        }
        let before = f.clone();
        assert_eq!(fold(&mut f), case == 0, "{case}");
        if case == 0 {
            super::super::post_lir::lir_cleanup(&mut f);
            crate::forward::cleanup_layout_cfg(&mut f);
            f.analyze_cfg_and_uses();
            verify_function(&f).unwrap();
            for x in [0, 1, 128, 256, 65536, 1 << 63, u64::MAX] {
                let run = |g| {
                    eval_function(g, &[EvalValue::Scalar(x)], &Default::default())
                        .unwrap()
                        .value
                };
                assert_eq!(run(&f), run(&before));
            }
        }
    }
}

#[test]
fn sentinel_uses_the_exact_hit_range_and_preserves_edge_arguments() {
    for code in [BinaryOp::Eq, BinaryOp::Ne] {
        for n in [7, 8, u64::MAX] {
            for swap in [false, true] {
                let mut f = fixture();
                let hit = BlockId(4);
                let result = f.new_block();
                let index = f.blocks[2].params[1];
                let word = f.ty(index);
                let bit = f.ty(f.blocks[2].insts[0]);
                let limit = crate::reducers::emit_scalar_const(&mut f, hit, n, word);
                let (a, b) = if swap { (limit, index) } else { (index, limit) };
                let test = f.append_inst(
                    hit,
                    InstRec::binop(code, false, a.0, b.0),
                    bit,
                    ValueFact::Unknown,
                );
                let [then_target, else_target] = [limit, index].map(|v| JumpTarget {
                    block: result,
                    args: f.push_edge_args(&[v]),
                });
                f.set_term(
                    hit,
                    Terminator::Branch {
                        cond: test,
                        then_target,
                        else_target,
                    },
                );
                let selected = f.add_block_param(result, word);
                f.set_term(result, Terminator::Return(Some(selected)));
                f.analyze_cfg_and_uses();
                let before = f.clone();
                assert!(fold(&mut f));
                assert_eq!(
                    matches!(f.blocks[hit.index()].term, Terminator::Goto(_)),
                    n >= 8
                );
                super::super::post_lir::lir_cleanup(&mut f);
                crate::forward::cleanup_layout_cfg(&mut f);
                f.analyze_cfg_and_uses();
                verify_function(&f).unwrap();
                for x in [0, 1, 256, 1 << 48, 1 << 56, 1 << 63, u64::MAX] {
                    let run = |g| {
                        eval_function(g, &[EvalValue::Scalar(x)], &Default::default())
                            .unwrap()
                            .value
                    };
                    assert_eq!(run(&f), run(&before));
                }
            }
        }
    }
}
