use super::*;
use kfrc_body::{FunctionAbi, IntegerWidth, PassMode, RecordedTypes, SizeAlign};
use kfrc_cfg_ir::eval::{EvalValue, eval_function};
use kfrc_cfg_ir::ir::{StackSlotDecl, inst_flags};

#[test]
fn only_forward_fields_unchanged_since_the_preheader_read() {
    for (off, clobber, pinned) in [
        (8, false, false),
        (4, false, false),
        (8, true, false),
        (8, false, true),
    ] {
        let mut types = RecordedTypes::new();
        let word = types.intern(
            TypeShape::Int {
                width: IntegerWidth::W64,
                signed: false,
            },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let pair = types.intern(
            TypeShape::Array {
                element: word,
                length: 2,
            },
            Some(SizeAlign { size: 16, align: 8 }),
        );
        let addr = types.intern_shape(TypeShape::PlaceAddress { pointee: pair });
        let word_ptr = types.intern_shape(TypeShape::PlaceAddress { pointee: word });
        let unit = types.intern_shape(TypeShape::Unit);
        let mut f = Function::new(
            "read_unchanged",
            FunctionAbi {
                args: vec![PassMode::Direct; 2],
                ret: PassMode::Direct,
                c_variadic: false,
            },
            word,
            types,
        );
        let n = f.add_param(word, ValueFact::Unknown, 0);
        let k = f.add_param(word, ValueFact::Unknown, 0);
        let [pre, header, body, tail, exit] = std::array::from_fn(|_| f.new_block());
        let dom = AliasDomain::local(0);
        let slot = f.add_slot(StackSlotDecl {
            ty: pair,
            size: 16,
            align: 8,
            is_indirect_ret: false,
            alias: dom,
        });
        let ptr = f.append_inst(
            pre,
            InstRec::new(Opcode::SlotAddr, dom, slot.0, 0, 0),
            addr,
            ValueFact::NonNull,
        );
        let other = f.append_inst(
            pre,
            InstRec::new(Opcode::FieldAddr, dom, off, ptr.0, 0),
            word_ptr,
            ValueFact::NonNull,
        );
        let store = |f: &mut Function, bb, v: ValueId, value: ValueId| {
            f.append_inst(
                bb,
                InstRec::new(Opcode::Store, dom, 0, v.0, value.0),
                unit,
                ValueFact::Unknown,
            )
        };
        let load = |f: &mut Function, bb, v: ValueId| {
            f.append_inst(
                bb,
                InstRec::new(Opcode::Load, dom, 0, v.0, 0),
                word,
                ValueFact::Unknown,
            )
        };
        let one = crate::reducers::emit_scalar_const(&mut f, pre, 1, word);
        store(&mut f, pre, other, k);
        store(&mut f, pre, ptr, n);
        let initial = load(&mut f, pre, other);
        if pinned {
            f.inst_mut(initial).flags |= inst_flags::PINNED;
        }
        if clobber {
            store(&mut f, pre, other, one);
        }
        let edge = crate::reducers::plain_target;
        let result = f.add_block_param(header, word);
        let args = f.push_edge_args(&[initial]);
        f.set_term(
            pre,
            Terminator::Goto(JumpTarget {
                block: header,
                args,
            }),
        );
        let count = load(&mut f, header, ptr);
        f.set_term(
            header,
            Terminator::Branch {
                cond: count,
                then_target: edge(body),
                else_target: edge(exit),
            },
        );
        let next = f.append_inst(
            body,
            InstRec::binop(BinaryOp::Sub, false, count.0, one.0),
            word,
            ValueFact::Unknown,
        );
        store(&mut f, body, ptr, next);
        f.set_term(body, Terminator::Goto(edge(tail)));
        let updated = load(&mut f, tail, ptr);
        store(&mut f, tail, ptr, updated);
        let seen = load(&mut f, tail, other);
        let args = f.push_edge_args(&[seen]);
        f.set_term(
            tail,
            Terminator::Goto(JumpTarget {
                block: header,
                args,
            }),
        );
        f.set_term(exit, Terminator::Return(Some(result)));
        f.analyze_cfg_and_uses();
        let original = f.clone();
        let (tree, preds) = DomTree::build_with_predecessors(&f);
        let mut defs = vec![BlockId::NONE; f.num_insts()];
        defs[ptr.index()] = pre;
        assert!(run(
            &mut f,
            pre,
            &[header, body, tail],
            &preds,
            &tree,
            &defs
        ));
        assert_eq!(
            f.inst(seen).op == Opcode::Copy,
            off == 8 && !clobber && !pinned
        );
        f.analyze_cfg_and_uses();
        kfrc_cfg_ir::verify::verify_function(&f).unwrap();
        for x in [0, 1, 2, 7] {
            for y in [1, 2, 0xffff_ffff_0000_0001, u64::MAX] {
                let args = [x, y].map(EvalValue::Scalar);
                let eval = |f| eval_function(f, &args, &Default::default()).unwrap().value;
                assert_eq!(eval(&f), eval(&original));
            }
        }
    }
}
