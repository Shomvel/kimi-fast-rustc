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
        forward_return_stores(&mut f),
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
    assert!(!forward_return_stores(&mut f));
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
        forward_return_stores(&mut f);
        for seed in [23, u64::MAX] {
            let expected = [if mutate_staging { seed } else { 16 }, seed, 101];
            assert_eq!(output(&original, seed), expected);
            assert_eq!(output(&f, seed), expected);
        }
    }
}
