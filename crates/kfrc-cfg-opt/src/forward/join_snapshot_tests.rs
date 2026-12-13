use super::*;
use kfrc_body::{FunctionAbi, IntegerWidth, PassMode, RecordedTypes};
use kfrc_cfg_ir::ir::StackSlotDecl;

#[test]
fn snapshot_stays_at_join_if_either_arm_can_observe_the_store() {
    let mut types = RecordedTypes::new();
    let word = types.intern_shape(TypeShape::Int {
        width: IntegerWidth::W64,
        signed: false,
    });
    let addr = types.intern_shape(TypeShape::PlaceAddress { pointee: word });
    let unit = types.intern_shape(TypeShape::Unit);
    let mut f = Function::new(
        "snapshot",
        FunctionAbi {
            args: vec![PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        word,
        types,
    );
    let arg = f.add_param(word, ValueFact::Unknown, 0);
    let [entry, l, r, join, yes, no] = [(); 6].map(|_| f.new_block());
    let edge = |block| JumpTarget {
        block,
        args: RangeU32::EMPTY,
    };
    let branch = |cond, x, y| Terminator::Branch {
        cond,
        then_target: edge(x),
        else_target: edge(y),
    };
    f.set_term(entry, branch(arg, l, r));
    for (bb, n) in [(l, 1), (r, 0)] {
        let id = f.add_const(ConstData::Scalar(n));
        let v = f.append_inst(
            bb,
            InstRec::new(Opcode::Const, AliasDomain::NONE, id.0, 0, 0),
            word,
            ValueFact::Unknown,
        );
        let args = f.push_edge_args(&[v]);
        f.set_term(bb, Terminator::Goto(JumpTarget { block: join, args }));
    }
    let tag = f.add_block_param(join, word);
    let dom = AliasDomain::local(0);
    let slot = f.add_slot(StackSlotDecl {
        ty: word,
        size: 8,
        align: 8,
        alias: dom,
        is_indirect_ret: false,
    });
    let ptr = f.append_inst(
        join,
        InstRec::new(Opcode::SlotAddr, dom, slot.0, 0, 0),
        addr,
        ValueFact::NonNull,
    );
    let store = f.append_inst(
        join,
        InstRec::new(Opcode::Store, dom, 0, ptr.0, arg.0),
        unit,
        ValueFact::Unknown,
    );
    f.set_term(join, branch(tag, yes, no));
    let load = InstRec::new(Opcode::Load, dom, 0, ptr.0, 0);
    let v = f.append_inst(yes, load, word, ValueFact::Unknown);
    f.set_term(yes, Terminator::Return(Some(v)));
    f.set_term(no, Terminator::Return(Some(arg)));
    for observer in [false, true] {
        let mut f = f.clone();
        if observer {
            let other = f.append_inst(no, load, word, ValueFact::Unknown);
            f.set_term(no, Terminator::Return(Some(other)));
        }
        thread_variant_branch_blocks(&mut f, &mut ForwardStats::default());
        f.recompute_uses();
        kfrc_cfg_ir::verify::verify_function(&f).unwrap();
        assert_eq!(f.compute_rpo().contains(&join), observer);
        assert_eq!(f.blocks[yes.index()].insts.contains(&store), !observer);
    }
}

#[test]
fn niche_bits_cross_integer_types_but_not_an_overlapping_write() {
    let mut t = RecordedTypes::new();
    let [word, usize_ty, byte] =
        [IntegerWidth::W64, IntegerWidth::Pointer, IntegerWidth::W8].map(|width| {
            t.intern_shape(TypeShape::Int {
                width,
                signed: false,
            })
        });
    let ptr = t.intern_shape(TypeShape::PlaceAddress { pointee: word });
    let mut f = Function::new(
        "niche",
        FunctionAbi {
            args: vec![PassMode::Direct, PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        usize_ty,
        t,
    );
    let p = f.add_param(ptr, ValueFact::Unknown, 8);
    let arg = f.add_param(byte, ValueFact::Unknown, 0);
    let bb = f.new_block();
    let bits = 0x8000_0000_0000_0012_u64;
    let id = f.add_const(ConstData::Scalar(bits.into()));
    let c = f.append_inst(
        bb,
        InstRec::new(Opcode::Const, AliasDomain::NONE, id.0, 0, 0),
        word,
        ValueFact::Unknown,
    );
    let mem = |op, off, val| InstRec::new(op, AliasDomain::SHARED_UNKNOWN, off, p.0, val);
    f.append_inst(bb, mem(Opcode::Store, 0, c.0), word, ValueFact::Unknown);
    for overwrite in [false, true] {
        let mut f = f.clone();
        if overwrite {
            f.append_inst(bb, mem(Opcode::Store, 7, arg.0), byte, ValueFact::Unknown);
        }
        let v = f.append_inst(bb, mem(Opcode::Load, 0, 0), usize_ty, ValueFact::Unknown);
        f.set_term(bb, Terminator::Return(Some(v)));
        f.analyze_cfg_and_escapes();
        f.recompute_uses();
        let (out, _) = fused_forward_reduce(f, None, &NoCallees, false);
        let Terminator::Return(Some(value)) = out.blocks[0].term else {
            panic!()
        };
        assert_eq!(const_scalar_of(&out, value), (!overwrite).then_some(bits));
    }
}
