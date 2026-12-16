use super::*;
use kfrc_body::{FunctionAbi, IntegerWidth, Mutability, PassMode, RecordedTypes, SizeAlign};
use kfrc_cfg_ir::eval::{EvalValue, eval_function};
use kfrc_cfg_ir::ir::StackSlotDecl;
use kfrc_cfg_ir::verify::verify_function;

// Pick (&x, &y) or (&y, &x) on two edges of the *same* branch.
// Increment the smaller counter until the larger reaches the bound.
fn counters(select: bool) -> (Function, ValueId, ValueId, BlockId) {
    let mut t = RecordedTypes::new();
    let layout = Some(SizeAlign { size: 8, align: 8 });
    let word = t.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        layout,
    );
    let flag = t.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    let unit = t.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
    let addr = t.intern(TypeShape::PlaceAddress { pointee: word }, layout);
    let ptr = t.intern(
        TypeShape::Reference {
            mutability: Mutability::Mut,
            pointee: word,
        },
        layout,
    );
    let pair = t.intern(
        TypeShape::Tuple(vec![ptr, ptr]),
        Some(SizeAlign { size: 16, align: 8 }),
    );
    let mut f = Function::new(
        "counters",
        FunctionAbi {
            args: vec![PassMode::Direct; 3],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        word,
        t,
    );
    let [x, y, bound] = [(); 3].map(|_| f.add_param(word, ValueFact::Unknown, 0));
    let [entry, head, join, step, exit] = [(); 5].map(|_| f.new_block());
    let [a, b] = [x, y].map(|v| {
        let alias = AliasDomain::local(f.slots.len() as u32);
        let slot = f.add_slot(StackSlotDecl {
            ty: word,
            size: 8,
            align: 8,
            alias,
            is_indirect_ret: false,
        });
        let p = f.append_inst(
            entry,
            InstRec::new(Opcode::SlotAddr, alias, slot.0, 0, 0),
            addr,
            ValueFact::NonNull,
        );
        f.append_inst(
            entry,
            InstRec::new(Opcode::Store, alias, 0, p.0, v.0),
            unit,
            ValueFact::Unknown,
        );
        p
    });
    let id = f.add_const(ConstData::Scalar(1));
    let one = f.append_inst(
        entry,
        InstRec::new(Opcode::Const, AliasDomain::NONE, id.0, 0, 0),
        word,
        ValueFact::Const(1),
    );
    let plain = |block| JumpTarget {
        block,
        args: RangeU32::EMPTY,
    };
    f.set_term(entry, Terminator::Goto(plain(head)));
    let [u, v] = [a, b].map(|p| {
        f.append_inst(
            head,
            InstRec::new(Opcode::Load, f.ptr_access_alias(p), 0, p.0, 0),
            word,
            ValueFact::Unknown,
        )
    });
    let bin = |op, a: ValueId, b: ValueId| {
        InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(op), a.0, b.0)
    };
    let cond = f.append_inst(head, bin(BinaryOp::Lt, u, v), flag, ValueFact::Unknown);
    let [p, q] = if select {
        f.set_term(head, Terminator::Goto(plain(join)));
        [(a, b), (b, a)].map(|(t, e)| {
            f.append_inst(
                join,
                InstRec::new(Opcode::Select, AliasDomain::NONE, cond.0, t.0, e.0),
                ptr,
                ValueFact::Unknown,
            )
        })
    } else {
        let phi = f.add_block_param(join, pair);
        let [left, right] = [[a, b], [b, a]].map(|args| {
            let (i, n) = f.push_extra(&args.map(|v| v.0));
            let pack = f.append_inst(
                entry,
                InstRec::new(Opcode::MakeAggregate, AliasDomain::NONE, 0, i, n),
                pair,
                ValueFact::Unknown,
            );
            JumpTarget {
                block: join,
                args: f.push_edge_args(&[pack]),
            }
        });
        f.set_term(
            head,
            Terminator::Branch {
                cond,
                then_target: left,
                else_target: right,
            },
        );
        [0, 1].map(|i| {
            f.append_inst(
                join,
                InstRec::new(Opcode::Field, AliasDomain::NONE, i, phi.0, 0),
                ptr,
                ValueFact::Unknown,
            )
        })
    };
    let [small, large] = [p, q].map(|ptr| {
        f.append_inst(
            join,
            InstRec::new(Opcode::Load, AliasDomain::SHARED_UNKNOWN, 0, ptr.0, 0),
            word,
            ValueFact::Unknown,
        )
    });
    let more = f.append_inst(
        join,
        bin(BinaryOp::Lt, large, bound),
        flag,
        ValueFact::Unknown,
    );
    f.set_term(
        join,
        Terminator::Branch {
            cond: more,
            then_target: plain(step),
            else_target: plain(exit),
        },
    );
    let inc = f.append_inst(
        step,
        bin(BinaryOp::Add, small, one),
        word,
        ValueFact::Unknown,
    );
    let store = f.append_inst(
        step,
        InstRec::new(Opcode::Store, AliasDomain::SHARED_UNKNOWN, 0, p.0, inc.0),
        unit,
        ValueFact::Unknown,
    );
    f.set_term(step, Terminator::Goto(plain(head)));
    let diff = f.append_inst(exit, bin(BinaryOp::Sub, u, v), word, ValueFact::Unknown);
    f.set_term(exit, Terminator::Return(Some(diff)));
    f.analyze_cfg_and_uses();
    (f, small, store, exit)
}

#[test]
fn two_edges_promote_selected_locals() {
    for select in [true, false] {
        let (mut f, ..) = counters(select);
        let run = |f: &Function| {
            (0..6)
                .flat_map(|x| {
                    (0..6).map(move |y| {
                        let args = [x, y, 4].map(EvalValue::Scalar);
                        eval_function(f, &args, &Default::default()).unwrap().value
                    })
                })
                .collect::<Vec<_>>()
        };
        let expected = run(&f);
        promote_local_slots(&mut f, &mut ForwardStats::default());
        f.analyze_cfg_and_uses();
        verify_function(&f).unwrap();
        assert_eq!(run(&f), expected);
        assert_eq!(f.live_slot_count(), 0);
    }
}

#[test]
fn reject_external_uses_and_published_addresses_even_with_stale_counts() {
    for publish in [false, true] {
        let (mut f, small, store, exit) = counters(false);
        if publish {
            f.inst_mut(store).b = f.inst(store).a;
        } else {
            f.set_term(exit, Terminator::Return(Some(small)));
        }
        let graph = SlotGraph::new(&f);
        assert!(!split(&mut f, &graph, &mut ForwardStats::default()));
    }
}

#[test]
fn independent_choices_must_not_be_correlated() {
    let (mut f, small, _, _) = counters(true);
    let address = ValueId(f.inst(small).a);
    let other = f
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .copied()
        .find(|&v| v != address && f.inst(v).op == Opcode::Select)
        .unwrap();
    f.inst_mut(other).aux = f.param_values[0].0;
    let graph = SlotGraph::new(&f);
    assert!(!split(&mut f, &graph, &mut ForwardStats::default()));
}
