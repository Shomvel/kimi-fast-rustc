//! Replace dense switches whose only effect is selecting constant values.
//! The extra default row makes the indexed load safe for any selector.
use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Destination {
    Return,
    Join(BlockId),
}

impl IselCtx<'_> {
    fn scalar_literal(&self, v: ValueId) -> Option<u64> {
        let r = self.func.inst(v);
        if r.op != Opcode::Const || self.func.scalar_int_info(self.func.ty(v))?.0 > 64 {
            return None;
        }
        match self.func.consts[r.aux as usize] {
            ConstData::Scalar(c) => Some(c as u64),
            _ => None,
        }
    }

    fn constant_edge(&self, t: JumpTarget) -> Option<(Destination, Vec<u64>)> {
        let args = self.func.edge_arg_slice(t.args);
        if args.is_empty() || args.len() > 4 {
            return None;
        }
        Some((
            Destination::Join(t.block),
            args.iter()
                .map(|&v| self.scalar_literal(v))
                .collect::<Option<_>>()?,
        ))
    }

    fn constant_arm(&self, t: JumpTarget) -> Option<(Destination, Vec<u64>)> {
        if !t.args.is_empty() {
            return self.constant_edge(t);
        }
        let b = &self.func.blocks[t.block.index()];
        // Bypassing a trampoline must not delete an SSA definition used by a
        // downstream block independently of its arguments.
        if !b.params.is_empty() || b.insts.len() > 4 {
            return None;
        }
        let safe = |used: &[ValueId]| {
            b.insts.iter().all(|&v| {
                let r = self.func.inst(v);
                r.is_dead()
                    || r.op == Opcode::Const
                        && !r.is_pinned()
                        && used.iter().filter(|&&a| a == v).count() == usize::from(r.uses)
            })
        };
        match b.term {
            Terminator::Goto(edge) if safe(self.func.edge_arg_slice(edge.args)) => {
                self.constant_edge(edge)
            }
            Terminator::Return(Some(v))
                if safe(&[v])
                    && self.wide_sret_slot.is_none()
                    && matches!(
                        self.func.abi.ret,
                        PassMode::Direct
                            | PassMode::DirectScalar(ScalarAbi {
                                is_float: false,
                                ..
                            })
                    ) =>
            {
                Some((Destination::Return, vec![self.scalar_literal(v)?]))
            }
            _ => None,
        }
    }

    pub(super) fn try_value_switch(
        &mut self,
        dv: Reg,
        is_32: bool,
        cases: &[(u64, JumpTarget)],
        default: JumpTarget,
        out: &mut Vec<MInst>,
    ) -> bool {
        if cases.len() < 4 || cases.len() > 256 {
            return false;
        }
        let lo = cases.iter().map(|c| c.0).min().unwrap();
        let hi = cases.iter().map(|c| c.0).max().unwrap();
        let span = hi - lo;
        let Ok(offset) = i32::try_from(lo as i64) else {
            return false;
        };
        if span >= 256 || span >= cases.len() as u64 * 3 {
            return false;
        }
        let Some((dest, fallback)) = self.constant_arm(default) else {
            return false;
        };
        let count = span as usize + 1;
        let mut columns: Vec<_> = fallback.iter().map(|&v| vec![v; count + 1]).collect();
        for &(key, t) in cases {
            let Some((d, row)) = self.constant_arm(t) else {
                return false;
            };
            if d != dest || row.len() != columns.len() {
                return false;
            }
            for (col, v) in columns.iter_mut().zip(row) {
                col[(key - lo) as usize] = v;
            }
        }

        let index = self.switch_offset(dv, offset, is_32, true, out);
        let sentinel = Reg::Virt(self.alloc_vreg());
        let bounded = Reg::Virt(self.alloc_vreg());
        out.push(MInst::MovImm {
            dst: sentinel,
            imm: count as i64,
        });
        out.push(MInst::CmpRI {
            lhs: index,
            imm: span as i32,
            is_32,
        });
        out.push(MInst::CMov {
            dst: bounded,
            cc: CondCode::Be,
            src: index,
            fallback: sentinel,
            is_32: false,
        });
        let mut results = Vec::new();
        for col in columns {
            let dst = Reg::Virt(self.alloc_vreg());
            if col.iter().all(|v| *v == col[0]) {
                out.push(MInst::MovImm {
                    dst,
                    imm: col[0] as i64,
                });
            } else if col.len() <= 64 && col.iter().all(|&v| v <= 1) {
                let bits = col
                    .iter()
                    .enumerate()
                    .fold(0u64, |mask, (i, &v)| mask | (v << i));
                let mask = Reg::Virt(self.alloc_vreg());
                out.push(MInst::MovImm {
                    dst: mask,
                    imm: bits as i64,
                });
                out.push(MInst::Bt {
                    lhs: mask,
                    rhs: bounded,
                    is_32: false,
                });
                out.push(MInst::SetCc {
                    dst,
                    cc: CondCode::B,
                });
            } else {
                let (bytes, signed) = table_format(&col);
                let data = col
                    .iter()
                    .flat_map(|v| v.to_le_bytes().into_iter().take(usize::from(bytes)))
                    .collect();
                let base = Reg::Virt(self.alloc_vreg());
                out.push(MInst::LeaTable {
                    dst: base,
                    align: bytes,
                    data,
                });
                let mem = MemOp {
                    base,
                    index: Some((bounded, bytes)),
                    disp: 0,
                };
                out.push(if signed {
                    MInst::LoadSx {
                        dst,
                        mem,
                        src_bytes: bytes,
                    }
                } else {
                    MInst::Load { dst, mem, bytes }
                });
            }
            results.push(dst);
        }
        match dest {
            Destination::Join(b) => {
                let copies = results
                    .into_iter()
                    .enumerate()
                    .map(|(i, src)| {
                        let param = self.func.blocks[b.index()].params[i];
                        (Reg::Virt(self.vreg_of(param)), src)
                    })
                    .collect();
                out.push(MInst::ParallelCopy(copies));
                out.push(MInst::Jmp { target: b.0 });
            }
            Destination::Return => {
                out.push(MInst::ParallelCopy(vec![(
                    Reg::Phys(PReg::Rax),
                    results[0],
                )]));
                out.push(MInst::Ret {
                    ret_regs: vec![PReg::Rax],
                    ret_xmms: vec![],
                });
            }
        }
        true
    }
}

fn table_format(col: &[u64]) -> (u8, bool) {
    for bytes in [1, 2, 4] {
        let shift = 64 - bytes * 8;
        if col.iter().all(|&v| (v << shift) >> shift == v) {
            return (bytes, false);
        }
        if col
            .iter()
            .all(|&v| (((v << shift) as i64) >> shift) as u64 == v)
        {
            return (bytes, true);
        }
    }
    (8, false)
}
