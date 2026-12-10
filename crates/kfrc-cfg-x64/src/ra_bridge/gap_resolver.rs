use super::*;

pub(super) fn emit_gap_edits(
    gap_edits: &[Edit],
    remat_info: &[RematKind],
    frame_reg: PReg,
    spill_disp: &impl Fn(u32, RegClass) -> i32,
    emergency_disp: i32,
    out: &mut Vec<MInst>,
    reloads: &mut Vec<usize>,
) {
    let mut r11_live = false;
    for (ei, e) in gap_edits.iter().enumerate() {
        let class = e.class;
        if class.is_bank1() {
            match (e.from, e.to) {
                (Loc::Reg(s), Loc::Reg(d)) => {
                    let (sx, dx) = (from_wxmm(s), from_wxmm(d));
                    if sx != dx {
                        match class {
                            RegClass::Float | RegClass::Vec128 => {
                                out.push(MInst::MovXmm {
                                    dst: XmmOperand::Phys(XmmReg(dx)),
                                    src: XmmOperand::Phys(XmmReg(sx)),
                                });
                            }
                            RegClass::Vec256 => {
                                out.push(MInst::MovVecWide {
                                    dst: XmmOperand::Phys(XmmReg(dx)),
                                    src: XmmOperand::Phys(XmmReg(sx)),
                                    is_512: false,
                                });
                            }
                            RegClass::Vec512 => {
                                out.push(MInst::MovVecWide {
                                    dst: XmmOperand::Phys(XmmReg(dx)),
                                    src: XmmOperand::Phys(XmmReg(sx)),
                                    is_512: true,
                                });
                            }
                            RegClass::Int => unreachable!(),
                        }
                    }
                }
                (Loc::Remat(v), Loc::Reg(d)) => {
                    let dx = from_wxmm(d);
                    match remat_info[v as usize] {
                        RematKind::VecZero(RegClass::Vec256) => {
                            out.push(MInst::ZeroVecWide {
                                dst: XmmOperand::Phys(XmmReg(dx)),
                                is_512: false,
                            });
                        }
                        RematKind::VecZero(RegClass::Vec512) => {
                            out.push(MInst::ZeroVecWide {
                                dst: XmmOperand::Phys(XmmReg(dx)),
                                is_512: true,
                            });
                        }
                        RematKind::VecZero(_) => {
                            out.push(MInst::ZeroXmm {
                                dst: XmmOperand::Phys(XmmReg(dx)),
                            });
                        }
                        _ => unreachable!("unexpected Bank-1 RematKind for Remat({v})"),
                    }
                }
                (Loc::Remat(v), Loc::Stack(d)) => {
                    match remat_info[v as usize] {
                        RematKind::VecZero(cls) => {
                            let units = cls.slot_units();
                            let d_base = spill_disp(d, cls);
                            for u in 0..units {
                                out.push(MInst::StoreImm {
                                    mem: MemOp::base_disp(
                                        Reg::Phys(frame_reg),
                                        d_base + (u * 8) as i32,
                                    ),
                                    imm: 0,
                                    bytes: 8,
                                });
                            }
                        }
                        _ => unreachable!("unexpected Bank-1 RematKind for Remat({v})"),
                    }
                }
                (Loc::Stack(s), Loc::Reg(d)) => {
                    let dx = from_wxmm(d);
                    let mem = MemOp::base_disp(Reg::Phys(frame_reg), spill_disp(s, class));
                    match class {
                        RegClass::Float => out.push(MInst::LoadFloat {
                            dst: XmmOperand::Phys(XmmReg(dx)),
                            mem,
                            is_f32: false,
                        }),
                        RegClass::Vec128 => out.push(MInst::LoadXmm128 {
                            xmm: XmmOperand::Phys(XmmReg(dx)),
                            mem,
                        }),
                        RegClass::Vec256 => out.push(MInst::LoadVecWide {
                            reg: XmmOperand::Phys(XmmReg(dx)),
                            mem,
                            is_512: false,
                        }),
                        RegClass::Vec512 => out.push(MInst::LoadVecWide {
                            reg: XmmOperand::Phys(XmmReg(dx)),
                            mem,
                            is_512: true,
                        }),
                        RegClass::Int => unreachable!(),
                    }
                }
                (Loc::Reg(s), Loc::Stack(d)) => {
                    let sx = from_wxmm(s);
                    let mem = MemOp::base_disp(Reg::Phys(frame_reg), spill_disp(d, class));
                    match class {
                        RegClass::Float => out.push(MInst::StoreFloat {
                            src: XmmOperand::Phys(XmmReg(sx)),
                            mem,
                            is_f32: false,
                        }),
                        RegClass::Vec128 => out.push(MInst::StoreXmm128 {
                            xmm: XmmOperand::Phys(XmmReg(sx)),
                            mem,
                        }),
                        RegClass::Vec256 => out.push(MInst::StoreVecWide {
                            reg: XmmOperand::Phys(XmmReg(sx)),
                            mem,
                            is_512: false,
                        }),
                        RegClass::Vec512 => out.push(MInst::StoreVecWide {
                            reg: XmmOperand::Phys(XmmReg(sx)),
                            mem,
                            is_512: true,
                        }),
                        RegClass::Int => unreachable!(),
                    }
                }
                (Loc::Stack(s), Loc::Stack(d)) => {
                    if s != d {
                        let units = class.slot_units();
                        let s_base = spill_disp(s, class);
                        let d_base = spill_disp(d, class);
                        if r11_live {
                            out.push(MInst::Store {
                                mem: MemOp::base_disp(Reg::Phys(frame_reg), emergency_disp),
                                src: Reg::Phys(PReg::R11),
                                bytes: 8,
                            });
                        }
                        for u in 0..units {
                            let off = (u * 8) as i32;
                            out.push(MInst::Load {
                                dst: Reg::Phys(PReg::R11),
                                mem: MemOp::base_disp(Reg::Phys(frame_reg), s_base + off),
                                bytes: 8,
                            });
                            out.push(MInst::Store {
                                mem: MemOp::base_disp(Reg::Phys(frame_reg), d_base + off),
                                src: Reg::Phys(PReg::R11),
                                bytes: 8,
                            });
                        }
                        if r11_live {
                            out.push(MInst::Load {
                                dst: Reg::Phys(PReg::R11),
                                mem: MemOp::base_disp(Reg::Phys(frame_reg), emergency_disp),
                                bytes: 8,
                            });
                        }
                    }
                }
                _ => unreachable!("unexpected Bank-1 edit: {e:?}"),
            }
            continue;
        }

        let dst_phys = |loc: Loc| -> Option<PReg> {
            match loc {
                Loc::Reg(p) => Some(from_wpreg(p)),
                Loc::Scratch => Some(PReg::R11),
                _ => None,
            }
        };
        let emit_remat_to = |dst: PReg, from: Loc, out: &mut Vec<MInst>| match from {
            Loc::Remat(v) => match &remat_info[v as usize] {
                RematKind::Imm(imm) => out.push(MInst::MovImm {
                    dst: Reg::Phys(dst),
                    imm: *imm,
                }),
                RematKind::Sym { symbol, addend } => out.push(MInst::LeaSymbol {
                    dst: Reg::Phys(dst),
                    symbol: symbol.clone(),
                    addend: *addend,
                    is_tls: false,
                }),
                RematKind::Slot(off) => out.push(MInst::Lea {
                    dst: Reg::Phys(dst),
                    mem: MemOp::base_disp(Reg::Phys(frame_reg), *off),
                }),
                _ => unreachable!("invalid RematKind for Remat({v})"),
            },
            Loc::RematBase(v, base_opt) => {
                let base = base_opt.map_or(PReg::R11, from_wpreg);
                let disp = match remat_info[v as usize] {
                    RematKind::AddBase(d) => d,
                    _ => unreachable!("invalid RematKind for RematBase({v})"),
                };
                out.push(MInst::Lea {
                    dst: Reg::Phys(dst),
                    mem: MemOp::base_disp(Reg::Phys(base), disp),
                });
            }
            _ => unreachable!(),
        };

        match (e.from, e.to) {
            (Loc::Reg(s), Loc::Reg(d)) => {
                let (sp, dp) = (from_wpreg(s), from_wpreg(d));
                if sp != dp {
                    out.push(MInst::Mov {
                        dst: Reg::Phys(dp),
                        src: Reg::Phys(sp),
                    });
                }
            }
            (Loc::Reg(s), Loc::Scratch) => {
                out.push(MInst::Mov {
                    dst: Reg::Phys(PReg::R11),
                    src: Reg::Phys(from_wpreg(s)),
                });
            }
            (Loc::Scratch, Loc::Reg(d)) => {
                out.push(MInst::Mov {
                    dst: Reg::Phys(from_wpreg(d)),
                    src: Reg::Phys(PReg::R11),
                });
            }
            (Loc::Stack(s), to) if dst_phys(to).is_some() => {
                reloads.push(out.len());
                out.push(MInst::Load {
                    dst: Reg::Phys(dst_phys(to).unwrap()),
                    mem: MemOp::base_disp(Reg::Phys(frame_reg), spill_disp(s, RegClass::Int)),
                    bytes: 8,
                });
            }
            (from, Loc::Stack(d)) if dst_phys(from).is_some() => {
                out.push(MInst::Store {
                    mem: MemOp::base_disp(Reg::Phys(frame_reg), spill_disp(d, RegClass::Int)),
                    src: Reg::Phys(dst_phys(from).unwrap()),
                    bytes: 8,
                });
            }
            (from @ (Loc::Remat(_) | Loc::RematBase(_, _)), to) if dst_phys(to).is_some() => {
                emit_remat_to(dst_phys(to).unwrap(), from, out);
            }
            (Loc::Stack(s), Loc::Stack(d)) => {
                if s != d {
                    if r11_live {
                        out.push(MInst::Store {
                            mem: MemOp::base_disp(Reg::Phys(frame_reg), emergency_disp),
                            src: Reg::Phys(PReg::R11),
                            bytes: 8,
                        });
                    }
                    out.push(MInst::Load {
                        dst: Reg::Phys(PReg::R11),
                        mem: MemOp::base_disp(Reg::Phys(frame_reg), spill_disp(s, RegClass::Int)),
                        bytes: 8,
                    });
                    out.push(MInst::Store {
                        mem: MemOp::base_disp(Reg::Phys(frame_reg), spill_disp(d, RegClass::Int)),
                        src: Reg::Phys(PReg::R11),
                        bytes: 8,
                    });
                    if r11_live {
                        out.push(MInst::Load {
                            dst: Reg::Phys(PReg::R11),
                            mem: MemOp::base_disp(Reg::Phys(frame_reg), emergency_disp),
                            bytes: 8,
                        });
                    }
                }
            }
            (from @ (Loc::Remat(_) | Loc::RematBase(_, _)), Loc::Stack(d)) => {
                let scratch_read_later = gap_edits[ei + 1..].iter().any(|x| x.from.uses_scratch());
                let save = r11_live && (!from.uses_scratch() || scratch_read_later);
                if save {
                    out.push(MInst::Store {
                        mem: MemOp::base_disp(Reg::Phys(frame_reg), emergency_disp),
                        src: Reg::Phys(PReg::R11),
                        bytes: 8,
                    });
                }
                emit_remat_to(PReg::R11, from, out);
                out.push(MInst::Store {
                    mem: MemOp::base_disp(Reg::Phys(frame_reg), spill_disp(d, RegClass::Int)),
                    src: Reg::Phys(PReg::R11),
                    bytes: 8,
                });
                if save {
                    out.push(MInst::Load {
                        dst: Reg::Phys(PReg::R11),
                        mem: MemOp::base_disp(Reg::Phys(frame_reg), emergency_disp),
                        bytes: 8,
                    });
                }
            }
            (Loc::Scratch, Loc::Scratch) => {}
            _ => unreachable!("unexpected edit: {e:?}"),
        }

        if e.to == Loc::Scratch {
            r11_live = true;
        } else if e.from.uses_scratch() {
            let still_read = gap_edits[ei + 1..].iter().any(|x| x.from.uses_scratch());
            if !still_read {
                r11_live = false;
            }
        }
    }
}
