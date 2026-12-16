//! Fold allocated instructions, forward reloads and narrow registers before
//! sharing identical comparisons and repairing compare/branch adjacency.

mod combine;
mod mem_cache;
mod zext32;
mod shared_flags;

use super::*;
use crate::mir::FlagDemand;

fn collect_flags(insts: &[MInst], live_out: bool, after: &mut Vec<FlagDemand>) {
    let mut live = if live_out { FlagDemand::All } else { FlagDemand::Dead };
    after.resize(insts.len(), FlagDemand::Dead);
    for (i, inst) in insts.iter().enumerate().rev() {
        // Allocation splits blocks at Jcc. If a standalone client supplies
        // an internal branch we cannot infer its taken edge from the suffix.
        if i + 1 != insts.len() && matches!(inst, MInst::Jcc { .. }) {
            live = FlagDemand::All;
        }
        after[i] = live;
        live = inst.flags_before(live);
    }
}

/// Fast local physical-register peephole after allocation.
pub(crate) fn peephole_phys_block(
    insts: &mut Vec<MInst>,
    r10_is_scratch: bool,
    frame_reg: Option<PReg>,
    spill_range: (i32, i32),
    live_out: bool,
) {
    let mut flags = Vec::new();
    collect_flags(insts, live_out, &mut flags);
    combine::run_combine_pass(insts, r10_is_scratch, frame_reg, &flags);
    mem_cache::run_mem_cache_pass(insts, frame_reg, spill_range);
    collect_flags(insts, live_out, &mut flags);
    zext32::run_zext32_pass(insts, &flags);
    if !kfrc_cfg_ir::PassEnv::get().is_disabled("shared_flags") {
        shared_flags::run(insts);
    }
    if !kfrc_cfg_ir::PassEnv::get().is_disabled("macro_fusion") {
        repair_macro_fusion(insts, frame_reg, spill_range);
    }
}

/// Restore x86-64 `cmp/test + jcc` macro-fusion when regalloc edge edits or reloads
/// landed between a pure flag-setting compare/test and its terminating `Jcc`.
fn repair_macro_fusion(insts: &mut Vec<MInst>, frame_reg: Option<PReg>, spill_range: (i32, i32)) {
    let jcc_idx = match insts.as_slice() {
        [.., MInst::Jcc { .. }] => insts.len() - 1,
        [.., MInst::Jcc { .. }, MInst::Jmp { .. }] => insts.len() - 2,
        _ => return,
    };
    if jcc_idx < 2 {
        return;
    }
    // Already macro-fused if immediately preceded by a comparison or ALU flag setter.
    let is_pure_cmp = |inst: &MInst| {
        matches!(
            inst,
            MInst::CmpRR { .. }
                | MInst::CmpRI { .. }
                | MInst::CmpRM { .. }
                | MInst::CmpMI { .. }
                | MInst::TestRI { .. }
                | MInst::TestRM { .. }
                | MInst::TestMI { .. }
        )
    };
    if is_pure_cmp(&insts[jcc_idx - 1]) {
        return;
    }
    // Scan back up to 4 intervening flag-preserving moves/loads (e.g. RA gap edits).
    let scan_lo = jcc_idx.saturating_sub(5);
    let mut defs_mask = 0u16;
    let mut cmp_idx = None;
    for idx in (scan_lo..jcc_idx).rev() {
        let mi = &insts[idx];
        if is_pure_cmp(mi) {
            cmp_idx = Some(idx);
            break;
        }
        let is_safe_mid = match *mi {
            MInst::Mov { .. } | MInst::Mov32 { .. } | MInst::MovImm { .. } | MInst::Lea { .. } => {
                true
            }
            MInst::Load { mem, bytes: 8, .. } => {
                matches!(mem.base, Reg::Phys(p) if Some(p) == frame_reg)
                    && mem.index.is_none()
                    && mem.disp >= spill_range.0
                    && i64::from(mem.disp) + 8 <= i64::from(spill_range.1)
            }
            _ => false,
        };
        if !is_safe_mid {
            return;
        }
        mi.for_each_def_reg(|r| {
            if let Reg::Phys(p) = r {
                defs_mask |= 1u16 << (p as u8);
            }
        });
    }
    let Some(ci) = cmp_idx else {
        return;
    };
    let mut cmp_uses_mid_def = false;
    insts[ci].for_each_use_reg(|r| {
        if let Reg::Phys(p) = r {
            cmp_uses_mid_def |= (defs_mask & (1u16 << (p as u8))) != 0;
        }
    });
    if cmp_uses_mid_def {
        return;
    }
    // Slide `cmp/test` down to immediately before `Jcc`. Intervening moves/reloads
    // do not read EFLAGS, and spill-slot loads cannot alias or trap.
    let cmp_inst = insts.remove(ci);
    insts.insert(jcc_idx - 1, cmp_inst);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mir::{MBlock, MFunc, MemOp};

    #[test]
    fn overwrites_preserve_address_inputs_and_zero_extension() {
        let dst = Reg::Phys(PReg::Rbx);
        let base = Reg::Phys(PReg::Rdi);
        let imm = MInst::MovImm { dst, imm: 4 };
        let addr = |base, index| MInst::Lea {
            dst,
            mem: MemOp { base, index, disp: 8 },
        };
        let last = addr(base, None);
        let mut chain = vec![imm.clone(), MInst::MovImm { dst, imm: 2 }, last.clone()];
        combine::run_combine_pass(&mut chain, false, None, &[FlagDemand::Dead; 3]);
        assert_eq!(chain, [last]);
        for read in [
            addr(dst, None),
            addr(base, Some((dst, 4))),
            MInst::Mov32 { dst, src: dst },
        ] {
            let mut pair = vec![imm.clone(), read.clone()];
            combine::run_combine_pass(&mut pair, false, None, &[FlagDemand::Dead; 2]);
            assert_eq!(pair, [imm.clone(), read]);
        }
    }

    #[test]
    fn redundant_masks_still_produce_flags_across_moves() {
        use crate::mir::CondCode;
        let [x, y, z] = [PReg::Rax, PReg::Rbx, PReg::Rdi].map(Reg::Phys);
        for imm in [255, 65535] {
            let mask = MInst::AluRI { op: AluOp::And, dst: x, lhs: x, imm, is_32: true };
            let mem = MemOp::base_disp(z, 0);
            let prefix = vec![
                MInst::MovImm { dst: x, imm: 7 },
                mask.clone(),
                MInst::Mov { dst: y, src: z },
                MInst::Lea { dst: y, mem },
                MInst::Load { dst: y, mem, bytes: 8 },
                MInst::Store { mem, src: y, bytes: 8 },
            ];
            for consumer in [
                MInst::Jcc { cc: CondCode::Ne, target: 1 },
                MInst::SetCc { dst: y, cc: CondCode::E },
                MInst::CMov { dst: y, src: x, fallback: z, cc: CondCode::E, is_32: false },
                MInst::AdcRR { dst: y, lhs: y, rhs: x },
            ] {
                let mut seq = prefix.clone();
                seq.push(consumer.clone());
                let mut flags = Vec::new();
                collect_flags(&seq, true, &mut flags);
                zext32::run_zext32_pass(&mut seq, &flags);
                assert!(seq.contains(&mask));
                let mut seq = prefix.clone();
                seq.push(MInst::CmpRI { lhs: z, imm: 7, is_32: false });
                seq.push(consumer);
                collect_flags(&seq, true, &mut flags);
                zext32::run_zext32_pass(&mut seq, &flags);
                assert!(!seq.contains(&mask));
            }
        }
    }

    #[test]
    fn preserve_zero_compare_for_carry_and_alu_flags_for_later_consumers() {
        use crate::mir::CondCode;
        let [x, y, z] = [PReg::Rax, PReg::Rcx, PReg::Rdi].map(Reg::Phys);
        let set = MInst::SetCc { dst: y, cc: CondCode::Ne };
        let cmp = MInst::CmpRI { lhs: x, imm: 0, is_32: false };
        let add = MInst::AluRI { op: AluOp::Add, dst: x, lhs: x, imm: 17, is_32: false };
        let adc = MInst::AdcRR { dst: z, lhs: z, rhs: x };
        for carry in [false, true] {
            let mut seq = vec![add.clone(), cmp.clone(), set.clone()];
            if carry {
                seq.push(adc.clone());
            }
            peephole_phys_block(&mut seq, false, None, (0, 0), false);
            assert_eq!(seq.contains(&cmp), carry);
        }
        for alu in [add, MInst::AluRR { op: AluOp::Add, dst: x, lhs: x, rhs: y, is_32: false }] {
            let mut seq = vec![MInst::Mov { dst: x, src: z }, alu.clone(), set.clone()];
            peephole_phys_block(&mut seq, false, None, (0, 0), false);
            assert!(seq.contains(&alu), "must not fold to flag-preserving lea");
        }
        for logic in [
            MInst::AluRI { op: AluOp::Or, dst: x, lhs: x, imm: 3, is_32: false },
            MInst::AluRR { op: AluOp::Xor, dst: x, lhs: x, rhs: z, is_32: false },
        ] {
            let mut seq = vec![
                MInst::MovImm { dst: x, imm: 0x8000_0000 },
                MInst::MovImm { dst: z, imm: 19 },
                logic.clone(),
                set.clone(),
                MInst::CMov { dst: y, src: x, fallback: z, cc: CondCode::L, is_32: false },
            ];
            peephole_phys_block(&mut seq, false, None, (0, 0), false);
            assert!(seq.contains(&logic));
        }
    }

    #[test]
    fn zero_upper_invalidates_only_wide_reloads() {
        let mem = MemOp::base_disp(Reg::Phys(PReg::Rdi), 0);
        let reg = crate::mir::XmmOperand::phys(2);
        for load in [
            MInst::LoadXmm128 { xmm: reg, mem },
            MInst::LoadVecWide { reg, mem, is_512: false },
            MInst::LoadVecWide { reg, mem, is_512: true },
        ] {
            let mut seq = vec![load.clone(), MInst::VZeroUpper, load.clone()];
            mem_cache::run_mem_cache_pass(&mut seq, None, (0, 0));
            assert_eq!(seq.len(), if matches!(load, MInst::LoadXmm128 { .. }) { 2 } else { 3 });
        }
    }

    #[test]
    fn peephole_store4_load4_preserves_zero_extension() {
        // Store low 32 bits of `rdi` (whose upper 32 bits are non-zero!) to `[rbp - 8]`,
        // then load 4 bytes into `rax` (or back into `rdi`) — MUST zero-extend via `Mov32`!
        let mem = MemOp::base_disp(Reg::Phys(PReg::Rbp), -8);
        let mut insts = vec![
            MInst::Store {
                mem,
                src: Reg::Phys(PReg::Rdi),
                bytes: 4,
            },
            MInst::Load {
                dst: Reg::Phys(PReg::Rax),
                mem,
                bytes: 4,
            },
            MInst::Ret {
                ret_regs: vec![PReg::Rax],
                ret_xmms: Vec::new(),
            },
        ];
        peephole_phys_block(&mut insts, false, Some(PReg::Rbp), (0, 0), false);
        let mfunc = MFunc {
            symbol: "store4_load4_zext".into(),
            blocks: vec![MBlock {
                label: 0,
                loop_depth: 0,
                is_cold: false,
                is_diverging: false,
                insts,
            }],
            vreg_count: 0,
            remat_consts: Default::default(),
            reg_hints: Default::default(),
            entry_bindings: Default::default(),
            entry_bindings_xmm: Default::default(),
            local_frame_bytes: 16,
            used_callee_saved: Vec::new(),
            total_frame_bytes: 16,
            has_calls: false,
            rbp_as_gpr: false,
            vreg_classes: Vec::new(),
            target_features: kfrc_cfg_ir::TargetFeatureSet::baseline(),
            func_allows_avx: false,
            ret_is_wide_vec: false,
            max_local_slot_align: 0,
            outgoing_stack_bytes: 0,
            calling_conv: kfrc_cfg_ir::ir::CallingConv::SysV,
            is_nounwind: false,
            section_tier: kfrc_body::CodeSectionTier::Normal,
        };
        let (ret, _) = crate::eval::eval_machine(&mfunc, &[0xFFFF_FFFF_0000_002Au64]).unwrap();
        assert_eq!(ret, 0x2A, "4B Store->Load forwarding must zero-extend upper 32 bits");
    }

    #[test]
    fn repair_macro_fusion_slides_cmp_past_independent_moves_only() {
        use crate::mir::CondCode;
        // Independent move between CmpRI(rdi, 0) and Jcc -> slides CmpRI down before Jcc.
        let mut insts = vec![
            MInst::CmpRI {
                lhs: Reg::Phys(PReg::Rdi),
                imm: 0,
                is_32: false,
            },
            MInst::MovImm {
                dst: Reg::Phys(PReg::Rax),
                imm: 42,
            },
            MInst::Jcc {
                cc: CondCode::E,
                target: 1,
            },
        ];
        repair_macro_fusion(&mut insts, None, (0, 0));
        assert!(matches!(
            insts.as_slice(),
            [MInst::MovImm { .. }, MInst::CmpRI { .. }, MInst::Jcc { .. }]
        ));

        // Intervening write to `rdi` (read by CmpRI) MUST NOT slide CmpRI past it.
        let mut clobbered = vec![
            MInst::CmpRI {
                lhs: Reg::Phys(PReg::Rdi),
                imm: 0,
                is_32: false,
            },
            MInst::MovImm {
                dst: Reg::Phys(PReg::Rdi),
                imm: 1,
            },
            MInst::Jcc {
                cc: CondCode::E,
                target: 1,
            },
        ];
        repair_macro_fusion(&mut clobbered, None, (0, 0));
        assert!(matches!(
            clobbered.as_slice(),
            [MInst::CmpRI { .. }, MInst::MovImm { .. }, MInst::Jcc { .. }]
        ));
    }
}

