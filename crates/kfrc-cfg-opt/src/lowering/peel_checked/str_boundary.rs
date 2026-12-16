//! Discharge the boundary test at the end of a verified ASCII prefix.
//! Called only after proving i starts at zero, i < len guards each load,
//! and every step consumes exactly one byte in the accepted interval.
use super::{branch, extract, literal, op, unsigned};
use kfrc_body::{BinaryOp, CastKind, Mutability, TypeOracle, TypeShape};
use kfrc_cfg_ir::ir::{BlockId, Function, Opcode, ValueId, decode_binop, decode_cast};

// &[u8] alone is insufficient: the first unconsumed byte could then be
// a continuation byte. Require both words of the same view of a shared
// str parameter. In particular, never infer UTF-8 from an alias tag.
fn text(f: &Function, base: ValueId, len: ValueId) -> Option<()> {
    let view = ValueId(f.inst(len).a);
    if !extract(f, len, view, 1)
        || !extract(f, base, view, 0)
        || f.types.size_align(f.ty(view))?.size != 16
    {
        return None;
    }
    let cast = f.inst(view);
    let TypeShape::Reference {
        mutability: Mutability::Not,
        pointee,
    } = f.types.shape(f.ty(view))
    else {
        return None;
    };
    if cast.op != Opcode::Cast
        || cast.is_dead()
        || cast.is_pinned()
        || decode_cast(cast.aux) != CastKind::Transmute
        || !matches!(f.types.shape(*pointee),TypeShape::Slice{element} if f.scalar_int_info(*element)==Some((8,false)))
    {
        return None;
    }
    let input = ValueId(cast.a);
    let TypeShape::Reference {
        mutability: Mutability::Not,
        pointee,
    } = f.types.shape(f.ty(input))
    else {
        return None;
    };
    (f.inst(input).op == Opcode::Param
        && f.types.size_align(f.ty(input))?.size == 16
        && matches!(f.types.shape(*pointee), TypeShape::Str))
    .then_some(())
}

pub(super) fn successor(
    f: &Function,
    at: BlockId,
    i: ValueId,
    len: ValueId,
    base: ValueId,
    offset: ValueId,
    max: ValueId,
) -> Option<BlockId> {
    // (byte - offset) mod 256 <= max implies ASCII only if the
    // complete accepted interval is below 128 and cannot wrap.
    if literal(f, offset)?.checked_add(literal(f, max)?)? >= 128 {
        return None;
    }
    text(f, base, len)?;
    let (at_end, equal, byte) = branch(f, at)?;
    let (test, ok, fail) = branch(f, equal)?;
    let (valid, yes, no) = branch(f, byte)?;
    if (ok, fail) != (yes, no)
        || [at, equal, byte].contains(&ok)
        || [at, equal, byte].contains(&fail)
        || op(f, at_end, BinaryOp::Ge) != Some((i, len))
        || op(f, test, BinaryOp::Eq) != Some((i, len))
        || f.blocks[at.index()].insts != [at_end]
        || f.blocks[equal.index()].insts != [test]
    {
        return None;
    }

    let &[ptr, load, narrow, k, cmp] = f.blocks[byte.index()].insts.as_slice() else {
        return None;
    };
    if f.blocks[byte.index()]
        .insts
        .iter()
        .any(|&v| f.inst(v).is_pinned() || f.inst(v).is_dead())
    {
        return None;
    }
    let p = f.inst(ptr);
    let ld = f.inst(load);
    let cast = f.inst(narrow);
    let c = f.inst(cmp);
    let signed_byte =
        |v| matches!(f.types.shape(f.ty(v)),TypeShape::Int{width,signed:true} if width.bits(64)==8);
    // This is the signed byte >= -64 check, i.e. outside 0x80..0xbf.
    (p.op == Opcode::IndexAddr
        && p.a == base.0
        && p.b == i.0
        && p.aux == 1
        && ld.op == Opcode::Load
        && ld.a == ptr.0
        && ld.aux == 0
        && ld.alias.is_frozen_or_const()
        && unsigned(f, load, 8)
        && cast.op == Opcode::Cast
        && cast.a == load.0
        && decode_cast(cast.aux) == CastKind::IntToInt
        && signed_byte(narrow)
        && signed_byte(k)
        && literal(f, k)? as u8 == 0xc0
        && valid == cmp
        && c.op == Opcode::BinOp
        && c.is_signed()
        && decode_binop(c.aux) == BinaryOp::Ge
        && c.a == narrow.0
        && c.b == k.0)
        .then_some(ok)
}
