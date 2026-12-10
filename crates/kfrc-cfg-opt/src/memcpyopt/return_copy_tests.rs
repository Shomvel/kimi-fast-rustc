use super::*;

struct Chain {
    f: Function,
    ret: BlockId,
    tmp: ValueId,
    staging: ValueId,
    dst: ValueId,
    count: ValueId,
    first: ValueId,
    last: ValueId,
}

fn chain() -> Chain {
    let Fixture {
        mut f,
        build,
        dst,
        addr: tmp,
        n: count,
        old,
        record,
        ..
    } = fixture();
    let Terminator::Goto(exit) = f.blocks[build.index()].term else {
        unreachable!()
    };
    let ret = exit.block;
    let last = f.blocks[ret.index()].insts[0];
    // Keep the fixture's construction: tmp = [16, original destination word].
    f.slots[0].is_indirect_ret = false;
    let alias = AliasDomain::local(1);
    let slot = f.add_slot(StackSlotDecl {
        ty: record,
        size: 16,
        align: 8,
        alias,
        is_indirect_ret: true,
    });
    let staging = f.append_inst(
        ret,
        InstRec::new(Opcode::SlotAddr, alias, slot.0, 0, 0),
        f.ty(tmp),
        ValueFact::NonNull,
    );
    let (a, b) = f.push_extra(&[staging.0, tmp.0, count.0]);
    let first = f.append_inst(
        ret,
        InstRec::new(Opcode::CopyBytes, alias, 1, a, b),
        f.ty(old),
        ValueFact::Unknown,
    );
    let (a, b) = f.push_extra(&[dst.0, staging.0, count.0]);
    f.inst_mut(last).a = a;
    f.inst_mut(last).b = b;
    f.blocks[ret.index()].insts.rotate_left(1); // address, first copy, final copy
    Chain {
        f,
        ret,
        tmp,
        staging,
        dst,
        count,
        first,
        last,
    }
}

fn output(f: &Function, seed: u64) -> [u64; 3] {
    kfrc_cfg_ir::verify::verify_function(f).unwrap();
    let mut m = Memory::new();
    let p = m.alloc(24, 8);
    for (i, v) in [seed, 97, 101].into_iter().enumerate() {
        m.write_u64(p + i as u64 * 8, v).unwrap();
    }
    let ret =
        eval_function_with_memory(f, &[EvalValue::Scalar(p)], &HashMap::default(), &mut m).unwrap();
    assert_eq!(ret.value, EvalValue::Scalar(p));
    [0, 8, 16].map(|off| m.read_u64(p + off).unwrap())
}

fn copies(f: &Function, bb: BlockId) -> usize {
    f.blocks[bb.index()]
        .insts
        .iter()
        .map(|&v| f.inst(v))
        .filter(|r| !r.is_dead() && r.op == Opcode::CopyBytes)
        .count()
}

#[test]
fn adjacent_local_return_copies_skip_staging_without_changing_other_arm() {
    let Chain {
        mut f,
        ret,
        dst,
        count,
        ..
    } = chain();
    let other = f.new_block();
    // Alternate arm stores to the caller directly; it must not gain the first
    // arm's copy. Select via an actual runtime word, not a constant edge.
    let entry = BlockId(0);
    let old = f.blocks[entry.index()]
        .insts
        .iter()
        .copied()
        .find(|&v| f.inst(v).op == Opcode::Load)
        .unwrap();
    let bit = f
        .types
        .intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    let cond = f.append_inst(
        entry,
        InstRec::binop(kfrc_body::BinaryOp::Eq, false, old.0, count.0),
        bit,
        ValueFact::Unknown,
    );
    let edge = |block| JumpTarget {
        block,
        args: RangeU32::EMPTY,
    };
    f.set_term(
        entry,
        Terminator::Branch {
            cond,
            then_target: edge(other),
            else_target: edge(ret),
        },
    );
    f.append_inst(
        other,
        InstRec::new(
            Opcode::Store,
            AliasDomain::SHARED_UNKNOWN,
            8,
            dst.0,
            count.0,
        ),
        f.ty(count),
        ValueFact::Unknown,
    );
    f.set_term(other, Terminator::Return(Some(dst)));

    let cases = [
        (0, [16, 0, 101]),
        (16, [16, 16, 101]),
        (u64::MAX, [16, u64::MAX, 101]),
    ];
    for (seed, expected) in cases {
        assert_eq!(output(&f, seed), expected);
    }
    assert!(
        forward_final_return(&mut f),
        "adjacent private return copies should coalesce"
    );
    assert_eq!(copies(&f, ret), 1);
    for (seed, expected) in cases {
        assert_eq!(output(&f, seed), expected);
    }
}

#[test]
fn partially_overlapping_caller_source_keeps_a_disjoint_snapshot() {
    let Chain {
        mut f,
        ret,
        dst,
        staging,
        count,
        first,
        ..
    } = chain();
    // staging <- dst+8, then dst <- staging: each copy is nonoverlapping.
    // A replacement nonoverlapping copy(dst, dst+8, 16) would violate its contract.
    let src = f.append_inst(
        ret,
        InstRec::new(Opcode::FieldAddr, AliasDomain::SHARED_UNKNOWN, 8, dst.0, 0),
        f.ty(dst),
        ValueFact::NonNull,
    );
    let insts = &mut f.blocks[ret.index()].insts;
    insts.pop();
    insts.insert(0, src);
    let (a, b) = f.push_extra(&[staging.0, src.0, count.0]);
    f.inst_mut(first).a = a;
    f.inst_mut(first).b = b;
    assert!(!forward_final_return(&mut f));
    assert_eq!(output(&f, 23), [97, 101, 101]);
}

#[test]
fn return_copy_preserves_the_snapshot_across_observations_and_mutations() {
    for mutate_staging in [false, true] {
        let Chain {
            mut f,
            ret,
            tmp,
            staging,
            count,
            last,
            ..
        } = chain();
        // Read a defined word from the staged result, then change either the
        // source (must not affect result) or staging itself (must affect result).
        let tmp_alias = AliasDomain::local(0);
        let ret_alias = AliasDomain::local(1);
        let old = f.append_inst(
            ret,
            InstRec::new(Opcode::Load, ret_alias, 8, staging.0, 0),
            f.ty(count),
            ValueFact::Unknown,
        );
        let (target, alias) = if mutate_staging {
            (staging, ret_alias)
        } else {
            (tmp, tmp_alias)
        };
        f.append_inst(
            ret,
            InstRec::new(Opcode::Store, alias, 0, target.0, old.0),
            f.ty(count),
            ValueFact::Unknown,
        );
        let insts = &mut f.blocks[ret.index()].insts;
        insts.retain(|&v| v != last);
        insts.push(last);
        let original = f.clone();
        forward_final_return(&mut f);
        for seed in [23, u64::MAX] {
            let expected = [if mutate_staging { seed } else { 16 }, seed, 101];
            assert_eq!(output(&original, seed), expected);
            assert_eq!(output(&f, seed), expected);
        }
    }
}

fn jump(f: &mut Function, from: BlockId, to: BlockId) {
    f.set_term(
        from,
        Terminator::Goto(JumpTarget {
            block: to,
            args: RangeU32::EMPTY,
        }),
    );
}

// success: memcpy(ret,tmp,N); StorageDead(tmp); goto exit
// fallback: write ret fields; goto observe
// observe: read the old caller destination into an external counter; goto exit
// exit: memcpy(dst,ret,N); return dst
#[test]
fn shared_epilogue_only_bypasses_the_direct_copy_predecessor() {
    let Chain {
        mut f,
        ret: exit,
        first,
        tmp,
        staging,
        count,
        dst,
        ..
    } = chain();
    let entry = BlockId(0);
    let [success, fallback, observe] = std::array::from_fn(|_| f.new_block());
    f.blocks[exit.index()]
        .insts
        .retain(|&v| v != staging && v != first);
    f.blocks[entry.index()].insts.push(staging);
    f.blocks[success.index()].insts.push(first);
    let end_tmp = f.append_inst(
        success,
        InstRec::new(Opcode::StorageDead, AliasDomain::local(0), 0, 0, 0),
        f.ty(count),
        ValueFact::Unknown,
    );
    jump(&mut f, success, exit);
    jump(&mut f, fallback, observe);
    jump(&mut f, observe, exit);
    let seed = f.blocks[entry.index()]
        .insts
        .iter()
        .copied()
        .find(|&v| f.inst(v).op == Opcode::Load)
        .unwrap();
    let bit = f
        .types
        .intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    let cond = f.append_inst(
        entry,
        InstRec::binop(kfrc_body::BinaryOp::Eq, false, seed.0, count.0),
        bit,
        ValueFact::Unknown,
    );
    let jt = |block| JumpTarget {
        block,
        args: RangeU32::EMPTY,
    };
    f.set_term(
        entry,
        Terminator::Branch {
            cond,
            then_target: jt(success),
            else_target: jt(fallback),
        },
    );
    // The fallback puts 16 first even for seed != 16. Publishing to dst early
    // would cause observe to record 16 rather than seed.
    for off in [0, 8] {
        f.append_inst(
            fallback,
            InstRec::new(
                Opcode::Store,
                AliasDomain::local(1),
                off,
                staging.0,
                count.0,
            ),
            f.ty(count),
            ValueFact::Unknown,
        );
    }
    let before = f.append_inst(
        observe,
        InstRec::new(Opcode::Load, AliasDomain::SHARED_UNKNOWN, 0, dst.0, 0),
        f.ty(count),
        ValueFact::Unknown,
    );
    f.append_inst(
        observe,
        InstRec::new(
            Opcode::Store,
            AliasDomain::SHARED_UNKNOWN,
            16,
            dst.0,
            before.0,
        ),
        f.ty(count),
        ValueFact::Unknown,
    );
    // If the marker ends the staging slot instead, the epilogue may not
    // reuse its pre-marker bytes. Check the decision, not an interpreter
    // value: reading bytes after their lifetime ended has no value oracle.
    let mut ended_staging = f.clone();
    let marker = ended_staging.inst_mut(end_tmp);
    marker.aux = 1;
    marker.alias = AliasDomain::local(1);
    assert!(!forward_final_return(&mut ended_staging));
    assert!(
        matches!(ended_staging.blocks[success.index()].term, Terminator::Goto(t) if t.block == exit)
    );

    let original = f.clone();
    // Before inlining, the success and fallback paths must still share an
    // epilogue. Exercise the early production entry point (other memcpy
    // simplifications on its path may change the instruction forms).
    let mut early = original.clone();
    crate::memcpyopt::run_memcpyopt(&mut early);
    assert!(matches!(early.blocks[success.index()].term, Terminator::Goto(t) if t.block == exit));
    assert!(matches!(early.blocks[observe.index()].term, Terminator::Goto(t) if t.block == exit));

    let mut late = early.clone();
    crate::lowering::post_lir::run_post_lir(&mut late, true);
    // CFG cleanup can expose whole-slot retirement as well. Either final
    // rewrite must leave the success copy writing directly to the caller.
    let final_copy = late.inst(first);
    assert_eq!(final_copy.op, Opcode::CopyBytes);
    assert!(!final_copy.is_dead());
    assert_eq!(
        late.extra_slice(final_copy.a, final_copy.b),
        &[dst.0, tmp.0, count.0]
    );

    assert!(!forward_return_stores(&mut f));
    assert!(forward_final_return(&mut f));
    // StorageDead is a no-op in the IR evaluator. Check the emitted order
    // and both copy operands as well as running the semantic oracle below.
    let live: Vec<_> = f.blocks[success.index()]
        .insts
        .iter()
        .map(|&v| f.inst(v))
        .filter(|r| !r.is_dead())
        .collect();
    assert_eq!(
        live.iter().map(|r| r.op).collect::<Vec<_>>(),
        [Opcode::CopyBytes, Opcode::StorageDead]
    );
    assert_eq!(
        f.extra_slice(live[0].a, live[0].b),
        &[dst.0, tmp.0, count.0]
    );
    assert_eq!(live[1].aux, f.inst(tmp).aux);
    assert!(matches!(f.blocks[success.index()].term,Terminator::Return(Some(p)) if p==dst));
    assert!(matches!(f.blocks[observe.index()].term,Terminator::Goto(t) if t.block==exit));
    assert_eq!(copies(&f, exit), 1);
    assert!(!f.is_slot_retired(SlotId(1)));
    for seed in [16, 0, 23, u64::MAX] {
        let expected = [16, 16, if seed == 16 { 101 } else { seed }];
        for version in [&original, &early, &late, &f] {
            assert_eq!(output(version, seed), expected);
        }
    }
}

#[test]
fn a_single_full_copy_predecessor_still_retires_its_result_slot() {
    let Chain {
        mut f,
        ret,
        staging,
        first,
        ..
    } = chain();
    // In the old pass all writes of this slot are observable only via the
    // epilogue: the whole-slot proof can retire it, rather than keep a frame
    // allocation and an unreachable epilogue.
    f.blocks[ret.index()]
        .insts
        .retain(|&v| v != staging && v != first);
    f.blocks[0].insts.extend([staging, first]);
    assert!(forward_final_return(&mut f));
    assert!(f.is_slot_retired(SlotId(1)));
    assert_eq!(output(&f, 23), [16, 23, 101]);
}

#[test]
fn a_published_staging_pointer_is_not_treated_as_private() {
    let Chain {
        mut f,
        ret,
        dst,
        staging,
        first,
        ..
    } = chain();
    // Publish the address before taking the snapshot, so it is still an
    // adjacent pair. The escape itself must prevent the local-only rewrite.
    let publish = f.append_inst(
        ret,
        InstRec::new(
            Opcode::Store,
            AliasDomain::SHARED_UNKNOWN,
            16,
            dst.0,
            staging.0,
        ),
        f.ty(staging),
        ValueFact::Unknown,
    );
    let ops = &mut f.blocks[ret.index()].insts;
    ops.pop();
    let where_first = ops.iter().position(|&v| v == first).unwrap();
    ops.insert(where_first, publish);
    assert!(!forward_final_return(&mut f));
    assert_eq!(copies(&f, ret), 2);
}
