use super::*;
use crate::forward::NoCallees;
use kfrc_body::{FunctionAbi, IntegerWidth, Mutability, PassMode, RecordedTypes, SizeAlign};
use kfrc_cfg_ir::{ir::inst_flags, verify::verify_function};

// Only the edge from a *reachable* side entry makes this loop irreducible.
// A zero-trip loop cannot speculate the full word from a short argument.
#[test]
fn reachable_predecessors_and_load_safety_both_gate_hoisting() {
    for live_side in [false, true] {
        for deref in [0, 7, 8] {
            for pinned in [true, false] {
                let mut types = RecordedTypes::new();
                let word = types.intern(
                    TypeShape::Int {
                        width: IntegerWidth::W64,
                        signed: false,
                    },
                    Some(SizeAlign { size: 8, align: 8 }),
                );
                let ptr = types.intern(
                    TypeShape::RawPointer {
                        mutability: Mutability::Not,
                        pointee: word,
                    },
                    Some(SizeAlign { size: 8, align: 8 }),
                );
                let bit = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
                let abi = FunctionAbi {
                    args: vec![PassMode::Direct; 2],
                    ret: PassMode::Ignore,
                    c_variadic: false,
                };
                let unit = types.intern_shape(TypeShape::Unit);
                let mut f = Function::new("invariant", abi, unit, types);
                let base = f.add_param(ptr, ValueFact::Unknown, deref);
                let go = f.add_param(bit, ValueFact::Unknown, 0);
                let [entry, head, body, side, latch, done] = [(); 6].map(|_| f.new_block());
                let target = |block| JumpTarget {
                    block,
                    args: RangeU32::EMPTY,
                };
                let branch = |yes, no| Terminator::Branch {
                    cond: go,
                    then_target: target(yes),
                    else_target: target(no),
                };
                f.set_term(
                    entry,
                    if live_side {
                        branch(head, side)
                    } else {
                        Terminator::Goto(target(head))
                    },
                );
                f.set_term(head, branch(body, done));
                let mut load = InstRec::new(Opcode::Load, AliasDomain::frozen(0), 0, base.0, 0);
                if pinned {
                    load.flags |= inst_flags::PINNED;
                }
                let v = f.append_inst(body, load, word, ValueFact::Unknown);
                f.set_term(body, Terminator::Goto(target(latch)));
                f.set_term(side, Terminator::Goto(target(latch)));
                f.set_term(latch, Terminator::Goto(target(head)));
                f.set_term(done, Terminator::Return(None));
                f.analyze_cfg_and_uses();
                let dom = DomTree::build(&f);
                run_alias_licm(&mut f, &dom, &NoCallees, &[], &mut LoopOptStats::default());
                verify_function(&f).unwrap();
                let expected = if !live_side && deref == 8 && !pinned {
                    entry
                } else {
                    body
                };
                assert!(
                    f.blocks[expected.index()].insts.contains(&v),
                    "side={live_side}, deref={deref}, pinned={pinned}"
                );
            }
        }
    }
}
