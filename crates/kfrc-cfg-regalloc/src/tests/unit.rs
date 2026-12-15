use super::*;

#[cfg(test)]
mod range_scan_tests {
    use super::*;

    fn rs(v: &[(u32, u32)]) -> Vec<Range> {
        v.iter().map(|&(from, to)| Range { from, to }).collect()
    }

    /// Position by position.
    fn naive(a: &[Range], b: &[Range], from: u32) -> Option<u32> {
        let covers = |l: &[Range], p: u32| l.iter().any(|r| r.from <= p && p < r.to);
        let end = a.iter().chain(b).map(|r| r.to).max().unwrap_or(0);
        (from..end).find(|&p| covers(a, p) && covers(b, p))
    }

    #[test]
    fn overlap_at_from_is_found_whatever_the_bound() {
        // An active interval: it covers `from`, so the answer is `from`.
        let a = rs(&[(0, 4), (10, 20)]);
        let cur = rs(&[(12, 14), (16, 30)]);
        assert_eq!(next_intersection(&a, &cur, 12), Some(12));
        assert_eq!(next_intersection_below(&a, &cur, 12, 13), Some(12));
        // A bound at or below `from` excludes everything.
        assert_eq!(next_intersection_below(&a, &cur, 12, 12), None);
        assert_eq!(next_intersection_below(&a, &cur, 12, 0), None);
    }

    #[test]
    fn intersection_at_or_after_the_bound_is_skipped() {
        // An inactive interval that comes back at 40.
        let a = rs(&[(0, 10), (40, 50)]);
        let cur = rs(&[(20, 60)]);
        assert_eq!(next_intersection(&a, &cur, 20), Some(40));
        assert_eq!(next_intersection_below(&a, &cur, 20, 41), Some(40));
        // Boundary: the bound itself is excluded.
        assert_eq!(next_intersection_below(&a, &cur, 20, 40), None);
        assert_eq!(next_intersection_below(&a, &cur, 20, 30), None);
    }

    #[test]
    fn holes_and_touching_ends_do_not_intersect() {
        // `cur` lives in the hole of `a`, ranges are half-open.
        let a = rs(&[(0, 10), (20, 30)]);
        let cur = rs(&[(10, 20)]);
        assert_eq!(next_intersection(&a, &cur, 10), None);
        assert_eq!(next_intersection(&cur, &a, 10), None);
        // One position past the hole.
        let cur = rs(&[(10, 21)]);
        assert_eq!(next_intersection(&a, &cur, 10), Some(20));
        assert_eq!(next_intersection_below(&a, &cur, 10, 21), Some(20));
        assert_eq!(next_intersection_below(&a, &cur, 10, 20), None);
        // Many short ranges, all in holes of the other list (gallops).
        let a: Vec<Range> = (0..100).map(|k| Range { from: 4 * k, to: 4 * k + 2 }).collect();
        let b: Vec<Range> = (0..100).map(|k| Range { from: 4 * k + 2, to: 4 * k + 4 }).collect();
        assert_eq!(next_intersection(&a, &b, 0), None);
        let b2 = rs(&[(2, 4), (397, 399)]);
        assert_eq!(next_intersection(&a, &b2, 0), Some(397));
    }

    #[test]
    fn matches_a_position_by_position_scan() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut rnd = |n: u32| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as u32
        };
        let list = |rnd: &mut dyn FnMut(u32) -> u32| {
            let mut v = Vec::new();
            let mut p = rnd(6);
            for _ in 0..rnd(12) {
                let len = 1 + rnd(5);
                v.push(Range { from: p, to: p + len });
                p += len + 1 + rnd(6);
            }
            v
        };
        for _ in 0..20_000 {
            let a = list(&mut rnd);
            let b = list(&mut rnd);
            let from = rnd(60);
            let limit = rnd(80);
            let want = naive(&a, &b, from);
            assert_eq!(next_intersection(&a, &b, from), want, "{a:?} {b:?} from {from}");
            assert_eq!(next_intersection_below(&a, &b, from, limit), want.filter(|&p| p < limit), "{a:?} {b:?} from {from} limit {limit}");
            for i in 0..=a.len() {
                let pos = rnd(70);
                let k = i + a[i..].iter().position(|r| r.to > pos).unwrap_or(a.len() - i);
                assert_eq!(seek_range(&a, i, pos), k);
                // Any hint, stale or past the end, gives the first index.
                let first = a.iter().position(|r| r.to > pos).unwrap_or(a.len());
                assert_eq!(seek_hint(&a, rnd(16), pos), first);
                let hint = rnd(16);
                let want = naive(&a, &b, from).filter(|&p| p < limit);
                assert_eq!(next_intersection_hinted(&a, hint, &b, from, limit), want, "{a:?} {b:?} hint {hint}");
            }
        }
    }
}

#[cfg(test)]
mod copy_optimization_tests {
    use super::*;
    use OperandKind::{Def, EarlyDef, Use};

    fn inst(f: &mut RaFunc, ops: &[(Reg, OperandKind)], flags: u8, clobber: u16) {
        let start = f.operands.len() as u32;
        f.operands.extend(ops.iter().map(|&(reg, kind)| Operand::new(reg, kind)));
        f.add_inst(start, flags, clobber);
    }

    #[test]
    fn argument_register_can_hold_a_value_still_used_at_the_call() {
        let mut f = RaFunc::default();
        let value = f.new_vreg(RegClass::Int).into();
        let arg = PReg(0).into();
        let clobbers = f.add_clobber_set(PRegSet::EMPTY.with(PReg(0)));
        let env = RegEnv {
            has_pair_ldst: true,
            allocatable: [vec![PReg(1), PReg(0)], vec![]],
            callee_saved: PRegSet::EMPTY.with(PReg(1)),
            partially_saved: PRegSet::EMPTY,
        };
        f.begin_block();
        inst(&mut f, &[(value, Def)], 0, NO_CLOBBER);
        inst(&mut f, &[(arg, Def), (value, Use)], INST_IS_MOVE, NO_CLOBBER);
        inst(&mut f, &[(value, Use), (arg, Use)], 0, clobbers);

        let mut allocator = RegAllocator::new();
        let mut out = RaOutput::default();
        allocator.run(&f, &env, &mut out).unwrap();
        assert_eq!(out.allocs, [PReg(0); 5]);
        assert!(out.edits.is_empty());
        assert!(!out.used.contains(PReg(1)));

        // A use after the call needs the callee-saved register for the whole interval.
        inst(&mut f, &[(value, Use)], 0, NO_CLOBBER);
        allocator.run(&f, &env, &mut out).unwrap();
        assert_eq!(out.allocs, [PReg(1), PReg(0), PReg(1), PReg(1), PReg(0), PReg(1)]);
        assert!(out.edits.is_empty());
    }

    #[test]
    fn argument_copy_preserves_other_fixed_values_before_and_after_it() {
        let env = RegEnv {
            has_pair_ldst: true,
            allocatable: [vec![PReg(0), PReg(1)], vec![]],
            callee_saved: PRegSet::EMPTY,
            partially_saved: PRegSet::EMPTY,
        };
        for prior_use in [false, true] {
            let mut f = RaFunc::default();
            let value = f.new_vreg(RegClass::Int).into();
            let arg = PReg(0).into();
            f.begin_block();
            inst(&mut f, &[(value, Def)], 0, NO_CLOBBER);
            if prior_use {
                inst(&mut f, &[(arg, Use)], 0, NO_CLOBBER);
            }
            inst(&mut f, &[(arg, Def), (value, Use)], INST_IS_MOVE, NO_CLOBBER);
            inst(&mut f, &[(arg, Use), (value, Use)], 0, NO_CLOBBER);
            if !prior_use {
                inst(&mut f, &[(arg, EarlyDef), (value, Use)], 0, NO_CLOBBER);
            }
            let mut out = RaOutput::default();
            RegAllocator::new().run(&f, &env, &mut out).unwrap();
            assert_eq!(out.allocs[0], PReg(1));
            assert_eq!(out.allocs.last(), Some(&PReg(1)));
            assert!(out.edits.is_empty());
        }
    }

    fn copy_group() -> RegAllocator {
        let mut allocator = RegAllocator::new();
        allocator.fixed.resize_with(PREG_LIMIT as usize, Vec::new);
        allocator.fixed_copy.resize(4, None);
        for (id, (reg, from, to)) in [(0, 0, 4), (0, 8, 12), (1, 2, 6), (1, 10, 14)].into_iter().enumerate() {
            allocator.intervals.push(Interval {
                vreg: id as u32,
                class: RegClass::Int,
                ranges: vec![Range { from, to }],
                use_range: 0..0,
                reg,
                spilled: false,
                lazy_until: 0,
                scan: 0,
            });
        }
        allocator.copy_links = vec![
            CopyLink { from: PREG_LIMIT, to: PREG_LIMIT + 1, weight: 1 },
            CopyLink { from: PREG_LIMIT, to: 1, weight: 1 },
            CopyLink { from: PREG_LIMIT + 1, to: 1, weight: 1 },
        ];
        allocator.affinity_start = vec![0, 2, 4, 4, 4];
        allocator.affinities = vec![(PREG_LIMIT + 1, 1), (1, 1), (PREG_LIMIT, 1), (1, 1)];
        allocator
    }

    #[test]
    fn coalesced_group_swaps_with_two_blockers() {
        let mut allocator = copy_group();
        let mut occ = Vec::new();
        allocator.recolor_groups(&mut occ, &mut CopyScores::new(), false);
        assert_eq!(allocator.intervals.iter().map(|it| it.reg).collect::<Vec<_>>(), [1, 1, 0, 0]);
        assert_eq!(occ[0].iter().map(|&(_, id)| id).collect::<Vec<_>>(), [2, 3]);
        assert_eq!(occ[1].iter().map(|&(_, id)| id).collect::<Vec<_>>(), [0, 1]);
    }

    #[test]
    fn copy_group_swap_respects_fixed_registers_and_hot_copies() {
        for fixed in [false, true] {
            let mut allocator = copy_group();
            if fixed {
                allocator.fixed[0].push(Range { from: 4, to: 5 });
                allocator.fixed_nonempty.insert(PReg(0));
            } else {
                // Saving two cold copies is insufficient if the swap
                // gives up a copy already coalesced on a loop backedge.
                allocator.affinities.push((1, 4));
                allocator.affinity_start[3..].fill(5);
            }
            let mut occ = Vec::new();
            allocator.build_occ(&mut occ);
            assert!(!allocator.swap_copy_group(&mut occ, &[0, 1], 0, 1));
            assert_eq!(allocator.intervals.iter().map(|it| it.reg).collect::<Vec<_>>(), [0, 0, 1, 1]);
        }
    }

    #[test]
    fn callee_pair_mate_is_free_for_recolor() {
        let mut allocator = RegAllocator::default();
        const PAIRS: &[(PReg, PReg)] = &[(PReg(19), PReg(20))];
        let mut env = RegEnv {
            has_pair_ldst: true,
            allocatable: [vec![PReg(0), PReg(19), PReg(20)], vec![]],
            callee_saved: PRegSet::EMPTY,
            partially_saved: PRegSet::EMPTY,
        };
        env.callee_saved.insert(PReg(19));
        env.callee_saved.insert(PReg(20));
        allocator.set_callee_pairs(PAIRS, &env);
        assert_eq!(allocator.callee_mate(PReg(19)), Some(PReg(20)));
        assert_eq!(allocator.callee_mate(PReg(20)), Some(PReg(19)));
        assert_eq!(allocator.callee_mate(PReg(21)), None);
        allocator.intervals.push(Interval {
            vreg: 0,
            class: RegClass::Int,
            reg: NO_REG,
            spilled: false,
            ranges: Vec::from(&[Range { from: 0, to: 2 }]),
            use_range: 0..0,
            scan: 0,
            lazy_until: 0,
        });
        allocator.last_reg = vec![NO_REG];
        allocator.copy_class = vec![0];
        allocator.class_reg = vec![NO_REG];
        allocator.assign(0, PReg(19), &env);
        assert!(allocator.used_callee.contains(PReg(19)));
        assert!(allocator.used_callee.contains(PReg(20)));
    }
}

#[cfg(test)]
mod hotness_eviction_tests {
    use super::*;
    use OperandKind::{Def, Use};

    fn inst(f: &mut RaFunc, ops: &[(Reg, OperandKind)]) {
        let start = f.operands.len() as u32;
        f.operands.extend(ops.iter().map(|&(reg, kind)| Operand::new(reg, kind)));
        f.add_inst(start, 0, NO_CLOBBER);
    }

    fn int_env(n: u8) -> RegEnv {
        RegEnv {
            has_pair_ldst: true,
            allocatable: [(0..n).map(PReg).collect(), vec![]],
            callee_saved: PRegSet::EMPTY,
            partially_saved: PRegSet::EMPTY,
        }
    }

    #[test]
    fn cold_block_does_not_evict_hot_loop_registers() {
        // 3 registers: `a` and `b` are hot loop-carried values; cold block B2
        // creates two cold temps `t0`, `t1` where `t0` is used sooner than
        // `a`/`b`. B2 must spill `t0`, never `a` or `b`, and hot loop blocks
        // must have zero spill edits.
        let mut f = RaFunc::default();
        let a = f.new_vreg(RegClass::Int);
        let b = f.new_vreg(RegClass::Int);
        let t0 = f.new_vreg(RegClass::Int);
        let t1 = f.new_vreg(RegClass::Int);

        // B0: entry (hot)
        f.begin_block();
        f.block_cold.push(false);
        inst(&mut f, &[(a.into(), Def)]);
        inst(&mut f, &[(b.into(), Def)]);
        inst(&mut f, &[]);
        f.add_succ(1);

        // B1: loop header (hot)
        f.begin_block();
        f.block_cold.push(false);
        inst(&mut f, &[(a.into(), Use), (b.into(), Use)]);
        inst(&mut f, &[(a.into(), Use), (b.into(), Use)]);
        f.add_succ(2);
        f.add_succ(3);

        // B2: cold slow path inside loop layout
        f.begin_block();
        f.block_cold.push(true);
        inst(&mut f, &[(t0.into(), Def)]);
        inst(&mut f, &[(t1.into(), Def)]);
        inst(&mut f, &[(t1.into(), Use)]);
        inst(&mut f, &[(t0.into(), Use)]);
        f.add_succ(4);

        // B3: hot body
        f.begin_block();
        f.block_cold.push(false);
        inst(&mut f, &[(a.into(), Use), (b.into(), Use)]);
        f.add_succ(4);

        // B4: hot latch test
        f.begin_block();
        f.block_cold.push(false);
        inst(&mut f, &[(a.into(), Use), (b.into(), Use)]);
        f.add_succ(5);
        f.add_succ(6);

        // B5: hot backedge
        f.begin_block();
        f.block_cold.push(false);
        inst(&mut f, &[]);
        f.add_succ(1);

        // B6: exit
        f.begin_block();
        f.block_cold.push(false);
        inst(&mut f, &[(a.into(), Use), (b.into(), Use)]);

        let mut ra = RegAllocator::new();
        let mut out = RaOutput::default();
        ra.run(&f, &int_env(3), &mut out).unwrap();

        assert_eq!(ra.block_weight[2], 0, "cold block must have weight 0");
        assert_eq!(ra.loop_inner[2], NONE, "cold block must be excluded from hot loop body");
        assert_eq!(ra.spill_slot[a.index()], NONE, "hot loop reg `a` must not spill:\n{}", ra.dump());
        assert_eq!(ra.spill_slot[b.index()], NONE, "hot loop reg `b` must not spill:\n{}", ra.dump());
        assert_ne!(ra.spill_slot[t0.index()], NONE, "cold temp `t0` should spill instead");
        for e in &out.edits {
            let blk = ra.inst_block[e.gap as usize];
            assert_eq!(blk, 2, "unexpected edit outside cold block B2: {e:?} (block {blk})");
        }

        // Also verify a cold block laid out at the end jumping back to a loop
        // header does not extend the hot loop's `loop_end`, and spills a
        // cold block-parameter whose first use is after block start rather than
        // evicting active hot loop registers.
        let mut f2 = RaFunc::default();
        let h0 = f2.new_vreg(RegClass::Int);
        let h1 = f2.new_vreg(RegClass::Int);
        let h2 = f2.new_vreg(RegClass::Int);
        let cold_p = f2.new_vreg(RegClass::Int);
        let cold_arg = f2.new_vreg(RegClass::Int);

        // B0: entry (hot)
        f2.begin_block();
        f2.block_cold.push(false);
        inst(&mut f2, &[(h0.into(), Def)]);
        inst(&mut f2, &[(h1.into(), Def)]);
        inst(&mut f2, &[(h2.into(), Def)]);
        inst(&mut f2, &[]);
        f2.add_succ(1);

        // B1: loop header (hot)
        f2.begin_block();
        f2.block_cold.push(false);
        inst(&mut f2, &[(h0.into(), Use), (h1.into(), Use), (h2.into(), Use)]);
        f2.add_succ(2);
        f2.add_succ(5);

        // B2: hot latch test
        f2.begin_block();
        f2.block_cold.push(false);
        inst(&mut f2, &[(h0.into(), Use), (h1.into(), Use), (h2.into(), Use)]);
        f2.add_succ(3);
        f2.add_succ(4);

        // B3: hot backedge
        f2.begin_block();
        f2.block_cold.push(false);
        inst(&mut f2, &[]);
        f2.add_succ(1);

        // B4: hot exit
        f2.begin_block();
        f2.block_cold.push(false);
        inst(&mut f2, &[(h0.into(), Use), (h1.into(), Use), (h2.into(), Use)]);

        // B5: cold edge block -> B6
        f2.begin_block();
        f2.block_cold.push(true);
        inst(&mut f2, &[(cold_arg.into(), Def)]);
        inst(&mut f2, &[]);
        f2.add_succ(6);
        f2.add_arg(cold_arg);

        // B6: cold slow path at the end jumping back to loop header B1
        f2.begin_block();
        f2.block_cold.push(true);
        f2.add_param(cold_p);
        inst(&mut f2, &[]);
        inst(&mut f2, &[(cold_p.into(), Use)]);
        f2.add_succ(1);

        let mut out2 = RaOutput::default();
        ra.run(&f2, &int_env(3), &mut out2).unwrap();
        assert_eq!(ra.loop_end[1], 3, "cold backedge from B6 must not extend hot loop_end");
        assert_eq!(ra.block_weight[5], 0);
        assert_eq!(ra.block_weight[6], 0);
    }

    #[test]
    fn vm_dispatch_rare_arm_spills_temp_not_hot_loop_state() {
        // Models a high-pressure VM dispatch loop (4 regs): `ip`, `sp`, `vm`
        // are hot loop-carried state used in the header and hot arms; rare
        // switch arm B5 (NOT marked cold, same loop depth) creates temporaries
        // `t0`, `t1`. Even though `t0`'s next use is closer than `ip`/`sp`/`vm`,
        // B5 must spill `t0` rather than evicting `ip`, `sp`, or `vm`.
        let mut f = RaFunc::default();
        let ip = f.new_vreg(RegClass::Int);
        let sp = f.new_vreg(RegClass::Int);
        let vm = f.new_vreg(RegClass::Int);
        let t0 = f.new_vreg(RegClass::Int);
        let t1 = f.new_vreg(RegClass::Int);

        // B0: entry
        f.begin_block();
        inst(&mut f, &[(ip.into(), Def)]);
        inst(&mut f, &[(sp.into(), Def)]);
        inst(&mut f, &[(vm.into(), Def)]);
        inst(&mut f, &[]);
        f.add_succ(1);

        // B1: VM dispatch header
        f.begin_block();
        inst(&mut f, &[(ip.into(), Use), (sp.into(), Use), (vm.into(), Use)]);
        for succ in 2..=7 {
            f.add_succ(succ);
        }

        // B2, B3, B4: hot opcode arms
        for _ in 2..=4 {
            f.begin_block();
            inst(&mut f, &[(ip.into(), Use), (sp.into(), Use), (vm.into(), Use)]);
            f.add_succ(1);
        }

        // B5: rare high-pressure opcode arm (NOT cold)
        f.begin_block();
        inst(&mut f, &[(t0.into(), Def)]);
        inst(&mut f, &[(t1.into(), Def)]);
        inst(&mut f, &[(t1.into(), Use)]);
        inst(&mut f, &[(t0.into(), Use)]);
        f.add_succ(1);

        // B6: another hot arm after B5
        f.begin_block();
        inst(&mut f, &[(ip.into(), Use), (sp.into(), Use), (vm.into(), Use)]);
        f.add_succ(1);

        // B7: exit
        f.begin_block();
        inst(&mut f, &[(ip.into(), Use), (sp.into(), Use), (vm.into(), Use)]);

        let mut ra = RegAllocator::new();
        let mut out = RaOutput::default();
        ra.run(&f, &int_env(4), &mut out).unwrap();

        assert_eq!(ra.spill_slot[ip.index()], NONE, "`ip` must stay in register:\n{}", ra.dump());
        assert_eq!(ra.spill_slot[sp.index()], NONE, "`sp` must stay in register:\n{}", ra.dump());
        assert_eq!(ra.spill_slot[vm.index()], NONE, "`vm` must stay in register:\n{}", ra.dump());
        assert_ne!(ra.spill_slot[t0.index()], NONE, "rare-arm temp `t0` should spill:\n{}", ra.dump());
        for e in &out.edits {
            let blk = ra.inst_block[e.gap as usize];
            assert_eq!(blk, 5, "unexpected spill/reload outside rare arm B5: {e:?} (block {blk})");
        }
    }

    #[test]
    fn all_tier2_eviction_always_makes_progress() {
        // All 3 registers hold tier-2 hot loop-carried values with distinct
        // use weights (`h0` hottest, `h1` medium, `h2` least hot). Inside rare
        // arm B4, `cur` is defined on an instruction that also reads `h0`
        // (`(fu & !1) <= start`), forcing eviction of a tier-2 value.
        // Allocation must terminate cleanly and evict the lowest-weight
        // tier-2 candidate (`h2`), never ping-ponging with `h0`.
        let mut f = RaFunc::default();
        let h0 = f.new_vreg(RegClass::Int);
        let h1 = f.new_vreg(RegClass::Int);
        let h2 = f.new_vreg(RegClass::Int);
        let cur = f.new_vreg(RegClass::Int);

        // B0: entry
        f.begin_block();
        inst(&mut f, &[(h0.into(), Def)]);
        inst(&mut f, &[(h1.into(), Def)]);
        inst(&mut f, &[(h2.into(), Def)]);
        inst(&mut f, &[]);
        f.add_succ(1);

        // B1: loop header
        f.begin_block();
        inst(&mut f, &[(h0.into(), Use), (h1.into(), Use), (h2.into(), Use)]);
        for succ in 2..=5 {
            f.add_succ(succ);
        }

        // B2, B3: hot arms heavily using `h0` and `h1`
        for _ in 2..=3 {
            f.begin_block();
            inst(&mut f, &[(h0.into(), Use), (h1.into(), Use)]);
            inst(&mut f, &[(h0.into(), Use), (h0.into(), Use)]);
            f.add_succ(1);
        }

        // B4: rare arm defining `cur` while reading `h0` on the same instruction
        f.begin_block();
        inst(&mut f, &[(cur.into(), Def), (h0.into(), Use)]);
        inst(&mut f, &[(cur.into(), Use)]);
        f.add_succ(1);

        // B5: exit
        f.begin_block();
        inst(&mut f, &[(h0.into(), Use), (h1.into(), Use), (h2.into(), Use)]);

        let mut ra = RegAllocator::new();
        let mut out = RaOutput::default();
        ra.run(&f, &int_env(3), &mut out).unwrap();

        assert_eq!(ra.spill_slot[h0.index()], NONE, "hottest loop reg `h0` must not be evicted:\n{}", ra.dump());
        assert_eq!(ra.spill_slot[h1.index()], NONE, "medium-hot loop reg `h1` must not be evicted:\n{}", ra.dump());
        assert_ne!(ra.spill_slot[h2.index()], NONE, "lowest-weight tier-2 reg `h2` should be evicted:\n{}", ra.dump());
    }

    #[test]
    fn non_branching_loop_uses_furthest_next_use() {
        // Models a tight high-pressure non-branching loop (like unrolled nbody):
        // 4 registers hold 3 loop-carried values (`a`, `b`, `c`, each used >2x
        // per turn) plus short-lived temp `tmp`. When `tmp2` needs a register
        // right before `tmp`'s use while `c` is dormant until the end of the
        // loop, every instruction in the loop runs on every turn, so Belady's
        // furthest-next-use must evict `c` rather than spilling `tmp`.
        let mut f = RaFunc::default();
        let a = f.new_vreg(RegClass::Int);
        let b = f.new_vreg(RegClass::Int);
        let c = f.new_vreg(RegClass::Int);
        let tmp = f.new_vreg(RegClass::Int);
        let tmp2 = f.new_vreg(RegClass::Int);

        // B0: entry
        f.begin_block();
        inst(&mut f, &[(a.into(), Def)]);
        inst(&mut f, &[(b.into(), Def)]);
        inst(&mut f, &[(c.into(), Def)]);
        inst(&mut f, &[]);
        f.add_succ(1);

        // B1: non-branching hot loop header/body
        f.begin_block();
        inst(&mut f, &[(tmp.into(), Def), (a.into(), Use), (b.into(), Use)]);
        inst(&mut f, &[(tmp2.into(), Def), (a.into(), Use), (b.into(), Use)]);
        inst(&mut f, &[(tmp.into(), Use), (tmp2.into(), Use)]);
        inst(&mut f, &[(a.into(), Use), (b.into(), Use)]);
        inst(&mut f, &[(c.into(), Use), (c.into(), Use), (c.into(), Use)]);
        f.add_succ(2);
        f.add_succ(3);

        // B2: split backedge latch
        f.begin_block();
        inst(&mut f, &[]);
        f.add_succ(1);

        // B3: exit
        f.begin_block();
        inst(&mut f, &[(a.into(), Use), (b.into(), Use), (c.into(), Use)]);

        let mut ra = RegAllocator::new();
        let mut out = RaOutput::default();
        ra.run(&f, &int_env(4), &mut out).unwrap();

        assert!(!ra.loop_branching[1], "non-branching loop must not be marked branching");
        assert_eq!(ra.spill_slot[tmp.index()], NONE, "short-lived temp `tmp` must not spill:\n{}", ra.dump());
        assert_ne!(ra.spill_slot[c.index()], NONE, "dormant loop-carried `c` should spill instead:\n{}", ra.dump());
    }

    #[test]
    fn branching_loop_header_uses_furthest_next_use() {
        // Even in a branching loop (`loop_branching[1] == true`), the loop
        // header B1 itself runs on every turn, so a short-lived temp `tmp` in
        // B1 must not be evicted ahead of a dormant loop-carried value `c`.
        let mut f = RaFunc::default();
        let a = f.new_vreg(RegClass::Int);
        let b = f.new_vreg(RegClass::Int);
        let c = f.new_vreg(RegClass::Int);
        let tmp = f.new_vreg(RegClass::Int);
        let tmp2 = f.new_vreg(RegClass::Int);

        // B0: entry
        f.begin_block();
        inst(&mut f, &[(a.into(), Def)]);
        inst(&mut f, &[(b.into(), Def)]);
        inst(&mut f, &[(c.into(), Def)]);
        inst(&mut f, &[]);
        f.add_succ(1);

        // B1: branching loop header
        f.begin_block();
        inst(&mut f, &[(tmp.into(), Def), (a.into(), Use), (b.into(), Use)]);
        inst(&mut f, &[(tmp2.into(), Def), (a.into(), Use), (b.into(), Use)]);
        inst(&mut f, &[(tmp.into(), Use), (tmp2.into(), Use)]);
        inst(&mut f, &[(a.into(), Use), (b.into(), Use)]);
        f.add_succ(2);
        f.add_succ(3);
        f.add_succ(4);

        // B2: hot arm using `c`
        f.begin_block();
        inst(&mut f, &[(c.into(), Use), (c.into(), Use), (c.into(), Use)]);
        f.add_succ(1);

        // B3: second in-loop arm
        f.begin_block();
        inst(&mut f, &[(a.into(), Use), (b.into(), Use)]);
        f.add_succ(1);

        // B4: exit
        f.begin_block();
        inst(&mut f, &[(a.into(), Use), (b.into(), Use), (c.into(), Use)]);

        let mut ra = RegAllocator::new();
        let mut out = RaOutput::default();
        ra.run(&f, &int_env(4), &mut out).unwrap();

        assert!(ra.loop_branching[1], "multi-arm loop must be marked branching");
        assert_eq!(ra.spill_slot[tmp.index()], NONE, "header temp `tmp` must not spill:\n{}", ra.dump());
        assert_ne!(ra.spill_slot[c.index()], NONE, "dormant `c` should spill instead:\n{}", ra.dump());
    }

    #[test]
    fn pgo_block_weight_scaling_handles_zero_and_u64_max_without_overflow() {
        assert_eq!(scale_pgo_weight(0, 0), 0);
        assert_eq!(scale_pgo_weight(0, u64::MAX), 0);
        assert_eq!(scale_pgo_weight(1, 100), 1);
        assert_eq!(scale_pgo_weight(100, 100), 100);

        let w_1 = scale_pgo_weight(1, u64::MAX);
        let w_1k = scale_pgo_weight(1_000, u64::MAX);
        let w_1m = scale_pgo_weight(1_000_000, u64::MAX);
        let w_max = scale_pgo_weight(u64::MAX, u64::MAX);
        assert!(0 < w_1 && w_1 < w_1k && w_1k < w_1m && w_1m < w_max && w_max <= MAX_PGO_BLOCK_WEIGHT);

        // Verify regalloc uses PGO weights without panic/overflow on extreme u64::MAX / 0 counts,
        // weighting cold blocks at 0 and hot blocks strictly higher than warm blocks.
        let mut f = RaFunc::default();
        let a = f.new_vreg(RegClass::Int);
        let b = f.new_vreg(RegClass::Int);
        let c = f.new_vreg(RegClass::Int);
        // block 0 (entry, warm = 100): defs c (cold-only), then a, b (hot) -> branches to 1 (hot = u64::MAX) or 2 (cold = 0).
        f.begin_block();
        inst(&mut f, &[(c.into(), Def)]);
        inst(&mut f, &[(a.into(), Def)]);
        inst(&mut f, &[(b.into(), Def)]);
        f.add_succ(1);
        f.add_succ(2);
        // block 1 (hot = u64::MAX): uses a, b -> jumps to 3.
        f.begin_block();
        inst(&mut f, &[(a.into(), Use), (b.into(), Use)]);
        f.add_succ(3);
        // block 2 (cold = 0): uses c -> jumps to 3.
        f.begin_block();
        inst(&mut f, &[(c.into(), Use)]);
        f.add_succ(3);
        // block 3 (exit = 100): uses a.
        f.begin_block();
        inst(&mut f, &[(a.into(), Use)]);
        f.block_pgo = vec![100, u64::MAX, 0, 100];

        let mut ra = RegAllocator::new();
        let mut out = RaOutput::default();
        ra.run(&f, &int_env(2), &mut out).unwrap();
        assert_eq!(ra.block_weight[2], 0, "zero-count PGO block must have weight 0");
        assert!(ra.block_weight[1] > ra.block_weight[0], "hot block weight must exceed warm block");
        assert!(ra.block_weight[1] <= MAX_PGO_BLOCK_WEIGHT);
        assert_eq!(ra.spill_slot[a.index()], NONE, "hot value `a` should stay in register");
        assert_eq!(ra.spill_slot[b.index()], NONE, "hot value `b` should stay in register");
        assert_ne!(ra.spill_slot[c.index()], NONE, "cold-only value `c` should spill");
    }
}

#[test]
fn simple_straight_line() {
    // v0 = 1; v1 = 2; v2 = v0 + v1; out v2
    let mut f = RaFunc::default();
    let v: Vec<VReg> = (0..3).map(|_| f.new_vreg(RegClass::Int)).collect();
    f.begin_block();
    let insts = vec![TI::Const(v[0], 1), TI::Const(v[1], 2), TI::Op(v[2], v[0], v[1], 0), TI::Out(v[2]), TI::Ret];
    for t in &insts {
        let s = f.operands.len() as u32;
        match t {
            TI::Const(d, _) => f.operands.push(Operand::new(Reg::vreg(*d), OperandKind::Def)),
            TI::Op(d, a, b, _) => {
                f.operands.push(Operand::new(Reg::vreg(*d), OperandKind::Def));
                f.operands.push(Operand::new(Reg::vreg(*a), OperandKind::Use));
                f.operands.push(Operand::new(Reg::vreg(*b), OperandKind::Use));
            }
            TI::Out(a) => f.operands.push(Operand::new(Reg::vreg(*a), OperandKind::Use)),
            _ => {}
        }
        f.add_inst(s, 0, NO_CLOBBER);
    }
    let p = Prog { f, insts };
    let mut ra = RegAllocator::new();
    let mut o = RaOutput::default();
    let e = env(4);
    ra.run(&p.f, &e, &mut o).unwrap();
    assert!(o.edits.is_empty(), "{:?}", o.edits);
    assert_eq!(run_alloc(&p, &o, &e, 1), vec![3]);
}

#[test]
fn spilled_param_and_argument_share_a_slot() {
    // A value carried around a loop through two block params (the header's
    // and a merge's), never used in the loop, with a call in the loop: it
    // waits in memory. Its two params get one slot, so no edge copies it
    // from slot to slot.
    //
    // B0: a = 3; m1 = -1; x = 7; n = 4; jump B1(x, n)
    // B1(p, i): call; t = a + i; brif t, B2, B3
    // B2: jump B4(p, i)        B3: jump B4(p, i)
    // B4(q, j): j2 = j - 1; w = a + j2; z = w - 1; out z; brif j2, B5, B6
    //           (a, m1, j2 and w need the four registers: q waits in memory)
    // B5: jump B1(q, j2)       B6: out q; out a; ret
    let mut f = RaFunc::default();
    let v: Vec<VReg> = (0..12).map(|_| f.new_vreg(RegClass::Int)).collect();
    let (a, m1, x, n, p, i, t, q, j, j2) = (v[0], v[1], v[2], v[3], v[4], v[5], v[6], v[7], v[8], v[9]);
    let (w, z) = (v[10], v[11]);
    let mut insts: Vec<TI> = Vec::new();
    let caller: PRegSet = PRegSet::EMPTY.with(PReg(0)).with(PReg(1));
    let mut emit = |f: &mut RaFunc, t: TI| {
        let s = f.operands.len() as u32;
        let mut clob = NO_CLOBBER;
        match &t {
            TI::Const(d, _) => f.operands.push(Operand::new(Reg::vreg(*d), OperandKind::Def)),
            TI::Op(d, a, b, _) => {
                f.operands.push(Operand::new(Reg::vreg(*d), OperandKind::Def));
                f.operands.push(Operand::new(Reg::vreg(*a), OperandKind::Use));
                f.operands.push(Operand::new(Reg::vreg(*b), OperandKind::Use));
            }
            TI::Out(a) | TI::CondBr(a) => f.operands.push(Operand::new(Reg::vreg(*a), OperandKind::Use)),
            TI::Call => clob = f.add_clobber_set(caller),
            _ => {}
        }
        f.add_inst(s, 0, clob);
        insts.push(t);
    };
    // B0
    f.begin_block();
    for t in [TI::Const(a, 3), TI::Const(m1, u64::MAX), TI::Const(x, 7), TI::Const(n, 4), TI::Jump] {
        emit(&mut f, t);
    }
    f.add_succ(1);
    f.add_arg(x);
    f.add_arg(n);
    // B1
    f.begin_block();
    f.add_param(p);
    f.add_param(i);
    for t in [TI::Call, TI::Op(t, a, i, 0), TI::CondBr(t)] {
        emit(&mut f, t);
    }
    f.add_succ(2);
    f.add_succ(3);
    // B2, B3
    for _ in 0..2 {
        f.begin_block();
        emit(&mut f, TI::Jump);
        f.add_succ(4);
        f.add_arg(p);
        f.add_arg(i);
    }
    // B4
    f.begin_block();
    f.add_param(q);
    f.add_param(j);
    for t in [TI::Op(j2, j, m1, 0), TI::Op(w, a, j2, 0), TI::Op(z, w, m1, 0), TI::Out(z), TI::CondBr(j2)] {
        emit(&mut f, t);
    }
    f.add_succ(5);
    f.add_succ(6);
    // B5
    f.begin_block();
    emit(&mut f, TI::Jump);
    f.add_succ(1);
    f.add_arg(q);
    f.add_arg(j2);
    // B6
    f.begin_block();
    for t in [TI::Out(q), TI::Out(a), TI::Ret] {
        emit(&mut f, t);
    }
    let prog = Prog { f, insts };
    let mut ra = RegAllocator::new();
    let mut o = RaOutput::default();
    let e = env(4);
    ra.run(&prog.f, &e, &mut o).unwrap();
    let want = run_ref(&prog);
    assert_eq!(want.len(), 6, "{want:?}");
    assert_eq!(run_alloc(&prog, &o, &e, 1), want);
    // p and q are both spilled, in one slot: no edge moves them.
    let slot_to_slot = o.edits.iter().filter(|m| matches!((m.from, m.to), (Loc::Stack(_), Loc::Stack(_)))).count();
    assert_eq!(slot_to_slot, 0, "{:?}\n{}", o.edits, ra.dump());
}

fn copy_test_inst(f: &mut RaFunc, ops: &[(Reg, OperandKind)], flags: u8, clobber: u16) {
    let start = f.operands.len() as u32;
    f.operands.extend(ops.iter().map(|&(reg, kind)| Operand::new(reg, kind)));
    f.add_inst(start, flags, clobber);
}

#[test]
fn split_value_matches_most_switch_edges() {
    use OperandKind::{Def, Use};
    let mut f = RaFunc::default();
    let value = f.new_vreg(RegClass::Int);
    let p1 = f.add_clobber_set(PRegSet::EMPTY.with(PReg(1)));
    let p02 = f.add_clobber_set(PRegSet::EMPTY.with(PReg(0)).with(PReg(2)));
    let p01 = f.add_clobber_set(PRegSet::EMPTY.with(PReg(0)).with(PReg(1)));
    let env = RegEnv {
        has_pair_ldst: true,
        allocatable: [vec![PReg(0), PReg(1), PReg(2)], vec![]],
        callee_saved: PRegSet::EMPTY,
        partially_saved: PRegSet::EMPTY,
    };

    // All three arms read the same value after calls. Layout puts the
    // arm that needs p1 immediately after the switch, but the other two
    // arms need p2. The first piece can use p2 across the switch.
    f.begin_block();
    copy_test_inst(&mut f, &[(value.into(), Def)], 0, NO_CLOBBER);
    copy_test_inst(&mut f, &[], 0, p1);
    copy_test_inst(&mut f, &[], 0, NO_CLOBBER);
    for block in 1..=3 {
        f.add_succ(block);
    }
    for clobber in [p02, p01, p01] {
        f.begin_block();
        copy_test_inst(&mut f, &[], 0, clobber);
        copy_test_inst(&mut f, &[(value.into(), Use)], 0, NO_CLOBBER);
        copy_test_inst(&mut f, &[], 0, NO_CLOBBER);
    }

    let mut out = RaOutput::default();
    RegAllocator::new().run(&f, &env, &mut out).unwrap();
    assert_eq!(out.allocs, [PReg(2), PReg(1), PReg(2), PReg(2)]);
    assert_eq!(
        out.edits,
        [Edit { gap: f.blocks[1].inst_start, from: Loc::Reg(PReg(2)), to: Loc::Reg(PReg(1)), class: RegClass::Int }],
    );
    assert_eq!(out.num_spill_slots, 0);
}

#[test]
fn merge_coalesces_three_of_four_predecessors() {
    use OperandKind::{Def, Use};
    let mut f = RaFunc::default();
    let param = f.new_vreg(RegClass::Int);
    let p0 = f.add_clobber_set(PRegSet::EMPTY.with(PReg(1)));
    let p1 = f.add_clobber_set(PRegSet::EMPTY.with(PReg(0)));
    let env = RegEnv {
        has_pair_ldst: true,
        allocatable: [vec![PReg(0), PReg(1)], vec![]],
        callee_saved: PRegSet::EMPTY,
        partially_saved: PRegSet::EMPTY,
    };

    f.begin_block();
    copy_test_inst(&mut f, &[], 0, NO_CLOBBER);
    for block in 1..=4 {
        f.add_succ(block);
    }
    // Each argument must survive a call in the only register it preserves.
    for clobber in [p0, p1, p1, p1] {
        f.begin_block();
        let arg = f.new_vreg(RegClass::Int);
        copy_test_inst(&mut f, &[(arg.into(), Def)], 0, NO_CLOBBER);
        copy_test_inst(&mut f, &[], 0, clobber);
        copy_test_inst(&mut f, &[], 0, NO_CLOBBER);
        f.add_succ(5);
        f.add_arg(arg);
    }
    f.begin_block();
    f.add_param(param);
    copy_test_inst(&mut f, &[(param.into(), Use)], 0, NO_CLOBBER);

    let mut out = RaOutput::default();
    RegAllocator::new().run(&f, &env, &mut out).unwrap();
    assert_eq!(out.allocs, [PReg(0), PReg(1), PReg(1), PReg(1), PReg(1)]);
    assert_eq!(
        out.edits,
        [Edit { gap: f.blocks[1].inst_end - 1, from: Loc::Reg(PReg(0)), to: Loc::Reg(PReg(1)), class: RegClass::Int }],
    );
    assert_eq!(out.num_spill_slots, 0);
}

#[test]
fn reuse_hint_cannot_introduce_a_callee_saved_register() {
    use OperandKind::{Def, Use};
    let mut f = RaFunc::default();
    let value = f.new_vreg(RegClass::Int);
    let env = env(4);

    f.begin_block();
    copy_test_inst(&mut f, &[(value.into(), Def), (PReg(3).into(), Use)], INST_REUSE_HINT, NO_CLOBBER);
    copy_test_inst(&mut f, &[(value.into(), Use)], 0, NO_CLOBBER);

    let mut out = RaOutput::default();
    RegAllocator::new().run(&f, &env, &mut out).unwrap();
    assert!(out.used.intersect(env.callee_saved).is_empty());
    assert_eq!(out.allocs, [PReg(0), PReg(3), PReg(0)]);
}

#[test]
fn vector_recolor_respects_partial_call_clobbers() {
    use OperandKind::{Def, Use};
    let mut f = RaFunc::default();
    let scalar = f.new_vreg(RegClass::Float);
    let vector = f.new_vreg(RegClass::Vec128);
    let (caller, partial, full) = (PReg(64), PReg(65), PReg(66));
    let env = RegEnv {
        has_pair_ldst: true,
        allocatable: [vec![], vec![caller, partial, full]],
        callee_saved: PRegSet::EMPTY.with(partial).with(full),
        partially_saved: PRegSet::EMPTY.with(partial),
    };
    let call = f.add_clobber_set(PRegSet::EMPTY.with(caller));

    f.begin_block();
    // Make the partially preserved register available to recoloring
    // by using it for a scalar.
    copy_test_inst(&mut f, &[(scalar.into(), Def), (partial.into(), Use)], INST_IS_MOVE, NO_CLOBBER);
    copy_test_inst(&mut f, &[(scalar.into(), Use)], 0, NO_CLOBBER);
    copy_test_inst(&mut f, &[], 0, NO_CLOBBER);
    f.add_succ(1);
    f.begin_block();
    copy_test_inst(&mut f, &[(partial.into(), Def)], 0, NO_CLOBBER);
    copy_test_inst(&mut f, &[(vector.into(), Def), (partial.into(), Use)], INST_REUSE_HINT, NO_CLOBBER);
    copy_test_inst(&mut f, &[], 0, call);
    copy_test_inst(&mut f, &[(vector.into(), Use)], 0, NO_CLOBBER);

    let mut out = RaOutput::default();
    RegAllocator::new().run(&f, &env, &mut out).unwrap();
    assert_eq!(out.allocs, [partial, partial, partial, partial, full, partial, full]);
    assert_eq!(out.num_spill_slots, 0);
}

#[test]
fn recoloring_does_not_add_vector_cycle_spills() {
    use OperandKind::{Def, Use};
    let mut f = RaFunc::default();
    let [a, b, x, y] = std::array::from_fn(|_| f.new_vreg(RegClass::Vec128));
    let (r0, r1, r2) = (PReg(64), PReg(65), PReg(66));
    let env = RegEnv {
        has_pair_ldst: true,
        allocatable: [vec![], vec![r0, r1, r2]],
        callee_saved: PRegSet::EMPTY,
        partially_saved: PRegSet::EMPTY,
    };
    f.begin_block();
    copy_test_inst(&mut f, &[(a.into(), Def)], 0, NO_CLOBBER);
    copy_test_inst(&mut f, &[(b.into(), Def)], 0, NO_CLOBBER);
    copy_test_inst(&mut f, &[], 0, NO_CLOBBER);
    f.add_succ(1);
    f.add_arg(a);
    f.add_arg(b);
    let jump = f.blocks[0].inst_end - 1;
    f.begin_block();
    f.add_param(x);
    f.add_param(y);
    copy_test_inst(&mut f, &[(x.into(), Use), (y.into(), Use)], 0, NO_CLOBBER);

    let mut ra = RegAllocator::new();
    ra.prepare(&f, &env).unwrap();
    ra.find_loops(&f);
    ra.build_intervals(&f, &env).unwrap();
    ra.group_pieces(f.vreg_class.len());
    // With b in r2 the edge is r0 -> r1, r2 -> r0. A tentative
    // recolor of b to r1 would turn it into a 128-bit swap.
    for (it, reg) in ra.intervals.iter_mut().zip([r0, r1, r1, r0]) {
        it.reg = reg.0;
    }
    ra.before_float_recolor.push((b.0, r2.0));
    ra.collect_transfers(&f);
    let mut edits = Vec::new();
    ra.resolve_edits(&f, &mut edits).unwrap();
    assert_eq!(ra.intervals[b.index()].reg, r2.0);
    assert_eq!(ra.num_slots, 0);
    assert_eq!(
        edits,
        [
            Edit { gap: jump, from: Loc::Reg(r0), to: Loc::Reg(r1), class: RegClass::Vec128 },
            Edit { gap: jump, from: Loc::Reg(r2), to: Loc::Reg(r0), class: RegClass::Vec128 },
        ],
    );
}

#[test]
fn value_that_changes_register_at_a_call_is_put_in_one() {
    // y and z take the two callee-saved registers across the first call.
    // x starts in a caller-saved one; at the call in B1 it needs a
    // callee-saved one and z, used last, is evicted back to its
    // definition. x then has two pieces in two registers, with a move
    // before the call and one on the edge B0 -> B2 that jumps over it:
    // its first piece goes to the register of the second, free since z
    // left it, and nothing moves.
    //
    // B0: y = 1; z = 2; call; x = 5; c = 1; brif c, B1, B2
    // B1: call; jump B3        B2: jump B3
    // B3: out x; out y; out z; ret
    let mut f = RaFunc::default();
    let v: Vec<VReg> = (0..4).map(|_| f.new_vreg(RegClass::Int)).collect();
    let (y, z, x, c) = (v[0], v[1], v[2], v[3]);
    let mut insts: Vec<TI> = Vec::new();
    let caller: PRegSet = PRegSet::EMPTY.with(PReg(0)).with(PReg(1));
    let mut emit = |f: &mut RaFunc, t: TI| {
        let s = f.operands.len() as u32;
        let mut clob = NO_CLOBBER;
        match &t {
            TI::Const(d, _) => f.operands.push(Operand::new(Reg::vreg(*d), OperandKind::Def)),
            TI::Out(a) | TI::CondBr(a) => f.operands.push(Operand::new(Reg::vreg(*a), OperandKind::Use)),
            TI::Call => clob = f.add_clobber_set(caller),
            _ => {}
        }
        f.add_inst(s, 0, clob);
        insts.push(t);
    };
    // B0
    f.begin_block();
    for t in [TI::Const(y, 1), TI::Const(z, 2), TI::Call, TI::Const(x, 5), TI::Const(c, 1), TI::CondBr(c)] {
        emit(&mut f, t);
    }
    f.add_succ(1);
    f.add_succ(2);
    // B1
    f.begin_block();
    for t in [TI::Call, TI::Jump] {
        emit(&mut f, t);
    }
    f.add_succ(3);
    // B2
    f.begin_block();
    emit(&mut f, TI::Jump);
    f.add_succ(3);
    // B3
    f.begin_block();
    for t in [TI::Out(x), TI::Out(y), TI::Out(z), TI::Ret] {
        emit(&mut f, t);
    }
    let prog = Prog { f, insts };
    let mut ra = RegAllocator::new();
    let mut o = RaOutput::default();
    let e = env(4);
    ra.run(&prog.f, &e, &mut o).unwrap();
    let want = run_ref(&prog);
    assert_eq!(want, vec![5, 1, 2]);
    assert_eq!(run_alloc(&prog, &o, &e, 1), want);
    let reg_to_reg = o.edits.iter().filter(|m| matches!((m.from, m.to), (Loc::Reg(_), Loc::Reg(_)))).count();
    assert_eq!(reg_to_reg, 0, "{:?}\n{}", o.edits, ra.dump());
}

#[test]
fn value_evicted_before_a_loop_is_reloaded_on_its_entry() {
    // `a` loses its register before the loop (b, c, d and e need the four)
    // and is next used in the loop, which has a register to spare: it is
    // reloaded on the edge entering the loop, not on every turn.
    //
    // B0: a = 5; b = 6; c = 7; d = 8; e = b + c; out e; out b; out c; out d;
    //     n = 3; m1 = -1; jump B1(n)
    // B1(i): i2 = i + m1; t = a + i2; out t; brif i2, B2, B3
    // B2: jump B1(i2)          B3: ret
    let mut f = RaFunc::default();
    let v: Vec<VReg> = (0..10).map(|_| f.new_vreg(RegClass::Int)).collect();
    let (a, b, c, d, e, n, m1, i, t, i2) = (v[0], v[1], v[2], v[3], v[4], v[5], v[6], v[7], v[8], v[9]);
    let mut insts: Vec<TI> = Vec::new();
    let mut emit = |f: &mut RaFunc, t: TI| {
        let s = f.operands.len() as u32;
        match &t {
            TI::Const(d, _) => f.operands.push(Operand::new(Reg::vreg(*d), OperandKind::Def)),
            TI::Op(d, a, b, _) => {
                f.operands.push(Operand::new(Reg::vreg(*d), OperandKind::Def));
                f.operands.push(Operand::new(Reg::vreg(*a), OperandKind::Use));
                f.operands.push(Operand::new(Reg::vreg(*b), OperandKind::Use));
            }
            TI::Out(a) | TI::CondBr(a) => f.operands.push(Operand::new(Reg::vreg(*a), OperandKind::Use)),
            _ => {}
        }
        f.add_inst(s, 0, NO_CLOBBER);
        insts.push(t);
    };
    // B0
    f.begin_block();
    for t in [
        TI::Const(a, 5),
        TI::Const(b, 6),
        TI::Const(c, 7),
        TI::Const(d, 8),
        TI::Op(e, b, c, 0),
        TI::Out(e),
        TI::Out(b),
        TI::Out(c),
        TI::Out(d),
        TI::Const(n, 3),
        TI::Const(m1, u64::MAX),
        TI::Jump,
    ] {
        emit(&mut f, t);
    }
    f.add_succ(1);
    f.add_arg(n);
    // B1
    f.begin_block();
    f.add_param(i);
    for t in [TI::Op(i2, i, m1, 0), TI::Op(t, a, i2, 0), TI::Out(t), TI::CondBr(i2)] {
        emit(&mut f, t);
    }
    f.add_succ(2);
    f.add_succ(3);
    // B2
    f.begin_block();
    emit(&mut f, TI::Jump);
    f.add_succ(1);
    f.add_arg(i2);
    // B3
    f.begin_block();
    emit(&mut f, TI::Ret);
    let loop_start = f.blocks[1].inst_start;
    let prog = Prog { f, insts };
    let mut ra = RegAllocator::new();
    let mut o = RaOutput::default();
    let env = env(4);
    ra.run(&prog.f, &env, &mut o).unwrap();
    let want = run_ref(&prog);
    assert_eq!(want.len(), 7, "{want:?}");
    assert_eq!(run_alloc(&prog, &o, &env, 1), want);
    let reloads: Vec<u32> = o.edits.iter().filter(|m| matches!(m.from, Loc::Stack(_))).map(|m| m.gap).collect();
    assert_eq!(reloads.len(), 1, "{:?}\n{}", o.edits, ra.dump());
    assert!(reloads[0] < loop_start, "{:?}\n{}", o.edits, ra.dump());
}

#[test]
fn reloaded_value_waits_in_its_slot_for_a_use_past_a_join() {
    // `a` loses its register in B0 (b, c, d and e need the four) and is
    // reloaded for its use in B2. In the linear order it would keep that
    // register up to its last use in B5, and B3 and B4, entered from B1
    // where it is in its slot, would each reload it. It goes back to its
    // slot after B2 instead, and B5 reloads it once.
    //
    // B0: a = 5; b = 6; c = 7; d = 8; e = b + c; out e; out b; out c; out d;
    //     k = ..; brif k, B1, B2
    // B1: brif k, B3, B4        B2: out a; jump B5
    // B3: jump B5               B4: jump B5
    // B5: out a; ret
    for kv in [0, 1] {
        let mut f = RaFunc::default();
        let v: Vec<VReg> = (0..6).map(|_| f.new_vreg(RegClass::Int)).collect();
        let (a, b, c, d, e, k) = (v[0], v[1], v[2], v[3], v[4], v[5]);
        let mut insts: Vec<TI> = Vec::new();
        let mut emit = |f: &mut RaFunc, t: TI| {
            let s = f.operands.len() as u32;
            match &t {
                TI::Const(d, _) => f.operands.push(Operand::new(Reg::vreg(*d), OperandKind::Def)),
                TI::Op(d, a, b, _) => {
                    f.operands.push(Operand::new(Reg::vreg(*d), OperandKind::Def));
                    f.operands.push(Operand::new(Reg::vreg(*a), OperandKind::Use));
                    f.operands.push(Operand::new(Reg::vreg(*b), OperandKind::Use));
                }
                TI::Out(a) | TI::CondBr(a) => f.operands.push(Operand::new(Reg::vreg(*a), OperandKind::Use)),
                _ => {}
            }
            f.add_inst(s, 0, NO_CLOBBER);
            insts.push(t);
        };
        // B0
        f.begin_block();
        for t in [
            TI::Const(a, 5),
            TI::Const(b, 6),
            TI::Const(c, 7),
            TI::Const(d, 8),
            TI::Op(e, b, c, 0),
            TI::Out(e),
            TI::Out(b),
            TI::Out(c),
            TI::Out(d),
            TI::Const(k, kv),
            TI::CondBr(k),
        ] {
            emit(&mut f, t);
        }
        f.add_succ(1);
        f.add_succ(2);
        // B1
        f.begin_block();
        emit(&mut f, TI::CondBr(k));
        f.add_succ(3);
        f.add_succ(4);
        // B2
        f.begin_block();
        for t in [TI::Out(a), TI::Jump] {
            emit(&mut f, t);
        }
        f.add_succ(5);
        // B3, B4
        for _ in 0..2 {
            f.begin_block();
            emit(&mut f, TI::Jump);
            f.add_succ(5);
        }
        // B5
        f.begin_block();
        for t in [TI::Out(a), TI::Ret] {
            emit(&mut f, t);
        }
        let (use_in_b2, join) = (f.blocks[2].inst_start, f.blocks[5].inst_start);
        let prog = Prog { f, insts };
        let mut ra = RegAllocator::new();
        let mut o = RaOutput::default();
        let env = env(4);
        ra.run(&prog.f, &env, &mut o).unwrap();
        let want = run_ref(&prog);
        assert_eq!(want.len(), if kv == 0 { 6 } else { 5 }, "{want:?}");
        assert_eq!(run_alloc(&prog, &o, &env, 1), want);
        let reloads: Vec<u32> = o.edits.iter().filter(|m| matches!(m.from, Loc::Stack(_))).map(|m| m.gap).collect();
        assert_eq!(reloads, vec![use_in_b2, join], "{:?}\n{}", o.edits, ra.dump());
    }
}


#[test]
fn loop_counter_that_crosses_a_call_stays_in_one_register() {
    // The counter i is passed around the loop as j = i op n, which lives
    // across a call (a callee-saved register). i itself crosses no call and
    // starts out where its initial constant is; but every turn moves j into
    // it unless i takes j's register: the move then happens once, on the
    // edge entering the loop.
    //
    // B0: n = 9; i0 = 0; jump B1(i0)
    // B1(i): c = i op n; brif c, B2, B3
    // B2: j = i op n; call; jump B1(j)
    // B3: out n; ret
    let mut f = RaFunc::default();
    let v: Vec<VReg> = (0..5).map(|_| f.new_vreg(RegClass::Int)).collect();
    let (n, i0, i, c, j) = (v[0], v[1], v[2], v[3], v[4]);
    let mut insts: Vec<TI> = Vec::new();
    let caller: PRegSet = PRegSet::EMPTY.with(PReg(0)).with(PReg(1)).with(PReg(2));
    let mut emit = |f: &mut RaFunc, t: TI| {
        let s = f.operands.len() as u32;
        let mut clob = NO_CLOBBER;
        match &t {
            TI::Const(d, _) => f.operands.push(Operand::new(Reg::vreg(*d), OperandKind::Def)),
            TI::Op(d, a, b, _) => {
                f.operands.push(Operand::new(Reg::vreg(*d), OperandKind::Def));
                f.operands.push(Operand::new(Reg::vreg(*a), OperandKind::Use));
                f.operands.push(Operand::new(Reg::vreg(*b), OperandKind::Use));
            }
            TI::Out(a) | TI::CondBr(a) => f.operands.push(Operand::new(Reg::vreg(*a), OperandKind::Use)),
            TI::Call => clob = f.add_clobber_set(caller),
            _ => {}
        }
        f.add_inst(s, 0, clob);
        insts.push(t);
    };
    f.begin_block();
    for t in [TI::Const(n, 9), TI::Const(i0, 0), TI::Jump] {
        emit(&mut f, t);
    }
    f.add_succ(1);
    f.add_arg(i0);
    f.begin_block();
    f.add_param(i);
    for t in [TI::Op(c, i, n, 2), TI::CondBr(c)] {
        emit(&mut f, t);
    }
    f.add_succ(2);
    f.add_succ(3);
    f.begin_block();
    for t in [TI::Op(j, i, n, 0), TI::Call, TI::Jump] {
        emit(&mut f, t);
    }
    f.add_succ(1);
    f.add_arg(j);
    f.begin_block();
    for t in [TI::Out(n), TI::Ret] {
        emit(&mut f, t);
    }
    let prog = Prog { f, insts };
    let mut ra = RegAllocator::new();
    let mut o = RaOutput::default();
    let e = env(5);
    ra.run(&prog.f, &e, &mut o).unwrap();
    let want = run_ref(&prog);
    assert_eq!(run_alloc(&prog, &o, &e, 1), want);
    let in_loop = o.edits.iter().filter(|m| m.gap >= 3 && matches!((m.from, m.to), (Loc::Reg(_), Loc::Reg(_)))).count();
    assert_eq!(in_loop, 0, "{:?}\n{}", o.edits, ra.dump());
}

#[test]
fn reload_of_a_value_still_in_its_register_is_a_register_move() {
    // B0: v0 = .. (p3); [store p3 -> s0]; v1 = .. (p0); brif B1, B2
    // B1: [reload s0 -> p1]; jump B3     B0 is its only predecessor, right before it
    // B2: v2 = .. (p3); [reload s0 -> p2]; jump B3
    // B3: [reload s0 -> p3]; [reload s0 -> p3]; ret     two predecessors
    fn inst(f: &mut RaFunc, allocs: &mut Vec<PReg>, def: Option<(VReg, u8)>) {
        let s = f.operands.len() as u32;
        if let Some((v, p)) = def {
            f.operands.push(Operand::new(Reg::vreg(v), OperandKind::Def));
            allocs.push(PReg(p));
        }
        f.add_inst(s, 0, NO_CLOBBER);
    }
    let mut f = RaFunc::default();
    let v: Vec<VReg> = (0..3).map(|_| f.new_vreg(RegClass::Int)).collect();
    let mut allocs = Vec::new();
    f.begin_block();
    inst(&mut f, &mut allocs, Some((v[0], 3)));
    inst(&mut f, &mut allocs, Some((v[1], 0)));
    inst(&mut f, &mut allocs, None);
    f.add_succ(1);
    f.add_succ(2);
    f.begin_block();
    inst(&mut f, &mut allocs, None);
    f.add_succ(3);
    f.begin_block();
    inst(&mut f, &mut allocs, Some((v[2], 3)));
    inst(&mut f, &mut allocs, None);
    f.add_succ(3);
    f.begin_block();
    inst(&mut f, &mut allocs, None);
    let mv = |gap, from, to| Edit { gap, from, to, class: RegClass::Int };
    let (p1, p2, p3) = (Loc::Reg(PReg(1)), Loc::Reg(PReg(2)), Loc::Reg(PReg(3)));
    let edits = vec![mv(1, p3, Loc::Stack(0)), mv(3, Loc::Stack(0), p1), mv(5, Loc::Stack(0), p2), mv(6, Loc::Stack(0), p3), mv(6, Loc::Stack(0), p3)];
    let mut o = RaOutput { allocs, edits, ..Default::default() };
    forward_reloads(&f, &env(5), &mut o);
    // In B1 the register still holds the value; in B2 it was defined again.
    // B3 comes from B1 with the value in p3: only B2 needs the reload, and
    // takes it, as a move from the register it has just reloaded.
    assert_eq!(o.edits, vec![mv(1, p3, Loc::Stack(0)), mv(3, p3, p1), mv(5, Loc::Stack(0), p2), mv(5, p2, p3)]);
}

#[test]
fn call_bypass_can_forward_a_spill_in_another_register() {
    // The call loses both values. B2, the short way to B3, has
    // them in p3 and p1; B3 wants different registers.
    let j: &[(Option<u8>, &[u8])] = &[(None, &[])];
    let (f, allocs) = edit_func(&[
        (&[(Some(3), &[]), (Some(1), &[]), (None, &[])], &[1, 2]),
        (&[(None, &[1, 3]), (None, &[])], &[3]),
        (j, &[3]),
        (j, &[]),
    ]);
    let mv = |gap, from, to| Edit { gap, from, to, class: RegClass::Int };
    let (p1, p2, p3) = (Loc::Reg(PReg(1)), Loc::Reg(PReg(2)), Loc::Reg(PReg(3)));
    let (s, t) = (Loc::Stack(0), Loc::Stack(1));
    let run = |target: &RegEnv, edits| {
        let mut o = RaOutput { allocs: allocs.clone(), edits, num_spill_slots: 2, ..Default::default() };
        forward_reloads(&f, target, &mut o);
        o
    };
    let mut target = env(5);
    let original = vec![mv(2, p3, s), mv(2, p1, t), mv(6, s, p2), mv(6, t, p3)];
    assert_eq!(run(&target, original.clone()).edits, original);
    target.has_pair_ldst = false;
    let mut o = run(&target, original);
    sink_spill_stores(&f, &target, &mut o);
    assert_eq!(o.edits, vec![
        mv(3, p3, s), mv(3, p1, t), mv(4, s, p2), mv(4, t, p3), mv(5, p3, p2), mv(5, p1, p3),
    ]);

    // Avoid splitting a single reload across both predecessors.
    let single = vec![mv(2, p3, s), mv(6, s, p1)];
    assert_eq!(run(&target, single.clone()).edits, single);

    // The first copy destroys the second mirror. Don't swap by
    // sequential copies: the second value must come from memory.
    let o = run(&target, vec![mv(2, p3, s), mv(2, p1, t), mv(6, s, p1), mv(6, t, p3)]);
    assert_eq!(&o.edits[2..], &[mv(4, s, p1), mv(4, t, p3), mv(5, p3, p1), mv(5, t, p3)]);

    // B3 reads p1 before the reload. Neither edge may overwrite it.
    let guarded = vec![mv(2, p3, s), mv(2, p1, t), mv(6, p1, p2), mv(6, s, p1), mv(6, t, p3)];
    assert_eq!(run(&target, guarded.clone()).edits, guarded);
}

#[test]
fn reload_at_a_loop_start_moves_to_the_way_in() {
    // B0: v0 = .. (p3); [store p3 -> s0]; v1 = .. (p3); jump B1
    // B1: [reload s0 -> p3]; ..; brif B2, B3       the loop
    // B2: jump B1                                  an empty edge block: p3 still has it
    // B3: ret
    let j: &[(Option<u8>, &[u8])] = &[(None, &[])];
    let (f, allocs) = edit_func(&[(&[(Some(3), &[]), (Some(3), &[]), (None, &[])], &[1]), (&[(None, &[]), (None, &[])], &[2, 3]), (j, &[1]), (j, &[])]);
    let mv = |gap, from, to| Edit { gap, from, to, class: RegClass::Int };
    let p3 = Loc::Reg(PReg(3));
    let edits = vec![mv(1, p3, Loc::Stack(0)), mv(3, Loc::Stack(0), p3)];
    let mut o = RaOutput { allocs: allocs.clone(), edits, ..Default::default() };
    forward_reloads(&f, &env(5), &mut o);
    // One reload before the loop (B0's jump is instruction 2), none per turn.
    assert_eq!(o.edits, vec![mv(1, p3, Loc::Stack(0)), mv(2, Loc::Stack(0), p3)]);

    // B1: ..; brif B2, B4    B4: v2 = .. (p3); brif B5, B3    B5: jump B1
    // The long way around loses the register and comes back through an
    // empty edge block: a reload there would cost a branch on that way, so
    // the loop start keeps it.
    let (f, allocs) = edit_func(&[
        (&[(Some(3), &[]), (Some(3), &[]), (None, &[])], &[1]),
        (&[(None, &[]), (None, &[])], &[2, 4]),
        (j, &[1]),
        (j, &[]),
        (&[(Some(3), &[]), (None, &[])], &[5, 3]),
        (j, &[1]),
    ]);
    let edits = vec![mv(1, p3, Loc::Stack(0)), mv(3, Loc::Stack(0), p3)];
    let mut o = RaOutput { allocs, edits: edits.clone(), ..Default::default() };
    forward_reloads(&f, &env(5), &mut o);
    assert_eq!(o.edits, edits);
}

#[test]
fn spill_store_moves_to_the_way_that_reloads() {
    // B0: v0 = .. (p3); [store p3 -> s0]; brif B1, B2
    // B1: call (clobbers p3); [reload s0 -> p3]; jump B3
    // B2: jump B3                                     never reads the slot
    // B3: ret
    let j: &[(Option<u8>, &[u8])] = &[(None, &[])];
    let blocks: &[EditTestBlock<'_>] = &[(&[(Some(3), &[]), (None, &[])], &[1, 2]), (&[(None, &[3]), (None, &[])], &[3]), (j, &[3]), (j, &[])];
    let (f, allocs) = edit_func(blocks);
    let mv = |gap, from, to| Edit { gap, from, to, class: RegClass::Int };
    let p3 = Loc::Reg(PReg(3));
    let edits = vec![mv(1, p3, Loc::Stack(0)), mv(3, Loc::Stack(0), p3)];
    let mut o = RaOutput { allocs: allocs.clone(), edits, num_spill_slots: 1, ..Default::default() };
    sink_spill_stores(&f, &env(5), &mut o);
    // The store is at the start of B1 (instruction 2), before the call.
    assert_eq!(o.edits, vec![mv(2, p3, Loc::Stack(0)), mv(3, Loc::Stack(0), p3)]);

    // A store nothing reloads is dropped; one that is read on every way
    // out, or whose register the rest of the block writes, stays.
    let mut o = RaOutput { allocs: allocs.clone(), edits: vec![mv(1, p3, Loc::Stack(0))], num_spill_slots: 1, ..Default::default() };
    sink_spill_stores(&f, &env(5), &mut o);
    assert_eq!(o.edits, vec![]);
    let both = vec![mv(1, p3, Loc::Stack(0)), mv(3, Loc::Stack(0), p3), mv(4, Loc::Stack(0), p3)];
    let mut o = RaOutput { allocs, edits: both.clone(), num_spill_slots: 1, ..Default::default() };
    sink_spill_stores(&f, &env(5), &mut o);
    assert_eq!(o.edits, both);
    // B0: v0 = .. (p3); [store p3 -> s0]; v1 = .. (p3); brif B1, B2
    let blocks: &[EditTestBlock<'_>] = &[(&[(Some(3), &[]), (Some(3), &[]), (None, &[])], &[1, 2]), (&[(None, &[3]), (None, &[])], &[3]), (j, &[3]), (j, &[])];
    let (f, allocs) = edit_func(blocks);
    let edits = vec![mv(1, p3, Loc::Stack(0)), mv(4, Loc::Stack(0), p3)];
    let mut o = RaOutput { allocs, edits: edits.clone(), num_spill_slots: 1, ..Default::default() };
    sink_spill_stores(&f, &env(5), &mut o);
    assert_eq!(o.edits, edits);
}

#[test]
fn spill_pairs_stay_together_only_on_pair_load_store_targets() {
    let j: &[(Option<u8>, &[u8])] = &[(None, &[])];
    let (f, allocs) = edit_func(&[
        (&[(Some(3), &[]), (Some(4), &[]), (None, &[])], &[1, 2]),
        (&[(None, &[3, 4]), (None, &[])], &[3]),
        (j, &[3]),
        (j, &[]),
    ]);
    let mv = |gap, from, to| Edit { gap, from, to, class: RegClass::Int };
    let edits = vec![
        mv(2, Loc::Reg(PReg(3)), Loc::Stack(0)),
        mv(2, Loc::Reg(PReg(4)), Loc::Stack(1)),
        mv(4, Loc::Stack(0), Loc::Reg(PReg(3))),
        mv(4, Loc::Stack(1), Loc::Reg(PReg(4))),
    ];
    for pairs in [true, false] {
        let mut target = env(5);
        target.has_pair_ldst = pairs;
        let mut o = RaOutput { allocs: allocs.clone(), edits: edits.clone(), num_spill_slots: 2, ..Default::default() };
        sink_spill_stores(&f, &target, &mut o);
        let mut expected = edits.clone();
        if !pairs {
            expected[0].gap = 3;
            expected[1].gap = 3;
        }
        assert_eq!(o.edits, expected);
    }
}

#[test]
fn moves_after_a_call_that_ends_a_block_are_not_made_on_its_unwind_edge() {
    // B0: v0 = .. (p3); [store p3 -> s0]; v1 = .. (p4); call (clobbers p0-p2); [store p4 -> s0]; invoke B1, B2
    // B1: [reload s0 -> p1]; ..; jump B3        the call returned: v1
    // B2: [reload s0 -> p1]; ..; jump B3        the call unwound: still v0
    // B3: ret
    // (The backends put nothing between an invoking call and the end of
    // its block; if something is there, it only runs when the call returns.)
    let j: &[(Option<u8>, &[u8])] = &[(None, &[]), (None, &[])];
    let blocks: &[EditTestBlock<'_>] =
        &[(&[(Some(3), &[]), (Some(4), &[]), (None, &[0, 1, 2]), (None, &[])], &[1, 2]), (j, &[3]), (j, &[3]), (&[(None, &[])], &[])];
    let (mut f, allocs) = edit_func(blocks);
    f.insts[3].flags = INST_UNWINDS;
    let mv = |gap, from, to| Edit { gap, from, to, class: RegClass::Int };
    let (p1, p3, p4) = (Loc::Reg(PReg(1)), Loc::Reg(PReg(3)), Loc::Reg(PReg(4)));
    let edits = vec![mv(1, p3, Loc::Stack(0)), mv(3, p4, Loc::Stack(0)), mv(4, Loc::Stack(0), p1), mv(6, Loc::Stack(0), p1)];
    // The first store is not dead (B2 reads it), the second does not move
    // to B2, and neither successor takes the slot for a mirror of p4: B2
    // would read v1 where v0 is due.
    let mut o = RaOutput { allocs: allocs.clone(), edits: edits.clone(), num_spill_slots: 1, ..Default::default() };
    sink_spill_stores(&f, &env(5), &mut o);
    assert_eq!(o.edits, edits);
    let mut o = RaOutput { allocs: allocs.clone(), edits: edits.clone(), num_spill_slots: 1, ..Default::default() };
    forward_reloads(&f, &env(5), &mut o);
    assert_eq!(o.edits, edits);
    // The same block ending in a plain branch (`call; reload; cbz`): both
    // ways out have v1 in the slot and in p4.
    f.insts[3].flags = 0;
    let mut o = RaOutput { allocs, edits: edits.clone(), num_spill_slots: 1, ..Default::default() };
    forward_reloads(&f, &env(5), &mut o);
    assert_eq!(o.edits, vec![edits[0], edits[1], mv(4, p4, p1), mv(6, p4, p1)]);
}

#[test]
fn long_reverse_chain_forwards_without_crossing_unwind_edge() {
    // Same invoking block B0 -> (B1, B2) where B1 is B0's single-pred
    // layout successor. B3 stores p4 in s1 and reaches B4 through nine
    // reverse edges. Only that reload may be forwarded.
    let j: &[(Option<u8>, &[u8])] = &[(None, &[]), (None, &[])];
    let mut blocks: Vec<EditTestBlock<'_>> = vec![
        (&[(Some(3), &[]), (Some(4), &[]), (None, &[0, 1, 2]), (None, &[])], &[1, 2]),
        (j, &[3]),
        (j, &[3]),
        (&[(Some(4), &[]), (None, &[])], &[12]),
    ];
    for s in [&[][..], &[4], &[5], &[6], &[7], &[8], &[9], &[10], &[11]] {
        blocks.push((&[(None, &[])], s));
    }
    let (mut f, allocs) = edit_func(&blocks);
    f.insts[3].flags = INST_UNWINDS;
    let mv = |gap, from, to| Edit { gap, from, to, class: RegClass::Int };
    let (p1, p3, p4) = (Loc::Reg(PReg(1)), Loc::Reg(PReg(3)), Loc::Reg(PReg(4)));
    let edits = vec![
        mv(1, p3, Loc::Stack(0)),
        mv(3, p4, Loc::Stack(0)),
        mv(4, Loc::Stack(0), p1),
        mv(6, Loc::Stack(0), p1),
        mv(9, p4, Loc::Stack(1)),
        mv(10, Loc::Stack(1), p4),
    ];
    let mut o = RaOutput { allocs, edits: edits.clone(), num_spill_slots: 2, ..Default::default() };
    forward_reloads(&f, &env(5), &mut o);
    assert_eq!(o.edits, edits[..edits.len() - 1]);
}

/// `color_spill_slots` on `edits` (of a function with `slots` slots).
fn colored(f: &RaFunc, allocs: &[PReg], edits: Vec<Edit>, slots: u32) -> RaOutput {
    let mut o = RaOutput { allocs: allocs.to_vec(), edits, num_spill_slots: slots, ..Default::default() };
    color_spill_slots(f, &[], &mut o);
    o
}

#[test]
fn spill_slots_share_places_unless_both_are_needed() {
    // One block of eight instructions; every gap can hold moves.
    let (f, allocs) = edit_func(&[(&[N; 8], &[])]);
    let mv = |gap, from, to| Edit { gap, from, to, class: RegClass::Int };
    let (r, s) = (|n| Loc::Reg(PReg(n)), Loc::Stack);
    // Only unused slots: the area goes away.
    let o = colored(&f, &allocs, vec![mv(0, r(0), r(1))], 5);
    assert_eq!((o.num_spill_slots, o.edits), (0, vec![mv(0, r(0), r(1))]));
    // Slot 3, then slot 7, then 3 again: one place.
    let seq = |a, b| vec![mv(0, r(0), s(a)), mv(1, s(a), r(1)), mv(2, r(1), s(b)), mv(3, s(b), r(2)), mv(4, r(2), s(a)), mv(5, s(a), r(0))];
    let o = colored(&f, &allocs, seq(3, 7), 8);
    assert_eq!((o.num_spill_slots, o.edits), (1, seq(0, 0)));
    // Slot 3 is read again after slot 7 is written: two places.
    let mut both = seq(3, 7);
    both[4].to = s(5);
    let o = colored(&f, &allocs, both, 8);
    assert_eq!(o.num_spill_slots, 2);
    assert_ne!(o.edits[2].to, o.edits[4].from);
    // A read before a write in one gap frees the place; the order is kept.
    let o = colored(&f, &allocs, vec![mv(0, r(0), s(1)), mv(1, s(1), r(2)), mv(1, r(3), s(4)), mv(2, s(4), r(0))], 6);
    assert_eq!((o.num_spill_slots, o.edits[1], o.edits[2]), (1, mv(1, s(0), r(2)), mv(1, r(3), s(0))));
    // A store nothing reads still must not write into a slot in use.
    let o = colored(&f, &allocs, vec![mv(0, r(0), s(0)), mv(1, r(1), s(1)), mv(2, s(0), r(0))], 2);
    assert_eq!(o.num_spill_slots, 2);
    // A move from slot to slot disappears when they get one place, and
    // stays when the first is written while the second is in use.
    let o = colored(&f, &allocs, vec![mv(0, r(0), s(1)), mv(1, s(1), s(3)), mv(2, s(3), r(0)), mv(3, s(1), r(0))], 4);
    assert_eq!((o.num_spill_slots, o.edits.len()), (1, 3));
    let o = colored(&f, &allocs, vec![mv(0, r(0), s(1)), mv(1, s(1), s(3)), mv(2, r(1), s(1)), mv(3, s(3), r(0)), mv(4, s(1), r(0))], 4);
    assert_eq!((o.num_spill_slots, o.edits.len()), (2, 5));
}

#[test]
fn spill_slot_places_keep_pairs_and_vector_alignment() {
    let (f, allocs) = edit_func(&[(&[N; 6], &[])]);
    let mv = |gap, from, to| Edit { gap, from, to, class: RegClass::Int };
    let wide = |gap, from, to| Edit { gap, from, to, class: RegClass::Vec128 };
    let (r, s) = (|n| Loc::Reg(PReg(n)), Loc::Stack);
    // Slots 2 and 9 are stored and reloaded together: neighbours, and the
    // moves in the order of their places.
    let o = colored(
        &f,
        &allocs,
        vec![mv(0, r(5), s(6)), mv(1, r(0), s(9)), mv(1, r(1), s(2)), mv(3, s(2), r(1)), mv(3, s(9), r(0)), mv(4, s(6), r(5))],
        10,
    );
    assert_eq!(o.num_spill_slots, 3);
    let slots: Vec<u32> = o.edits.iter().map(|e| if let (Loc::Stack(x), _) | (_, Loc::Stack(x)) = (e.from, e.to) { x } else { unreachable!() }).collect();
    assert_eq!(slots[1] + 1, slots[2]);
    assert_eq!(slots[3] + 1, slots[4]);
    // 16-byte slots start at even places, and two of them share one.
    let v = |n| Loc::Reg(PReg(FB + n));
    let o = colored(
        &f,
        &allocs,
        vec![wide(0, v(0), s(2)), mv(0, r(0), s(7)), wide(1, s(2), v(0)), wide(2, v(1), s(4)), wide(3, s(4), v(1)), mv(4, s(7), r(0))],
        8,
    );
    assert_eq!(o.num_spill_slots, 4);
    assert_eq!(o.edits[0].to, s(2));
    assert_eq!(o.edits[3].to, s(2));
    assert_eq!(o.edits[1].to, s(0));
}

#[test]
fn spill_slots_live_around_a_loop_or_on_an_unwind_edge_keep_their_place() {
    let mv = |gap, from, to| Edit { gap, from, to, class: RegClass::Int };
    let (r, s) = (|n| Loc::Reg(PReg(n)), Loc::Stack);
    // B0: [store s0]; jump B1
    // B1: [reload s0]; [store s1]; [reload s1]; brif B2, B3
    // B2: jump B1          B3: ret
    let j: &[(Option<u8>, &[u8])] = &[(None, &[])];
    let (f, allocs) = edit_func(&[(j, &[1]), (&[N; 4], &[2, 3]), (j, &[1]), (j, &[])]);
    let edits = vec![mv(0, r(0), s(0)), mv(1, s(0), r(0)), mv(2, r(1), s(1)), mv(3, s(1), r(1))];
    assert_eq!(colored(&f, &allocs, edits.clone(), 2).num_spill_slots, 2);
    // Without the way back, the reload of s0 is the last.
    let (f, allocs) = edit_func(&[(j, &[1]), (&[N; 4], &[2, 3]), (j, &[3]), (j, &[])]);
    assert_eq!(colored(&f, &allocs, edits, 2).num_spill_slots, 1);

    // B0: [store s0]; [store s1]; [reload s1]; call; [store s0]; invoke B1, B2
    // B1: ret                  B2: [reload s0]; ret
    // The store after the call is not made when it unwinds: s0 is needed
    // from the first one on.
    let (mut f, allocs) = edit_func(&[(&[(None, &[]), (None, &[]), (None, &[0]), (None, &[])], &[1, 2]), (j, &[]), (j, &[])]);
    let edits = vec![mv(0, r(3), s(0)), mv(1, r(1), s(1)), mv(2, s(1), r(1)), mv(3, r(4), s(0)), mv(5, s(0), r(1))];
    assert_eq!(colored(&f, &allocs, edits.clone(), 2).num_spill_slots, 1);
    f.insts[3].flags = INST_UNWINDS;
    assert_eq!(colored(&f, &allocs, edits, 2).num_spill_slots, 2);
}

#[test]
fn slots_of_calls_in_a_row_share_the_frame() {
    // Each call finds two values live, and no two calls the same ones:
    // two places do for all six.
    let mut f = RaFunc::default();
    let e = RegEnv { has_pair_ldst: true, allocatable: [(0..4).map(PReg).collect(), vec![]], callee_saved: PRegSet::EMPTY, partially_saved: PRegSet::EMPTY };
    let c = f.add_clobber_set((0..4).fold(PRegSet::EMPTY, |s, r| s.with(PReg(r))));
    f.begin_block();
    for _ in 0..3 {
        let (a, b) = (f.new_vreg(RegClass::Int).into(), f.new_vreg(RegClass::Int).into());
        copy_test_inst(&mut f, &[(a, OperandKind::Def), (b, OperandKind::Def)], 0, NO_CLOBBER);
        copy_test_inst(&mut f, &[], 0, c);
        copy_test_inst(&mut f, &[(a, OperandKind::Use), (b, OperandKind::Use)], 0, NO_CLOBBER);
    }
    let mut o = RaOutput::default();
    RegAllocator::new().run(&f, &e, &mut o).unwrap();
    assert_eq!(o.num_spill_slots, 2, "{:?}", o.edits);
}

/// The loop each block is in, as (first, last) of the innermost one.
fn loops_of(succs: &[&[u32]]) -> Vec<Option<(u32, u32)>> {
    let mut f = RaFunc::default();
    let mut ra = RegAllocator::new();
    for s in succs {
        f.begin_block();
        f.add_inst(0, 0, NO_CLOBBER);
        s.iter().for_each(|&x| f.add_succ(x));
    }
    ra.pred_start.push(0);
    for b in 0..succs.len() as u32 {
        ra.preds.extend((0..succs.len() as u32).filter(|&p| succs[p as usize].contains(&b)));
        ra.pred_start.push(ra.preds.len() as u32);
    }
    ra.find_loops(&f);
    (0..succs.len()).map(|b| Some(ra.loop_inner[b]).filter(|&h| h != NONE).map(|h| (h, ra.loop_end[h as usize]))).collect()
}

#[test]
fn rarely_run_blocks_at_the_end_do_not_make_loops() {
    // B4, at the end, jumps back to the code it left.
    assert_eq!(loops_of(&[&[1, 4], &[2], &[3], &[], &[2]]), [None; 5]);
    // The same in a loop (B1 to B3): the loop ends at its own jump back.
    let l = Some((1, 3));
    assert_eq!(loops_of(&[&[1], &[2, 5], &[3], &[1, 4], &[], &[2]]), [None, l, l, l, None, None]);
    // One goes around again: the loop still ends at the last jump back of
    // the blocks before the rarely run ones.
    let got = loops_of(&[&[1], &[2, 5], &[3], &[1, 4], &[], &[6, 7], &[2], &[1]]);
    assert_eq!(got, [None, l, l, l, None, None, None, None]);
    // Into a loop, from before it.
    let l = Some((2, 3));
    assert_eq!(loops_of(&[&[1, 5], &[2], &[3, 4], &[2], &[], &[2]]), [None, None, l, l, None, None]);
    // A loop among the rarely run blocks is one.
    let l = Some((3, 5));
    assert_eq!(loops_of(&[&[1, 3], &[2], &[], &[4], &[5, 6], &[3], &[1]]), [None, None, None, l, l, l, None]);
    // The only way around a loop, whatever is done out of line elsewhere.
    let l = Some((2, 5));
    assert_eq!(loops_of(&[&[1, 6], &[2], &[3, 4], &[5], &[5], &[2, 7], &[1], &[]]), [None, None, l, l, l, l, None, None]);
}

#[test]
fn loops_laid_out_below_their_body_are_loops() {
    // B0 jumps to the test B3, which goes back to the body.
    let l = Some((1, 3));
    assert_eq!(loops_of(&[&[3], &[2], &[3], &[1, 4], &[]]), [None, l, l, l, None]);
    // With a rarely run block that goes back into the body.
    assert_eq!(loops_of(&[&[3], &[2, 5], &[3], &[1, 4], &[], &[2]]), [None, l, l, l, None, None]);
    // Through an edge block after the test.
    let l = Some((1, 4));
    assert_eq!(loops_of(&[&[3], &[2], &[3], &[4, 5], &[1], &[]]), [None, l, l, l, l, None]);
}

/// `forward_reloads` on `edits`.
fn forwarded(f: &RaFunc, e: &RegEnv, allocs: &[PReg], edits: Vec<Edit>) -> Vec<Edit> {
    let mut o = RaOutput { allocs: allocs.to_vec(), edits, ..Default::default() };
    forward_reloads(f, e, &mut o);
    o.edits
}

#[test]
fn values_already_in_the_register_are_not_moved_there() {
    let (f, allocs) = edit_func(&[(&[N; 6], &[])]);
    let mv = |gap, from, to| Edit { gap, from, to, class: RegClass::Int };
    let (r, s) = (|n| Loc::Reg(PReg(n)), Loc::Stack);
    let e = env(6);
    // Two registers mirror slot 0: a reload into the second is nothing
    // (and not a move from the first), nor is a move between them.
    let first = [mv(0, r(1), s(0)), mv(1, r(1), r(2))];
    let mut edits = first.to_vec();
    edits.extend([mv(2, s(0), r(2)), mv(3, r(2), r(1))]);
    assert_eq!(forwarded(&f, &e, &allocs, edits), first);
    // A register that mirrors two slots hands on both.
    let first = [mv(0, r(1), s(0)), mv(1, r(1), s(1)), mv(2, r(1), r(2))];
    let mut edits = first.to_vec();
    edits.extend([mv(3, s(0), r(2)), mv(4, s(1), r(2))]);
    assert_eq!(forwarded(&f, &e, &allocs, edits), first);
}

#[test]
fn constants_still_in_their_register_are_not_loaded_again() {
    // B0: v0 = const (p3); brif B1, B2     B1: ..; jump B3
    // B2: v1 = .. (p3); jump B3            B3: ..; call (clobbers p3); ..
    let (mut f, allocs) = edit_func(&[(&[(Some(3), &[]), N], &[1, 2]), (&[N, N], &[3]), (&[(Some(3), &[]), N], &[3]), (&[N, (None, &[3]), N], &[])]);
    let mv = |gap, from, to| Edit { gap, from, to, class: RegClass::Int };
    let (r3, c) = (Loc::Reg(PReg(3)), Loc::Remat(0));
    f.remat = vec![true, false];
    let e = env(5);
    // In B0 and B1 the definition is still there; B2 wrote the register,
    // so B3 cannot know; the second load of B3 finds it, the one after the
    // call does not.
    let edits = vec![mv(1, c, r3), mv(3, c, r3), mv(6, c, r3), mv(7, c, r3), mv(8, c, r3)];
    assert_eq!(forwarded(&f, &e, &allocs, edits), [mv(6, c, r3), mv(8, c, r3)]);
    // Another register, or another width, is another matter.
    let other = vec![mv(1, c, Loc::Reg(PReg(4))), Edit { gap: 3, from: c, to: r3, class: RegClass::Float }];
    assert_eq!(forwarded(&f, &e, &allocs, other.clone()), other);
}

#[test]
fn omitted_constant_is_available_only_after_its_first_rematerialization() {
    // Neither the analysis of a successor nor local forwarding may
    // assume that the deleted definition in B0 still populates p3.
    let (mut f, allocs) = edit_func(&[(&[(Some(3), &[]), N], &[1]), (&[N, N, N], &[])]);
    f.remat = vec![true];
    let load = |gap| Edit { gap, from: Loc::Remat(0), to: Loc::Reg(PReg(3)), class: RegClass::Int };
    for gap in [1, 2] {
        let mut o = RaOutput {
            allocs: allocs.clone(),
            edits: vec![load(gap), load(3)],
            dead_remat_defs: vec![(0, 0)],
            ..Default::default()
        };
        forward_reloads(&f, &env(5), &mut o);
        assert_eq!(o.dead_remat_defs, vec![(0, 0)]);
        assert_eq!(o.edits, vec![load(gap)]);
    }
}

#[test]
fn calls_keep_scalars_in_partially_saved_registers() {
    // [store p64 -> s0]; call; [reload s0 -> p64]
    let (f, allocs) = edit_func(&[(&[N, (None, &[0]), N], &[])]);
    let mut e = env(5);
    e.partially_saved.insert(PReg(FB));
    let v = Loc::Reg(PReg(FB));
    for (class, gone) in [(RegClass::Float, true), (RegClass::Vec128, false)] {
        let edits = vec![Edit { gap: 0, from: v, to: Loc::Stack(0), class }, Edit { gap: 2, from: Loc::Stack(0), to: v, class }];
        assert_eq!(forwarded(&f, &e, &allocs, edits).len(), if gone { 1 } else { 2 });
    }
    // The store of such a value moves past the call to the way that reads
    // it; that of a vector stays.
    let (f, allocs) = edit_func(&[(&[N, (None, &[0]), N], &[1, 2]), (&[N, N], &[3]), (&[N], &[3]), (&[N], &[])]);
    for (class, gap) in [(RegClass::Float, 3), (RegClass::Vec128, 1)] {
        let edits = vec![Edit { gap: 1, from: v, to: Loc::Stack(0), class }, Edit { gap: 4, from: Loc::Stack(0), to: v, class }];
        let mut o = RaOutput { allocs: allocs.clone(), edits, num_spill_slots: 2, ..Default::default() };
        sink_spill_stores(&f, &e, &mut o);
        assert_eq!(o.edits[0].gap, gap, "{class:?}");
    }
}

/// A block of a hand-written test program: parameters, instructions (with
/// their instruction flags), successors and arguments.

#[test]
fn loop_swap_closes_no_move_cycle() {
    // The new value must not take `px`'s register (free from its last
    // read to the back edge), or the back edge swaps two registers through
    // the scratch: three moves instead of two.
    let fib = swap_loop(0, 0, 9, 8);
    assert_eq!(run_ref(&fib), vec![34]);
    for op in 0..4 {
        for flags in [0, INST_REUSE_HINT, INST_REUSE_HINT | INST_REUSE_COMMUTES] {
            for nregs in 5..9 {
                let p = swap_loop(op, flags, 9, nregs);
                let o = alloc_checked(&p, &env(nregs));
                let (moves, scratch) = moves_before_jump(&p, &o, 2);
                // A two-address op whose result shares no register with an
                // input it may reuse costs a copy first: taking `px`'s
                // register for it then saves as much as the cycle costs.
                let op_regs = &o.allocs[p.f.insts[p.f.blocks[2].inst_start as usize].op_start as usize..][..3];
                let copy = flags & INST_REUSE_HINT != 0
                    && op_regs[0] != op_regs[1]
                    && !(flags & INST_REUSE_COMMUTES != 0 && op_regs[0] == op_regs[2]);
                let cost = moves + usize::from(copy);
                let best = if flags == 0 { 2 } else { 3 };
                assert!(cost <= best && (!scratch || flags != 0), "op {op} flags {flags} nregs {nregs}: {:?}", o.edits);
            }
        }
    }
}

#[test]
fn commuting_result_takes_the_register_of_its_dying_input() {
    // c = 1; x = 5; y = 7; out c; z = x op y; out z; out x
    // `x` lives on, `y` dies at the op: a commuting two-address op writes
    // `z` over `y` (`op y, x`) instead of copying `x` first. Register 0,
    // free since `out c`, comes first in the allocation order.
    let v = vregs(4);
    let (c, x, y, z) = (v[0], v[1], v[2], v[3]);
    let prog = |flags| {
        build(4, 6, vec![blk(
            &[],
            vec![
                (TI::Const(c, 1), 0),
                (TI::Const(x, 5), 0),
                (TI::Const(y, 7), 0),
                (TI::Out(c), 0),
                (TI::Op(z, x, y, 0), flags),
                (TI::Out(z), 0),
                (TI::Out(x), 0),
                (TI::Ret, 0),
            ],
            &[],
            &[],
        )])
    };
    let reg = |p: &Prog, o: &RaOutput, i: usize, k: usize| o.allocs[p.f.insts[i].op_start as usize + k];
    let p = prog(INST_REUSE_HINT | INST_REUSE_COMMUTES);
    let o = alloc_checked(&p, &env(6));
    assert!(o.edits.is_empty(), "{:?}", o.edits);
    assert_eq!(reg(&p, &o, 4, 0), reg(&p, &o, 4, 2), "allocs {:?}", o.allocs);
    // Without the commuting flag, `y`'s register is not preferred.
    let p = prog(INST_REUSE_HINT);
    let o = alloc_checked(&p, &env(6));
    assert_ne!(reg(&p, &o, 4, 0), reg(&p, &o, 4, 1), "allocs {:?}", o.allocs);
}

#[test]
fn loop_parameters_follow_their_hottest_copies() {
    // A value carried around a loop with a call in it, copied to a new
    // vreg on the back edge: the copy, the parameter and the argument
    // share one register, so neither the back edge nor the copy moves
    // anything.
    //
    // B0: s = 3; n = 6; m1 = -1; jump B1(s, n)
    // B1(ps, i): call; brif i, B2, B3
    // B2: c = ps (move); s2 = c op i; i2 = i + m1; jump B1(s2, i2)
    // B3: out ps; ret
    let v = vregs(9);
    let (s, n, m1, ps, i, c, s2, i2) = (v[0], v[1], v[2], v[3], v[4], v[5], v[6], v[7]);
    let p = |nregs| build(9, nregs, vec![
        blk(&[], vec![(TI::Const(s, 3), 0), (TI::Const(n, 6), 0), (TI::Const(m1, u64::MAX), 0), (TI::Jump, 0)], &[1], &[s, n]),
        blk(&[ps, i], vec![(TI::Call, 0), (TI::CondBr(i), 0)], &[2, 3], &[]),
        blk(&[], vec![(TI::Mov(c, ps), INST_IS_MOVE), (TI::Op(s2, c, i, 1), INST_REUSE_HINT), (TI::Op(i2, i, m1, 0), 0), (TI::Jump, 0)], &[1], &[s2, i2]),
        blk(&[], vec![(TI::Out(ps), 0), (TI::Ret, 0)], &[], &[]),
    ]);
    for nregs in 7..9 {
        let p = p(nregs);
        let o = alloc_checked(&p, &env(nregs));
        let (moves, _) = moves_before_jump(&p, &o, 2);
        assert_eq!(moves, 0, "nregs {nregs}: {:?}", o.edits);
    }
}


#[test]
fn non_commuting_reuse_avoids_rm_in_hints_and_recolor() {
    // `x` stays live across `z = x op y` (non-commuting `INST_REUSE_HINT`),
    // while `y` dies at the op. `y` was moved from `r_hint` (which stays
    // allocated in `y`'s register), and `z` is moved into `w` which is
    // copied back to `r_hint`'s register: both `affinity_hints` and `recolor`
    // would naively place `z` in `y`'s register (`rd == rm`), turning a
    // 1-copy op into a 2-copy scratch bounce. With `reuse_avoid` enforced,
    // `z` picks another free register instead.
    let v = vregs(6);
    let (seed, x, y, z, w, k) = (v[0], v[1], v[2], v[3], v[4], v[5]);
    let prog = |nregs| {
        build(
            6,
            nregs,
            vec![blk(
                &[],
                vec![
                    (TI::Const(seed, 7), 0),
                    (TI::Mov(y, seed), INST_IS_MOVE),
                    (TI::Const(x, 11), 0),
                    (TI::Op(z, x, y, 1), INST_REUSE_HINT),
                    (TI::Mov(w, z), INST_IS_MOVE),
                    // `w` has a reuse affinity to `seed`'s register via `k`.
                    (TI::Op(k, w, x, 0), INST_REUSE_HINT),
                    (TI::Out(k), 0),
                    (TI::Out(x), 0),
                    (TI::Ret, 0),
                ],
                &[],
                &[],
            )],
        )
    };
    let reg = |p: &Prog, o: &RaOutput, i: usize, k: usize| o.allocs[p.f.insts[i].op_start as usize + k];
    // With plenty of registers, `z` must not take `y`'s register (`rd != rm`).
    let p = prog(6);
    let o = alloc_checked(&p, &env(6));
    assert_ne!(reg(&p, &o, 3, 0), reg(&p, &o, 3, 2), "rd == rm scratch bounce: {:?}", o.allocs);

    // Loop back-edge case: `y` dies at `z = x op y`, and `z` is passed on the
    // back edge into the same block parameter that fed `y` (giving `z` a direct
    // loop-weighted affinity edge to `y`'s register!). Taking `y`'s register
    // saves 1 back-edge move only by adding 1 scratch bounce at `op`, so
    // neither `try_alloc_free` nor `recolor` should put `z` in `y`'s register
    // when another free register exists.
    let lv = vregs(8);
    let (init_x, init_y, px, py, cnt, z2, cnt2, cnt3) = (lv[0], lv[1], lv[2], lv[3], lv[4], lv[5], lv[6], lv[7]);
    let lp = |nregs| {
        build(
            8,
            nregs,
            vec![
                blk(
                    &[],
                    vec![(TI::Const(init_x, 5), 0), (TI::Const(init_y, 9), 0), (TI::Const(cnt, 4), 0), (TI::Jump, 0)],
                    &[1],
                    &[init_x, init_y, cnt],
                ),
                blk(&[px, py, cnt2], vec![(TI::CondBr(cnt2), 0)], &[2, 3], &[]),
                blk(
                    &[],
                    vec![
                        (TI::Op(z2, px, py, 3), INST_REUSE_HINT),
                        (TI::AddImm(cnt3, cnt2, u64::MAX), 0),
                        (TI::Jump, 0),
                    ],
                    &[1],
                    &[px, z2, cnt3],
                ),
                blk(&[], vec![(TI::Out(px), 0), (TI::Out(py), 0), (TI::Ret, 0)], &[], &[]),
            ],
        )
    };
    let p_loop = lp(6);
    let o_loop = alloc_checked(&p_loop, &env(6));
    let op_idx = p_loop.f.blocks[2].inst_start as usize;
    assert_ne!(
        reg(&p_loop, &o_loop, op_idx, 0),
        reg(&p_loop, &o_loop, op_idx, 2),
        "loop recolor/hints introduced rd == rm scratch bounce: {:?}",
        o_loop.allocs
    );

    // Fallback: when `y`'s register is the ONLY free register (2 registers total
    // for live `x` + dying `y`), allocation still succeeds without spilling.
    let sv = vregs(3);
    let (sx, sy, sz) = (sv[0], sv[1], sv[2]);
    let tight = build(
        3,
        2,
        vec![blk(
            &[],
            vec![
                (TI::Const(sx, 10), 0),
                (TI::Const(sy, 3), 0),
                (TI::Op(sz, sx, sy, 1), INST_REUSE_HINT),
                (TI::Out(sz), 0),
                (TI::Out(sx), 0),
                (TI::Ret, 0),
            ],
            &[],
            &[],
        )],
    );
    let o_tight = alloc_checked(&tight, &env(2));
    assert_eq!(o_tight.num_spill_slots, 0, "tight fallback should reuse rm instead of spilling: {:?}", o_tight.edits);
}

