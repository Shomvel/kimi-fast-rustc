use super::*;

impl<'a> IselCtx<'a> {
    pub(super) fn lower_binop_128(
        &mut self,
        v: ValueId,
        op: BinaryOp,
        signed: bool,
        lhs_id: ValueId,
        rhs_id: ValueId,
        out: &mut Vec<MInst>,
    ) {
        let dst = self.vreg_of(v);
        let a_lo = self.vreg_of(lhs_id);
        let a_hi = self.vreg_hi_or_zero(lhs_id, out);
        let b_lo = self.vreg_of(rhs_id);

        if matches!(
            op,
            BinaryOp::Eq
                | BinaryOp::Ne
                | BinaryOp::Lt
                | BinaryOp::Le
                | BinaryOp::Gt
                | BinaryOp::Ge
                | BinaryOp::Cmp
        ) {
            let b_hi = self.vreg_hi_or_zero(rhs_id, out);
            match op {
                BinaryOp::Eq | BinaryOp::Ne => {
                    let x0 = self.alloc_vreg();
                    let x1 = self.alloc_vreg();
                    let orv = self.alloc_vreg();
                    out.push(MInst::AluRR {
                        op: AluOp::Xor,
                        dst: Reg::Virt(x0),
                        lhs: Reg::Virt(a_lo),
                        rhs: Reg::Virt(b_lo),
                        is_32: false,
                    });
                    out.push(MInst::AluRR {
                        op: AluOp::Xor,
                        dst: Reg::Virt(x1),
                        lhs: Reg::Virt(a_hi),
                        rhs: Reg::Virt(b_hi),
                        is_32: false,
                    });
                    out.push(MInst::AluRR {
                        op: AluOp::Or,
                        dst: Reg::Virt(orv),
                        lhs: Reg::Virt(x0),
                        rhs: Reg::Virt(x1),
                        is_32: false,
                    });
                    out.push(MInst::CmpRI {
                        lhs: Reg::Virt(orv),
                        imm: 0,
                        is_32: false,
                    });
                    out.push(MInst::SetCc {
                        dst: Reg::Virt(dst),
                        cc: if op == BinaryOp::Eq {
                            CondCode::E
                        } else {
                            CondCode::Ne
                        },
                    });
                }
                BinaryOp::Cmp => {
                    let hi_gt = self.alloc_vreg();
                    let hi_lt = self.alloc_vreg();
                    let lo_gt = self.alloc_vreg();
                    let lo_lt = self.alloc_vreg();
                    out.push(MInst::CmpRR {
                        lhs: Reg::Virt(a_hi),
                        rhs: Reg::Virt(b_hi),
                        is_32: false,
                    });
                    out.push(MInst::SetCc {
                        dst: Reg::Virt(hi_gt),
                        cc: if signed { CondCode::G } else { CondCode::A },
                    });
                    out.push(MInst::SetCc {
                        dst: Reg::Virt(hi_lt),
                        cc: if signed { CondCode::L } else { CondCode::B },
                    });
                    let hi_ord = self.alloc_vreg();
                    out.push(MInst::AluRR {
                        op: AluOp::Sub,
                        dst: Reg::Virt(hi_ord),
                        lhs: Reg::Virt(hi_gt),
                        rhs: Reg::Virt(hi_lt),
                        is_32: true,
                    });
                    out.push(MInst::CmpRR {
                        lhs: Reg::Virt(a_lo),
                        rhs: Reg::Virt(b_lo),
                        is_32: false,
                    });
                    out.push(MInst::SetCc {
                        dst: Reg::Virt(lo_gt),
                        cc: CondCode::A,
                    });
                    out.push(MInst::SetCc {
                        dst: Reg::Virt(lo_lt),
                        cc: CondCode::B,
                    });
                    let lo_ord = self.alloc_vreg();
                    out.push(MInst::AluRR {
                        op: AluOp::Sub,
                        dst: Reg::Virt(lo_ord),
                        lhs: Reg::Virt(lo_gt),
                        rhs: Reg::Virt(lo_lt),
                        is_32: true,
                    });
                    out.push(MInst::CmpRR {
                        lhs: Reg::Virt(a_hi),
                        rhs: Reg::Virt(b_hi),
                        is_32: false,
                    });
                    let sel = self.alloc_vreg();
                    out.push(MInst::CMov {
                        dst: Reg::Virt(sel),
                        cc: CondCode::E,
                        src: Reg::Virt(lo_ord),
                        fallback: Reg::Virt(hi_ord),
                        is_32: true,
                    });
                    out.push(MInst::AluRI {
                        op: AluOp::And,
                        dst: Reg::Virt(dst),
                        lhs: Reg::Virt(sel),
                        imm: 0xff,
                        is_32: true,
                    });
                }
                _ => {
                    let hi_cc = match (op, signed) {
                        (BinaryOp::Lt | BinaryOp::Le, true) => CondCode::L,
                        (BinaryOp::Lt | BinaryOp::Le, false) => CondCode::B,
                        (BinaryOp::Gt | BinaryOp::Ge, true) => CondCode::G,
                        _ => CondCode::A,
                    };
                    let lo_cc = match op {
                        BinaryOp::Lt => CondCode::B,
                        BinaryOp::Le => CondCode::Be,
                        BinaryOp::Gt => CondCode::A,
                        _ => CondCode::Ae,
                    };
                    let hi_res = self.alloc_vreg();
                    out.push(MInst::CmpRR {
                        lhs: Reg::Virt(a_hi),
                        rhs: Reg::Virt(b_hi),
                        is_32: false,
                    });
                    out.push(MInst::SetCc {
                        dst: Reg::Virt(hi_res),
                        cc: hi_cc,
                    });
                    let lo_res = self.alloc_vreg();
                    out.push(MInst::CmpRR {
                        lhs: Reg::Virt(a_lo),
                        rhs: Reg::Virt(b_lo),
                        is_32: false,
                    });
                    out.push(MInst::SetCc {
                        dst: Reg::Virt(lo_res),
                        cc: lo_cc,
                    });
                    out.push(MInst::CmpRR {
                        lhs: Reg::Virt(a_hi),
                        rhs: Reg::Virt(b_hi),
                        is_32: false,
                    });
                    out.push(MInst::CMov {
                        dst: Reg::Virt(dst),
                        cc: CondCode::E,
                        src: Reg::Virt(lo_res),
                        fallback: Reg::Virt(hi_res),
                        is_32: true,
                    });
                }
            }
            return;
        }

        let hi_dead = self.u128_hi_dead.contains(&v)
            && matches!(
                op,
                BinaryOp::Shr | BinaryOp::ShrUnchecked | BinaryOp::Shl | BinaryOp::ShlUnchecked
            );
        let dst_hi = if hi_dead {
            VReg(0)
        } else {
            self.val_to_vreg_hi[v.index()].unwrap_or_else(|| {
                let h = self.alloc_vreg();
                self.val_to_vreg_hi[v.index()] = Some(h);
                h
            })
        };

        match op {
            BinaryOp::BitAnd | BinaryOp::BitOr | BinaryOp::BitOrDisjoint | BinaryOp::BitXor => {
                let b_hi = self.vreg_hi_or_zero(rhs_id, out);
                let alu = match op {
                    BinaryOp::BitAnd => AluOp::And,
                    BinaryOp::BitXor => AluOp::Xor,
                    _ => AluOp::Or,
                };
                out.push(MInst::AluRR {
                    op: alu,
                    dst: Reg::Virt(dst),
                    lhs: Reg::Virt(a_lo),
                    rhs: Reg::Virt(b_lo),
                    is_32: false,
                });
                out.push(MInst::AluRR {
                    op: alu,
                    dst: Reg::Virt(dst_hi),
                    lhs: Reg::Virt(a_hi),
                    rhs: Reg::Virt(b_hi),
                    is_32: false,
                });
            }
            BinaryOp::Add | BinaryOp::AddUnchecked => {
                let a_hi_zero = self.remat_consts.get(&a_hi) == Some(&0);
                let b_hi_opt = self.val_to_vreg_hi[rhs_id.index()];
                let b_hi_zero = b_hi_opt.is_none()
                    || b_hi_opt.is_some_and(|h| self.remat_consts.get(&h) == Some(&0));
                let carry = self.alloc_vreg();
                out.push(MInst::AddCarry {
                    dst_lo: Reg::Virt(dst),
                    carry: Some(Reg::Virt(carry)),
                    lhs: Reg::Virt(a_lo),
                    rhs: Reg::Virt(b_lo),
                });
                if a_hi_zero && b_hi_zero {
                    out.push(MInst::Mov {
                        dst: Reg::Virt(dst_hi),
                        src: Reg::Virt(carry),
                    });
                } else if b_hi_zero {
                    out.push(MInst::AluRR {
                        op: AluOp::Add,
                        dst: Reg::Virt(dst_hi),
                        lhs: Reg::Virt(a_hi),
                        rhs: Reg::Virt(carry),
                        is_32: false,
                    });
                } else if a_hi_zero {
                    let b_hi = b_hi_opt.unwrap();
                    out.push(MInst::AluRR {
                        op: AluOp::Add,
                        dst: Reg::Virt(dst_hi),
                        lhs: Reg::Virt(b_hi),
                        rhs: Reg::Virt(carry),
                        is_32: false,
                    });
                } else {
                    let b_hi = b_hi_opt.unwrap();
                    let sum_hi = self.alloc_vreg();
                    out.push(MInst::AluRR {
                        op: AluOp::Add,
                        dst: Reg::Virt(sum_hi),
                        lhs: Reg::Virt(a_hi),
                        rhs: Reg::Virt(b_hi),
                        is_32: false,
                    });
                    out.push(MInst::AluRR {
                        op: AluOp::Add,
                        dst: Reg::Virt(dst_hi),
                        lhs: Reg::Virt(sum_hi),
                        rhs: Reg::Virt(carry),
                        is_32: false,
                    });
                }
            }
            BinaryOp::Sub | BinaryOp::SubUnchecked => {
                let b_hi = self.vreg_hi_or_zero(rhs_id, out);
                let borrow = self.alloc_vreg();
                out.push(MInst::CmpRR {
                    lhs: Reg::Virt(a_lo),
                    rhs: Reg::Virt(b_lo),
                    is_32: false,
                });
                out.push(MInst::SetCc {
                    dst: Reg::Virt(borrow),
                    cc: CondCode::B,
                });
                out.push(MInst::AluRR {
                    op: AluOp::Sub,
                    dst: Reg::Virt(dst),
                    lhs: Reg::Virt(a_lo),
                    rhs: Reg::Virt(b_lo),
                    is_32: false,
                });
                let diff_hi = self.alloc_vreg();
                out.push(MInst::AluRR {
                    op: AluOp::Sub,
                    dst: Reg::Virt(diff_hi),
                    lhs: Reg::Virt(a_hi),
                    rhs: Reg::Virt(b_hi),
                    is_32: false,
                });
                out.push(MInst::AluRR {
                    op: AluOp::Sub,
                    dst: Reg::Virt(dst_hi),
                    lhs: Reg::Virt(diff_hi),
                    rhs: Reg::Virt(borrow),
                    is_32: false,
                });
            }
            BinaryOp::Mul | BinaryOp::MulUnchecked => {
                let ir_hi_zero = |vid: ValueId| -> bool {
                    if !vid.is_valid() || vid.index() >= self.func.num_insts() {
                        return false;
                    }
                    let r = self.func.inst(vid);
                    match r.op {
                        Opcode::Const => matches!(
                            self.func.consts.get(r.aux as usize),
                            Some(&ConstData::Scalar(c)) if (c >> 64) == 0
                        ),
                        Opcode::PackWords => {
                            kfrc_cfg_ir::pointer::scalar_const_u64(self.func, ValueId(r.b))
                                == Some(0)
                        }
                        Opcode::Cast
                            if decode_cast(r.aux) == CastKind::IntToInt =>
                        {
                            self.func
                                .scalar_int_info(self.func.ty(ValueId(r.a)))
                                .is_some_and(|(bits, signed)| !signed && bits <= 64)
                        }
                        _ => false,
                    }
                };
                let b_hi = self.vreg_hi_or_zero(rhs_id, out);
                let a_hi_zero =
                    self.remat_consts.get(&a_hi) == Some(&0) || ir_hi_zero(lhs_id);
                let b_hi_zero =
                    self.remat_consts.get(&b_hi) == Some(&0) || ir_hi_zero(rhs_id);
                if a_hi_zero && b_hi_zero {
                    // Exact 64×64→128 widening multiply in ONE hardware `mul` (`rax` + `rdx`)!
                    out.push(MInst::MulWide {
                        dst_lo: Reg::Virt(dst),
                        dst_hi: Reg::Virt(dst_hi),
                        lhs: Reg::Virt(a_lo),
                        rhs: Reg::Virt(b_lo),
                        signed: false,
                    });
                } else {
                    let mut acc = self.alloc_vreg();
                    out.push(MInst::MulWide {
                        dst_lo: Reg::Virt(dst),
                        dst_hi: Reg::Virt(acc),
                        lhs: Reg::Virt(a_lo),
                        rhs: Reg::Virt(b_lo),
                        signed: false,
                    });
                    if !b_hi_zero {
                        let p1 = self.alloc_vreg();
                        out.push(MInst::AluRR {
                            op: AluOp::Imul,
                            dst: Reg::Virt(p1),
                            lhs: Reg::Virt(a_lo),
                            rhs: Reg::Virt(b_hi),
                            is_32: false,
                        });
                        let next = if a_hi_zero { dst_hi } else { self.alloc_vreg() };
                        out.push(MInst::AluRR {
                            op: AluOp::Add,
                            dst: Reg::Virt(next),
                            lhs: Reg::Virt(acc),
                            rhs: Reg::Virt(p1),
                            is_32: false,
                        });
                        acc = next;
                    }
                    if !a_hi_zero {
                        let p2 = self.alloc_vreg();
                        out.push(MInst::AluRR {
                            op: AluOp::Imul,
                            dst: Reg::Virt(p2),
                            lhs: Reg::Virt(a_hi),
                            rhs: Reg::Virt(b_lo),
                            is_32: false,
                        });
                        out.push(MInst::AluRR {
                            op: AluOp::Add,
                            dst: Reg::Virt(dst_hi),
                            lhs: Reg::Virt(acc),
                            rhs: Reg::Virt(p2),
                            is_32: false,
                        });
                    }
                }
            }
            BinaryOp::Div | BinaryOp::DivExact | BinaryOp::Rem => {
                let b_hi = self.vreg_hi_or_zero(rhs_id, out);
                self.has_calls = true;
                let sym = match (signed, op == BinaryOp::Rem) {
                    (false, false) => "__udivti3",
                    (false, true) => "__umodti3",
                    (true, false) => "__divti3",
                    (true, true) => "__modti3",
                };
                self.reg_hints.insert(dst, PReg::Rax);
                self.reg_hints.insert(dst_hi, PReg::Rdx);
                out.push(MInst::CallDirect {
                    symbol: sym.to_owned(),
                    args: vec![
                        Reg::Virt(a_lo),
                        Reg::Virt(a_hi),
                        Reg::Virt(b_lo),
                        Reg::Virt(b_hi),
                    ],
                    stack_args: Vec::new(),
                    ret: Some(Reg::Virt(dst)),
                    ret2: Some(Reg::Virt(dst_hi)),
                    xmm_args: Vec::new(),
                    xmm_rets: Vec::new(),
                    has_wide_vec_arg: false,
                    varargs_al: None,
                    preserve_most: false,
                    extra_rets: Vec::new(),
                });
            }
            BinaryOp::Shl | BinaryOp::ShlUnchecked => {
                if let Some(imm) = self.const_i32(rhs_id) {
                    let k = imm & 127;
                    if k == 0 {
                        out.push(MInst::Mov {
                            dst: Reg::Virt(dst),
                            src: Reg::Virt(a_lo),
                        });
                        out.push(MInst::Mov {
                            dst: Reg::Virt(dst_hi),
                            src: Reg::Virt(a_hi),
                        });
                    } else if k == 64 {
                        self.remat_consts.insert(dst, 0);
                        out.push(MInst::MovImm {
                            dst: Reg::Virt(dst),
                            imm: 0,
                        });
                        out.push(MInst::Mov {
                            dst: Reg::Virt(dst_hi),
                            src: Reg::Virt(a_lo),
                        });
                    } else if k > 64 {
                        self.remat_consts.insert(dst, 0);
                        out.push(MInst::MovImm {
                            dst: Reg::Virt(dst),
                            imm: 0,
                        });
                        out.push(MInst::AluRI {
                            op: AluOp::Shl,
                            dst: Reg::Virt(dst_hi),
                            lhs: Reg::Virt(a_lo),
                            imm: k - 64,
                            is_32: false,
                        });
                    } else {
                        out.push(MInst::AluRI {
                            op: AluOp::Shl,
                            dst: Reg::Virt(dst),
                            lhs: Reg::Virt(a_lo),
                            imm: k,
                            is_32: false,
                        });
                        // `(a_hi << k) | (a_lo >> (64 - k))` in ONE `shrdq $(64-k), a_hi, a_lo`!
                        out.push(MInst::ShrdImm {
                            dst: Reg::Virt(dst_hi),
                            lo: Reg::Virt(a_lo),
                            hi: Reg::Virt(a_hi),
                            imm: (64 - k) as u8,
                        });
                    }
                    return;
                }
                if hi_dead {
                    // Upper 64 bits are dead: `dst = (b_lo & 64 != 0) ? 0 : (a_lo << (b_lo & 63))`.
                    let lo_sm = self.alloc_vreg();
                    out.push(MInst::AluRR {
                        op: AluOp::Shl,
                        dst: Reg::Virt(lo_sm),
                        lhs: Reg::Virt(a_lo),
                        rhs: Reg::Virt(b_lo),
                        is_32: false,
                    });
                    let zero = self.alloc_vreg();
                    self.remat_consts.insert(zero, 0);
                    out.push(MInst::MovImm {
                        dst: Reg::Virt(zero),
                        imm: 0,
                    });
                    out.push(MInst::TestRI {
                        lhs: Reg::Virt(b_lo),
                        imm: 64,
                        is_32: true,
                    });
                    out.push(MInst::CMov {
                        dst: Reg::Virt(dst),
                        cc: CondCode::Ne,
                        src: Reg::Virt(zero),
                        fallback: Reg::Virt(lo_sm),
                        is_32: false,
                    });
                    return;
                }
                let amt = self.alloc_vreg();
                out.push(MInst::AluRI {
                    op: AluOp::And,
                    dst: Reg::Virt(amt),
                    lhs: Reg::Virt(b_lo),
                    imm: 127,
                    is_32: true,
                });
                let s = self.alloc_vreg();
                out.push(MInst::AluRI {
                    op: AluOp::And,
                    dst: Reg::Virt(s),
                    lhs: Reg::Virt(amt),
                    imm: 63,
                    is_32: true,
                });
                // Small shift (< 64): lo_sm = a_lo << s, hi_sm = (a_hi << s) | (s == 0 ? 0 : a_lo >> (64 - s))
                let lo_sm = self.alloc_vreg();
                out.push(MInst::AluRR {
                    op: AluOp::Shl,
                    dst: Reg::Virt(lo_sm),
                    lhs: Reg::Virt(a_lo),
                    rhs: Reg::Virt(s),
                    is_32: false,
                });
                let hi_part = self.alloc_vreg();
                out.push(MInst::AluRR {
                    op: AluOp::Shl,
                    dst: Reg::Virt(hi_part),
                    lhs: Reg::Virt(a_hi),
                    rhs: Reg::Virt(s),
                    is_32: false,
                });
                let c64 = self.alloc_vreg();
                self.remat_consts.insert(c64, 64);
                out.push(MInst::MovImm {
                    dst: Reg::Virt(c64),
                    imm: 64,
                });
                let rshift = self.alloc_vreg();
                out.push(MInst::AluRR {
                    op: AluOp::Sub,
                    dst: Reg::Virt(rshift),
                    lhs: Reg::Virt(c64),
                    rhs: Reg::Virt(s),
                    is_32: true,
                });
                let carry_raw = self.alloc_vreg();
                out.push(MInst::AluRR {
                    op: AluOp::Shr,
                    dst: Reg::Virt(carry_raw),
                    lhs: Reg::Virt(a_lo),
                    rhs: Reg::Virt(rshift),
                    is_32: false,
                });
                let zero = self.alloc_vreg();
                self.remat_consts.insert(zero, 0);
                out.push(MInst::MovImm {
                    dst: Reg::Virt(zero),
                    imm: 0,
                });
                let carry = self.alloc_vreg();
                out.push(MInst::CmpRI {
                    lhs: Reg::Virt(s),
                    imm: 0,
                    is_32: true,
                });
                out.push(MInst::CMov {
                    dst: Reg::Virt(carry),
                    cc: CondCode::E,
                    src: Reg::Virt(zero),
                    fallback: Reg::Virt(carry_raw),
                    is_32: false,
                });
                let hi_sm = self.alloc_vreg();
                out.push(MInst::AluRR {
                    op: AluOp::Or,
                    dst: Reg::Virt(hi_sm),
                    lhs: Reg::Virt(hi_part),
                    rhs: Reg::Virt(carry),
                    is_32: false,
                });
                // If amt >= 64: dst = 0, dst_hi = lo_sm; else dst = lo_sm, dst_hi = hi_sm
                out.push(MInst::TestRI {
                    lhs: Reg::Virt(amt),
                    imm: 64,
                    is_32: true,
                });
                out.push(MInst::CMov {
                    dst: Reg::Virt(dst),
                    cc: CondCode::Ne,
                    src: Reg::Virt(zero),
                    fallback: Reg::Virt(lo_sm),
                    is_32: false,
                });
                out.push(MInst::TestRI {
                    lhs: Reg::Virt(amt),
                    imm: 64,
                    is_32: true,
                });
                out.push(MInst::CMov {
                    dst: Reg::Virt(dst_hi),
                    cc: CondCode::Ne,
                    src: Reg::Virt(lo_sm),
                    fallback: Reg::Virt(hi_sm),
                    is_32: false,
                });
            }
            BinaryOp::Shr | BinaryOp::ShrUnchecked => {
                let r_op = if signed { AluOp::Sar } else { AluOp::Shr };
                if let Some(imm) = self.const_i32(rhs_id) {
                    let k = imm & 127;
                    if k == 0 {
                        out.push(MInst::Mov {
                            dst: Reg::Virt(dst),
                            src: Reg::Virt(a_lo),
                        });
                        if !hi_dead {
                            out.push(MInst::Mov {
                                dst: Reg::Virt(dst_hi),
                                src: Reg::Virt(a_hi),
                            });
                        }
                    } else if k == 64 {
                        // Ultra-hot `u128 >> 64` (`fastrand`, `itoa`, `ryu`): 1 move!
                        out.push(MInst::Mov {
                            dst: Reg::Virt(dst),
                            src: Reg::Virt(a_hi),
                        });
                        if !hi_dead {
                            if signed {
                                out.push(MInst::AluRI {
                                    op: AluOp::Sar,
                                    dst: Reg::Virt(dst_hi),
                                    lhs: Reg::Virt(a_hi),
                                    imm: 63,
                                    is_32: false,
                                });
                            } else {
                                self.remat_consts.insert(dst_hi, 0);
                                out.push(MInst::MovImm {
                                    dst: Reg::Virt(dst_hi),
                                    imm: 0,
                                });
                            }
                        }
                    } else if k > 64 {
                        out.push(MInst::AluRI {
                            op: r_op,
                            dst: Reg::Virt(dst),
                            lhs: Reg::Virt(a_hi),
                            imm: k - 64,
                            is_32: false,
                        });
                        if !hi_dead {
                            if signed {
                                out.push(MInst::AluRI {
                                    op: AluOp::Sar,
                                    dst: Reg::Virt(dst_hi),
                                    lhs: Reg::Virt(a_hi),
                                    imm: 63,
                                    is_32: false,
                                });
                            } else {
                                self.remat_consts.insert(dst_hi, 0);
                                out.push(MInst::MovImm {
                                    dst: Reg::Virt(dst_hi),
                                    imm: 0,
                                });
                            }
                        }
                    } else {
                        // `(a_lo >> k) | (a_hi << (64 - k))` in ONE `shrdq $k, a_hi, a_lo`!
                        out.push(MInst::ShrdImm {
                            dst: Reg::Virt(dst),
                            lo: Reg::Virt(a_lo),
                            hi: Reg::Virt(a_hi),
                            imm: k as u8,
                        });
                        if !hi_dead {
                            out.push(MInst::AluRI {
                                op: r_op,
                                dst: Reg::Virt(dst_hi),
                                lhs: Reg::Virt(a_hi),
                                imm: k,
                                is_32: false,
                            });
                        }
                    }
                    return;
                }
                if !kfrc_cfg_ir::PassEnv::get().is_disabled("x64_u128_shrd") {
                    // Hardware `shrdq %cl, a_hi, lo_sm` masks `%cl` by 63 and handles `s == 0`
                    // directly; `shr/sar %cl` masks `%cl` by 63; bit 6 (`test $64`) selects `>= 64`.
                    let lo_sm = self.alloc_vreg();
                    out.push(MInst::ShrdCl {
                        dst: Reg::Virt(lo_sm),
                        lo: Reg::Virt(a_lo),
                        hi: Reg::Virt(a_hi),
                        cnt: Reg::Virt(b_lo),
                    });
                    let hi_sm = self.alloc_vreg();
                    out.push(MInst::AluRR {
                        op: r_op,
                        dst: Reg::Virt(hi_sm),
                        lhs: Reg::Virt(a_hi),
                        rhs: Reg::Virt(b_lo),
                        is_32: false,
                    });
                    out.push(MInst::TestRI {
                        lhs: Reg::Virt(b_lo),
                        imm: 64,
                        is_32: true,
                    });
                    out.push(MInst::CMov {
                        dst: Reg::Virt(dst),
                        cc: CondCode::Ne,
                        src: Reg::Virt(hi_sm),
                        fallback: Reg::Virt(lo_sm),
                        is_32: false,
                    });
                    if !hi_dead {
                        let hi_lg = if signed {
                            let sg = self.alloc_vreg();
                            out.push(MInst::AluRI {
                                op: AluOp::Sar,
                                dst: Reg::Virt(sg),
                                lhs: Reg::Virt(a_hi),
                                imm: 63,
                                is_32: false,
                            });
                            sg
                        } else {
                            let z = self.alloc_vreg();
                            self.remat_consts.insert(z, 0);
                            out.push(MInst::MovImm {
                                dst: Reg::Virt(z),
                                imm: 0,
                            });
                            z
                        };
                        out.push(MInst::TestRI {
                            lhs: Reg::Virt(b_lo),
                            imm: 64,
                            is_32: true,
                        });
                        out.push(MInst::CMov {
                            dst: Reg::Virt(dst_hi),
                            cc: CondCode::Ne,
                            src: Reg::Virt(hi_lg),
                            fallback: Reg::Virt(hi_sm),
                            is_32: false,
                        });
                    }
                    return;
                }
                let amt = self.alloc_vreg();
                out.push(MInst::AluRI {
                    op: AluOp::And,
                    dst: Reg::Virt(amt),
                    lhs: Reg::Virt(b_lo),
                    imm: 127,
                    is_32: true,
                });
                let s = self.alloc_vreg();
                out.push(MInst::AluRI {
                    op: AluOp::And,
                    dst: Reg::Virt(s),
                    lhs: Reg::Virt(amt),
                    imm: 63,
                    is_32: true,
                });
                let hi_sm = self.alloc_vreg();
                out.push(MInst::AluRR {
                    op: r_op,
                    dst: Reg::Virt(hi_sm),
                    lhs: Reg::Virt(a_hi),
                    rhs: Reg::Virt(s),
                    is_32: false,
                });
                let lo_part = self.alloc_vreg();
                out.push(MInst::AluRR {
                    op: AluOp::Shr,
                    dst: Reg::Virt(lo_part),
                    lhs: Reg::Virt(a_lo),
                    rhs: Reg::Virt(s),
                    is_32: false,
                });
                let c64 = self.alloc_vreg();
                self.remat_consts.insert(c64, 64);
                out.push(MInst::MovImm {
                    dst: Reg::Virt(c64),
                    imm: 64,
                });
                let lshift = self.alloc_vreg();
                out.push(MInst::AluRR {
                    op: AluOp::Sub,
                    dst: Reg::Virt(lshift),
                    lhs: Reg::Virt(c64),
                    rhs: Reg::Virt(s),
                    is_32: true,
                });
                let carry_raw = self.alloc_vreg();
                out.push(MInst::AluRR {
                    op: AluOp::Shl,
                    dst: Reg::Virt(carry_raw),
                    lhs: Reg::Virt(a_hi),
                    rhs: Reg::Virt(lshift),
                    is_32: false,
                });
                let zero = self.alloc_vreg();
                self.remat_consts.insert(zero, 0);
                out.push(MInst::MovImm {
                    dst: Reg::Virt(zero),
                    imm: 0,
                });
                let carry = self.alloc_vreg();
                out.push(MInst::CmpRI {
                    lhs: Reg::Virt(s),
                    imm: 0,
                    is_32: true,
                });
                out.push(MInst::CMov {
                    dst: Reg::Virt(carry),
                    cc: CondCode::E,
                    src: Reg::Virt(zero),
                    fallback: Reg::Virt(carry_raw),
                    is_32: false,
                });
                let lo_sm = self.alloc_vreg();
                out.push(MInst::AluRR {
                    op: AluOp::Or,
                    dst: Reg::Virt(lo_sm),
                    lhs: Reg::Virt(lo_part),
                    rhs: Reg::Virt(carry),
                    is_32: false,
                });
                let hi_lg = if signed {
                    let sg = self.alloc_vreg();
                    out.push(MInst::AluRI {
                        op: AluOp::Sar,
                        dst: Reg::Virt(sg),
                        lhs: Reg::Virt(a_hi),
                        imm: 63,
                        is_32: false,
                    });
                    sg
                } else {
                    zero
                };
                out.push(MInst::TestRI {
                    lhs: Reg::Virt(amt),
                    imm: 64,
                    is_32: true,
                });
                out.push(MInst::CMov {
                    dst: Reg::Virt(dst),
                    cc: CondCode::Ne,
                    src: Reg::Virt(hi_sm),
                    fallback: Reg::Virt(lo_sm),
                    is_32: false,
                });
                out.push(MInst::TestRI {
                    lhs: Reg::Virt(amt),
                    imm: 64,
                    is_32: true,
                });
                out.push(MInst::CMov {
                    dst: Reg::Virt(dst_hi),
                    cc: CondCode::Ne,
                    src: Reg::Virt(hi_lg),
                    fallback: Reg::Virt(hi_sm),
                    is_32: false,
                });
            }
            _ => {}
        }
    }

    pub(super) fn lower_checked_binop(&mut self, v: ValueId, out: &mut Vec<MInst>) {
        let rec = self.func.inst(v);
        let op = decode_binop(rec.aux);
        let lhs_id = ValueId(rec.a);
        let rhs_id = ValueId(rec.b);
        let (bits, signed) = self
            .func
            .scalar_int_info(self.func.ty(lhs_id))
            .unwrap_or((64, rec.is_signed()));
        let lhs = self.vreg_of(lhs_id);
        let rhs = self.vreg_of(rhs_id);
        let dst = self.vreg_of(v);
        let ovf = self.val_to_vreg_hi[v.index()].unwrap_or_else(|| {
            let h = self.alloc_vreg();
            self.val_to_vreg_hi[v.index()] = Some(h);
            h
        });
        let a = if signed && bits < 64 {
            self.emit_sext_from_bits(lhs, bits, out)
        } else if !signed && bits < 64 {
            self.emit_mask_bits(lhs, bits, out)
        } else {
            lhs
        };
        let b = if signed && bits < 64 {
            self.emit_sext_from_bits(rhs, bits, out)
        } else if !signed && bits < 64 {
            self.emit_mask_bits(rhs, bits, out)
        } else {
            rhs
        };
        match op {
            BinaryOp::AddWithOverflow | BinaryOp::Add => {
                // Idiom #12: Hardware `CF`/`OF` flag fusion (`add + setc/seto`) for 32/64-bit!
                if !signed && bits == 64 {
                    // ADD r64, imm32 sign-extends. Keep shared large constants
                    // in registers rather than duplicating four literal bytes.
                    let immediate = |v| self.const_i32(v).filter(|&n| {
                        i8::try_from(n).is_ok() || self.func.inst(v).uses <= 1
                    });
                    if let Some((lhs, imm)) = immediate(rhs_id).map(|k| (a, k))
                        .or_else(|| immediate(lhs_id).map(|k| (b, k)))
                        && !kfrc_cfg_ir::PassEnv::get().is_disabled("x64_carry_imm")
                    {
                        out.push(MInst::AddCarryImm {
                            dst: Reg::Virt(dst),
                            lhs: Reg::Virt(lhs),
                            imm,
                        });
                    } else {
                        out.push(MInst::AddCarry {
                            dst_lo: Reg::Virt(dst),
                            carry: None,
                            lhs: Reg::Virt(a),
                            rhs: Reg::Virt(b),
                        });
                    }
                    out.push(MInst::SetCc { dst: Reg::Virt(ovf), cc: CondCode::B });
                } else if !signed && bits == 32 {
                    out.push(MInst::AluOverflow {
                        is_sub: false,
                        signed: false,
                        is_32: bits == 32,
                        dst: Reg::Virt(dst),
                        ovf: Reg::Virt(ovf),
                        lhs: Reg::Virt(a),
                        rhs: Reg::Virt(b),
                    });
                } else if signed && bits == 64 {
                    out.push(MInst::AluOverflow {
                        is_sub: false,
                        signed: true,
                        is_32: false,
                        dst: Reg::Virt(dst),
                        ovf: Reg::Virt(ovf),
                        lhs: Reg::Virt(a),
                        rhs: Reg::Virt(b),
                    });
                } else if signed && bits == 32 {
                    let raw = self.alloc_vreg();
                    out.push(MInst::AluOverflow {
                        is_sub: false,
                        signed: true,
                        is_32: true,
                        dst: Reg::Virt(raw),
                        ovf: Reg::Virt(ovf),
                        lhs: Reg::Virt(a),
                        rhs: Reg::Virt(b),
                    });
                    let res = self.emit_sext_from_bits(raw, 32, out);
                    out.push(MInst::Mov {
                        dst: Reg::Virt(dst),
                        src: Reg::Virt(res),
                    });
                } else {
                    let raw = self.alloc_vreg();
                    out.push(MInst::AluRR {
                        op: AluOp::Add,
                        dst: Reg::Virt(raw),
                        lhs: Reg::Virt(a),
                        rhs: Reg::Virt(b),
                        is_32: false,
                    });
                    if !signed {
                        let res = self.emit_mask_bits(raw, bits, out);
                        out.push(MInst::Mov {
                            dst: Reg::Virt(dst),
                            src: Reg::Virt(res),
                        });
                        out.push(MInst::CmpRR {
                            lhs: Reg::Virt(res),
                            rhs: Reg::Virt(a),
                            is_32: false,
                        });
                        out.push(MInst::SetCc {
                            dst: Reg::Virt(ovf),
                            cc: CondCode::B,
                        });
                    } else {
                        let res = self.emit_sext_from_bits(raw, bits, out);
                        out.push(MInst::Mov {
                            dst: Reg::Virt(dst),
                            src: Reg::Virt(res),
                        });
                        out.push(MInst::CmpRR {
                            lhs: Reg::Virt(res),
                            rhs: Reg::Virt(raw),
                            is_32: false,
                        });
                        out.push(MInst::SetCc {
                            dst: Reg::Virt(ovf),
                            cc: CondCode::Ne,
                        });
                    }
                }
            }
            BinaryOp::SubWithOverflow | BinaryOp::Sub => {
                // Idiom #12: Hardware `CF`/`OF` flag fusion (`sub + setc/seto`) for 32/64-bit!
                if !signed && matches!(bits, 32 | 64) {
                    out.push(MInst::AluOverflow {
                        is_sub: true,
                        signed: false,
                        is_32: bits == 32,
                        dst: Reg::Virt(dst),
                        ovf: Reg::Virt(ovf),
                        lhs: Reg::Virt(a),
                        rhs: Reg::Virt(b),
                    });
                } else if signed && bits == 64 {
                    out.push(MInst::AluOverflow {
                        is_sub: true,
                        signed: true,
                        is_32: false,
                        dst: Reg::Virt(dst),
                        ovf: Reg::Virt(ovf),
                        lhs: Reg::Virt(a),
                        rhs: Reg::Virt(b),
                    });
                } else if signed && bits == 32 {
                    let raw = self.alloc_vreg();
                    out.push(MInst::AluOverflow {
                        is_sub: true,
                        signed: true,
                        is_32: true,
                        dst: Reg::Virt(raw),
                        ovf: Reg::Virt(ovf),
                        lhs: Reg::Virt(a),
                        rhs: Reg::Virt(b),
                    });
                    let res = self.emit_sext_from_bits(raw, 32, out);
                    out.push(MInst::Mov {
                        dst: Reg::Virt(dst),
                        src: Reg::Virt(res),
                    });
                } else {
                    let raw = self.alloc_vreg();
                    out.push(MInst::AluRR {
                        op: AluOp::Sub,
                        dst: Reg::Virt(raw),
                        lhs: Reg::Virt(a),
                        rhs: Reg::Virt(b),
                        is_32: false,
                    });
                    if !signed {
                        let res = self.emit_mask_bits(raw, bits, out);
                        out.push(MInst::Mov {
                            dst: Reg::Virt(dst),
                            src: Reg::Virt(res),
                        });
                        out.push(MInst::CmpRR {
                            lhs: Reg::Virt(a),
                            rhs: Reg::Virt(b),
                            is_32: false,
                        });
                        out.push(MInst::SetCc {
                            dst: Reg::Virt(ovf),
                            cc: CondCode::B,
                        });
                    } else {
                        let res = self.emit_sext_from_bits(raw, bits, out);
                        out.push(MInst::Mov {
                            dst: Reg::Virt(dst),
                            src: Reg::Virt(res),
                        });
                        out.push(MInst::CmpRR {
                            lhs: Reg::Virt(res),
                            rhs: Reg::Virt(raw),
                            is_32: false,
                        });
                        out.push(MInst::SetCc {
                            dst: Reg::Virt(ovf),
                            cc: CondCode::Ne,
                        });
                    }
                }
            }
            _ => {
                // MulWithOverflow
                if bits < 64 {
                    let raw = self.alloc_vreg();
                    out.push(MInst::AluRR {
                        op: AluOp::Imul,
                        dst: Reg::Virt(raw),
                        lhs: Reg::Virt(a),
                        rhs: Reg::Virt(b),
                        is_32: false,
                    });
                    let res = if signed {
                        self.emit_sext_from_bits(raw, bits, out)
                    } else {
                        self.emit_mask_bits(raw, bits, out)
                    };
                    out.push(MInst::Mov {
                        dst: Reg::Virt(dst),
                        src: Reg::Virt(res),
                    });
                    out.push(MInst::CmpRR {
                        lhs: Reg::Virt(res),
                        rhs: Reg::Virt(raw),
                        is_32: false,
                    });
                    out.push(MInst::SetCc {
                        dst: Reg::Virt(ovf),
                        cc: CondCode::Ne,
                    });
                } else {
                    // Single hardware `mul`/`imul` producing both `dst` (`rax`) and `hi` (`rdx`)!
                    let hi = self.alloc_vreg();
                    out.push(MInst::MulWide {
                        dst_lo: Reg::Virt(dst),
                        dst_hi: Reg::Virt(hi),
                        lhs: Reg::Virt(a),
                        rhs: Reg::Virt(b),
                        signed,
                    });
                    if signed {
                        let sign_ext = self.alloc_vreg();
                        out.push(MInst::AluRI {
                            op: AluOp::Sar,
                            dst: Reg::Virt(sign_ext),
                            lhs: Reg::Virt(dst),
                            imm: 63,
                            is_32: false,
                        });
                        out.push(MInst::CmpRR {
                            lhs: Reg::Virt(hi),
                            rhs: Reg::Virt(sign_ext),
                            is_32: false,
                        });
                        out.push(MInst::SetCc {
                            dst: Reg::Virt(ovf),
                            cc: CondCode::Ne,
                        });
                    } else {
                        // Unsigned MUL sets CF iff its high word is nonzero.
                        out.push(MInst::SetCc { dst: Reg::Virt(ovf), cc: CondCode::B });
                    }
                }
            }
        }
    }

    pub(super) fn lower_int_intrinsic(&mut self, v: ValueId, out: &mut Vec<MInst>) {
        let rec = self.func.inst(v);
        let intr = self.func.intrinsics[rec.aux as usize].clone();
        let ops = self.func.extra_slice(rec.a, rec.b).to_vec();
        let dst = self.vreg_of(v);
        let op0 = ValueId(ops[0]);
        let op0_ty = self.func.ty(op0);
        let is_128 = self.is_128_int(op0_ty).is_some();
        let (bits, signed) = self
            .func
            .scalar_int_info(op0_ty)
            .unwrap_or((if is_128 { 128 } else { 64 }, false));

        match intr {
            IntegerIntrinsic::BitCount { kind, zero_poison } => {
                if is_128 {
                    let lo = self.vreg_of(op0);
                    let hi = self.vreg_hi_or_zero(op0, out);
                    match kind {
                        BitCountKind::Ones => {
                            let c0 = self.alloc_vreg();
                            let c1 = self.alloc_vreg();
                            out.push(MInst::BitOp {
                                kind: BitCountKind::Ones,
                                bits: 64,
                                dst: Reg::Virt(c0),
                                src: Reg::Virt(lo),
                                nonzero: false,
                            });
                            out.push(MInst::BitOp {
                                kind: BitCountKind::Ones,
                                bits: 64,
                                dst: Reg::Virt(c1),
                                src: Reg::Virt(hi),
                                nonzero: false,
                            });
                            out.push(MInst::AluRR {
                                op: AluOp::Add,
                                dst: Reg::Virt(dst),
                                lhs: Reg::Virt(c0),
                                rhs: Reg::Virt(c1),
                                is_32: true,
                            });
                        }
                        BitCountKind::LeadingZeros => {
                            let lz_hi = self.alloc_vreg();
                            let lz_lo = self.alloc_vreg();
                            let lz_lo_plus = self.alloc_vreg();
                            out.push(MInst::BitOp {
                                kind: BitCountKind::LeadingZeros,
                                bits: 64,
                                dst: Reg::Virt(lz_hi),
                                src: Reg::Virt(hi),
                                nonzero: false,
                            });
                            out.push(MInst::BitOp {
                                kind: BitCountKind::LeadingZeros,
                                bits: 64,
                                dst: Reg::Virt(lz_lo),
                                src: Reg::Virt(lo),
                                nonzero: false,
                            });
                            out.push(MInst::AluRI {
                                op: AluOp::Add,
                                dst: Reg::Virt(lz_lo_plus),
                                lhs: Reg::Virt(lz_lo),
                                imm: 64,
                                is_32: true,
                            });
                            out.push(MInst::CmpRI {
                                lhs: Reg::Virt(hi),
                                imm: 0,
                                is_32: false,
                            });
                            out.push(MInst::CMov {
                                dst: Reg::Virt(dst),
                                cc: CondCode::E,
                                src: Reg::Virt(lz_lo_plus),
                                fallback: Reg::Virt(lz_hi),
                                is_32: true,
                            });
                        }
                        BitCountKind::TrailingZeros => {
                            let tz_lo = self.alloc_vreg();
                            let tz_hi = self.alloc_vreg();
                            let tz_hi_plus = self.alloc_vreg();
                            out.push(MInst::BitOp {
                                kind: BitCountKind::TrailingZeros,
                                bits: 64,
                                dst: Reg::Virt(tz_lo),
                                src: Reg::Virt(lo),
                                nonzero: false,
                            });
                            out.push(MInst::BitOp {
                                kind: BitCountKind::TrailingZeros,
                                bits: 64,
                                dst: Reg::Virt(tz_hi),
                                src: Reg::Virt(hi),
                                nonzero: false,
                            });
                            out.push(MInst::AluRI {
                                op: AluOp::Add,
                                dst: Reg::Virt(tz_hi_plus),
                                lhs: Reg::Virt(tz_hi),
                                imm: 64,
                                is_32: true,
                            });
                            out.push(MInst::CmpRI {
                                lhs: Reg::Virt(lo),
                                imm: 0,
                                is_32: false,
                            });
                            out.push(MInst::CMov {
                                dst: Reg::Virt(dst),
                                cc: CondCode::E,
                                src: Reg::Virt(tz_hi_plus),
                                fallback: Reg::Virt(tz_lo),
                                is_32: true,
                            });
                        }
                    }
                } else {
                    let s = self.vreg_of(op0);
                    let is_nz = zero_poison
                        || match self.func.fact(op0) {
                            ValueFact::NonNull => true,
                            ValueFact::Const(c) => c != 0,
                            ValueFact::UnsignedRange { min, .. } => min >= 1,
                            _ => false,
                        };
                    out.push(MInst::BitOp {
                        kind,
                        bits,
                        dst: Reg::Virt(dst),
                        src: Reg::Virt(s),
                        nonzero: is_nz,
                    });
                }
            }
            IntegerIntrinsic::ByteSwap => {
                if is_128 {
                    let lo = self.vreg_of(op0);
                    let hi = self.vreg_hi_or_zero(op0, out);
                    let d_hi = self.val_to_vreg_hi[v.index()].unwrap_or_else(|| {
                        let h = self.alloc_vreg();
                        self.val_to_vreg_hi[v.index()] = Some(h);
                        h
                    });
                    out.push(MInst::Bswap {
                        bits: 64,
                        dst: Reg::Virt(dst),
                        src: Reg::Virt(hi),
                    });
                    out.push(MInst::Bswap {
                        bits: 64,
                        dst: Reg::Virt(d_hi),
                        src: Reg::Virt(lo),
                    });
                } else {
                    let s = self.vreg_of(op0);
                    out.push(MInst::Bswap {
                        bits,
                        dst: Reg::Virt(dst),
                        src: Reg::Virt(s),
                    });
                }
            }
            IntegerIntrinsic::BitReverse => {
                // Reverse bits via bswap + 3 SWAR nibble/2-bit/1-bit swaps.
                let rev64 = |this: &mut Self, x: VReg, w: u8, out: &mut Vec<MInst>| -> VReg {
                    let bsw = this.alloc_vreg();
                    out.push(MInst::Bswap {
                        bits: w,
                        dst: Reg::Virt(bsw),
                        src: Reg::Virt(x),
                    });
                    let mut cur = bsw;
                    for (shift, mask) in [
                        (4i32, 0x0F0F_0F0F_0F0F_0F0Fu64 as i64),
                        (2, 0x3333_3333_3333_3333u64 as i64),
                        (1, 0x5555_5555_5555_5555u64 as i64),
                    ] {
                        let m = this.alloc_vreg();
                        this.remat_consts.insert(m, mask);
                        out.push(MInst::MovImm {
                            dst: Reg::Virt(m),
                            imm: mask,
                        });
                        let p1 = this.alloc_vreg();
                        let p1s = this.alloc_vreg();
                        let p2 = this.alloc_vreg();
                        let p2s = this.alloc_vreg();
                        let nxt = this.alloc_vreg();
                        out.push(MInst::AluRR {
                            op: AluOp::And,
                            dst: Reg::Virt(p1),
                            lhs: Reg::Virt(cur),
                            rhs: Reg::Virt(m),
                            is_32: false,
                        });
                        out.push(MInst::AluRI {
                            op: AluOp::Shl,
                            dst: Reg::Virt(p1s),
                            lhs: Reg::Virt(p1),
                            imm: shift,
                            is_32: false,
                        });
                        out.push(MInst::AluRI {
                            op: AluOp::Shr,
                            dst: Reg::Virt(p2s),
                            lhs: Reg::Virt(cur),
                            imm: shift,
                            is_32: false,
                        });
                        out.push(MInst::AluRR {
                            op: AluOp::And,
                            dst: Reg::Virt(p2),
                            lhs: Reg::Virt(p2s),
                            rhs: Reg::Virt(m),
                            is_32: false,
                        });
                        out.push(MInst::AluRR {
                            op: AluOp::Or,
                            dst: Reg::Virt(nxt),
                            lhs: Reg::Virt(p1s),
                            rhs: Reg::Virt(p2),
                            is_32: false,
                        });
                        cur = nxt;
                    }
                    this.emit_mask_bits(cur, w, out)
                };
                if is_128 {
                    let lo = self.vreg_of(op0);
                    let hi = self.vreg_hi_or_zero(op0, out);
                    let d_hi = self.val_to_vreg_hi[v.index()].unwrap_or_else(|| {
                        let h = self.alloc_vreg();
                        self.val_to_vreg_hi[v.index()] = Some(h);
                        h
                    });
                    let r_hi = rev64(self, hi, 64, out);
                    let r_lo = rev64(self, lo, 64, out);
                    out.push(MInst::Mov {
                        dst: Reg::Virt(dst),
                        src: Reg::Virt(r_hi),
                    });
                    out.push(MInst::Mov {
                        dst: Reg::Virt(d_hi),
                        src: Reg::Virt(r_lo),
                    });
                } else {
                    let s = self.vreg_of(op0);
                    let r = rev64(self, s, bits, out);
                    out.push(MInst::Mov {
                        dst: Reg::Virt(dst),
                        src: Reg::Virt(r),
                    });
                }
            }
            IntegerIntrinsic::FunnelShift { direction, .. } => {
                // Idiom #17: Single-instruction hardware `rol`/`ror` for 8/16/32/64-bit rotations
                // (`FunnelShift(x, x, amt)` — 10x smaller & faster than 11-inst fallback!).
                let op1 = ValueId(ops[1]);
                let a_raw = self.vreg_of(op0);
                let b_raw = self.vreg_of(op1);
                if op0 == op1 && matches!(bits, 8 | 16 | 32 | 64) {
                    let left = matches!(direction, FunnelDirection::Left);
                    if let Some(amt_c) = self.const_i32(ValueId(ops[2])) {
                        let s = ((amt_c as u32) & (u32::from(bits) - 1)) as u8;
                        if s == 0 {
                            let res = self.emit_mask_bits(a_raw, bits, out);
                            out.push(MInst::Mov {
                                dst: Reg::Virt(dst),
                                src: Reg::Virt(res),
                            });
                        } else {
                            out.push(MInst::RotateImm {
                                dst: Reg::Virt(dst),
                                src: Reg::Virt(a_raw),
                                imm: s,
                                left,
                                bits,
                            });
                        }
                    } else {
                        let cnt = self.vreg_of(ValueId(ops[2]));
                        out.push(MInst::RotateCl {
                            dst: Reg::Virt(dst),
                            src: Reg::Virt(a_raw),
                            cnt: Reg::Virt(cnt),
                            left,
                            bits,
                        });
                    }
                    return;
                }
                // FunnelShift(hi_a, lo_b, amt): Left => (a << s) | (b >> (w - s)); Right => (b >> s) | (a << (w - s))
                if bits == 64
                    && let Some(amt_c) = self.const_i32(ValueId(ops[2]))
                {
                    let s = (amt_c & 63) as u8;
                    if s == 0 {
                        let src = match direction {
                            FunnelDirection::Left => a_raw,
                            FunnelDirection::Right => b_raw,
                        };
                        out.push(MInst::Mov {
                            dst: Reg::Virt(dst),
                            src: Reg::Virt(src),
                        });
                    } else {
                        let imm = match direction {
                            FunnelDirection::Right => s,
                            FunnelDirection::Left => 64 - s,
                        };
                        out.push(MInst::ShrdImm {
                            dst: Reg::Virt(dst),
                            lo: Reg::Virt(b_raw),
                            hi: Reg::Virt(a_raw),
                            imm,
                        });
                    }
                    return;
                }
                let a = self.emit_mask_bits(a_raw, bits, out);
                let b = self.emit_mask_bits(b_raw, bits, out);
                let raw_amt = self.vreg_of(ValueId(ops[2]));
                let s = self.alloc_vreg();
                out.push(MInst::AluRI {
                    op: AluOp::And,
                    dst: Reg::Virt(s),
                    lhs: Reg::Virt(raw_amt),
                    imm: (bits as i32) - 1,
                    is_32: true,
                });
                let cw = self.alloc_vreg();
                self.remat_consts.insert(cw, bits as i64);
                out.push(MInst::MovImm {
                    dst: Reg::Virt(cw),
                    imm: bits as i64,
                });
                let inv_s = self.alloc_vreg();
                out.push(MInst::AluRR {
                    op: AluOp::Sub,
                    dst: Reg::Virt(inv_s),
                    lhs: Reg::Virt(cw),
                    rhs: Reg::Virt(s),
                    is_32: true,
                });
                let (p1, p2, zero_case) = match direction {
                    FunnelDirection::Left => {
                        let l = self.alloc_vreg();
                        out.push(MInst::AluRR {
                            op: AluOp::Shl,
                            dst: Reg::Virt(l),
                            lhs: Reg::Virt(a),
                            rhs: Reg::Virt(s),
                            is_32: false,
                        });
                        let r = self.alloc_vreg();
                        out.push(MInst::AluRR {
                            op: AluOp::Shr,
                            dst: Reg::Virt(r),
                            lhs: Reg::Virt(b),
                            rhs: Reg::Virt(inv_s),
                            is_32: false,
                        });
                        (l, r, a)
                    }
                    FunnelDirection::Right => {
                        let r = self.alloc_vreg();
                        out.push(MInst::AluRR {
                            op: AluOp::Shr,
                            dst: Reg::Virt(r),
                            lhs: Reg::Virt(b),
                            rhs: Reg::Virt(s),
                            is_32: false,
                        });
                        let l = self.alloc_vreg();
                        out.push(MInst::AluRR {
                            op: AluOp::Shl,
                            dst: Reg::Virt(l),
                            lhs: Reg::Virt(a),
                            rhs: Reg::Virt(inv_s),
                            is_32: false,
                        });
                        (l, r, b)
                    }
                };
                let combined = self.alloc_vreg();
                out.push(MInst::AluRR {
                    op: AluOp::Or,
                    dst: Reg::Virt(combined),
                    lhs: Reg::Virt(p1),
                    rhs: Reg::Virt(p2),
                    is_32: false,
                });
                let masked = self.emit_mask_bits(combined, bits, out);
                out.push(MInst::CmpRI {
                    lhs: Reg::Virt(s),
                    imm: 0,
                    is_32: true,
                });
                out.push(MInst::CMov {
                    dst: Reg::Virt(dst),
                    cc: CondCode::E,
                    src: Reg::Virt(zero_case),
                    fallback: Reg::Virt(masked),
                    is_32: false,
                });
            }
            IntegerIntrinsic::SaturatingAdd | IntegerIntrinsic::SaturatingSub => {
                let is_add = matches!(intr, IntegerIntrinsic::SaturatingAdd);
                let a_raw = self.vreg_of(op0);
                let b_raw = self.vreg_of(ValueId(ops[1]));
                let a = if signed && bits < 64 {
                    self.emit_sext_from_bits(a_raw, bits, out)
                } else {
                    self.emit_mask_bits(a_raw, bits, out)
                };
                let b = if signed && bits < 64 {
                    self.emit_sext_from_bits(b_raw, bits, out)
                } else {
                    self.emit_mask_bits(b_raw, bits, out)
                };
                let raw = self.alloc_vreg();
                out.push(MInst::AluRR {
                    op: if is_add { AluOp::Add } else { AluOp::Sub },
                    dst: Reg::Virt(raw),
                    lhs: Reg::Virt(a),
                    rhs: Reg::Virt(b),
                    is_32: false,
                });
                if !signed {
                    let res = self.emit_mask_bits(raw, bits, out);
                    let sat_val = self.alloc_vreg();
                    let sat_imm: i64 = if is_add {
                        if bits >= 64 {
                            -1i64
                        } else {
                            ((1u64 << bits) - 1) as i64
                        }
                    } else {
                        0
                    };
                    self.remat_consts.insert(sat_val, sat_imm);
                    out.push(MInst::MovImm {
                        dst: Reg::Virt(sat_val),
                        imm: sat_imm,
                    });
                    if is_add {
                        out.push(MInst::CmpRR {
                            lhs: Reg::Virt(res),
                            rhs: Reg::Virt(a),
                            is_32: false,
                        });
                    } else {
                        out.push(MInst::CmpRR {
                            lhs: Reg::Virt(a),
                            rhs: Reg::Virt(b),
                            is_32: false,
                        });
                    }
                    out.push(MInst::CMov {
                        dst: Reg::Virt(dst),
                        cc: CondCode::B,
                        src: Reg::Virt(sat_val),
                        fallback: Reg::Virt(res),
                        is_32: false,
                    });
                } else {
                    let smin: i64 = -1i64 << (bits - 1);
                    let smax: i64 = ((1u64 << (bits - 1)) - 1) as i64;
                    let vmin = self.alloc_vreg();
                    let vmax = self.alloc_vreg();
                    self.remat_consts.insert(vmin, smin);
                    self.remat_consts.insert(vmax, smax);
                    out.push(MInst::MovImm {
                        dst: Reg::Virt(vmin),
                        imm: smin,
                    });
                    out.push(MInst::MovImm {
                        dst: Reg::Virt(vmax),
                        imm: smax,
                    });
                    let sat_target = self.alloc_vreg();
                    out.push(MInst::CmpRI {
                        lhs: Reg::Virt(a),
                        imm: 0,
                        is_32: false,
                    });
                    out.push(MInst::CMov {
                        dst: Reg::Virt(sat_target),
                        cc: CondCode::L,
                        src: Reg::Virt(vmin),
                        fallback: Reg::Virt(vmax),
                        is_32: false,
                    });
                    if bits < 64 {
                        let res = self.emit_sext_from_bits(raw, bits, out);
                        out.push(MInst::CmpRR {
                            lhs: Reg::Virt(res),
                            rhs: Reg::Virt(raw),
                            is_32: false,
                        });
                        out.push(MInst::CMov {
                            dst: Reg::Virt(dst),
                            cc: CondCode::Ne,
                            src: Reg::Virt(sat_target),
                            fallback: Reg::Virt(res),
                            is_32: false,
                        });
                    } else {
                        let x1 = self.alloc_vreg();
                        let x2 = self.alloc_vreg();
                        let ov = self.alloc_vreg();
                        if is_add {
                            out.push(MInst::AluRR {
                                op: AluOp::Xor,
                                dst: Reg::Virt(x1),
                                lhs: Reg::Virt(a),
                                rhs: Reg::Virt(raw),
                                is_32: false,
                            });
                            out.push(MInst::AluRR {
                                op: AluOp::Xor,
                                dst: Reg::Virt(x2),
                                lhs: Reg::Virt(b),
                                rhs: Reg::Virt(raw),
                                is_32: false,
                            });
                        } else {
                            out.push(MInst::AluRR {
                                op: AluOp::Xor,
                                dst: Reg::Virt(x1),
                                lhs: Reg::Virt(a),
                                rhs: Reg::Virt(b),
                                is_32: false,
                            });
                            out.push(MInst::AluRR {
                                op: AluOp::Xor,
                                dst: Reg::Virt(x2),
                                lhs: Reg::Virt(a),
                                rhs: Reg::Virt(raw),
                                is_32: false,
                            });
                        }
                        out.push(MInst::AluRR {
                            op: AluOp::And,
                            dst: Reg::Virt(ov),
                            lhs: Reg::Virt(x1),
                            rhs: Reg::Virt(x2),
                            is_32: false,
                        });
                        out.push(MInst::CmpRI {
                            lhs: Reg::Virt(ov),
                            imm: 0,
                            is_32: false,
                        });
                        out.push(MInst::CMov {
                            dst: Reg::Virt(dst),
                            cc: CondCode::L,
                            src: Reg::Virt(sat_target),
                            fallback: Reg::Virt(raw),
                            is_32: false,
                        });
                    }
                }
            }
        }
    }

}
