use super::*;
use crate::forward::NoCallees;
use kfrc_body::{FunctionAbi, IntegerWidth, Mutability, PassMode, RecordedTypes};
use kfrc_cfg_ir::{ir::inst_flags, verify::verify_function};

#[test]
fn zero_trip_loop_may_skip_the_disjoint_or_precondition() {
    let mut types = RecordedTypes::new();
    let word = types.intern_shape(TypeShape::Int {
        width: IntegerWidth::W64,
        signed: false,
    });
    let bit = types.intern_shape(TypeShape::Bool);
    let abi = FunctionAbi::direct(3);
    let mut f = Function::new("conditional_or", abi, word, types);
    let [x, y, go] = [word, word, bit].map(|t| f.add_param(t, ValueFact::Unknown, 0));
    let [pre, head, body, done] = [(); 4].map(|_| f.new_block());
    let edge = |block| JumpTarget::empty(block);
    f.set_term(pre, Terminator::Goto(edge(head)));
    f.set_term(head, Terminator::branch(go, edge(body), edge(done)));
    let [plain, disjoint] = [BinaryOp::BitOr, BinaryOp::BitOrDisjoint].map(|op| {
        f.emit_binop(body, op, x, y, word)
    });
    f.set_term(body, Terminator::Goto(edge(head)));
    f.set_term(done, Terminator::Return(Some(x)));
    f.analyze_cfg_and_uses();
    let dom = DomTree::build(&f);
    run_alias_licm(&mut f, &dom, &NoCallees, &[], &mut LoopOptStats::default());
    verify_function(&f).unwrap();
    assert!(f.blocks[pre.index()].insts.contains(&plain));
    assert!(f.blocks[body.index()].insts.contains(&disjoint));
}

// A branch can end a lifetime even though it does not dominate the preheader.
// Keep one positive case so this check cannot disable speculative LICM entirely.
#[test]
fn previous_reads_require_an_unbroken_lifetime_on_every_path() {
    for effect in [
        None,
        Some(Opcode::HeapFree),
        Some(Opcode::Call),
        Some(Opcode::StorageDead),
    ] {
        for side in [true, false] {
            let mut types = RecordedTypes::new();
            let word = types.intern_int(IntegerWidth::W64, false);
            let ptr = types.intern_shape(TypeShape::RawPointer {
                pointee: word,
                mutability: Mutability::Mut,
            });
            let unit = types.intern_shape(TypeShape::Unit);
            let bit = types.intern_shape(TypeShape::Bool);
            let abi = FunctionAbi::fixed(vec![PassMode::Direct; 2], PassMode::Ignore);
            let mut f = Function::new("zero_trip", abi, unit, types);
            let arg = f.add_param(ptr, ValueFact::Unknown, 0);
            let go = f.add_param(bit, ValueFact::Unknown, 0);
            let [entry, arm, pre, head, body, done] = [(); 6].map(|_| f.new_block());
            let target = |block| JumpTarget::empty(block);
            let branch = |yes, no| Terminator::branch(go, target(yes), target(no));
            let (alias, address) = if effect == Some(Opcode::StorageDead) {
                let alias = AliasDomain::local(0);
                let slot = f.add_slot(StackSlotDecl {
                    ty: word,
                    size: 8,
                    align: 8,
                    alias,
                    is_indirect_ret: false,
                });
                let addr = f.emit_slot_addr(entry, slot, alias, ptr);
                (alias, addr)
            } else {
                (AliasDomain::SHARED_UNKNOWN, arg)
            };
            let load = InstRec::load(alias, address, 0);
            f.emit(entry, load, word);
            f.set_term(entry, branch(pre, arm));
            f.set_term(arm, Terminator::Goto(target(pre)));

            let at = if side { arm } else { pre };
            if let Some(op) = effect {
                let r = match op {
                    Opcode::HeapFree => {
                        let n = crate::reducers::emit_scalar_const(&mut f, at, 8, word);
                        let (a, b) = f.push_extra(&[arg.0, n.0, n.0]);
                        InstRec::new(op, alias, 0, a, b)
                    }
                    Opcode::Call => {
                        let callee = f.add_callee(kfrc_cfg_ir::ir::CalleeDecl {
                            symbol: "release".into(),
                            abi: FunctionAbi::fixed(vec![PassMode::Direct], PassMode::Ignore),
                            calling_conv: kfrc_cfg_ir::ir::CallingConv::SysV,
                            atomic_kind: None,
                        });
                        let (a, b) = f.push_extra(&[arg.0]);
                        InstRec::new(op, AliasDomain::NONE, callee.0, a, b)
                    }
                    _ => InstRec::new(op, alias, 0, 0, 0),
                };
                f.emit(at, r, unit);
            }
            f.set_term(pre, Terminator::Goto(target(head)));
            f.set_term(head, branch(body, done));
            let read = f.emit(body, load, word);
            f.set_term(body, Terminator::Goto(target(head)));
            f.set_term(done, Terminator::Return(None));
            f.analyze_cfg_and_uses();
            let dom = DomTree::build(&f);
            run_alias_licm(&mut f, &dom, &NoCallees, &[], &mut LoopOptStats::default());
            verify_function(&f).unwrap();
            assert_eq!(
                f.blocks[pre.index()].insts.contains(&read),
                effect.is_none(),
                "{effect:?} side={side}"
            );
        }
    }
}

#[test]
fn reread_a_local_updated_through_a_remapped_destination() {
    use kfrc_cfg_ir::eval::eval_function;

    for bulk in [false, true] {
        let mut types = RecordedTypes::new();
        let word = types.intern_int(IntegerWidth::W64, false);
        let ptr = types.intern_thin_ptr(word, Mutability::Mut);
        let bit = types.intern_bool();
        let unit = types.intern_shape(TypeShape::Unit);
        let abi = FunctionAbi::direct(0);
        let mut f = Function::new("cursor", abi, word, types);
        let [entry, head, body, done] = [(); 4].map(|_| f.new_block());
        let target = |block| JumpTarget::empty(block);
        let [dst, src] = [0, 1].map(|index| {
            let alias = AliasDomain::local(index);
            let slot = f.add_slot(StackSlotDecl {
                ty: word,
                size: 8,
                align: 8,
                alias,
                is_indirect_ret: false,
            });
            let r = InstRec::new(Opcode::SlotAddr, alias, slot.0, 0, 0);
            f.emit(entry, r, ptr)
        });
        let [zero, eight] =
            [0, 8].map(|n| crate::reducers::emit_scalar_const(&mut f, entry, n, word));
        let raw = AliasDomain::SHARED_UNKNOWN;
        for (i, addr, value) in [(0, dst, zero), (1, src, eight)] {
            let r = InstRec::store(AliasDomain::local(i), addr, 0, value);
            f.emit(entry, r, unit);
        }
        f.set_term(entry, Terminator::Goto(target(head)));
        let read = InstRec::load(AliasDomain::local(0), dst, 0);
        let cursor = f.emit(head, read, word);
        let cmp = InstRec::binop(BinaryOp::Eq, false, cursor.0, zero.0);
        let cond = f.emit(head, cmp, bit);
        f.set_term(head, Terminator::branch(cond, target(body), target(done)));
        let write = if bulk {
            let (start, len) = f.push_extra(&[dst.0, src.0, eight.0]);
            InstRec::new(Opcode::CopyBytes, raw, 1, start, len)
        } else {
            InstRec::store(raw, dst, 0, eight)
        };
        f.emit(body, write, unit);
        f.set_term(body, Terminator::Goto(target(head)));
        f.set_term(done, Terminator::Return(Some(cursor)));
        f.analyze_cfg_and_uses();
        let dom = DomTree::build(&f);
        run_alias_licm(&mut f, &dom, &NoCallees, &[], &mut LoopOptStats::default());
        verify_function(&f).unwrap();
        assert!(f.blocks[head.index()].insts.contains(&cursor));
        let result = eval_function(&f, &[], &Default::default()).unwrap();
        assert_eq!(result.value.as_u64().unwrap(), 8);
    }
}

// Only the edge from a *reachable* side entry makes this loop irreducible.
// A zero-trip loop cannot speculate the full word from a short argument.
#[test]
fn reachable_predecessors_and_load_safety_both_gate_hoisting() {
    for live_side in [false, true] {
        for deref in [0, 7, 8] {
            for scenario in [
                "plain", "pinned", "shared", "call", "write", "opaque", "guard",
            ] {
                let mut types = RecordedTypes::new();
                let word = types.intern_int(IntegerWidth::W64, false);
                let ptr = types.intern_thin_ptr(word, Mutability::Not);
                let bit = types.intern_bool();
                let abi = FunctionAbi::fixed(vec![PassMode::Direct; 2], PassMode::Ignore);
                let unit = types.intern_shape(TypeShape::Unit);
                let mut f = Function::new("invariant", abi, unit, types);
                let go = f.add_param(bit, ValueFact::Unknown, 0);
                let base = f.add_param(ptr, ValueFact::Unknown, deref);
                // The first shared reference need not be parameter zero.
                f.inst_mut(base).alias = AliasDomain::frozen(0);
                let [entry, head, body, side, latch, done] = [(); 6].map(|_| f.new_block());
                let target = |block| JumpTarget::empty(block);
                let branch = |yes, no| Terminator::branch(go, target(yes), target(no));
                f.set_term(
                    entry,
                    if live_side {
                        branch(head, side)
                    } else {
                        Terminator::Goto(target(head))
                    },
                );
                f.set_term(head, branch(body, done));
                let mut load = InstRec::load(AliasDomain::frozen(0), base, 0);
                if scenario == "pinned" {
                    load.flags |= inst_flags::PINNED;
                }
                if scenario == "shared" {
                    load.alias = AliasDomain::SHARED_UNKNOWN;
                }
                let v = f.emit(body, load, word);
                match scenario {
                    "call" => {
                        use kfrc_cfg_ir::ir::{CalleeDecl, CallingConv};
                        let callee = f.add_callee(CalleeDecl {
                            symbol: "update".into(),
                            abi: FunctionAbi::fixed(vec![], PassMode::Ignore),
                            calling_conv: CallingConv::SysV,
                            atomic_kind: None,
                        });
                        let call = InstRec::new(Opcode::Call, AliasDomain::NONE, callee.0, 0, 0);
                        f.emit(latch, call, unit);
                    }
                    "write" => {
                        let other = f.add_param(ptr, ValueFact::Unknown, 8);
                        f.abi.args.push(PassMode::Direct);
                        let store = InstRec::store(AliasDomain::SHARED_UNKNOWN, other, 0, v);
                        f.emit(body, store, unit);
                    }
                    "opaque" => {
                        let opaque = InstRec::new(Opcode::Opaque, AliasDomain::NONE, 0, go.0, 0);
                        f.emit(latch, opaque, bit);
                    }
                    "guard" => f.blocks[entry.index()].is_feature_guard = true,
                    _ => {}
                }
                f.set_term(body, Terminator::Goto(target(latch)));
                f.set_term(side, Terminator::Goto(target(latch)));
                f.set_term(latch, Terminator::Goto(target(head)));
                f.set_term(done, Terminator::Return(None));
                f.analyze_cfg_and_uses();
                let dom = DomTree::build(&f);
                run_alias_licm(&mut f, &dom, &NoCallees, &[], &mut LoopOptStats::default());
                verify_function(&f).unwrap();
                let expected = if !live_side && deref == 8 && scenario == "plain" {
                    entry
                } else {
                    body
                };
                assert!(
                    f.blocks[expected.index()].insts.contains(&v),
                    "side={live_side}, deref={deref}, scenario={scenario}"
                );
            }
        }
    }
}

#[test]
fn prior_read_evidence_requires_the_same_projection_root() {
    use kfrc_cfg_ir::ir::encode_cast;
    use kfrc_body::CastKind;
    let mut types = RecordedTypes::new();
    let word = types.intern_shape(TypeShape::Int { width: IntegerWidth::W64, signed: false });
    let ptr = types.intern_shape(TypeShape::RawPointer { pointee: word, mutability: Mutability::Not });
    let abi = FunctionAbi::direct(1);
    let mut f = Function::new("fields", abi, word, types);
    let arg = f.add_param(ptr, ValueFact::Unknown, 0);
    let [entry, next] = [(); 2].map(|_| f.new_block());
    let alias = AliasDomain::SHARED_UNKNOWN;
    let mut field = arg;
    for _ in 0..64 {
        let r = InstRec::field_addr(alias, field, 1);
        field = f.emit(entry, r, ptr);
    }
    let load = |base: ValueId, off| InstRec::load(alias, base, off);
    f.emit(entry, load(field, 0), word);
    f.set_term(entry, Terminator::Goto(JumpTarget::empty(next)));
    let zero = crate::reducers::emit_scalar_const(&mut f, next, 0, word);
    let mut reads = Vec::new();
    for r in [
        InstRec::new(Opcode::Cast, alias, encode_cast(CastKind::Transmute), field.0, 0),
        InstRec::index_addr(alias, field, zero, 8),
    ] {
        let base = f.emit(next, r, ptr);
        reads.push(f.emit(next, load(base, 0), word));
    }
    reads.push(f.emit(next, load(field, 1), word));
    let same = f.emit(next, load(field, 0), word);
    f.set_term(next, Terminator::Return(Some(same)));
    f.analyze_cfg_and_uses();
    let (dom, preds) = DomTree::build_with_predecessors(&f);
    let mut available = available_reads::AvailableReads::default();
    available.collect(&f, &dom, &preds, entry, &NoCallees);
    assert!(available.contains(&f, same));
    assert!(reads.into_iter().all(|v| !available.contains(&f, v)));
}
