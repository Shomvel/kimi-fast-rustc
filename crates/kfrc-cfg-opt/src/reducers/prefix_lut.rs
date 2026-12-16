//! Specialize the low keys of a search over local read-only tables.
//! Inspired by forge-opt's prefix_lut (MIT OR Apache-2.0). Here a
//! bounded walk can follow loops, and block arguments move in parallel.
use super::*;
use kfrc_body::{TagEncoding, TyId, TypeOracle};
use kfrc_cfg_ir::eval::eval_binop_typed;

const KEYS: usize = 128;
const MAX_STEPS: usize = 384;
const MIN_LOADS: usize = 8;

#[derive(Clone, Copy)]
enum Val {
    Bits(u64),
    Address(u32, usize),
    Variant(u32, u64),
}

impl Val {
    fn bits(self) -> Option<u64> {
        if let Self::Bits(n) = self {
            Some(n)
        } else {
            None
        }
    }

    fn offset(self, delta: u64) -> Option<Self> {
        let Self::Address(i, base) = self else {
            return None;
        };
        Some(Self::Address(
            i,
            base.checked_add(usize::try_from(delta).ok()?)?,
        ))
    }
}

fn width(f: &Function, ty: TyId) -> Option<u8> {
    match f.types.shape(ty) {
        TypeShape::Bool => Some(1),
        TypeShape::Char => Some(32),
        TypeShape::Int {
            signed: false,
            width,
        } if width.bits(64) <= 64 => Some(width.bits(64)),
        _ => None,
    }
}

fn tags(f: &Function, ty: TyId) -> Option<&[u128]> {
    let layout = f.types.enum_layout(ty)?;
    let tag = layout.tag.as_ref()?;
    let TagEncoding::Direct { discriminants } = &layout.encoding else {
        return None;
    };
    (tag.offset == 0 && f.types.size_align(tag.ty)?.size == 1 && f.types.size_align(ty)?.size == 1)
        .then_some(discriminants)
}

fn load(f: &Function, base: Val, offset: u32, ty: TyId) -> Option<u64> {
    let Val::Address(id, start) = base.offset(offset.into())? else {
        return None;
    };
    // Resolve only when a pointer is read. An unused address (e.g. the
    // location passed to a bounds-check panic) need not denote a table.
    let name = f.symbols.get(id as usize)?;
    let table = f.readonly_table(name)?;
    let size = match width(f, ty) {
        Some(8 | 16 | 32 | 64) => f.types.size_align(ty)?.size as usize,
        None if tags(f, ty).is_some() => 1,
        _ => return None,
    };
    let mut raw = [0; 8];
    raw.get_mut(..size)?
        .copy_from_slice(table.get(start..start.checked_add(size)?)?);
    Some(u64::from_le_bytes(raw))
}

#[derive(Debug, PartialEq, Eq)]
struct Field {
    offset: u32,
    ty: TyId,
    alias: AliasDomain,
    result_ty: TyId,
}

// Only byte-sized results are worth tabulating. The original store
// type, width and offset still control the write to the return place.
fn trace(
    f: &Function,
    values: &mut [Option<Val>],
    input: usize,
    size: u64,
) -> Option<Vec<(Field, u8)>> {
    use Val::*;
    let [out, key] = *f.param_values.as_slice() else {
        return None;
    };
    values.fill(None);
    values[key.index()] = Some(Bits(input as u64));
    let mut block = BlockId(0);
    let mut loads = 0;
    let mut budget = MAX_STEPS;
    let mut args = Vec::new();
    let mut writes = Vec::new();
    loop {
        budget = budget.checked_sub(1)?;
        let b = &f.blocks[block.index()];
        if b.is_feature_guard || b.required_features & !f.blocks[0].required_features != 0 {
            return None;
        }
        for &v in &b.insts {
            let r = f.inst(v);
            if r.is_dead() {
                continue;
            }
            budget = budget.checked_sub(1)?;
            let ty = f.ty(v);
            let get = |n: u32| values[n as usize];
            let bits = |n| get(n)?.bits();
            if r.is_pinned() && !matches!(r.op, Opcode::Assume | Opcode::Store) {
                return None;
            }
            let val = match r.op {
                Opcode::Const => match f.consts[r.aux as usize] {
                    ConstData::Scalar(n) if width(f, ty).is_some() => Bits(u64::try_from(n).ok()?),
                    ConstData::SymbolAddress { symbol, addend } => {
                        Address(symbol.0, addend.try_into().ok()?)
                    }
                    _ => return None,
                },
                Opcode::SymbolAddr => Address(r.aux, 0),
                Opcode::Copy => get(r.a)?,
                Opcode::Cast => match decode_cast(r.aux) {
                    CastKind::PtrToPtr if matches!(get(r.a)?, Address(..)) => get(r.a)?,
                    CastKind::IntToInt => {
                        let n = width(f, ty)?.min(width(f, f.ty(ValueId(r.a)))?);
                        Bits(bits(r.a)? & (u64::MAX >> (64 - n)))
                    }
                    _ => return None,
                },
                Opcode::BinOp if !r.is_signed() => {
                    let op = decode_binop(r.aux);
                    let w = width(f, f.ty(ValueId(r.a)))?;
                    if !matches!(
                        op,
                        BinaryOp::Add
                            | BinaryOp::Sub
                            | BinaryOp::SubUnchecked
                            | BinaryOp::Shl
                            | BinaryOp::Shr
                            | BinaryOp::Lt
                            | BinaryOp::Le
                            | BinaryOp::Gt
                            | BinaryOp::Ge
                            | BinaryOp::Ne
                            | BinaryOp::Eq
                    ) {
                        return None;
                    }
                    Bits(eval_binop_typed(op, bits(r.a)?, bits(r.b)?, w, false).ok()?)
                }
                Opcode::Assume if bits(r.a)? != 0 => continue,
                Opcode::Select => get(if bits(r.aux)? != 0 { r.a } else { r.b })?,
                Opcode::FieldAddr => get(r.a)?.offset(r.aux.into())?,
                Opcode::IndexAddr => get(r.a)?.offset(bits(r.b)?.checked_mul(r.aux.into())?)?,
                Opcode::Load => {
                    loads += 1;
                    Bits(load(f, get(r.a)?, r.aux, ty)?)
                }
                Opcode::MakeVariant if r.b == 1 => Variant(r.aux, bits(f.extra[r.a as usize])?),
                Opcode::VariantPayload if r.b == 0 => {
                    let Variant(tag, payload) = get(r.a)? else {
                        return None;
                    };
                    if tag != r.aux {
                        return None;
                    }
                    Bits(payload)
                }
                Opcode::MakeVariant if r.b == 0 => Bits(
                    u8::try_from(*tags(f, ty)?.get(r.aux as usize)?)
                        .ok()?
                        .into(),
                ),
                Opcode::Store if ValueId(r.a) == out && writes.len() < 4 => {
                    let field = f.ty(ValueId(r.b));
                    if !matches!(width(f, field), Some(8 | 16 | 32 | 64))
                        && tags(f, field).is_none()
                    {
                        return None;
                    }
                    if u64::from(r.aux).checked_add(f.types.size_align(field)?.size)? > size {
                        return None;
                    }
                    writes.push((
                        Field {
                            offset: r.aux,
                            ty: field,
                            alias: f.memory_access_alias(r),
                            result_ty: ty,
                        },
                        u8::try_from(bits(r.b)?).ok()?,
                    ));
                    continue;
                }
                _ => return None,
            };
            values[v.index()] = Some(val);
        }
        let edge = match b.term {
            Terminator::Goto(t) => t,
            Terminator::Branch {
                cond,
                then_target,
                else_target,
            } => {
                if values[cond.index()]?.bits()? != 0 {
                    then_target
                } else {
                    else_target
                }
            }
            Terminator::Return(Some(v)) if v == out && loads >= MIN_LOADS && !writes.is_empty() => {
                return Some(writes);
            }
            _ => return None,
        };
        block = edge.block;
        args.clear();
        let inputs = f.edge_arg_slice(edge.args);
        budget = budget.checked_sub(inputs.len())?;
        for v in inputs {
            args.push(values[v.index()]?);
        }
        let params = &f.blocks[block.index()].params;
        if params.len() != args.len() {
            return None;
        }
        for (v, &x) in params.iter().zip(&args) {
            values[v.index()] = Some(x);
        }
    }
}

/// Before a search helper is inlined, a table lookup can look like a
/// cheap, loop-free wrapper. Duplicating it into a caller's loop hides
/// the scalar key and the result address from the later specialization.
pub(crate) fn wraps_search(f: &Function, callees: &dyn crate::forward::CalleeProvider) -> bool {
    let [_, key] = *f.param_values.as_slice() else {
        return false;
    };
    if !matches!(width(f, f.ty(key)), Some(16 | 32 | 64))
        || f.num_insts() > 512
        || !f.data_objects.iter().any(DataObject::shareable_table)
    {
        return false;
    }
    f.blocks.iter().filter(|b| !b.is_cold).any(|b| {
        b.insts.iter().any(|&v| {
            let r = f.inst(v);
            if r.is_dead() || r.op != Opcode::Call || f.ty(v) != f.return_ty {
                return false;
            }
            let args = f.extra_slice(r.a, r.b);
            args.contains(&key.0)
                && args.iter().any(|&a| {
                    let slice = f.inst(ValueId(a));
                    slice.op == Opcode::MakeSlice
                        && f.inst(ValueId(slice.a)).op == Opcode::IndexAddr
                })
                && callees
                    .get_summary(&f.callees[r.aux as usize].symbol)
                    .is_some_and(|s| s.has_loops)
        })
    })
}

fn plan(f: &Function) -> Option<Vec<(Field, Vec<u8>)>> {
    let [_, key] = *f.param_values.as_slice() else {
        return None;
    };
    if !cfg!(target_endian = "little")
        || !f.has_loops
        || f.num_insts() > 512
        || f.blocks.len() > 128
        || !matches!(width(f, f.ty(key)), Some(16 | 32 | 64))
        || f.data_objects.is_empty()
        || f.data_objects.len() > 64
        || !f.blocks.first()?.params.is_empty()
    {
        return None;
    }
    let size = kfrc_cfg_ir::abi::sret_return_size(f)?;
    if !f.predecessors()[0].is_empty() {
        return None;
    }
    let mut values = vec![None; f.num_insts()];
    let mut fields: Vec<_> = trace(f, &mut values, 0, size)?
        .into_iter()
        .map(|(field, x)| (field, vec![x]))
        .collect();
    for k in 1..KEYS {
        let row = trace(f, &mut values, k, size)?;
        if row.len() != fields.len() {
            return None;
        }
        for ((field, bytes), (write, x)) in fields.iter_mut().zip(row) {
            if *field != write {
                return None;
            }
            bytes.push(x);
        }
    }
    Some(fields)
}

/// Keep the original entry for larger keys. Emit one byte column per
/// store, widening only integer fields and preserving the actual enum tag.
pub(crate) fn run(f: &mut Function) -> bool {
    let Some(fields) = plan(f) else { return false };
    let out = f.param_values[0];
    let key = f.param_values[1];
    let key_ty = f.ty(key);
    let entry = BlockId(0);
    let slow = f.new_block();
    let fast = f.new_block();
    f.blocks.swap(entry.index(), slow.index());
    // Both arms execute in the original entry's feature environment.
    // The slow block retains the original instructions and terminator.
    for bb in [entry, fast] {
        f.blocks[bb.index()].required_features = f.blocks[slow.index()].required_features;
        f.blocks[bb.index()].cold_path_hint = f.blocks[slow.index()].cold_path_hint;
    }
    let boolean = intern_bool(f);
    let byte = intern_u8(f);
    let ptr = intern_ptr_u8(f);
    let word = intern_u64(f);
    let limit = emit_scalar_const(f, entry, KEYS as u64, key_ty);
    let cond = f.append_inst(
        entry,
        InstRec::binop(BinaryOp::Lt, false, key.0, limit.0),
        boolean,
        ValueFact::Unknown,
    );
    f.blocks[0].term = Terminator::Branch {
        cond,
        then_target: plain_target(fast),
        else_target: plain_target(slow),
    };
    let index = f.append_inst(
        fast,
        InstRec::new(
            Opcode::Cast,
            AliasDomain::NONE,
            encode_cast(CastKind::IntToInt),
            key.0,
            0,
        ),
        word,
        ValueFact::Unknown,
    );
    let symbol = format!(".Lkfrc_prefix_{}_{}", f.symbol, f.data_objects.len());
    let id = f.intern_symbol(&symbol);
    f.data_objects.push(DataObject {
        symbol,
        binding: DataBinding::Local,
        bytes: fields
            .iter()
            .flat_map(|(_, column)| column.iter().copied())
            .collect::<Vec<_>>()
            .into(),
        align: 1,
        writable: false,
        thread_local: false,
        unnamed_address: true,
        relocations: vec![],
    });
    let ro = AliasDomain::READONLY_CONST;
    let base = f.append_inst(
        fast,
        InstRec::new(Opcode::SymbolAddr, ro, id.0, 0, 0),
        ptr,
        ValueFact::NonNull,
    );
    let addr = f.append_inst(
        fast,
        InstRec::new(Opcode::IndexAddr, ro, 1, base.0, index.0),
        ptr,
        ValueFact::NonNull,
    );
    for (i, (field, _)) in fields.into_iter().enumerate() {
        let narrow = width(f, field.ty).is_some_and(|n| n > 8);
        let mut v = f.append_inst(
            fast,
            InstRec::new(Opcode::Load, ro, (KEYS * i) as u32, addr.0, 0),
            if narrow { byte } else { field.ty },
            ValueFact::Unknown,
        );
        if narrow {
            v = f.append_inst(
                fast,
                InstRec::new(
                    Opcode::Cast,
                    AliasDomain::NONE,
                    encode_cast(CastKind::IntToInt),
                    v.0,
                    0,
                ),
                field.ty,
                ValueFact::Unknown,
            );
        }
        f.append_inst(
            fast,
            InstRec::new(Opcode::Store, field.alias, field.offset, out.0, v.0),
            field.result_ty,
            ValueFact::Unknown,
        );
    }
    f.blocks[fast.index()].term = Terminator::Return(Some(out));
    f.bump_def_epoch();
    f.bump_mem_epoch();
    f.analyze_cfg_and_uses();
    true
}

#[cfg(test)]
mod tests;
