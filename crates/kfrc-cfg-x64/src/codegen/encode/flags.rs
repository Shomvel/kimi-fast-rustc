//! L32 + L45: Exact inter-block backward EFLAGS liveness fixpoint across all physical blocks
//! so `MovImm(0)` (`xor`) and `MovImm(-1)` (`or -1`) NEVER clobber live EFLAGS — even across
//! tail-merged physical successor blocks.

use kfrc_body::fx_hash::HashMap;

use crate::mir::{AluOp, CondCode, MFunc, MInst, PReg, Reg};

/// Only an adjacent compare/test kills all flags that SETcc may read
/// without changing a GPR. The destination must be free even for address
/// computation; e.g. clearing EAX before cmp [rdi+rax], 0 is not legal.
pub(super) fn setcc_zero_first(pair: &[MInst]) -> Option<PReg> {
    let [
        cmp,
        MInst::SetCc {
            dst: Reg::Phys(dst),
            ..
        },
        ..,
    ] = pair
    else {
        return None;
    };
    if *dst == PReg::Rsp
        || !matches!(
            cmp,
            MInst::CmpRR { .. }
                | MInst::CmpRI { .. }
                | MInst::CmpRM { .. }
                | MInst::CmpMI { .. }
                | MInst::TestRI { .. }
                | MInst::TestRM { .. }
                | MInst::TestMI { .. }
        )
    {
        return None;
    }
    let mut used = false;
    cmp.for_each_use_reg(|r| used |= r == Reg::Phys(*dst));
    (!used && !kfrc_cfg_ir::PassEnv::get().is_disabled("x64_setcc_zero")).then_some(*dst)
}

/// Narrowing a compare of two zero-extended bytes preserves CF and ZF,
/// but not signed conditions. Require one consumer and a fresh byte result.
pub(super) fn can_compare_byte(insts: &[MInst], i: usize, live: &[bool], lhs: Reg) -> bool {
    let Some(MInst::Jcc { cc, .. } | MInst::SetCc { cc, .. } | MInst::CMov { cc, .. }) =
        insts.get(i + 1)
    else {
        return false;
    };
    if i == 0
        || live[i + 1]
        || !matches!(
            cc,
            CondCode::E | CondCode::Ne | CondCode::B | CondCode::Be | CondCode::A | CondCode::Ae
        )
    {
        return false;
    }
    matches!(
        insts[i - 1],
        MInst::Load { dst, bytes: 1, .. }
            | MInst::AtomicLoad { dst, bytes: 1, .. }
            | MInst::SetCc { dst, .. }
            | MInst::MovImm { dst, imm: 0..=255 }
            | MInst::AluRI { op: AluOp::And, dst, imm: 0..=255, .. }
            if dst == lhs
    )
}

/// Compute per-block, per-instruction EFLAGS liveness (`true` if EFLAGS is live AFTER `inst`).
pub(super) fn analyze_flow(
    mfunc: &MFunc,
    sw_bb0_insts: Option<&[MInst]>,
) -> (Vec<Vec<bool>>, Option<Vec<bool>>) {
    // L32 + L45: Compute exact inter-block backward EFLAGS liveness fixpoint across all
    // physical blocks so `MovImm(0)` (`xor`) and `MovImm(-1)` (`or -1`) NEVER clobber
    // live EFLAGS — even when `post_cfg` tail-merges a shared `SetCc`/`CMov`/`Adc`/`Jcc`
    // consumer into a separate successor block!
    let step_flags_live = |inst: &MInst, mut live_f: bool| -> bool {
        // L32: Only clear `live_f` when the encoded instruction is GUARANTEED to overwrite
        // ALL condition flags (CF, ZF, SF, OF, PF). In particular:
        // - `AluRR`/`AluRI` emitted as `lea`, `inc`/`dec` (preserves CF!), `imul`, or shift-by-0 do NOT overwrite all flags.
        // - `RotateImm`/`RotateCl`/`ShrdImm`/`BitOp`/`MulHi`/`MulWide`/`InlineAsm` may preserve some or all flags!
        match *inst {
            MInst::CMov { .. }
            | MInst::SetCc { .. }
            | MInst::Jcc { .. }
            | MInst::AdcRR { .. }
            | MInst::AdcRI { .. } => {
                live_f = true;
            }
            MInst::CmpRR { .. }
            | MInst::CmpRI { .. }
            | MInst::TestRI { .. }
            | MInst::CmpRM { .. } | MInst::TestRM { .. }
            | MInst::CmpMI { .. } | MInst::TestMI { .. }
            | MInst::AluRM { .. }
            | MInst::AluMI { .. }
            | MInst::AluMR { .. }
            | MInst::AddCarry { .. }
            | MInst::AddCarryImm { .. }
            | MInst::AluOverflow { .. }
            | MInst::UnaryNeg { .. }
            | MInst::CallDirect { .. }
            | MInst::CallIndirect { .. } => {
                live_f = false;
            }
            MInst::AluRR {
                op, dst, lhs, rhs, ..
            } => {
                let uses_lea = op == AluOp::Add
                    && dst != lhs
                    && dst != rhs
                    && lhs != Reg::Phys(PReg::Rsp)
                    && rhs != Reg::Phys(PReg::Rsp);
                if !uses_lea
                    && matches!(
                        op,
                        AluOp::Add | AluOp::Sub | AluOp::And | AluOp::Or | AluOp::Xor
                    )
                {
                    live_f = false;
                }
            }
            MInst::AluRI {
                op, dst, lhs, imm, ..
            } => {
                let uses_lea = (op == AluOp::Add && dst != lhs && imm != 0)
                    || (op == AluOp::Sub && dst != lhs && imm != i32::MIN && imm != 0);
                let uses_inc_dec =
                    matches!(op, AluOp::Add | AluOp::Sub) && (imm == 1 || imm == -1);
                if !uses_lea
                    && !uses_inc_dec
                    && matches!(
                        op,
                        AluOp::Add | AluOp::Sub | AluOp::And | AluOp::Or | AluOp::Xor
                    )
                {
                    live_f = false;
                }
            }
            _ => {}
        }
        live_f
    };

    let n_mblocks = mfunc.blocks.len();
    let mut lbl_to_bi: HashMap<u32, usize> = HashMap::default();
    for (bi, b) in mfunc.blocks.iter().enumerate() {
        lbl_to_bi.insert(b.label, bi);
    }
    let block_insts_of = |bi: usize| -> &[MInst] {
        if bi == 0
            && let Some(sw_insts) = sw_bb0_insts
        {
            sw_insts
        } else {
            &mfunc.blocks[bi].insts
        }
    };
    let mut phys_succs: Vec<Vec<usize>> = Vec::with_capacity(n_mblocks);
    for bi in 0..n_mblocks {
        let insts = block_insts_of(bi);
        let mut s = Vec::new();
        match insts.last() {
            Some(MInst::Jmp { target }) => {
                if let Some(&ti) = lbl_to_bi.get(target) {
                    s.push(ti);
                }
            }
            Some(MInst::Jcc { target, .. }) => {
                if let Some(&ti) = lbl_to_bi.get(target) {
                    s.push(ti);
                }
                if bi + 1 < n_mblocks {
                    s.push(bi + 1);
                }
            }
            Some(MInst::JumpTable { targets, .. }) => {
                for t in targets {
                    if let Some(&ti) = lbl_to_bi.get(t) {
                        s.push(ti);
                    }
                }
            }
            Some(MInst::Ret { .. } | MInst::Trap | MInst::TailCallDirect { .. }) => {}
            _ => {
                if bi + 1 < n_mblocks {
                    s.push(bi + 1);
                }
            }
        }
        phys_succs.push(s);
    }
    let mut flags_live_in = vec![false; n_mblocks];
    let mut flags_live_out = vec![false; n_mblocks];
    let mut flags_changed = true;
    while flags_changed {
        flags_changed = false;
        for bi in (0..n_mblocks).rev() {
            let out_f = phys_succs[bi].iter().any(|&s| flags_live_in[s]);
            let mut cur_f = out_f;
            for inst in block_insts_of(bi).iter().rev() {
                cur_f = step_flags_live(inst, cur_f);
            }
            if cur_f != flags_live_in[bi] || out_f != flags_live_out[bi] {
                flags_live_in[bi] = cur_f;
                flags_live_out[bi] = out_f;
                flags_changed = true;
            }
        }
    }

    let block_flags_live: Vec<Vec<bool>> = (0..n_mblocks)
        .map(|bi| {
            let block_insts = block_insts_of(bi);
            let n_insts = block_insts.len();
            let mut flags_live = vec![false; n_insts];
            let mut live_f = flags_live_out[bi];
            for i in (0..n_insts).rev() {
                // A nonterminal Jcc (notably Jcc; Jmp) also passes flags to
                // its taken edge. The fixed point already treats Jcc as a use.
                flags_live[i] = live_f || matches!(
                    block_insts[i],
                    MInst::Jcc { target, .. }
                        if lbl_to_bi.get(&target).is_some_and(|&t| flags_live_in[t])
                );
                live_f = step_flags_live(&block_insts[i], live_f);
            }
            flags_live
        })
        .collect();
    // The liveness fixed point needs only terminal successors: every
    // Jcc consumes flags. For layout include the internal taken edges
    // (Jcc; Jmp, switch chains) as well, reusing the same physical CFG.
    let headers = (mfunc.blocks.iter().any(|b| b.loop_depth != 0)
        && !kfrc_cfg_ir::PassEnv::get().is_disabled("x64_loop_headers"))
        .then(|| {
            for (bi, succs) in phys_succs.iter_mut().enumerate() {
                for inst in block_insts_of(bi).iter().rev().skip(1) {
                    if let MInst::Jcc { target, .. } = inst
                        && let Some(&ti) = lbl_to_bi.get(target)
                    {
                        succs.push(ti);
                    }
                }
            }
            super::align::loop_headers(&phys_succs)
        });
    (block_flags_live, headers)
}
