//! Frame-free leaf paths in functions whose only calls are diverging
//! exits. At most one needs locals, the other needs just one byte to
//! align its register-only SysV call. Neither has a successor to unframe.
use super::{MFunc, MInst, PReg, Reg, inst_is_shrinkwrap_safe};
use kfrc_cfg_ir::ir::CallingConv;

pub(crate) struct ExitFrames {
    pub(crate) full: Option<usize>,
}

// Inserting a subtraction clobbers incoming flags. Only allow straight-line
// argument setup which reads no flags before the final non-returning call.
fn needs_locals(insts: &[MInst]) -> Option<bool> {
    let (call, setup) = insts.split_last()?;
    if !matches!(call,MInst::CallDirect{args,stack_args,has_wide_vec_arg:false,..}
        if stack_args.is_empty() && args.iter().all(|r| !matches!(r,Reg::Phys(PReg::Rsp|PReg::Rbp))))
    {
        return None;
    }
    let mut local = false;
    for inst in setup {
        if !matches!(
            inst,
            MInst::Mov { .. }
                | MInst::Mov32 { .. }
                | MInst::MovImm { .. }
                | MInst::LeaSymbol { is_tls: false, .. }
                | MInst::Lea { .. }
                | MInst::Load { .. }
                | MInst::Store { .. }
                | MInst::StoreImm { .. }
        ) {
            return None;
        }
        inst.for_each_use_reg(|r| local |= matches!(r, Reg::Phys(PReg::Rsp | PReg::Rbp)));
        let mut writes_frame = false;
        inst.for_each_def_reg(|r| writes_frame |= matches!(r, Reg::Phys(PReg::Rsp | PReg::Rbp)));
        if writes_frame {
            return None;
        }
    }
    Some(local)
}

pub(crate) fn detect(f: &MFunc) -> Option<ExitFrames> {
    if !f.has_calls
        || !f.used_callee_saved.is_empty()
        || f.outgoing_stack_bytes != 0
        || f.calling_conv != CallingConv::SysV
        || f.max_local_slot_align > 16
        || f.blocks.len() > 48
        || f.blocks.first()?.is_diverging
    {
        return None;
    }
    let mut full = None;
    let mut exits = 0;
    let mut returns = false;
    for (bi, b) in f.blocks.iter().enumerate() {
        if b.is_diverging {
            exits += 1;
            if exits > 2 {
                return None;
            }
            if needs_locals(&b.insts)? && full.replace(bi).is_some() {
                return None;
            }
        } else {
            for inst in &b.insts {
                match inst {
                    MInst::Jmp { .. } => {}
                    MInst::Ret { .. } => returns = true,
                    MInst::TailCallDirect { .. } => return None,
                    _ if inst_is_shrinkwrap_safe(inst, &[]) => {}
                    _ => return None,
                }
            }
        }
    }
    (returns && exits > 0).then_some(ExitFrames { full })
}
