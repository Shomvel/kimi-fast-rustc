//! Route adjacent definitions into their final argument registers. Work
//! backwards over straight-line call setup only: a value may still be needed
//! as an address, an indirect target, or by a caller using IPRA.
use super::*;

fn bit(r: Reg) -> u16 {
    match r {
        Reg::Phys(p) => 1 << (p as u8),
        Reg::Virt(_) => 0,
    }
}

fn destination(mi: &mut MInst) -> Option<&mut Reg> {
    match mi {
        MInst::Lea { dst, .. }
        | MInst::LeaSymbol {
            dst, is_tls: false, ..
        }
        | MInst::Load { dst, .. }
        | MInst::LoadSx { dst, .. }
        | MInst::MovImm { dst, .. }
        | MInst::Mov32 { dst, .. }
        | MInst::Mov { dst, .. } => Some(dst),
        _ => None,
    }
}

pub(super) fn fold(insts: &mut [MInst], ipra: Option<&HashMap<String, IpraClobberMask>>) {
    let mut dead = 0u16;
    let mut setup = false;
    for i in (0..insts.len()).rev() {
        let (before, tail) = insts.split_at_mut(i);
        let mi = &mut tail[0];
        let varargs = match mi {
            MInst::CallDirect {
                symbol,
                preserve_most,
                varargs_al,
                ..
            } => {
                dead = ipra.and_then(|m| m.get(symbol)).map_or_else(
                    || {
                        if *preserve_most {
                            bit(Reg::Phys(PReg::Rax))
                        } else {
                            crate::SYSV_CALLER_SAVED_GPR_MASK
                        }
                    },
                    |m| m.gpr_mask & crate::SYSV_CALLER_SAVED_GPR_MASK,
                );
                varargs_al.is_some()
            }
            MInst::CallIndirect { varargs_al, .. } => {
                dead = crate::SYSV_CALLER_SAVED_GPR_MASK;
                varargs_al.is_some()
            }
            _ if !setup => continue,
            _ => {
                if let MInst::Mov { dst, src } = *mi
                    && src != dst
                    && (dead & bit(src)) != 0
                    && !matches!(dst, Reg::Phys(PReg::Rsp | PReg::Rbp))
                    && let Some(out) = before.last_mut().and_then(destination)
                    && *out == src
                {
                    *out = dst;
                    // The adjacent combiner removes identity moves. Process
                    // the rewritten definition on the next iteration.
                    *mi = MInst::Mov { dst, src: dst };
                    continue;
                }
                if let Some(dst) = destination(mi) {
                    dead |= bit(*dst);
                } else if !matches!(mi, MInst::Store { .. } | MInst::StoreImm { .. }) {
                    setup = false;
                    continue;
                }
                mi.for_each_use_reg(|r| dead &= !bit(r));
                continue;
            }
        };
        setup = true;
        if varargs {
            dead &= !bit(Reg::Phys(PReg::Rax));
        }
        mi.for_each_use_reg(|r| dead &= !bit(r));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Reg::Phys;

    fn call(preserve_most: bool) -> MInst {
        MInst::CallDirect {
            symbol: "callee".into(),
            args: vec![Phys(PReg::Rdi), Phys(PReg::Rsi)],
            stack_args: vec![],
            ret: None,
            ret2: None,
            xmm_args: vec![],
            xmm_rets: vec![],
            has_wide_vec_arg: false,
            varargs_al: None,
            preserve_most,
            extra_rets: vec![],
        }
    }

    fn address(dst: Reg, off: i32) -> MInst {
        MInst::Lea {
            dst,
            mem: MemOp::base_disp(Phys(PReg::Rsp), off),
        }
    }

    #[test]
    fn only_dead_temporaries_feed_arguments_directly() {
        let [a, b, saved, tmp] = [PReg::Rdi, PReg::Rsi, PReg::R12, PReg::R10].map(Phys);
        for second in [tmp, saved] {
            let mut insts = vec![
                address(saved, 16),
                MInst::Mov { dst: a, src: saved },
                address(second, 48),
                MInst::Mov {
                    dst: b,
                    src: second,
                },
                call(false),
            ];
            fold(&mut insts, None);
            assert_eq!(
                insts[0],
                address(if second == saved { a } else { saved }, 16)
            );
            assert_eq!(insts[2], address(if second == tmp { b } else { saved }, 48));
        }
        let mut insts = vec![
            address(tmp, 16),
            MInst::Mov { dst: a, src: tmp },
            MInst::Load {
                dst: b,
                mem: MemOp::base_disp(tmp, 8),
                bytes: 8,
            },
            call(false),
        ];
        let original = insts.clone();
        fold(&mut insts, None);
        assert_eq!(insts, original);
    }

    #[test]
    fn call_specific_inputs_and_preservation_override_sysv() {
        let [tmp, a, b, rax] = [PReg::R10, PReg::Rdi, PReg::Rsi, PReg::Rax].map(Phys);
        let indirect = MInst::CallIndirect {
            target: tmp,
            args: vec![a, b],
            stack_args: vec![],
            ret: None,
            ret2: None,
            xmm_args: vec![],
            xmm_rets: vec![],
            has_wide_vec_arg: false,
            varargs_al: None,
        };
        let mut variadic = call(false);
        if let MInst::CallDirect { varargs_al, .. } = &mut variadic {
            *varargs_al = Some(1);
        }
        let mut ipra = HashMap::default();
        ipra.insert(
            "callee".to_owned(),
            IpraClobberMask {
                gpr_mask: 0,
                ..IpraClobberMask::conservative_sysv()
            },
        );
        for (temp, end, map) in [
            (tmp, call(true), None),
            (tmp, call(false), Some(&ipra)),
            (tmp, indirect, None),
            (rax, variadic, None),
            (b, call(false), None),
        ] {
            let mut code = vec![address(temp, 16), MInst::Mov { dst: a, src: temp }, end];
            let original = code.clone();
            fold(&mut code, map);
            assert_eq!(code, original);
        }
    }
}
