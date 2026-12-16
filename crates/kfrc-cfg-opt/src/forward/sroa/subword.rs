//! Normalize overlapping, integer-only accesses to one initialized word. The
//! next mem2reg round then builds ordinary SSA, including joins between stores.
use super::*;
use kfrc_body::{IntegerWidth, SizeAlign};

type Store = (BlockId, ValueId, ValueId, usize, u32, u32);
type Load = (BlockId, ValueId, usize, u32, u32);

#[derive(Clone, Copy)]
pub(super) struct Access {
    // Address of the dominating full-width store; it is in scope at every use.
    addr: ValueId,
    disp: u32,
    word_bytes: u32,
    width: u32,
    shift: u32,
    // If this was the only store, no intermediate memory access is necessary.
    single_value: Option<ValueId>,
}

fn integer_bits(f: &Function, ty: TyId, bytes: u32) -> bool {
    matches!(f.types.shape(ty), TypeShape::Int { .. })
        && f.scalar_int_info(ty)
            .is_some_and(|(bits, _)| u32::from(bits) == bytes * 8)
}

fn bytes_only(f: &Function, ty: TyId, bytes: u32) -> bool {
    if !matches!(bytes, 1 | 2 | 4 | 8) {
        return false;
    }
    integer_bits(f, ty, bytes)
        || matches!(f.types.shape(ty),
        TypeShape::Array { element, length } if *length == u64::from(bytes) && integer_bits(f, *element, 1))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn plan(
    f: &Function,
    dom: &DomTree,
    slot: usize,
    fields: &mut [(u32, u32)],
    stores: &[Store],
    loads: &[Load],
    lifetimes: &[(BlockId, usize)],
    out: &mut HashMap<ValueId, Access>,
) {
    // At most eight bytes per component. Limit candidate analysis independently
    // of total function size.
    if fields.len() > 32 || stores.len() + loads.len() > 128 {
        return;
    }
    fields.sort_unstable_by_key(|&(off, n)| (off, std::cmp::Reverse(n)));
    let mut fields = &*fields;
    while let Some(&(base, bytes)) = fields.first() {
        let mut end = base.saturating_add(bytes);
        let mut n = 1;
        while n < fields.len() && fields[n].0 < end {
            end = end.max(fields[n].0.saturating_add(fields[n].1));
            n += 1;
        }
        fields = &fields[n..];
        if n < 2
            || !matches!(bytes, 2 | 4 | 8)
            || base % bytes != 0
            || base.checked_add(bytes) != Some(end)
            || end > f.slots[slot].size
        {
            continue;
        }

        let in_word = |off| (base..end).contains(&off);
        let mut ws = stores.iter().copied().filter(|s| in_word(s.4));
        let Some(init) = ws.clone().find(|s| s.4 == base && s.5 == bytes) else {
            continue;
        };
        let (sb, st, value, sp, _, _) = init;
        let after = |bb, pos| {
            if bb == sb {
                pos >= sp
            } else {
                dom.dominates(sb, bb)
            }
        };
        let mut rs = loads.iter().copied().filter(|r| in_word(r.3));
        // Never introduce a wide read of uninitialized bytes, padding, or a
        // pointer representation. Require each lifetime reset to precede init.
        if !lifetimes.iter().all(|&(bb, pos)| {
            if bb == sb {
                pos < sp
            } else {
                dom.dominates(bb, sb)
            }
        }) || !ws
            .clone()
            .all(|(bb, _, v, pos, _, w)| after(bb, pos) && bytes_only(f, f.ty(v), w))
            || !rs.clone().all(|(bb, v, pos, _, w)| {
                after(bb, pos) && !f.inst(v).is_pinned() && bytes_only(f, f.ty(v), w)
            })
        {
            continue;
        }
        // A 128-bit (or larger) aggregate built from u32 lanes is already split
        // into word pairs by the aggregate forwarder. Repacking each pair into
        // u64 only to unpack both halves hides independent lanes from SLP.
        if f.slots[slot].size >= 16
            && bytes == 8
            && ws.clone().all(|s| s.5 == bytes)
            && rs.clone().all(|r| r.4 == 4 && (r.3 - base) % 4 == 0)
            && [base, base + 4]
                .iter()
                .all(|off| rs.clone().any(|r| r.3 == *off))
        {
            continue;
        }
        let init_rec = f.inst(st);
        let single = (ws.clone().count() == 1).then_some(value);
        let mut record = |v, off, width| {
            // The kfrc backend and IR interpreter both use little-endian byte order.
            out.insert(
                v,
                Access {
                    addr: ValueId(init_rec.a),
                    disp: init_rec.aux,
                    word_bytes: bytes,
                    width,
                    shift: (off - base) * 8,
                    single_value: single,
                },
            );
        };
        for (_, v, _, _, off, w) in &mut ws {
            record(v, off, w);
        }
        for (_, v, _, off, w) in &mut rs {
            record(v, off, w);
        }
    }
}

fn unsigned(f: &mut Function, bytes: u32) -> TyId {
    let width = match bytes {
        1 => IntegerWidth::W8,
        2 => IntegerWidth::W16,
        4 => IntegerWidth::W32,
        8 => IntegerWidth::W64,
        _ => unreachable!(),
    };
    f.types.intern(
        TypeShape::Int {
            width,
            signed: false,
        },
        Some(SizeAlign {
            size: bytes.into(),
            align: u64::from(bytes),
        }),
    )
}

struct Builder<'a> {
    f: &'a mut Function,
    insts: &'a mut Vec<ValueId>,
}

impl Builder<'_> {
    fn emit(&mut self, rec: InstRec, ty: TyId) -> ValueId {
        let v = self.f.alloc_inst(rec, ty, ValueFact::Unknown);
        self.insts.push(v);
        v
    }
    fn literal(&mut self, n: u64, ty: TyId) -> ValueId {
        let c = self.f.add_const(ConstData::Scalar(n.into()));
        self.emit(
            InstRec::new(Opcode::Const, AliasDomain::NONE, c.0, 0, 0),
            ty,
        )
    }
    fn cast(&mut self, v: ValueId, kind: CastKind, ty: TyId) -> ValueId {
        if self.f.ty(v) == ty {
            return v;
        }
        self.emit(
            InstRec::new(
                Opcode::Cast,
                AliasDomain::NONE,
                kfrc_cfg_ir::ir::encode_cast(kind),
                v.0,
                0,
            ),
            ty,
        )
    }
    fn reinterpret(&mut self, v: ValueId, ty: TyId) -> ValueId {
        let kind = if self.f.scalar_int_info(self.f.ty(v)).is_some()
            && self.f.scalar_int_info(ty).is_some()
        {
            CastKind::IntToInt
        } else {
            CastKind::Transmute
        };
        self.cast(v, kind, ty)
    }
    fn bin(&mut self, op: BinaryOp, lhs: ValueId, rhs: ValueId, ty: TyId) -> ValueId {
        self.emit(InstRec::binop(op, false, lhs.0, rhs.0), ty)
    }
    fn apply(&mut self, v: ValueId, a: Access) {
        let rec = self.f.inst(v);
        let word = unsigned(self.f, a.word_bytes);
        let narrow = unsigned(self.f, a.width);
        if rec.op == Opcode::Store && a.single_value.is_some() {
            self.f.inst_mut(v).mark_dead();
            return;
        }
        let read = |this: &mut Self| {
            if let Some(value) = a.single_value {
                this.reinterpret(value, word)
            } else {
                this.emit(
                    InstRec::new(Opcode::Load, rec.alias, a.disp, a.addr.0, 0),
                    word,
                )
            }
        };
        if rec.op == Opcode::Load {
            let mut val = read(self);
            if a.shift != 0 {
                let shift = self.literal(a.shift.into(), word);
                val = self.bin(BinaryOp::Shr, val, shift, word);
            }
            val = self.cast(val, CastKind::IntToInt, narrow);
            let result = self.reinterpret(val, self.f.ty(v));
            *self.f.inst_mut(v) = InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, result.0, 0);
            self.f.set_fact(v, ValueFact::Unknown);
        } else {
            let field = self.reinterpret(ValueId(rec.b), narrow);
            let mut val = self.cast(field, CastKind::IntToInt, word);
            if a.width < a.word_bytes {
                // Preserve all neighbouring bits including the sign bit of a signed field.
                let clear = !(((1u64 << (a.width * 8)) - 1) << a.shift);
                let word_mask = u64::MAX >> (64 - a.word_bytes * 8);
                let mask = self.literal(clear & word_mask, word);
                if a.shift != 0 {
                    let shift = self.literal(a.shift.into(), word);
                    val = self.bin(BinaryOp::Shl, val, shift, word);
                }
                let original = read(self);
                let kept = self.bin(BinaryOp::BitAnd, original, mask, word);
                val = self.bin(BinaryOp::BitOr, kept, val, word);
            }
            *self.f.inst_mut(v) = InstRec::new(Opcode::Store, rec.alias, a.disp, a.addr.0, val.0);
        }
    }
}

pub(super) fn rewrite(f: &mut Function, rpo: &[BlockId], plans: &HashMap<ValueId, Access>) {
    for &bb in rpo {
        if !f.blocks[bb.index()]
            .insts
            .iter()
            .any(|v| plans.contains_key(v))
        {
            continue;
        }
        let old = std::mem::take(&mut f.blocks[bb.index()].insts);
        let mut insts = Vec::with_capacity(old.len());
        for v in old {
            if let Some(&access) = plans.get(&v) {
                Builder {
                    f,
                    insts: &mut insts,
                }
                .apply(v, access);
            }
            insts.push(v);
        }
        f.blocks[bb.index()].insts = insts;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kfrc_body::{FunctionAbi, Mutability, PassMode, RecordedTypes};
    use kfrc_cfg_ir::eval::{EvalValue, eval_function};
    use kfrc_cfg_ir::ir::{BlockId, JumpTarget, RangeU32, StackSlotDecl};
    use kfrc_cfg_ir::verify::verify_function;

    fn fixture(width: u32, off: u32, read_field: bool, overwrite: bool, reset: bool) -> Function {
        let mut types = RecordedTypes::new();
        let u64ty = types.intern(
            TypeShape::Int {
                width: IntegerWidth::W64,
                signed: false,
            },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let mut f = Function::new(
            "packed_field",
            FunctionAbi {
                args: vec![PassMode::Direct; 3],
                ret: PassMode::Direct,
                c_variadic: false,
            },
            u64ty,
            types,
        );
        let ty = unsigned(&mut f, width);
        let signed = f.types.intern(
            TypeShape::Int {
                width: match width {
                    1 => IntegerWidth::W8,
                    2 => IntegerWidth::W16,
                    _ => IntegerWidth::W32,
                },
                signed: true,
            },
            Some(SizeAlign {
                size: width.into(),
                align: width.into(),
            }),
        );
        let pty = f.types.intern(
            TypeShape::RawPointer {
                mutability: Mutability::Mut,
                pointee: ty,
            },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let bool_ty = f
            .types
            .intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
        let word = f.add_param(u64ty, ValueFact::Unknown, 0);
        let replacement = f.add_param(signed, ValueFact::Unknown, 1);
        let cond = f.add_param(bool_ty, ValueFact::Unknown, 2);
        let [entry, patch, read] = std::array::from_fn(|_| f.new_block());
        let alias = AliasDomain::local(0);
        let slot = f.add_slot(StackSlotDecl {
            ty: u64ty,
            size: 8,
            align: 8,
            alias,
            is_indirect_ret: false,
        });
        let addr = f.append_inst(
            entry,
            InstRec::new(Opcode::SlotAddr, alias, slot.0, 0, 0),
            pty,
            ValueFact::Unknown,
        );
        f.append_inst(
            entry,
            InstRec::new(Opcode::Store, alias, 0, addr.0, word.0),
            u64ty,
            ValueFact::Unknown,
        );
        let jt = |block: BlockId| JumpTarget {
            block,
            args: RangeU32::EMPTY,
        };
        f.blocks[entry.index()].term = Terminator::Branch {
            cond,
            then_target: jt(patch),
            else_target: jt(read),
        };
        if reset {
            f.append_inst(
                patch,
                InstRec::new(Opcode::StorageLive, alias, slot.0, 0, 0),
                u64ty,
                ValueFact::Unknown,
            );
        }
        if overwrite {
            f.append_inst(
                patch,
                InstRec::new(Opcode::Store, alias, off, addr.0, replacement.0),
                signed,
                ValueFact::Unknown,
            );
        }
        f.blocks[patch.index()].term = Terminator::Goto(jt(read));
        let value = f.append_inst(
            read,
            InstRec::new(
                Opcode::Load,
                alias,
                if read_field { off } else { 0 },
                addr.0,
                0,
            ),
            if read_field { signed } else { u64ty },
            ValueFact::Unknown,
        );
        f.return_ty = f.ty(value);
        f.blocks[read.index()].term = Terminator::Return(Some(value));
        f
    }

    #[test]
    fn first_and_last_subword_reads_and_writes_agree_with_byte_memory() {
        for width in [1, 2, 4] {
            for off in [0, 1, 8 - width] {
                for (read_field, overwrite) in [(true, false), (true, true), (false, true)] {
                    let orig = fixture(width, off, read_field, overwrite, false);
                    let mut opt = orig.clone();
                    promote_local_slots(&mut opt, &mut ForwardStats::default());
                    assert!(opt.is_slot_retired(SlotId(0)));
                    verify_function(&opt).unwrap();
                    for c in [0, 1] {
                        for input in [0x80a3_f00d_05f2_87ff, 1, u64::MAX] {
                            let args = [input, 0xffff_ffff_ffff_ff81, c].map(EvalValue::Scalar);
                            let want = eval_function(&orig, &args, &Default::default())
                                .unwrap()
                                .value;
                            assert_eq!(
                                eval_function(&opt, &args, &Default::default())
                                    .unwrap()
                                    .value,
                                want
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn keep_both_u32_lanes_visible_to_slp() {
        let mut f = fixture(4, 0, true, false, false);
        f.slots[0].size = 16;
        let bb = BlockId(2);
        let first = *f.blocks[bb.index()].insts.last().unwrap();
        let mut rec = f.inst(first);
        rec.aux = 4;
        let second = f.append_inst(bb, rec, f.ty(first), ValueFact::Unknown);
        let sum = f.append_inst(
            bb,
            InstRec::binop(BinaryOp::Add, false, first.0, second.0),
            f.ty(first),
            ValueFact::Unknown,
        );
        f.blocks[bb.index()].term = Terminator::Return(Some(sum));
        let graph = SlotGraph::new(&f);
        assert!(!promote_local_slots_once(
            &mut f,
            &mut ForwardStats::default(),
            &graph,
        ));
        assert_eq!(
            (f.inst(first).op, f.inst(second).op),
            (Opcode::Load, Opcode::Load)
        );
    }

    #[test]
    fn fresh_partial_lifetime_does_not_widen_a_narrow_write() {
        let mut f = fixture(1, 7, false, true, true);
        let graph = SlotGraph::new(&f);
        assert!(!promote_local_slots_once(
            &mut f,
            &mut ForwardStats::default(),
            &graph,
        ));
        assert!(!f.is_slot_retired(SlotId(0)));
    }
}
