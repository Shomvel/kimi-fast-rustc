//! Fixed-size byte comparisons whose users only distinguish zero from nonzero.
use super::*;
use kfrc_body::fx_hash::HashMap;
use kfrc_body::{PassMode, TypeOracle};
use kfrc_cfg_ir::ir::{CallingConv, decode_binop};
use kfrc_cfg_ir::pointer::scalar_const_u64;

fn edge_length(f: &Function, preds: &[Vec<BlockId>], bb: BlockId, len: ValueId) -> Option<u64> {
    if bb == BlockId(0) {
        return None;
    }
    let [pred] = preds[bb.index()][..] else {
        return None;
    };
    let Terminator::Branch {
        cond,
        then_target,
        else_target,
    } = f.blocks[pred.index()].term
    else {
        return None;
    };
    let r = f.inst(cond);
    if then_target.block == else_target.block || r.op != Opcode::BinOp {
        return None;
    }
    match decode_binop(r.aux) {
        BinaryOp::Eq if then_target.block == bb => {}
        BinaryOp::Ne if else_target.block == bb => {}
        _ => return None,
    }
    let (a, b) = (ValueId(r.a), ValueId(r.b));
    let k = if a == len {
        b
    } else if b == len {
        a
    } else {
        return None;
    };
    if f.ty(k) != f.ty(len) {
        return None;
    }
    scalar_const_u64(f, k)
}

pub(super) fn sites(f: &Function) -> HashMap<ValueId, u8> {
    let mut sites = HashMap::default();
    let mut preds = None;
    for (bi, block) in f.blocks.iter().enumerate() {
        if block.is_cold {
            continue;
        }
        for &v in &block.insts {
            let r = f.inst(v);
            if r.is_dead() || r.op != Opcode::Call || r.b != 3 {
                continue;
            }
            let c = &f.callees[r.aux as usize];
            // The frontend marks its RuntimeComparison call readonly and
            // emits one direct SysV register per argument. A same-named
            // plain extern declaration is not a proof of those semantics.
            if r.alias != AliasDomain::READONLY_CONST
                || c.calling_conv != CallingConv::SysV
                || c.abi.c_variadic
                || c.abi.ret != PassMode::Direct
                || c.abi.args.as_slice() != [PassMode::Direct; 3]
                || c.atomic_kind.is_some()
                || !matches!(c.symbol.as_str(), "memcmp" | "bcmp")
                || f.scalar_int_info(f.ty(v)) != Some((32, true))
            {
                continue;
            }
            let args = f.extra_slice(r.a, r.b);
            let len = ValueId(args[2]);
            if !matches!(
                f.types.shape(f.ty(len)),
                TypeShape::Int { signed: false, .. }
            ) || f.scalar_int_info(f.ty(len)) != Some((64, false))
                || !args[..2].iter().all(|&p| {
                    let ty = f.ty(ValueId(p));
                    matches!(
                        f.types.shape(ty),
                        TypeShape::RawPointer { .. }
                            | TypeShape::Reference { .. }
                            | TypeShape::PlaceAddress { .. }
                    ) && f.types.size_align(ty).is_some_and(|a| a.size == 8)
                })
            {
                continue;
            }
            let n = scalar_const_u64(f, len).or_else(|| {
                edge_length(
                    f,
                    preds.get_or_insert_with(|| f.predecessors()),
                    BlockId(bi as u32),
                    len,
                )
            });
            if let Some(n @ 0..=8) = n {
                sites.insert(v, n as u8);
            }
        }
    }
    if sites.is_empty() {
        return sites;
    }

    // A signed ordering, a returned raw value or an outgoing block argument
    // could distinguish 1 from the original nonzero libc result.
    for block in &f.blocks {
        for &v in &block.insts {
            let r = f.inst(v);
            if r.is_dead() {
                continue;
            }
            if r.op == Opcode::BinOp
                && matches!(decode_binop(r.aux), BinaryOp::Eq | BinaryOp::Ne)
                && (scalar_const_u64(f, ValueId(r.a)) == Some(0)
                    || scalar_const_u64(f, ValueId(r.b)) == Some(0))
            {
                continue;
            }
            f.for_each_operand(v, |x| {
                sites.remove(&x);
            });
        }
        match block.term {
            Terminator::Branch { cond: x, .. }
            | Terminator::Return(Some(x))
            | Terminator::Switch {
                discriminant: x, ..
            } => {
                sites.remove(&x);
            }
            _ => {}
        }
        block.term.for_each_target(|t| {
            for x in f.edge_arg_slice(t.args) {
                sites.remove(x);
            }
        });
    }
    sites
}

pub(super) fn byte_slice(f: &Function, v: ValueId) -> bool {
    let TypeShape::Reference { pointee, .. } = f.types.shape(f.ty(v)) else {
        return false;
    };
    match f.types.shape(*pointee) {
        TypeShape::Str => true,
        TypeShape::Slice { element } => f.scalar_int_info(*element) == Some((8, false)),
        _ => false,
    }
}

// The literal side often arrives as (&str as &[u8]).data as *const u8.
// Only follow the data word of an actual slice, never an arbitrary aggregate.
fn literal_word(f: &Function, ptr: ValueId, offset: u8, bytes: u8) -> Option<u64> {
    use kfrc_cfg_ir::ir::decode_cast;
    let mut v = ptr;
    let mut slice = false;
    for _ in 0..6 {
        let r = f.inst(v);
        match r.op {
            Opcode::Cast
                if decode_cast(r.aux) == CastKind::PtrToPtr
                    && !slice
                    && f.types.size_align(f.ty(ValueId(r.a)))?.size == 8 =>
            {
                v = ValueId(r.a)
            }
            Opcode::Cast
                if decode_cast(r.aux) == CastKind::Transmute
                    && slice
                    && byte_slice(f, v)
                    && byte_slice(f, ValueId(r.a)) =>
            {
                v = ValueId(r.a)
            }
            Opcode::Field | Opcode::SlicePtr
                if !slice && r.aux == 0 && byte_slice(f, ValueId(r.a)) =>
            {
                slice = true;
                v = ValueId(r.a);
            }
            Opcode::MakeSlice if slice => {
                slice = false;
                v = ValueId(r.a);
            }
            Opcode::Const if !slice => {
                let ConstData::SymbolAddress { symbol, addend } = f.consts[r.aux as usize] else {
                    return None;
                };
                let name = &f.symbols[symbol.index()];
                let obj = f
                    .data_objects
                    .iter()
                    .find(|o| o.symbol == *name && o.shareable_table())?;
                let start = usize::try_from(addend.checked_add(i64::from(offset))?).ok()?;
                let mut word = [0; 8];
                let n = usize::from(bytes);
                word[..n].copy_from_slice(obj.bytes.get(start..start.checked_add(n)?)?);
                return Some(u64::from_le_bytes(word));
            }
            _ => return None,
        }
    }
    None
}

pub(super) fn emit(
    ctx: &mut CopyCtx<'_>,
    a: ValueId,
    b: ValueId,
    n: u8,
    ret_ty: kfrc_body::TyId,
) -> ValueId {
    let bb = ctx.cur_out_blk;
    if n == 0 {
        return ctx.emit_scalar_const(bb, 0, ret_ty);
    }
    let bytes = 1u8 << n.ilog2();
    let width = match bytes {
        1 => IntegerWidth::W8,
        2 => IntegerWidth::W16,
        4 => IntegerWidth::W32,
        _ => IntegerWidth::W64,
    };
    let ty = ctx.output.types.intern(
        TypeShape::Int {
            width,
            signed: false,
        },
        Some(SizeAlign {
            size: bytes.into(),
            align: bytes.into(),
        }),
    );
    let mut mismatch = |off: u8| {
        let [x, y] = [a, b].map(|ptr| {
            if let Some(k) = literal_word(&ctx.output, ptr, off, bytes) {
                return ctx.emit_scalar_const(bb, k, ty);
            }
            ctx.output.append_inst(
                bb,
                InstRec::new(
                    Opcode::Load,
                    AliasDomain::SHARED_UNKNOWN,
                    off.into(),
                    ptr.0,
                    0,
                ),
                ty,
                ValueFact::Unknown,
            )
        });
        ctx.output.append_inst(
            bb,
            InstRec::binop(BinaryOp::BitXor, false, x.0, y.0),
            ty,
            ValueFact::Unknown,
        )
    };
    // At most two scalar loads per side. An overlapping tail stays entirely
    // within [0,n), even if the last byte comes immediately before a guard page.
    let first = mismatch(0);
    let diff = if bytes == n {
        first
    } else {
        let last = mismatch(n - bytes);
        ctx.output.append_inst(
            bb,
            InstRec::binop(BinaryOp::BitOr, false, first.0, last.0),
            ty,
            ValueFact::Unknown,
        )
    };
    // The signed comparison result is only tested against zero. A mismatch
    // word of at most 32 bits survives conversion to i32 without losing any
    // set bit; leave the sole zero-test to the caller.
    if bytes <= 4 {
        return ctx.output.append_inst(
            bb,
            InstRec::new(
                Opcode::Cast,
                AliasDomain::NONE,
                encode_cast(CastKind::IntToInt),
                diff.0,
                0,
            ),
            ret_ty,
            ValueFact::Unknown,
        );
    }
    let zero = ctx.emit_scalar_const(bb, 0, ty);
    let boolean = intern_bool(&mut ctx.output);
    let neq = ctx.output.append_inst(
        bb,
        InstRec::binop(BinaryOp::Ne, false, diff.0, zero.0),
        boolean,
        ValueFact::UnsignedRange { min: 0, max: 1 },
    );
    ctx.output.append_inst(
        bb,
        InstRec::new(
            Opcode::Cast,
            AliasDomain::NONE,
            encode_cast(CastKind::IntToInt),
            neq.0,
            0,
        ),
        ret_ty,
        ValueFact::UnsignedRange { min: 0, max: 1 },
    )
}
