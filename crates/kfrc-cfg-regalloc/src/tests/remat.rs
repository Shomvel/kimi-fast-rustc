use super::*;

#[test]
fn reloads_moved_to_several_predecessors_stay_in_gap_order() {
    // B0: v (p3); v (p4); [store p3 -> s0, p4 -> s2]; brif B1, B5
    // B1: v (p3); v (p4); jump B3      no moves of its own: needs both reloads
    // B2: v (p3); v (p4); jump B3      likewise
    // B3: [reload s0 -> p3, s2 -> p4]; ..; ret
    // B4: jump B3                      p3 and p4 still mirror the slots
    // B5: brif B2, B4
    // B1 and B2 both get their reloads at the same index of `edits`: they
    // must come out by gap, B1's before B2's.
    let j: &[(Option<u8>, &[u8])] = &[(None, &[])];
    let two: &[(Option<u8>, &[u8])] = &[(Some(3), &[]), (Some(4), &[]), (None, &[])];
    let (f, allocs) = edit_func(&[(two, &[1, 5]), (two, &[3]), (two, &[3]), (&[(None, &[]), (None, &[])], &[]), (j, &[3]), (j, &[2, 4])]);
    let mv = |gap, from, to| Edit { gap, from, to, class: RegClass::Int };
    let (p3, p4, s0, s2) = (Loc::Reg(PReg(3)), Loc::Reg(PReg(4)), Loc::Stack(0), Loc::Stack(2));
    let edits = vec![mv(2, p3, s0), mv(2, p4, s2), mv(9, s0, p3), mv(9, s2, p4)];
    let mut o = RaOutput { allocs, edits, num_spill_slots: 3, ..Default::default() };
    forward_reloads(&f, &env(6), &mut o);
    let reloads = [mv(5, s0, p3), mv(5, s2, p4), mv(8, s0, p3), mv(8, s2, p4)];
    assert_eq!(o.edits[2..], reloads);
    assert!(o.edits.is_sorted_by_key(|e| e.gap));
    // The passes after it find each block's moves by gap.
    sink_spill_stores(&f, &env(6), &mut o);
    assert_eq!(o.edits[2..], reloads);
}

#[test]
fn remat_base_avoids_spill_slot_when_base_stays_live() {
    // 4 registers (p0, p1 caller-saved; p2, p3 callee-saved).
    // base (v0) and other (v1) take both callee-saved registers across Call;
    // derived = base + 24 (v2) is spilled across Call and MUST rematerialize
    // from base's callee-saved register with zero spill slots allocated!
    let v = vregs(4);
    let (base, other, derived, res) = (v[0], v[1], v[2], v[3]);
    let mut p = build(
        4,
        4,
        vec![blk(
            &[],
            vec![
                (TI::Const(base, 1000), 0),
                (TI::Const(other, 7), 0),
                (TI::AddImm(derived, base, 24), 0),
                (TI::Call, 0),
                (TI::Out(other), 0),
                (TI::Op(res, derived, base, 0), 0),
                (TI::Out(res), 0),
                (TI::Ret, 0),
            ],
            &[],
            &[],
        )],
    );
    p.f.remat_base = vec![VReg(NONE); 4];
    p.f.remat_base[derived.index()] = base;
    let o = alloc_checked(&p, &env(4));
    assert_eq!(o.num_spill_slots, 0, "derived should remat without allocating a spill slot: {:?}", o.edits);
    assert!(
        o.edits.iter().any(|e| matches!(e.from, Loc::RematBase(v, Some(_)) if v == derived.0)),
        "expected RematBase edit for derived: {:?}",
        o.edits
    );
    assert!(
        o.dead_remat_defs.iter().any(|&(v, _)| v == derived.0),
        "expected dead_remat_defs to include rematerialized AddImm `derived`: {:?}",
        o.dead_remat_defs
    );
    assert!(
        !o.dead_remat_defs.iter().any(|&(v, _)| v == base.0),
        "base is still live for RematBase and must not be marked dead: {:?}",
        o.dead_remat_defs
    );
}

#[test]
fn remat_base_falls_back_when_base_is_spilled_or_dead() {
    // 4 registers (p0, p1 caller-saved; p2, p3 callee-saved).
    // base (v0) is DEAD after defining derived = base + 24 (v1), while k1, k2
    // take both callee-saved regs across Call. Because base is NOT live at
    // derived's reload after Call, derived MUST NOT rematerialize from a
    // clobbered/reassigned register; it must spill and reload safely.
    let v = vregs(5);
    let (base, derived, k1, k2, res) = (v[0], v[1], v[2], v[3], v[4]);
    let mut p = build(
        5,
        4,
        vec![blk(
            &[],
            vec![
                (TI::Const(base, 500), 0),
                (TI::AddImm(derived, base, 24), 0),
                (TI::Const(k1, 11), 0),
                (TI::Const(k2, 22), 0),
                (TI::Call, 0),
                (TI::Out(k1), 0),
                (TI::Out(k2), 0),
                (TI::Op(res, derived, k1, 0), 0),
                (TI::Out(res), 0),
                (TI::Ret, 0),
            ],
            &[],
            &[],
        )],
    );
    p.f.remat_base = vec![VReg(NONE); 5];
    p.f.remat_base[derived.index()] = base;
    let o = alloc_checked(&p, &env(4));
    assert!(
        !o.edits.iter().any(|e| matches!(e.from, Loc::RematBase(v, _) if v == derived.0)),
        "derived must not RematBase when base is dead across call: {:?}",
        o.edits
    );
}

#[test]
fn random_programs_with_remat_base() {
    // Differential fuzz test with 1-input RematBase enabled across loops, calls,
    // block params, and shuffled block layouts under tight register pressure.
    let mut remat_base_hits = 0usize;
    for seed in 100..250 {
        let nregs = 4 + (seed as usize % 3);
        let p = gen_prog(seed * 2, nregs); // even seeds enable remat_base
        let e = env(nregs);
        let o = alloc_checked(&p, &e);
        if o.edits.iter().any(|ed| matches!(ed.from, Loc::RematBase(_, _))) {
            remat_base_hits += 1;
        }
        let sp = shuffle(&p, seed);
        alloc_checked(&sp, &e);
    }
    assert!(remat_base_hits > 0, "fuzz test should actually exercise RematBase");
}

