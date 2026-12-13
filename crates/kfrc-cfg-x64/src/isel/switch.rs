//! Dispatch on the unsigned bit pattern of a scalar. Canonicalize each edge
//! before grouping keys: block arguments are part of an edge's identity.
use super::*;
use kfrc_cfg_ir::ir::BlockData;

#[derive(Clone, Copy)]
struct Range {
    lo: u64,
    hi: u64,
    dest: u32,
}

impl IselCtx<'_> {
    pub(super) fn lower_switch(
        &mut self,
        discr: ValueId,
        cases: &[(u64, JumpTarget)],
        default: JumpTarget,
        block: &BlockData,
        fallthrough: Option<BlockId>,
        out: &mut Vec<MInst>,
    ) {
        let dv = Reg::Virt(self.vreg_of(discr));
        let is_32 = self.is_32_cmp(self.func.ty(discr), false);
        if self.try_value_switch(dv, is_32, cases, default, out) { return; }
        let mut edges = HashMap::<(BlockId, Vec<ValueId>), u32>::default();
        let mut edge = |ctx: &mut Self, t: JumpTarget| {
            if t.args.is_empty() {
                return t.block.0;
            }
            let key = (t.block, ctx.func.edge_arg_slice(t.args).to_vec());
            *edges.entry(key).or_insert_with(|| {
                let label = ctx.alloc_synth_label();
                let mut insts = Vec::new();
                ctx.emit_edge_copies(t, &mut insts);
                insts.push(MInst::Jmp { target: t.block.0 });
                ctx.extra_blocks.push(MBlock {
                    label,
                    loop_depth: block.loop_depth,
                    is_cold: block.is_cold,
                    is_diverging: false,
                    insts,
                });
                label
            })
        };
        let otherwise = edge(self, default);
        let mut keys: Vec<_> = cases
            .iter()
            .filter_map(|&(k, t)| {
                let dest = edge(self, t);
                (dest != otherwise).then_some((k, dest))
            })
            .collect();
        keys.sort_unstable_by_key(|&(k, _)| k);
        let mut ranges = Vec::<Range>::new();
        for &(key, dest) in &keys {
            if let Some(r) = ranges.last_mut()
                && r.dest == dest
                && r.hi.checked_add(1) == Some(key)
            {
                r.hi = key;
            } else {
                ranges.push(Range {
                    lo: key,
                    hi: key,
                    dest,
                });
            }
        }
        if let (Some(first), Some(last)) = (ranges.first(), ranges.last()) {
            let span = last.hi - first.lo;
            let bitset = keys.len() >= 3
                && ranges.len() >= 2
                && span < 64
                && ranges.iter().all(|r| r.dest == first.dest);
            let table = ranges.len() >= 4 && span <= 255 && span < keys.len() as u64 * 3;
            if (bitset || table)
                && let Ok(lo) = i32::try_from(first.lo as i64)
            {
                let idx = self.switch_offset(dv, lo, is_32, table, out);
                // Omit the `cmp + ja` bounds guard when `ValueFact` proves `discr` is
                // already within `[first.lo, first.lo + 63]` (for 64-bit `bt` bitset) or
                // `[first.lo, last.hi]` (for `JumpTable`), avoiding a redundant branch on
                // enum tags and bounded ASCII/byte switches.
                let discr_range = match self.func.fact(discr) {
                    ValueFact::UnsignedRange { min, max } => Some((min, max)),
                    ValueFact::Const(c) => Some((c, c)),
                    _ if matches!(self.func.types.shape(self.func.ty(discr)), TypeShape::Bool) => {
                        Some((0, 1))
                    }
                    _ => None,
                };
                let guard_redundant = !kfrc_cfg_ir::PassEnv::get().is_disabled("typed_switch_guard")
                    && first.lo <= i32::MAX as u64
                    && discr_range.is_some_and(|(min, max)| {
                        min >= first.lo
                            && if bitset {
                                max <= first.lo.saturating_add(63)
                            } else {
                                max <= last.hi
                            }
                    });
                if !guard_redundant {
                    out.push(MInst::CmpRI {
                        lhs: idx,
                        imm: span as i32,
                        is_32,
                    });
                    out.push(MInst::Jcc {
                        cc: CondCode::A,
                        target: otherwise,
                    });
                }
                if bitset {
                    let bits = keys.iter().fold(0u64, |m, (k, _)| m | 1 << (k - first.lo));
                    let mask = Reg::Virt(self.alloc_vreg());
                    out.push(MInst::MovImm {
                        dst: mask,
                        imm: bits as i64,
                    });
                    out.push(MInst::Bt {
                        lhs: mask,
                        rhs: idx,
                    });
                    out.push(MInst::Jcc {
                        cc: CondCode::B,
                        target: first.dest,
                    });
                    self.switch_default(otherwise, fallthrough, out);
                } else {
                    let mut targets = vec![otherwise; (span + 1) as usize];
                    for (k, dest) in keys {
                        targets[(k - first.lo) as usize] = dest;
                    }
                    out.push(MInst::JumpTable {
                        idx,
                        tmp: Reg::Virt(self.alloc_vreg()),
                        targets,
                    });
                }
                return;
            }
        }
        if ranges.len() >= 7 {
            self.switch_tree(dv, is_32, &ranges, otherwise, block, out);
        } else {
            for r in ranges {
                self.switch_range(dv, is_32, r, out);
            }
            self.switch_default(otherwise, fallthrough, out);
        }
    }

    fn switch_default(&self, dest: u32, fallthrough: Option<BlockId>, out: &mut Vec<MInst>) {
        if !self.extra_blocks.is_empty() || fallthrough.map(|b| b.0) != Some(dest) {
            out.push(MInst::Jmp { target: dest });
        }
    }

    pub(super) fn switch_offset(
        &mut self,
        dv: Reg,
        lo: i32,
        is_32: bool,
        for_table: bool,
        out: &mut Vec<MInst>,
    ) -> Reg {
        if lo == 0 && !(is_32 && for_table) {
            return dv;
        }
        let dst = Reg::Virt(self.alloc_vreg());
        out.push(if lo == 0 {
            MInst::Mov32 { dst, src: dv }
        } else {
            MInst::AluRI {
                op: AluOp::Sub,
                dst,
                lhs: dv,
                imm: lo,
                is_32,
            }
        });
        dst
    }

    fn switch_cmp(&mut self, dv: Reg, is_32: bool, key: u64, out: &mut Vec<MInst>) {
        if let Ok(imm) = i32::try_from(key as i64) {
            out.push(MInst::CmpRI {
                lhs: dv,
                imm,
                is_32,
            });
        } else {
            let tmp = Reg::Virt(self.alloc_vreg());
            out.push(MInst::MovImm {
                dst: tmp,
                imm: key as i64,
            });
            out.push(MInst::CmpRR {
                lhs: dv,
                rhs: tmp,
                is_32,
            });
        }
    }

    fn switch_range(&mut self, dv: Reg, is_32: bool, r: Range, out: &mut Vec<MInst>) {
        if r.lo == r.hi {
            let cc = if r.lo <= 1 && super::terminator::checked_carry_is_live(out, dv) {
                if r.lo == 0 { CondCode::Ae } else { CondCode::B }
            } else {
                self.switch_cmp(dv, is_32, r.lo, out);
                CondCode::E
            };
            out.push(MInst::Jcc { cc, target: r.dest });
        } else {
            let idx = if let Ok(lo) = i32::try_from(r.lo as i64) {
                self.switch_offset(dv, lo, is_32, false, out)
            } else {
                let lo = Reg::Virt(self.alloc_vreg());
                let idx = Reg::Virt(self.alloc_vreg());
                out.push(MInst::MovImm {
                    dst: lo,
                    imm: r.lo as i64,
                });
                out.push(MInst::AluRR {
                    op: AluOp::Sub,
                    dst: idx,
                    lhs: dv,
                    rhs: lo,
                    is_32,
                });
                idx
            };
            self.switch_cmp(idx, is_32, r.hi - r.lo, out);
            out.push(MInst::Jcc {
                cc: CondCode::Be,
                target: r.dest,
            });
        }
    }

    fn switch_tree(
        &mut self,
        dv: Reg,
        is_32: bool,
        ranges: &[Range],
        default: u32,
        block: &BlockData,
        out: &mut Vec<MInst>,
    ) {
        if ranges.len() <= 3 {
            for &r in ranges {
                self.switch_range(dv, is_32, r, out);
            }
            out.push(MInst::Jmp { target: default });
            return;
        }
        let mid = ranges.len() / 2;
        let pivot = ranges[mid];
        let left = self.alloc_synth_label();
        self.switch_cmp(dv, is_32, pivot.lo, out);
        out.push(MInst::Jcc {
            cc: CondCode::B,
            target: left,
        });
        if pivot.hi != pivot.lo {
            self.switch_cmp(dv, is_32, pivot.hi, out);
        }
        out.push(MInst::Jcc {
            cc: CondCode::Be,
            target: pivot.dest,
        });
        self.switch_tree(dv, is_32, &ranges[mid + 1..], default, block, out);
        let mut insts = Vec::new();
        self.switch_tree(dv, is_32, &ranges[..mid], default, block, &mut insts);
        self.extra_blocks.push(MBlock {
            label: left,
            loop_depth: block.loop_depth,
            is_cold: block.is_cold,
            is_diverging: false,
            insts,
        });
    }
}
