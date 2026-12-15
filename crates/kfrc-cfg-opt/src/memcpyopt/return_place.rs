//! Write the initialized fields of a return value at its final destination.
//! After ABI normalization the hidden first parameter is the result address.

use super::*;

fn return_place(f: &Function) -> Option<(SlotId, ValueId)> {
    let si = f.slots.iter().position(|slot| slot.is_indirect_ret)?;
    let slot = SlotId(si as u32);
    let dst = *f.param_values.first()?;
    let TypeShape::PlaceAddress { pointee } = f.types.shape(f.return_ty) else { return None };
    (!f.is_slot_retired(slot)
        && f.ty(dst) == f.return_ty
        && *pointee == f.slots[si].ty
        && f.abi.ret == kfrc_body::PassMode::Direct)
        .then_some((slot, dst))
}

pub(crate) fn forward_return_stores(f: &mut Function) -> bool {
    return_place(f).is_some_and(|(slot, dst)| forward_whole_return(f, slot, dst, false))
}

/// Keep a shared epilogue for inlining and aggregate simplification in S-IR.
/// Once layout is fixed, a full-copy predecessor can return independently.
pub(crate) fn forward_final_return(f: &mut Function) -> bool {
    return_place(f).is_some_and(|(slot, dst)| {
        forward_whole_return(f, slot, dst, true) || super::return_relay::fold(f, slot, dst)
    })
}

// Both words of a by-value ABI pair are captured at the definition,
// including a slice returned by a call. A pointer to a place is not a
// snapshot, even if its pointee has exactly the same layout.
pub(super) fn pair_snapshot(f: &Function, value: ValueId) -> bool {
    let r = f.inst(value);
    match r.op {
        Opcode::PackWords | Opcode::Const => true,
        Opcode::Param => f.abi.args.get(r.aux as usize).is_some_and(|arg| arg.is_pair()),
        Opcode::Call => f.callees.get(r.aux as usize).is_some_and(|c| c.abi.ret.is_pair()),
        _ => false,
    }
}

fn forward_whole_return(f: &mut Function, slot: SlotId, dst: ValueId, lowered: bool) -> bool {
    let si = slot.index();

    // Projected stores frequently survive ABI lowering as a FieldAddr followed
    // by Store(+0). Keep the validated displacement when retargeting the store.
    let offset = |v| trace_slot_offset(f, v).and_then(|(s, off)| (s == slot).then_some(off));
    let is_addr = |v| offset(v).is_some();
    let mut matched = None;
    for (bi, b) in f.blocks.iter().enumerate() {
        if !matches!(b.term, Terminator::Return(Some(v)) if v == dst) {
            continue;
        }
        for &v in &b.insts {
            let r = f.inst(v);
            if r.is_dead() {
                continue;
            }
            match r.op {
                Opcode::Const | Opcode::SlotAddr => {}
                Opcode::StorageLive | Opcode::StorageDead if r.aux != slot.0 => {}
                Opcode::CopyBytes if matched.is_none() => {
                    let args = f.extra_slice(r.a, r.b);
                    if args.len() != 3
                        || ValueId(args[0]) != dst
                        || offset(ValueId(args[1])) != Some(0)
                        || const_copy_bytes(f, r) != Some(u64::from(f.slots[si].size))
                    {
                        return false;
                    }
                    matched = Some((BlockId(bi as u32), v));
                }
                _ => return false,
            }
        }
    }
    let Some((exit, copy)) = matched else {
        return false;
    };

    // The slot cannot escape or be observed except by the final copy. Every
    // construction block jumps straight to that copy. Delay its stores until
    // after *all* original computations, including possible reads and traps.
    let mut writes = Vec::new();
    let mut addresses = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate() {
        if matches!(b.term, Terminator::Return(Some(v)) if is_addr(v))
            || matches!(b.term, Terminator::Branch { cond: v, .. } | Terminator::Switch { discriminant: v, .. } if is_addr(v))
        {
            return false;
        }
        let mut escapes = false;
        b.term
            .for_each_target(|t| escapes |= f.edge_arg_slice(t.args).iter().copied().any(is_addr));
        if escapes {
            return false;
        }
        let mut block_writes = Vec::new();
        let mut copying = false;
        for &v in &b.insts {
            let r = f.inst(v);
            if r.is_dead() || v == copy {
                continue;
            }
            if is_addr(v) {
                addresses.push(v);
            } else if r.op == Opcode::Store && is_addr(ValueId(r.a)) {
                if is_addr(ValueId(r.b))
                    || !matches!(b.term, Terminator::Goto(t) if t.block == exit)
                {
                    return false;
                }
                let Some(sa) = f.types.size_align(f.ty(ValueId(r.b))) else {
                    return false;
                };
                let off = offset(ValueId(r.a)).unwrap() + u64::from(r.aux);
                // After ABI lowering a scalar pair is an SSA snapshot, just
                // like a vector. Neither word is read from the slot at commit.
                let pair = lowered && sa.size == 16 && pair_snapshot(f, ValueId(r.b));
                if !(matches!(sa.size, 1 | 2 | 4 | 8) || pair
                    || f.vec_width_bits(f.ty(ValueId(r.b))).is_some()
                        && matches!(sa.size, 16 | 32 | 64))
                    || off + sa.size > u64::from(f.slots[si].size)
                {
                    return false;
                }
                block_writes.push(v);
            } else if r.op == Opcode::CopyBytes
                && let [out, src, _] = f.extra_slice(r.a, r.b)
                && is_addr(ValueId(*out))
            {
                // Preserve the non-overlap contract of CopyBytes: a distinct,
                // callee-local source cannot overlap the caller's return place.
                if !matches!(b.term, Terminator::Goto(t) if t.block == exit)
                    || const_copy_bytes(f, r) != Some(u64::from(f.slots[si].size))
                    || offset(ValueId(*out)) != Some(0)
                    || !matches!(trace_slot_offset(f, ValueId(*src)), Some((s, src_off))
                        if s != slot && src_off + u64::from(f.slots[si].size) <= u64::from(f.slots[s.index()].size))
                {
                    return false;
                }
                copying = true;
                block_writes.push(v);
            } else {
                // A copy's source bytes, unlike a scalar store's SSA value,
                // are read when the copy executes. Do not delay that read
                // across a call, a store, a trap or a lifetime boundary.
                if copying && !matches!(r.op, Opcode::Const | Opcode::SlotAddr) {
                    return false;
                }
                f.for_each_operand(v, |op| escapes |= is_addr(op));
                if escapes {
                    return false;
                }
            }
        }
        // A lifetime restart between stores can discard their contents.
        if !block_writes.is_empty() {
            if b.insts.iter().any(|&v| {
                let r = f.inst(v);
                !r.is_dead()
                    && matches!(r.op, Opcode::StorageLive | Opcode::StorageDead)
                    && r.aux == slot.0
            }) {
                return false;
            }
            writes.push((bi, block_writes));
        }
    }
    if writes.is_empty() {
        return false;
    }
    for (bi, stores) in writes {
        let alias = f.ptr_access_alias(dst);
        for &v in &stores {
            let old = f.inst(v);
            if old.op == Opcode::CopyBytes {
                let args = f.extra_slice(old.a, old.b);
                let (a, b) = f.push_extra(&[dst.0, args[1], args[2]]);
                let r = f.inst_mut(v);
                r.a = a;
                r.b = b;
                r.alias = alias;
            } else {
                let (_, off) = trace_slot_offset(f, ValueId(old.a)).unwrap();
                let r = f.inst_mut(v);
                r.aux += off as u32;
                r.a = dst.0;
                r.alias = alias;
            }
        }
        let mut iter = stores.iter().peekable();
        f.blocks[bi].insts.retain(|v| {
            if iter.peek() == Some(&v) {
                iter.next();
                false
            } else {
                true
            }
        });
        f.blocks[bi].insts.extend(stores);
    }
    for v in addresses {
        f.inst_mut(v).mark_dead();
    }
    f.inst_mut(copy).mark_dead();
    f.retire_slot_and_erase_markers(slot);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use kfrc_body::{FunctionAbi, PassMode, RecordedTypes};
    use kfrc_cfg_ir::eval::{EvalValue, Memory, eval_function_with_memory};
    use kfrc_cfg_ir::ir::{JumpTarget, RangeU32, StackSlotDecl};

    struct Fixture {
        f: Function,
        build: BlockId,
        dst: ValueId,
        addr: ValueId,
        field: ValueId,
        old: ValueId,
        n: ValueId,
        record: kfrc_body::TyId,
    }

    fn fixture() -> Fixture {
        sized_fixture(16)
    }

    fn sized_fixture(size: u32) -> Fixture {
        let mut types = RecordedTypes::new();
        let word = types.intern(
            TypeShape::Int {
                width: IntegerWidth::W64,
                signed: false,
            },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let record = types.intern(
            TypeShape::Adt {
                name: "Record".into(),
            },
            Some(SizeAlign {
                size: u64::from(size),
                align: if size.is_multiple_of(8) { 8 } else { 1 },
            }),
        );
        let ptr = types.intern(
            TypeShape::PlaceAddress { pointee: record },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let abi = FunctionAbi {
            args: vec![PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        };
        let mut f = Function::new("construct", abi, ptr, types);
        let dst = f.add_param(ptr, ValueFact::NonNull, size);
        let build = f.new_block();
        let ret = f.new_block();
        let local = AliasDomain::local(0);
        let slot = f.add_slot(StackSlotDecl {
            ty: record,
            size,
            align: 8,
            alias: local,
            is_indirect_ret: true,
        });
        let addr = f.append_inst(
            build,
            InstRec::new(Opcode::SlotAddr, local, slot.0, 0, 0),
            ptr,
            ValueFact::NonNull,
        );
        let cid = f.add_const(ConstData::Scalar(size.into()));
        let n = f.append_inst(
            build,
            InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
            word,
            ValueFact::Const(size.into()),
        );
        f.append_inst(
            build,
            InstRec::new(Opcode::Store, local, 0, addr.0, n.0),
            word,
            ValueFact::Unknown,
        );
        let old = f.append_inst(
            build,
            InstRec::new(Opcode::Load, AliasDomain::SHARED_UNKNOWN, 0, dst.0, 0),
            word,
            ValueFact::Unknown,
        );
        let field = f.append_inst(
            build,
            InstRec::new(Opcode::FieldAddr, local, 8, addr.0, 0),
            ptr,
            ValueFact::NonNull,
        );
        f.append_inst(
            build,
            InstRec::new(Opcode::Store, local, 0, field.0, old.0),
            word,
            ValueFact::Unknown,
        );
        f.blocks[build.index()].term = Terminator::Goto(JumpTarget {
            block: ret,
            args: RangeU32::EMPTY,
        });
        let (a, b) = f.push_extra(&[dst.0, addr.0, n.0]);
        f.append_inst(
            ret,
            InstRec::new(Opcode::CopyBytes, AliasDomain::SHARED_UNKNOWN, 1, a, b),
            word,
            ValueFact::Unknown,
        );
        f.blocks[ret.index()].term = Terminator::Return(Some(dst));

        Fixture {
            f,
            build,
            dst,
            addr,
            field,
            old,
            n,
            record,
        }
    }

    fn run(func: &Function) -> (u64, u64) {
        let mut mem = Memory::new();
        let p = mem.alloc(16, 8);
        mem.write_u64(p, 0x1122334455667788).unwrap();
        eval_function_with_memory(func, &[EvalValue::Scalar(p)], &HashMap::default(), &mut mem)
            .unwrap();
        (mem.read_u64(p).unwrap(), mem.read_u64(p + 8).unwrap())
    }

    #[test]
    fn caller_memory_is_read_before_construction_is_committed() {
        let Fixture { mut f, .. } = fixture();
        let expected = run(&f);
        assert_eq!(expected, (16, 0x1122334455667788));
        assert!(forward_return_stores(&mut f));
        assert_eq!(run(&f), expected);
    }

    #[test]
    fn observed_or_out_of_bounds_scratch_is_not_redirected() {
        let Fixture {
            f,
            old,
            addr,
            field,
            build,
            dst,
            ..
        } = fixture();
        let mut observed = f.clone();
        observed.inst_mut(old).a = addr.0;
        assert!(
            !forward_return_stores(&mut observed),
            "a read of the scratch must see its previous write"
        );
        let mut out_of_bounds = f.clone();
        out_of_bounds.inst_mut(field).aux = 12;
        assert!(!forward_return_stores(&mut out_of_bounds));

        let mut escaped = f.clone();
        let word = f.ty(old);
        escaped.append_inst(
            build,
            InstRec::new(
                Opcode::Store,
                AliasDomain::SHARED_UNKNOWN,
                0,
                dst.0,
                field.0,
            ),
            word,
            ValueFact::Unknown,
        );
        assert!(
            !forward_return_stores(&mut escaped),
            "a projected scratch address escapes"
        );
    }

    #[test]
    fn incoming_pair_can_fill_a_projected_return_field() {
        let Fixture { mut f, build, field, .. } = sized_fixture(24);
        let pair = f.types.intern(
            TypeShape::Adt { name: "Pair".into() },
            Some(SizeAlign { size: 16, align: 8 }),
        );
        f.abi.args.push(PassMode::Pair);
        let input = f.add_param(pair, ValueFact::Unknown, 0);
        f.append_inst(
            build,
            InstRec::new(Opcode::Store, AliasDomain::local(0), 0, field.0, input.0),
            pair,
            ValueFact::Unknown,
        );
        let mut indirect = f.clone();
        indirect.abi.args[1] = PassMode::Indirect;
        assert!(!forward_final_return(&mut indirect));
        assert!(!forward_return_stores(&mut f));

        let eval = |f: &Function| {
            let mut mem = Memory::new();
            let p = mem.alloc(24, 8);
            mem.write_u64(p, 0).unwrap();
            let args = [EvalValue::Scalar(p), EvalValue::Scalar128((17 << 64) | 9)];
            eval_function_with_memory(f, &args, &HashMap::default(), &mut mem).unwrap();
            [0, 8, 16].map(|off| mem.read_u64(p + off).unwrap())
        };
        assert_eq!(eval(&f), [24, 9, 17]);
        assert!(forward_final_return(&mut f));
        assert_eq!(eval(&f), [24, 9, 17]);
    }

    #[test]
    fn lowered_pair_is_committed_after_reading_the_caller() {
        let Fixture { mut f, build, addr, field, old, n, record, .. } = fixture();
        let pair = f.append_inst(
            build,
            InstRec::new(Opcode::PackWords, AliasDomain::NONE, 0, old.0, n.0),
            record,
            ValueFact::Unknown,
        );
        let store = f.append_inst(
            build,
            InstRec::new(Opcode::Store, AliasDomain::local(0), 0, addr.0, pair.0),
            record,
            ValueFact::Unknown,
        );
        let mut projected = f.clone();
        projected.inst_mut(store).a = field.0;
        assert!(!forward_final_return(&mut projected), "pair extends past return slot");
        assert!(!forward_return_stores(&mut f));
        let expected = run(&f);
        assert_eq!(expected, (0x1122334455667788, 16));
        assert!(forward_final_return(&mut f));
        assert_eq!(run(&f), expected);
    }

    #[test]
    fn same_block_call_pair_replays_both_words_at_copy_time() {
        use crate::memcpyopt::inplace_nrvo::run_narrow_and_inplace_copies;
        use kfrc_cfg_ir::ir::CalleeDecl;

        let Fixture { mut f, build, addr, old, n, record, dst, .. } = fixture();
        let abi = FunctionAbi {
            args: vec![PassMode::Direct; 2],
            ret: PassMode::Pair,
            c_variadic: false,
        };
        let mut pair = Function::new("pair", abi.clone(), record, f.types.clone());
        let entry = pair.new_block();
        let lo = pair.add_param(f.ty(old), ValueFact::Unknown, 0);
        let hi = pair.add_param(f.ty(n), ValueFact::Unknown, 0);
        let words = pair.append_inst(
            entry,
            InstRec::new(Opcode::PackWords, AliasDomain::NONE, 0, lo.0, hi.0),
            record,
            ValueFact::Unknown,
        );
        pair.set_term(entry, Terminator::Return(Some(words)));
        let callee = f.add_callee(CalleeDecl {
            symbol: pair.symbol.clone(),
            abi,
            calling_conv: pair.calling_conv,
            atomic_kind: None,
        });
        let (a, b) = f.push_extra(&[old.0, n.0]);
        let value = f.append_inst(
            build,
            InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, callee.0, a, b),
            record,
            ValueFact::Unknown,
        );
        let store = f.append_inst(
            build,
            InstRec::new(Opcode::Store, AliasDomain::local(0), 0, addr.0, value.0),
            record,
            ValueFact::Unknown,
        );
        let ret = f.blocks.pop().unwrap();
        f.set_term(build, Terminator::Return(Some(dst)));
        f.blocks[build.index()].insts.extend(ret.insts);
        let optimize = |f: &mut Function| {
            let mut stats = MemcpyOptStats::default();
            let rpo = f.compute_rpo();
            run_narrow_and_inplace_copies(f, &mut stats, &rpo);
            stats.narrow_or_inplace_copies
        };
        let mut indirect = f.clone();
        indirect.callees[0].abi.ret = PassMode::Indirect;
        assert_eq!(optimize(&mut indirect), 0);
        let mut outside = f.clone();
        outside.inst_mut(store).aux = 1;
        assert_eq!(optimize(&mut outside), 0);
        let mut restarted = f.clone();
        let marker = restarted.alloc_inst(
            InstRec::new(Opcode::StorageLive, AliasDomain::local(0), 0, 0, 0),
            f.ty(store),
            ValueFact::Unknown,
        );
        let pos = restarted.blocks[0].insts.len() - 1;
        restarted.blocks[0].insts.insert(pos, marker);
        assert_eq!(optimize(&mut restarted), 0);

        let evaluate = |f: &Function| {
            let mut mem = Memory::new();
            let p = mem.alloc(16, 8);
            mem.write_u64(p, 0x1122_3344_5566_7788).unwrap();
            let mut callees = HashMap::default();
            callees.insert(pair.symbol.clone(), &pair);
            eval_function_with_memory(f, &[EvalValue::Scalar(p)], &callees, &mut mem).unwrap();
            [0, 8].map(|off| mem.read_u64(p + off).unwrap())
        };
        let expected = evaluate(&f);
        assert_eq!(expected, [0x1122_3344_5566_7788, 16]);
        assert_eq!(optimize(&mut f), 1);
        assert_eq!(evaluate(&f), expected);
    }

    #[test]
    fn vector_store_uses_the_original_caller_value() {
        let Fixture {
            f: mut wide,
            build,
            dst,
            addr,
            old,
            ..
        } = fixture();
        let local = AliasDomain::local(0);
        let word = wide.ty(old);
        let vec = wide.types.intern(
            TypeShape::Simd {
                element: word,
                lanes: 2,
                nominal: None,
            },
            Some(SizeAlign { size: 16, align: 8 }),
        );
        let val = wide.append_inst(
            build,
            InstRec::new(Opcode::Load, AliasDomain::SHARED_UNKNOWN, 0, dst.0, 0),
            vec,
            ValueFact::Unknown,
        );
        wide.append_inst(
            build,
            InstRec::new(Opcode::Store, local, 0, addr.0, val.0),
            vec,
            ValueFact::Unknown,
        );
        let expected_wide = run(&wide);
        assert!(forward_return_stores(&mut wide));
        assert_eq!(run(&wide), expected_wide);
    }

    #[test]
    fn local_copy_preserves_snapshot_and_requires_disjoint_source() {
        let Fixture {
            f: mut staged,
            build,
            dst,
            addr,
            old,
            n,
            record,
            ..
        } = fixture();
        let local = AliasDomain::local(0);
        let word = staged.ty(old);
        let ptr = staged.ty(addr);
        let src_alias = AliasDomain::local(1);
        let src_slot = staged.add_slot(StackSlotDecl {
            ty: record,
            size: 16,
            align: 8,
            alias: src_alias,
            is_indirect_ret: false,
        });
        let src = staged.append_inst(
            build,
            InstRec::new(Opcode::SlotAddr, src_alias, src_slot.0, 0, 0),
            ptr,
            ValueFact::NonNull,
        );
        for (off, value) in [(0, old), (8, n)] {
            staged.append_inst(
                build,
                InstRec::new(Opcode::Store, src_alias, off, src.0, value.0),
                word,
                ValueFact::Unknown,
            );
        }
        let (a, b) = staged.push_extra(&[addr.0, src.0, n.0]);
        let copy = staged.append_inst(
            build,
            InstRec::new(Opcode::CopyBytes, local, 1, a, b),
            word,
            ValueFact::Unknown,
        );

        // Retargeting a non-overlapping copy from an external pointer could
        // make it overlap with the caller's result. A separate local is safe.
        let mut external = staged.clone();
        let (a, b) = external.push_extra(&[addr.0, dst.0, n.0]);
        external.inst_mut(copy).a = a;
        external.inst_mut(copy).b = b;
        assert!(!forward_return_stores(&mut external));

        let mut undersized = staged.clone();
        undersized.slots[src_slot.index()].size = 8;
        assert!(!forward_return_stores(&mut undersized));

        let mut modified = staged.clone();
        modified.append_inst(
            build,
            InstRec::new(Opcode::Store, src_alias, 0, src.0, n.0),
            word,
            ValueFact::Unknown,
        );
        assert_eq!(run(&modified), (0x1122334455667788, 16));
        assert!(
            !forward_return_stores(&mut modified),
            "the source is rewritten after the snapshot"
        );

        let expected_staged = run(&staged);
        assert_eq!(expected_staged, (0x1122334455667788, 16));
        assert!(forward_return_stores(&mut staged));
        assert_eq!(run(&staged), expected_staged);
    }

    mod return_copy_tests {
        include!("return_copy_tests.rs");
    }
}
