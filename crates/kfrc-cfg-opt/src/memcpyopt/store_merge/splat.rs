use super::*;
use kfrc_cfg_ir::pointer::scalar_const_u64;

const REPEATED_ONE: u64 = 0x0101_0101_0101_0101;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ByteSplatSrc {
    Zero,
    ConstByte(u8),
    DynamicByte(ValueId),
}

// Multiplication by REPEATED_ONE broadcasts x only if *the multiplicand*
// fits in a byte. In particular, sign extension and truncation of an
// unbounded integer to u64 do not prove this.
fn byte_source(f: &Function, x: ValueId) -> Option<ValueId> {
    let r = f.inst(x);
    if r.is_dead()
        || !matches!(f.types.shape(f.ty(x)), TypeShape::Int { width, .. } if width.bits(64) == 64)
    {
        return None;
    }
    if r.op == Opcode::Cast && decode_cast(r.aux) == CastKind::IntToInt {
        let v = ValueId(r.a);
        if matches!(
            f.types.shape(f.ty(v)),
            TypeShape::Int {
                width: IntegerWidth::W8,
                signed: false
            }
        ) {
            return Some(v);
        }
    }
    if r.op == Opcode::BinOp && decode_binop(r.aux) == BinaryOp::BitAnd {
        for (mask, value) in [(r.b, r.a), (r.a, r.b)] {
            if scalar_const_u64(f, ValueId(mask)) == Some(255) {
                return Some(ValueId(value));
            }
        }
    }
    matches!(
        f.fact(x),
        ValueFact::UnsignedRange { max: 0..=255, .. } | ValueFact::Const(0..=255)
    )
    .then_some(x)
}

pub(super) fn word_splat(f: &Function, mut v: ValueId) -> Option<ByteSplatSrc> {
    for _ in 0..4 {
        if !matches!(f.types.shape(f.ty(v)), TypeShape::Int { width, .. } if width.bits(64) == 64) {
            return None;
        }
        if let Some(c) = scalar_const_u64(f, v) {
            let b = c as u8;
            return if c == 0 {
                Some(ByteSplatSrc::Zero)
            } else {
                (c == u64::from(b) * REPEATED_ONE).then_some(ByteSplatSrc::ConstByte(b))
            };
        }
        let r = f.inst(v);
        if r.is_dead() {
            return None;
        }
        match r.op {
            Opcode::Copy => v = ValueId(r.a),
            Opcode::BinOp
                if matches!(decode_binop(r.aux), BinaryOp::Mul | BinaryOp::MulUnchecked) =>
            {
                for (factor, value) in [(r.b, r.a), (r.a, r.b)] {
                    if scalar_const_u64(f, ValueId(factor)) == Some(REPEATED_ONE) {
                        return byte_source(f, ValueId(value)).map(ByteSplatSrc::DynamicByte);
                    }
                }
                return None;
            }
            _ => return None,
        }
    }
    None
}

struct Store {
    off: u64,
    pos: usize,
    id: ValueId,
}

pub(super) struct Run<'a> {
    stores: &'a mut [Store],
    stride: u64,
}

pub(super) struct Chunk {
    pub(super) offset: u32,
    pub(super) lanes: u16,
    pub(super) last: usize,
    pub(super) stores: Vec<ValueId>,
}

impl Run<'_> {
    /// Consume complete groups, including every duplicate store to a
    /// covered offset. No map or per-lane alias selection is needed.
    pub(super) fn chunks(self, min: u16, max: u16) -> impl Iterator<Item = Chunk> {
        self.stores.sort_unstable_by_key(|s| s.off);
        let mut rest: &[Store] = self.stores;
        std::iter::from_fn(move || {
            while rest.len() >= usize::from(min) && min <= max {
                let offset = u32::try_from(rest[0].off).ok()?;
                let mut end = 0;
                let mut lanes = 0;
                let mut take = 0;
                for i in 0..max {
                    let expected = u64::from(offset) + u64::from(i) * self.stride;
                    if end == rest.len() || rest[end].off != expected {
                        break;
                    }
                    while end < rest.len() && rest[end].off == expected {
                        end += 1;
                    }
                    if i == 0 || i + 1 == min || i + 1 == max {
                        take = end;
                        lanes = i + 1;
                    }
                }
                let (group, tail) = rest.split_at(take);
                rest = tail;
                if lanes >= min {
                    return Some(Chunk {
                        offset,
                        lanes,
                        last: group.iter().map(|s| s.pos).max().unwrap(),
                        stores: group.iter().map(|s| s.id).collect(),
                    });
                }
            }
            None
        })
    }
}

/// Only merge writes with a common base, repeated byte and effective
/// alias domain. Any intervening observer or effect ends the run.
pub(super) fn splat_runs<S: Copy + Eq>(
    f: &Function,
    insts: &[ValueId],
    bytes: u32,
    source: impl Fn(&Function, ValueId) -> Option<S>,
    mut visit: impl FnMut(ValueId, S, AliasDomain, Run<'_>),
) {
    let min = if bytes == 1 { 8 } else { 2 };
    if insts.len() < min
        || insts
            .iter()
            .filter(|&&v| f.inst(v).op == Opcode::Store)
            .nth(min - 1)
            .is_none()
    {
        return;
    }
    let mut run = Vec::new();
    let mut active = None;
    let mut flush = |key: Option<(ValueId, S, AliasDomain)>, run: &mut Vec<Store>| {
        if run.len() >= min
            && let Some((base, val, alias)) = key
        {
            visit(
                base,
                val,
                alias,
                Run {
                    stores: run,
                    stride: u64::from(bytes),
                },
            );
        }
        run.clear();
    };

    for (pos, &id) in insts.iter().enumerate() {
        let r = f.inst(id);
        if r.is_dead() {
            continue;
        }
        match r.op {
            Opcode::Store => {
                let v = ValueId(r.b);
                if kfrc_cfg_ir::summary::mem_access_bytes(f, f.ty(v)) == bytes
                    && let Some(val) = source(f, v)
                {
                    let (base, start) = trace_base_offset(f, ValueId(r.a));
                    if let Some(off) = start.checked_add(u64::from(r.aux)) {
                        let key = (base, val, f.memory_access_alias(r));
                        if active != Some(key) {
                            flush(active, &mut run);
                            active = Some(key);
                        }
                        run.push(Store { pos, id, off });
                        continue;
                    }
                }
            }
            Opcode::Const
            | Opcode::SlotAddr
            | Opcode::FieldAddr
            | Opcode::Copy
            | Opcode::Cast
            | Opcode::UnaryOp
            | Opcode::SymbolAddr
            | Opcode::VecUnary
            | Opcode::VecBinOp
            | Opcode::VecOp3
            | Opcode::Assume => continue,
            Opcode::BinOp if !r.is_pinned() && !decode_binop(r.aux).may_trap() => continue,
            _ => {}
        }
        flush(active.take(), &mut run);
    }
    flush(active, &mut run);
}
