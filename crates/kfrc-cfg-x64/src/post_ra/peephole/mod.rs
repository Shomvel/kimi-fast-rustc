//! Post-regalloc physical-register peephole pipeline (3 sequential passes):
//! 1. [`combine`]: adjacent mov/ALU/cmp combining & scratch folding
//! 2. [`mem_cache`]: intra-block constant & spill/load forwarding cache
//! 3. [`zext32`]: provable zero-extended 32-bit register narrowing & redundant `test` elision

mod combine;
mod mem_cache;
mod zext32;
mod shared_flags;

use super::*;

/// Fast local physical-register peephole after allocation.
pub(crate) fn peephole_phys_block(
    insts: &mut Vec<MInst>,
    r10_is_scratch: bool,
    frame_reg: Option<PReg>,
    spill_range: (i32, i32),
) {
    combine::run_combine_pass(insts, r10_is_scratch, frame_reg);
    mem_cache::run_mem_cache_pass(insts, frame_reg, spill_range);
    zext32::run_zext32_pass(insts);
    if !kfrc_cfg_ir::PassEnv::get().is_disabled("shared_flags") {
        shared_flags::run(insts);
    }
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
        combine::run_combine_pass(&mut chain, false, None);
        assert_eq!(chain, [last]);
        for read in [
            addr(dst, None),
            addr(base, Some((dst, 4))),
            MInst::Mov32 { dst, src: dst },
        ] {
            let mut pair = vec![imm.clone(), read.clone()];
            combine::run_combine_pass(&mut pair, false, None);
            assert_eq!(pair, [imm.clone(), read]);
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
        peephole_phys_block(&mut insts, false, Some(PReg::Rbp), (0, 0));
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
}

