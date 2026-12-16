//! Pack consecutive big-endian bit fields indexing an immutable byte array.
//! The scalar window proves the length of every input read and output store;
//! typed references prove initialization of the entire table and disjointness.
use super::{MAX_BLOCK_INSTS, simd};
use crate::{
    loops::vplan::branch_on_avx2,
    reducers::{intern_ptr_u8, intern_u8, plain_target},
};
use kfrc_body::{
    BinaryOp, CastKind, DataBinding, DataObject, IntegerIntrinsic, Mutability, Simd128Op as S,
    TyId, TypeOracle, TypeShape,
};
use kfrc_cfg_ir::{
    PassEnv, TargetFeatureSet,
    alias::AliasDomain,
    ir::{
        BlockId, CompileTier, Function, InstRec, Opcode, Terminator, ValueFact, ValueId,
        decode_binop, decode_cast,
    },
    pointer::trace_field_offset,
};

const LANES: usize = 32;
const KEY_BITS: u64 = 6;

#[cfg(test)]
mod tests;

fn unsigned(f: &Function, v: ValueId, bits: u8) -> bool {
    matches!(f.types.shape(f.ty(v)), TypeShape::Int { width, signed: false } if width.bits(64) == bits)
}

fn address(f: &Function, r: InstRec) -> Option<(ValueId, u64)> {
    let (base, off) = trace_field_offset(f, ValueId(r.a))?;
    Some((base, off.checked_add(r.aux.into())?))
}

fn reference(f: &Function, v: ValueId, access: Mutability) -> Option<TyId> {
    let TypeShape::Reference {
        mutability,
        pointee,
    } = *f.types.shape(f.ty(v))
    else {
        return None;
    };
    (f.inst(v).op == Opcode::Param && mutability == access).then_some(pointee)
}

// Only accept direct projections of distinct Rust reference parameters.
// A raw pointer, even one with a different SSA name, proves nothing here.
fn byte_slice(f: &Function, base: ValueId, access: Mutability) -> bool {
    let r = f.inst(base);
    if r.op != Opcode::IndexAddr || r.aux != 1 {
        return false;
    }
    let Some((ptr, 0)) = trace_field_offset(f, ValueId(r.a)) else {
        return false;
    };
    let p = f.inst(ptr);
    if p.op != Opcode::ExtractWord || p.aux != 0 {
        return false;
    }
    let Some(ty) = reference(f, ValueId(p.a), access) else {
        return false;
    };
    matches!(*f.types.shape(ty), TypeShape::Slice { element } if f.scalar_int_info(element) == Some((8, false)))
}

struct Lane {
    table: ValueId,
    input: ValueId,
    output: ValueId,
    bit: u64,
    byte: u64,
}

// Recover the absolute bit position, independent of word alignment, overlap
// between adjacent scalar loads, and omission of a redundant top mask.
fn lane(f: &Function, store: InstRec, body: &[ValueId]) -> Option<Lane> {
    let (output, byte) = address(f, store)?;
    let val = ValueId(store.b);
    let lookup = f.inst(val);
    if lookup.op != Opcode::Load || lookup.aux != 0 || !unsigned(f, val, 8) || !body.contains(&val)
    {
        return None;
    }
    let addr = f.inst(ValueId(lookup.a));
    if addr.op != Opcode::IndexAddr || addr.aux != 1 {
        return None;
    }
    let table = ValueId(addr.a);
    let mut index = ValueId(addr.b);
    let cast = f.inst(index);
    if cast.op == Opcode::Cast && decode_cast(cast.aux) == CastKind::IntToInt {
        if !unsigned(f, index, 64) {
            return None;
        }
        index = ValueId(cast.a);
    }
    let (width, false) = f.scalar_int_info(f.ty(index))? else {
        return None;
    };
    if !matches!(width, 16 | 32 | 64) {
        return None;
    }
    let mask = f.inst(index);
    let masked = mask.op == Opcode::BinOp && decode_binop(mask.aux) == BinaryOp::BitAnd;
    if masked {
        if f.scalar_literal(ValueId(mask.b)) != Some((1 << KEY_BITS) - 1) {
            return None;
        }
        index = ValueId(mask.a);
    }
    let shr = f.inst(index);
    let (word, shift) =
        if shr.op == Opcode::BinOp && decode_binop(shr.aux) == BinaryOp::Shr && !shr.is_signed() {
            (
                ValueId(shr.a),
                u64::try_from(f.scalar_literal(ValueId(shr.b))?).ok()?,
            )
        } else {
            (index, 0)
        };
    let start = u64::from(width).checked_sub(shift.checked_add(KEY_BITS)?)?;
    if !masked && start != 0 || !unsigned(f, index, width) || !unsigned(f, word, width) {
        return None;
    }
    let swap = f.inst(word);
    if swap.op != Opcode::IntIntrinsic
        || swap.b != 1
        || !matches!(
            f.intrinsics.get(swap.aux as usize),
            Some(IntegerIntrinsic::ByteSwap)
        )
    {
        return None;
    }
    let v = ValueId(f.extra_slice(swap.a, 1)[0]);
    let load = f.inst(v);
    if load.op != Opcode::Load || !unsigned(f, v, width) || !body.contains(&v) {
        return None;
    }
    let (input, offset) = address(f, load)?;
    Some(Lane {
        input,
        output,
        table,
        bit: offset.checked_mul(8)?.checked_add(start)?,
        byte,
    })
}

fn table_bytes(f: &Function, table: ValueId) -> Option<u64> {
    let (base, off) = trace_field_offset(f, table)?;
    let ty = reference(f, base, Mutability::Not)?;
    if !f.is_freeze_shared_ref_val(base) {
        return None;
    }
    let array = if let TypeShape::Array { .. } = f.types.shape(ty) {
        if off != 0 {
            return None;
        }
        ty
    } else {
        let sem = f.types.semantic();
        if sem.is_enum(ty) || sem.is_union(ty) || sem.maybe_uninit_inner(ty).is_some() {
            return None;
        }
        f.types
            .aggregate(ty)?
            .fields
            .iter()
            .find(|a| a.offset == off && matches!(f.types.shape(a.ty), TypeShape::Array { .. }))?
            .ty
    };
    let TypeShape::Array { element, length } = *f.types.shape(array) else {
        return None;
    };
    (f.scalar_int_info(element) == Some((8, false))
        && off.checked_add(length)? <= f.types.size_align(ty)?.size)
        .then_some(length)
}

struct Pack {
    input: ValueId,
    output: ValueId,
    table: ValueId,
    start: usize,
    end: usize,
}

fn recognize(f: &Function, b: BlockId) -> Option<Pack> {
    let insts = &f.blocks[b.index()].insts;
    let start = insts.iter().position(|&v| f.inst(v).op == Opcode::Load)?;
    let end = insts.iter().rposition(|&v| f.inst(v).op == Opcode::Store)? + 1;
    let body = insts.get(start..end)?;
    // DCE may leave tombstones in the block. They are neither memory
    // effects nor consumers in the live SSA use counts below.
    if body.iter().any(|&v| f.inst(v).is_dead()) {
        return None;
    }
    let mut stores = body.iter().filter(|&&v| f.inst(v).op == Opcode::Store);
    let first = lane(f, f.inst(*stores.next()?), body)?;
    if first.bit != 0
        || first.byte != 0
        || table_bytes(f, first.table)? < (1 << KEY_BITS)
        || !byte_slice(f, first.input, Mutability::Not)
        || !byte_slice(f, first.output, Mutability::Mut)
    {
        return None;
    }
    for i in 1..LANES {
        let x = lane(f, f.inst(*stores.next()?), body)?;
        if x.input != first.input
            || x.output != first.output
            || x.table != first.table
            || x.bit != i as u64 * KEY_BITS
            || x.byte != i as u64
        {
            return None;
        }
    }
    if stores.next().is_some()
        || [first.input, first.output, first.table]
            .iter()
            .any(|v| body.contains(v))
    {
        return None;
    }
    // The whole region is replaced; no intermediate may escape to the
    // continuation or an edge. Reject barriers and potentially trapping ops.
    let mut uses = f.use_counts_and_visit(&f.compute_rpo(), |_, _| {});
    for &v in body {
        let r = f.inst(v);
        match r.op {
            Opcode::Store => {}
            _ if r.is_pinned() => return None,
            Opcode::Cast | Opcode::FieldAddr | Opcode::IndexAddr | Opcode::Copy | Opcode::Load => {}
            Opcode::IntIntrinsic
                if matches!(
                    f.intrinsics.get(r.aux as usize),
                    Some(IntegerIntrinsic::ByteSwap)
                ) => {}
            Opcode::BinOp if matches!(decode_binop(r.aux), BinaryOp::Shr | BinaryOp::BitAnd) => {}
            _ => return None,
        }
        f.for_each_operand(v, |x| {
            let u = &mut uses[x.index()];
            if *u != u8::MAX {
                *u = u.saturating_sub(1);
            }
        });
    }
    if body.iter().any(|v| uses[v.index()] != 0) {
        return None;
    }
    Some(Pack {
        input: first.input,
        output: first.output,
        table: first.table,
        start,
        end,
    })
}

// One 12-byte input in each 128-bit half. Two overlapping loads cover
// exactly 24 bytes; the high half skips the first four bytes of the second.
fn controls() -> Vec<u8> {
    let mut data = Vec::new();
    for skip in [0, 4] {
        for group in 0..4 {
            let i = skip + group * 3;
            data.extend_from_slice(&[i + 1, i, i + 2, i + 1]);
        }
    }
    for pair in [[0xfc00u16, 0x0fc0], [64, 1024], [0x03f0, 0x003f], [16, 256]] {
        for _ in 0..8 {
            for half in pair {
                data.extend_from_slice(&half.to_le_bytes());
            }
        }
    }
    for v in [112, 16, 32, 48] {
        data.extend_from_slice(&[v; LANES]);
    }
    data
}

fn emit(f: &mut Function, b: BlockId, pack: &Pack) {
    let byte = intern_u8(f);
    let ptr = intern_ptr_u8(f);
    let xmm = f.intern_simd_ty(byte, 16);
    let ymm = f.intern_simd_ty(byte, 32);
    let symbol = format!(".Lkfrc_bit_windows_{}_{}", f.symbol, f.data_objects.len());
    let id = f.intern_symbol(&symbol);
    f.data_objects.push(DataObject {
        symbol,
        binding: DataBinding::Local,
        bytes: controls().into(),
        align: 32,
        writable: false,
        thread_local: false,
        unnamed_address: true,
        relocations: vec![],
    });
    let ro = AliasDomain::READONLY_CONST;
    let constants = f.append_inst(
        b,
        InstRec::new(Opcode::SymbolAddr, ro, id.0, 0, 0),
        ptr,
        ValueFact::NonNull,
    );

    let read = |f: &mut Function, base: ValueId, off, ty| {
        let alias = if base == constants {
            ro
        } else {
            AliasDomain::SHARED_UNKNOWN
        };
        f.append_inst(
            b,
            InstRec::new(Opcode::Load, alias, off, base.0, 0),
            ty,
            ValueFact::Unknown,
        )
    };
    let mask = |f: &mut Function, i: u32| read(f, constants, i * 32, ymm);
    let op = |f: &mut Function, s, a, c| simd(f, b, ymm, s, a, Some(c));
    let lo = read(f, pack.input, 0, xmm);
    let hi = read(f, pack.input, 8, xmm);
    let lo = simd(f, b, ymm, S::ZeroExt128To256, lo, None);
    let input = op(f, S::Insert128(1), lo, hi);
    let order = mask(f, 0);
    let words = op(f, S::Pshufb, input, order);
    // For each group a,b,c form [a:b, b:c] as u16s. Multiply-high
    // shifts the even fields right; multiply-low places odd fields in
    // the high byte of each word without crossing a lane boundary.
    let fields = |f: &mut Function, i, mul| {
        let m = mask(f, i);
        let bits = op(f, S::BitAnd, words, m);
        let scale = mask(f, i + 1);
        op(f, mul, bits, scale)
    };
    let even = fields(f, 1, S::MulHiU16);
    let odd = fields(f, 3, S::MulLo16);
    let index = op(f, S::BitOr, even, odd);
    // PSHUFB ignores bits 4..6 and returns zero on bit 7. XOR moves
    // the requested quarter to 0..15; adding 112 sets bit 7 exactly
    // for the other quarters and leaves the low nibble unchanged.
    let bias = mask(f, 5);
    let parts = [0, 1].map(|i| {
        let chunk = read(f, pack.table, i * 32, ymm);
        let [a, c] = [0, 1].map(|j| {
            let q = 2 * i + j;
            let key = if q == 0 {
                index
            } else {
                let select = mask(f, 5 + q);
                op(f, S::BitXor, index, select)
            };
            let key = op(f, S::Add8, key, bias);
            let table = op(f, S::Perm2x128((j * 0x11) as u8), chunk, chunk);
            op(f, S::Pshufb, table, key)
        });
        op(f, S::BitOr, a, c)
    });
    let result = op(f, S::BitOr, parts[0], parts[1]);
    let unit = f.types.intern_shape(TypeShape::Unit);
    f.append_inst(
        b,
        InstRec::new(
            Opcode::Store,
            AliasDomain::SHARED_UNKNOWN,
            0,
            pack.output.0,
            result.0,
        ),
        unit,
        ValueFact::Unknown,
    );
}

pub(crate) fn run(f: &mut Function) -> bool {
    let dispatch = !f.target_features.has_avx2();
    if !f.has_loops
        || f.num_insts() < LANES * 3
        || dispatch
            && (f.compile_tier != CompileTier::Tier2Hot || PassEnv::get().is_disabled("cpuid_mv"))
    {
        return false;
    }
    for i in 0..f.blocks.len() {
        let bb = &f.blocks[i];
        if bb.loop_depth == 0
            || bb.infrequent()
            || bb.is_feature_guard
            || bb.required_features != 0
            || !(LANES * 3..=MAX_BLOCK_INSTS).contains(&bb.insts.len())
            || !matches!(bb.term, Terminator::Goto(_))
        {
            continue;
        }
        let b = BlockId(i as u32);
        let Some(pack) = recognize(f, b) else {
            continue;
        };
        let suffix = f.blocks[i].insts.split_off(pack.end);
        let original = f.blocks[i].insts.split_off(pack.start);
        if dispatch {
            let slow = f.new_block();
            let fast = f.new_block();
            let join = f.new_block();
            f.blocks[join.index()].term =
                std::mem::replace(&mut f.blocks[i].term, Terminator::Unreachable);
            f.blocks[join.index()].insts = suffix;
            f.blocks[slow.index()].insts = original;
            f.blocks[fast.index()].required_features = TargetFeatureSet::AVX2;
            branch_on_avx2(f, b, plain_target(fast), plain_target(slow));
            emit(f, fast, &pack);
            for block in [slow, fast] {
                f.set_term(block, Terminator::Goto(plain_target(join)));
            }
        } else {
            for v in original {
                f.inst_mut(v).mark_dead();
            }
            emit(f, b, &pack);
            f.blocks[i].insts.extend(suffix);
        }
        f.analyze_cfg_and_uses();
        return true;
    }
    false
}
