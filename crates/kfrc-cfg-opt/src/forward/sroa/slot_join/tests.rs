use super::*;
use kfrc_body::{FunctionAbi, IntegerWidth, Mutability, RecordedTypes, SizeAlign};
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
    let flag = t.intern_bool();
    let unit = t.intern_unit();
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
        FunctionAbi::direct(3),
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
        let p = f.emit_slot_addr(entry, slot, alias, addr);
        f.emit_store(entry, alias, p, 0, v, unit);
        p
    });
    let one = f.emit_scalar(entry, 1, word);
    let plain = |block| JumpTarget::empty(block);
    f.set_term(entry, Terminator::Goto(plain(head)));
    let [u, v] = [a, b].map(|p| {
        f.emit_load(head, f.ptr_access_alias(p), p, 0, word)
    });
    let bin = |op, a: ValueId, b: ValueId| {
        InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(op), a.0, b.0)
    };
    let cond = f.emit(head, bin(BinaryOp::Lt, u, v), flag);
    let [p, q] = if select {
        f.set_term(head, Terminator::Goto(plain(join)));
        [(a, b), (b, a)].map(|(t, e)| {
            f.emit(join, InstRec::select(cond, t, e), ptr)
        })
    } else {
        let phi = f.add_block_param(join, pair);
        let [left, right] = [[a, b], [b, a]].map(|args| {
            let (i, n) = f.push_extra(&args.map(|v| v.0));
            let pack =
                f.emit(entry, InstRec::new(Opcode::MakeAggregate, AliasDomain::NONE, 0, i, n), pair);
            f.edge(join, &[pack])
        });
        f.set_term(head, Terminator::branch(cond, left, right));
        [0, 1].map(|i| {
            f.emit(join, InstRec::new(Opcode::Field, AliasDomain::NONE, i, phi.0, 0), ptr)
        })
    };
    let [small, large] = [p, q].map(|ptr| {
        f.emit_load(join, AliasDomain::SHARED_UNKNOWN, ptr, 0, word)
    });
    let more = f.emit(join, bin(BinaryOp::Lt, large, bound), flag);
    f.set_term(join, Terminator::branch(more, plain(step), plain(exit)));
    let inc = f.emit(step, bin(BinaryOp::Add, small, one), word);
    let store = f.emit_store(step, AliasDomain::SHARED_UNKNOWN, p, 0, inc, unit);
    f.set_term(step, Terminator::Goto(plain(head)));
    let diff = f.emit(exit, bin(BinaryOp::Sub, u, v), word);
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
