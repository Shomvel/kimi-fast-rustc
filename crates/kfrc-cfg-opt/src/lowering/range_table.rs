//! Read-only interval tables. The comparison "high >= key" is true on
//! the path "low > key" if every potentially indexed record has low <= high.
//! Prove this while S-IR still has the index bound supplied by the producer.
use kfrc_body::{BinaryOp, TypeOracle, TypeShape};
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::ir::{
    BlockId, ConstData, Function, InstRec, Opcode, Terminator, ValueFact, ValueId, decode_binop,
};

pub(super) fn op(f: &Function, v: ValueId, op: BinaryOp) -> Option<(ValueId, ValueId)> {
    let r = f.inst(v);
    (r.op == Opcode::BinOp
        && !r.is_dead()
        && !r.is_signed()
        && !r.is_pinned()
        && decode_binop(r.aux) == op)
        .then_some((ValueId(r.a), ValueId(r.b)))
}

pub(super) fn literal(f: &Function, v: ValueId) -> Option<u64> {
    let r = f.inst(v);
    if r.op == Opcode::Const
        && let ConstData::Scalar(n) = f.consts[r.aux as usize]
    {
        return n.try_into().ok();
    }
    None
}

fn word(f: &Function, v: ValueId) -> bool {
    f.scalar_int_info(f.ty(v)) == Some((64, false))
}

fn index_bound(f: &Function, bb: BlockId, row: ValueId, index: ValueId) -> Option<ValueId> {
    let insts = &f.blocks[bb.index()].insts;
    let pos = insts.iter().position(|&v| v == row)?;
    for &v in &insts[..pos] {
        let r = f.inst(v);
        if r.op == Opcode::Assume
            && !r.is_dead()
            && let Some((left, right)) = op(f, ValueId(r.a), BinaryOp::Lt)
            && left == index
            && word(f, left)
            && word(f, right)
        {
            return Some(right);
        }
    }
    None
}

// A dynamically selected subslice must have passed both of the normal
// slice checks on every path from entry. Stop at joins; never infer bounds
// from a test that can be bypassed or has parallel true and false edges.
fn checked_slice(f: &Function, mut block: BlockId, start: ValueId, end: ValueId) -> Option<u64> {
    let preds = f.predecessors();
    let mut bound = None;
    for _ in 0..12 {
        if block == BlockId(0) {
            return None;
        }
        let &[prev] = preds[block.index()].as_slice() else {
            return None;
        };
        if let Terminator::Branch {
            cond,
            then_target,
            else_target,
        } = f.blocks[prev.index()].term
        {
            if then_target.block == block
                && let Some((x, limit)) = op(f, cond, BinaryOp::Le)
                && x == end
                && word(f, limit)
            {
                bound = literal(f, limit);
            }
            if else_target.block == block && op(f, cond, BinaryOp::Lt) == Some((end, start)) {
                return bound;
            }
        }
        block = prev;
    }
    None
}

// Resolve either table[i] with i < N, or table[start..end][i] with
// start <= end <= N and i < end - start. The second proof also rules
// out unsigned wrap in start + i.
fn rows(f: &Function, bb: BlockId, row: ValueId) -> Option<&[u8]> {
    let r = f.inst(row);
    if r.op != Opcode::IndexAddr || r.aux == 0 {
        return None;
    }
    let mut base = ValueId(r.a);
    let n = index_bound(f, bb, row, ValueId(r.b))?;
    let max = if let Some(count) = literal(f, n) {
        count
    } else {
        let (end, start) = op(f, n, BinaryOp::SubUnchecked)?;
        let from = f.inst(base);
        if from.op != Opcode::IndexAddr
            || from.aux != r.aux
            || from.b != start.0
            || !word(f, end)
            || !word(f, start)
        {
            return None;
        }
        let owner = f.blocks.iter().position(|b| b.insts.contains(&base))?;
        base = ValueId(from.a);
        checked_slice(f, BlockId(owner as u32), start, end)?
    };
    table_bytes(f, base, max, r.aux)
}

fn table_bytes(f: &Function, base: ValueId, max: u64, stride: u32) -> Option<&[u8]> {
    let (sym, offset) = crate::module_opt::symbol_addr_of(f, base)?;
    if max == 0 {
        return None;
    }
    let start = usize::try_from(offset).ok()?;
    let bytes = usize::try_from(max.checked_mul(u64::from(stride))?).ok()?;
    // Bound compiler work, even on deeply inlined generated data.
    if bytes > 256 * 1024 {
        return None;
    }
    f.readonly_table(&sym)?.get(start..start.checked_add(bytes)?)
}

fn read_at(f: &Function, v: ValueId) -> Option<(ValueId, usize)> {
    let ld = f.inst(v);
    if ld.op != Opcode::Load
        || ld.is_pinned()
        || ld.is_dead()
        || ld.alias != AliasDomain::READONLY_CONST
    {
        return None;
    }
    let base = ValueId(ld.a);
    let r = f.inst(base);
    if r.op == Opcode::FieldAddr {
        Some((ValueId(r.a), (r.aux as usize).checked_add(ld.aux as usize)?))
    } else {
        Some((base, ld.aux as usize))
    }
}

fn ordered(f: &Function, bb: BlockId, low: ValueId, high: ValueId, key: ValueId) -> Option<()> {
    let ty = f.ty(key);
    if f.ty(low) != ty || f.ty(high) != ty {
        return None;
    }
    let width = field_width(f, key)?;
    let (row, lo) = read_at(f, low)?;
    let (other, hi) = read_at(f, high)?;
    if row != other {
        return None;
    }
    let bytes = rows(f, bb, row)?;
    for record in bytes.chunks_exact(f.inst(row).aux as usize) {
        if field(record, lo, width)? > field(record, hi, width)? {
            return None;
        }
    }
    Some(())
}

fn field_width(f: &Function, key: ValueId) -> Option<usize> {
    let ty = f.ty(key);
    let bits = match f.types.shape(ty) {
        TypeShape::Char => 32,
        TypeShape::Int {
            signed: false,
            width,
        } => width.bits(64),
        _ => return None,
    };
    if !matches!(bits, 8 | 16 | 32 | 64) || f.types.size_align(ty)?.size != u64::from(bits / 8) {
        return None;
    }
    Some(usize::from(bits / 8))
}

fn field(record: &[u8], offset: usize, width: usize) -> Option<u64> {
    let mut buf = [0; 8];
    buf[..width].copy_from_slice(record.get(offset..offset.checked_add(width)?)?);
    Some(u64::from_le_bytes(buf))
}

pub(super) mod low_keys;

// Handle both the diamond and the branchless form of the same test.
pub(super) fn fold(f: &mut Function) {
    if !cfg!(target_endian = "little") || f.data_objects.is_empty() || !f.has_loops {
        return;
    }
    let mut preds = None;
    for bi in 0..f.blocks.len() {
        let bb = BlockId(bi as u32);
        if f.blocks[bi].loop_depth == 0 || f.blocks[bi].is_feature_guard {
            continue;
        }
        for i in 0..f.blocks[bi].insts.len() {
            let v = f.blocks[bi].insts[i];
            let sel = f.inst(v);
            if sel.op != Opcode::Select
                || sel.is_dead()
                || sel.is_pinned()
                || literal(f, ValueId(sel.a)) != Some(0)
                || !matches!(f.types.shape(f.ty(v)), TypeShape::Bool)
            {
                continue;
            }
            if let Some((lo, key)) = op(f, ValueId(sel.aux), BinaryOp::Le)
                && let Some((hi, k)) = op(f, ValueId(sel.b), BinaryOp::Ge)
                && key == k
                && ordered(f, bb, lo, hi, key).is_some()
            {
                *f.inst_mut(v) = InstRec::binop(BinaryOp::Lt, false, key.0, lo.0);
                f.set_fact(v, ValueFact::Unknown);
                f.bump_def_epoch();
            }
        }
        let Terminator::Branch {
            cond,
            else_target: miss,
            ..
        } = f.blocks[bi].term
        else {
            continue;
        };
        let Some((lo, key)) = op(f, cond, BinaryOp::Le) else {
            continue;
        };
        if miss.block == BlockId(0) || miss.block == bb || read_at(f, lo).is_none() {
            continue;
        }
        let mi = miss.block.index();
        if f.blocks[mi].is_feature_guard || f.blocks[mi].required_features != f.blocks[bi].required_features {
            continue;
        }
        for i in 0..f.blocks[mi].insts.len() {
            let v = f.blocks[mi].insts[i];
            if let Some((hi, k)) = op(f, v, BinaryOp::Ge)
                && key == k
                && ordered(f, bb, lo, hi, key).is_some()
                && preds.get_or_insert_with(|| f.predecessors())[mi] == [bb]
            {
                let yes = f.add_const(ConstData::Scalar(1));
                *f.inst_mut(v) = InstRec::new(Opcode::Const, AliasDomain::NONE, yes.0, 0, 0);
                f.set_fact(v, ValueFact::Const(1));
                f.bump_def_epoch();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kfrc_body::{DataBinding, DataObject, FunctionAbi, IntegerWidth, PassMode, RecordedTypes};
    use kfrc_cfg_ir::ir::{JumpTarget, RangeU32};

    fn sample() -> (Function, ValueId, ValueId) {
        let mut types = RecordedTypes::new();
        let word = types.intern_shape(TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        });
        let key_ty = types.intern(
            TypeShape::Int {
                width: IntegerWidth::W32,
                signed: false,
            },
            Some(kfrc_body::SizeAlign { size: 4, align: 4 }),
        );
        let flag = types.intern_shape(TypeShape::Bool);
        let unit = types.intern_shape(TypeShape::Unit);
        let ptr = types.intern_shape(TypeShape::PlaceAddress { pointee: key_ty });
        let mut f = Function::new(
            "interval",
            FunctionAbi {
                args: vec![PassMode::Direct; 2],
                ret: PassMode::Direct,
                c_variadic: false,
            },
            flag,
            types,
        );
        let i = f.add_param(word, ValueFact::Unknown, 0);
        let k = f.add_param(key_ty, ValueFact::Unknown, 0);
        let bb = f.new_block();
        f.has_loops = true;
        f.blocks[0].loop_depth = 1;
        let bytes = [0xff000001u32, 0xff000003, 4, 4, 7, 0xffffffff]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect::<Vec<_>>();
        f.data_objects.push(DataObject {
            symbol: "records".into(),
            bytes: bytes.into(),
            align: 4,
            unnamed_address: true,
            ..DataObject::default()
        });
        let p = f.alloc_symbol_address("records", 0, ptr);
        f.blocks[0].insts.push(p);
        let n = f.add_const(ConstData::Scalar(3));
        let z = f.add_const(ConstData::Scalar(0));
        let mut add = |r, ty| f.append_inst(bb, r, ty, ValueFact::Unknown);

        let n = add(
            InstRec::new(Opcode::Const, AliasDomain::NONE, n.0, 0, 0),
            word,
        );
        let zero = add(
            InstRec::new(Opcode::Const, AliasDomain::NONE, z.0, 0, 0),
            flag,
        );
        let cmp = add(InstRec::binop(BinaryOp::Lt, false, i.0, n.0), flag);
        let assumption = add(
            InstRec::new(Opcode::Assume, AliasDomain::NONE, 0, cmp.0, 0),
            unit,
        );
        let ro = AliasDomain::READONLY_CONST;
        let row = add(InstRec::new(Opcode::IndexAddr, ro, 8, p.0, i.0), ptr);
        let lo = add(InstRec::new(Opcode::Load, ro, 0, row.0, 0), key_ty);
        let hi = add(InstRec::new(Opcode::Load, ro, 4, row.0, 0), key_ty);
        let left = add(InstRec::binop(BinaryOp::Le, false, lo.0, k.0), flag);
        let right = add(InstRec::binop(BinaryOp::Ge, false, hi.0, k.0), flag);
        let sel = add(
            InstRec::new(Opcode::Select, AliasDomain::NONE, left.0, zero.0, right.0),
            flag,
        );
        f.set_term(bb, Terminator::Return(Some(sel)));
        (f, sel, assumption)
    }

    #[test]
    fn only_with_certified_indices_and_every_row_ordered() {
        let (mut f, sel, assume) = sample();
        for mutation in 0..9 {
            let mut g = f.clone();
            let data = &mut g.data_objects[0];
            match mutation {
                0 => data.writable = true,
                1 => data.binding = DataBinding::Weak { hidden: true },
                2 => data.thread_local = true,
                3 => std::sync::Arc::make_mut(&mut data.bytes)[8] = 5,
                4 => std::sync::Arc::make_mut(&mut data.bytes).truncate(23),
                5 => g.mark_dead(assume),
                6 => g.data_objects.push(f.data_objects[0].clone()),
                7 => { g.weak_extern_symbols.insert("records".into()); }
                _ => g.blocks[0].is_feature_guard = true,
            }
            fold(&mut g);
            assert_eq!(g.inst(sel).op, Opcode::Select, "mutation {mutation}");
        }
        fold(&mut f);
        assert_eq!(f.inst(sel).op, Opcode::BinOp);
        assert_eq!(decode_binop(f.inst(sel).aux), BinaryOp::Lt);
        let k = f.param_values[1];
        assert_eq!(f.inst(sel).a, k.0);
    }

    #[test]
    fn subslice_guards_have_to_dominate_the_dynamic_base() {
        let (mut f, _, _) = sample();
        let word = f.ty(f.param_values[0]);
        let start = f.param_values[0];
        let end = f.add_param(word, ValueFact::Unknown, 0);
        f.abi.args.push(PassMode::Direct);
        let limit = f.blocks[0].insts[1];
        let flag = f.return_ty;
        let entry = BlockId(0);
        let [check_end, access, error] = [(); 3].map(|_| f.new_block());
        let t = |block| JumpTarget {
            block,
            args: RangeU32::EMPTY,
        };
        let x = f.append_inst(
            entry,
            InstRec::binop(BinaryOp::Lt, false, end.0, start.0),
            flag,
            ValueFact::Unknown,
        );
        let y = f.append_inst(
            check_end,
            InstRec::binop(BinaryOp::Le, false, end.0, limit.0),
            flag,
            ValueFact::Unknown,
        );
        f.set_term(
            entry,
            Terminator::Branch {
                cond: x,
                then_target: t(error),
                else_target: t(check_end),
            },
        );
        f.set_term(
            check_end,
            Terminator::Branch {
                cond: y,
                then_target: t(access),
                else_target: t(error),
            },
        );
        assert_eq!(checked_slice(&f, access, start, end), Some(3));
        f.set_term(
            entry,
            Terminator::Branch {
                cond: x,
                then_target: t(check_end),
                else_target: t(error),
            },
        );
        assert_eq!(checked_slice(&f, access, start, end), None);
        f.set_term(
            entry,
            Terminator::Branch {
                cond: x,
                then_target: t(access),
                else_target: t(check_end),
            },
        );
        assert_eq!(checked_slice(&f, access, start, end), None);
    }
}
