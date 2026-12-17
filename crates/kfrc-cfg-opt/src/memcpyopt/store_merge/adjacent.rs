//! Merge non-overlapping adjacent stores. A constant, a copy and a
//! lane-zero vector need different proofs, but use the same run boundaries,
//! byte coverage and placement of the wider store.
use super::*;
use kfrc_body::TyId;
use kfrc_cfg_ir::summary::mem_access_bytes;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    Constant,
    Copy,
    Vector,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Key {
    base: PtrBase,
    alias: AliasDomain,
    // Copies must also agree on source base, alias and relative offset.
    source: Option<(PtrBase, AliasDomain, i64)>,
}

struct Part {
    store: ValueId,
    pos: usize,
    off: i64,
    bytes: u8,
    bits: Option<u64>,
}

enum Source {
    Constant(u128),
    Load(InstRec),
    LaneZero(ValueId),
}

struct Plan {
    dead: Vec<ValueId>,
    last: usize,
    base: ValueId,
    offset: u32,
    alias: AliasDomain,
    bytes: u8,
    source: Source,
}

#[derive(Default)]
struct Window {
    key: Option<Key>,
    parts: Vec<Part>,
    plans: Vec<Plan>,
}

impl Window {
    fn add(&mut self, f: &Function, mode: Mode, key: Key, part: Part) {
        if self.key != Some(key) {
            self.finish(f, mode);
            self.key = Some(key);
        }
        self.parts.push(part);
    }

    fn finish(&mut self, f: &Function, mode: Mode) {
        let Some(key) = self.key.take() else { return };
        if self.parts.len() >= 2 {
            self.parts.sort_unstable_by_key(|p| (p.off, p.pos));
            // An overlap invalidates the whole run, including its prefix.
            if self
                .parts
                .windows(2)
                .all(|p| p[1].off.abs_diff(p[0].off) >= u64::from(p[0].bytes))
            {
                let mut rest = &self.parts[..];
                while rest.len() >= 2 {
                    if let Some((plan, take)) = plan(f, mode, key, rest) {
                        self.plans.push(plan);
                        rest = &rest[take..];
                    } else {
                        rest = &rest[1..];
                    }
                }
            }
        }
        self.parts.clear();
    }
}

// Pick the longest contiguous prefix that fits one wider access. Copy
// offsets can be signed; a fixed wrapping delta in the key guarantees that
// the same addresses are consecutive on both sides of the copy.
fn plan(f: &Function, mode: Mode, key: Key, parts: &[Part]) -> Option<(Plan, usize)> {
    let first = &parts[0];
    let mut best = None;
    let mut span = 0u8;
    for (i, part) in parts.iter().enumerate() {
        if part.off.abs_diff(first.off) != u64::from(span) {
            break;
        }
        span += part.bytes;
        if mode == Mode::Vector {
            if span == 16 {
                best = Some((i + 1, span));
            }
            if span >= 16 {
                break;
            }
        } else {
            if i > 0 && matches!(span, 2 | 4 | 8) {
                best = Some((i + 1, span));
            }
            if span >= 8 {
                break;
            }
        }
    }
    let (take, bytes) = best?;
    let group = &parts[..take];
    let first_store = f.inst(first.store);
    let (base, offset, source) = if let Some((_, alias, _)) = key.source {
        // Use the actual addresses of the low pair, not just the
        // normalized bases used for grouping indexed pointers.
        let load = f.inst(ValueId(first_store.b));
        (
            ValueId(first_store.a),
            first_store.aux,
            Source::Load(InstRec::load(alias, ValueId(load.a), load.aux)),
        )
    } else {
        let offset = u32::try_from(first.off).ok()?;
        let source = if first.bits.is_none() && group[1..].iter().all(|p| p.bits == Some(0)) {
            Source::LaneZero(ValueId(first_store.b))
        } else {
            let mut bits = 0u128;
            for p in group {
                let mask = (1u128 << (p.bytes * 8)) - 1;
                bits |= (u128::from(p.bits?) & mask) << ((p.off - first.off) * 8);
            }
            Source::Constant(bits)
        };
        (key.base.root_val(), offset, source)
    };
    let mut dead = Vec::with_capacity(take * if mode == Mode::Copy { 2 } else { 1 });
    let mut last = 0;
    for p in group {
        if mode == Mode::Copy {
            dead.push(ValueId(f.inst(p.store).b));
        }
        dead.push(p.store);
        last = last.max(p.pos);
    }
    Some((
        Plan {
            dead,
            last,
            base,
            offset,
            alias: key.alias,
            bytes,
            source,
        },
        take,
    ))
}

fn constant(f: &Function, v: ValueId) -> Option<u64> {
    match f.fact(v) {
        ValueFact::Const(c) => Some(c),
        _ => {
            let r = f.inst(v);
            if r.op == Opcode::Const
                && let ConstData::Scalar(c) = f.consts[r.aux as usize]
            {
                Some(c as u64)
            } else {
                None
            }
        }
    }
}

// A vector literal consumes the raw bits (including floating-point zeros),
// never a floating-point ValueFact. Look through at most two copies.
fn raw_bits(f: &Function, mut v: ValueId) -> Option<u64> {
    for _ in 0..3 {
        let r = f.insts().get(v.index())?;
        if r.is_dead() {
            return None;
        }
        match r.op {
            Opcode::Copy => v = ValueId(r.a),
            Opcode::Const => return f.scalar_literal(v).map(|x| x as u64),
            _ if !matches!(f.types.shape(f.ty(v)), TypeShape::Float { .. }) => {
                return constant(f, v);
            }
            _ => return None,
        }
    }
    None
}

struct Read {
    base: PtrBase,
    off: i64,
    alias: AliasDomain,
}

fn store(
    f: &Function,
    r: InstRec,
    mode: Mode,
    pending: &mut HashMap<ValueId, Read>,
    escape: kfrc_cfg_ir::alias::EscapeState,
    pos: usize,
    id: ValueId,
) -> Option<(Key, Part)> {
    let val = ValueId(r.b);
    let ty = f.ty(val);
    let bytes = mem_access_bytes(f, ty);
    let alias = f.memory_access_alias(r);
    let (base, off, source, bits) = if mode == Mode::Copy {
        let read = pending.remove(&val)?;
        if write_may_clobber_read(alias, read.alias, escape) {
            return None;
        }
        let (base, offset) = trace_indexed_offset(f, ValueId(r.a))?;
        if base.root_val() == read.base.root_val() {
            return None;
        }
        let off = offset.checked_add(i64::from(r.aux))?;
        let source = (read.base, read.alias, off.wrapping_sub(read.off));
        (base, off, Some(source), None)
    } else {
        let integer = matches!(f.types.shape(ty), TypeShape::Int { .. } | TypeShape::Bool);
        let bits = if mode == Mode::Vector {
            if !(integer || matches!(f.types.shape(ty), TypeShape::Float { bits: 32 | 64 }))
                || !matches!(bytes, 1 | 2 | 4 | 8)
            {
                return None;
            }
            raw_bits(f, val)
        } else {
            if !integer || !matches!(bytes, 1 | 2 | 4) {
                return None;
            }
            Some(constant(f, val)?)
        };
        // trace_base_offset visits at most eight u32 field offsets.
        let (base, off) = trace_base_offset(f, ValueId(r.a));
        (
            PtrBase::Direct(base),
            off as i64 + i64::from(r.aux),
            None,
            bits,
        )
    };
    Some((
        Key {
            base,
            alias,
            source,
        },
        Part {
            store: id,
            pos,
            off,
            bytes: bytes as u8,
            bits,
        },
    ))
}

fn collect(f: &Function, bi: usize, mode: Mode) -> Vec<Plan> {
    let block = &f.blocks[bi];
    let escape = block.escape_out;
    let mut pending: HashMap<ValueId, Read> = HashMap::default();
    let mut window = Window::default();
    for (pos, &v) in block.insts.iter().enumerate() {
        let r = f.inst(v);
        if r.is_dead() {
            continue;
        }
        match r.op {
            Opcode::Load if mode == Mode::Copy && !r.is_pinned() => {
                let indexed = trace_indexed_offset(f, ValueId(r.a));
                let alias = if !r.alias.is_frozen_or_const()
                    && indexed.is_some_and(|(base, _)| is_readonly_rodata_ptr(f, base.root_val()))
                {
                    AliasDomain::READONLY_CONST
                } else {
                    f.memory_access_alias(r)
                };
                // An intervening read of the destination must see its
                // original store, even if we can use the read in a later pair.
                if window
                    .key
                    .is_some_and(|k| write_may_clobber_read(k.alias, alias, escape))
                {
                    window.finish(f, mode);
                }
                if r.uses == 1
                    && matches!(mem_access_bytes(f, f.ty(v)), 1 | 2 | 4)
                    && let Some((base, start)) = indexed
                    && let Some(off) = start.checked_add(i64::from(r.aux))
                {
                    pending.insert(v, Read { base, off, alias });
                }
                continue;
            }
            Opcode::Store => {
                if let Some((key, part)) = store(f, r, mode, &mut pending, escape, pos, v) {
                    window.add(f, mode, key, part);
                    if mode == Mode::Copy {
                        pending.retain(|_, read| {
                            !write_may_clobber_read(key.alias, read.alias, escape)
                        });
                    }
                    continue;
                }
            }
            _ if transparent(r, mode) => continue,
            _ => {}
        }
        window.finish(f, mode);
        pending.clear();
    }
    window.finish(f, mode);
    window.plans
}

pub(super) fn transparent(r: InstRec, mode: Mode) -> bool {
    match r.op {
        Opcode::Const
        | Opcode::Copy
        | Opcode::SymbolAddr
        | Opcode::SlotAddr
        | Opcode::FieldAddr
        | Opcode::Cast
        | Opcode::UnaryOp
        | Opcode::VecUnary
        | Opcode::VecBinOp
        | Opcode::VecOp3 => true,
        Opcode::BinOp => !r.is_pinned() && !decode_binop(r.aux).may_trap(),
        Opcode::IndexAddr | Opcode::Select => mode != Mode::Vector,
        Opcode::Assume => mode != Mode::Constant,
        Opcode::Escape => mode == Mode::Copy,
        _ => false,
    }
}

#[derive(Default)]
pub(super) struct Types {
    unit: Option<TyId>,
    ints: [Option<TyId>; 4],
}

impl Types {
    fn int(&mut self, f: &mut Function, bytes: u8) -> TyId {
        let width = match bytes {
            1 => IntegerWidth::W8,
            2 => IntegerWidth::W16,
            4 => IntegerWidth::W32,
            8 => IntegerWidth::W64,
            _ => unreachable!(),
        };
        *self.ints[bytes.trailing_zeros() as usize]
            .get_or_insert_with(|| f.types.intern_int(width, false))
    }
}

pub(super) fn merge(f: &mut Function, bi: usize, mode: Mode, types: &mut Types) -> u32 {
    let plans = collect(f, bi, mode);
    if plans.is_empty() {
        return 0;
    }
    let byte = (mode == Mode::Vector).then(|| types.int(f, 1));
    let unit = *types.unit.get_or_insert_with(|| f.types.intern_unit());
    let vector = byte.map(|u8_ty| f.intern_simd_ty(u8_ty, 16));
    rewrite(f, bi, plans, |f, p| {
        for v in p.dead {
            f.insts_mut()[v.index()].mark_dead();
        }
        let ty = vector.unwrap_or_else(|| types.int(f, p.bytes));
        let value = match p.source {
            Source::Load(r) => f.alloc_value(r, ty),
            Source::Constant(bits) if vector.is_none() => f.alloc_scalar(bits, ty),
            Source::Constant(bits) => vector_constant(f, ty, bits),
            Source::LaneZero(v) => f.alloc_value(
                InstRec::vec_unary(kfrc_body::Simd128Op::ScalarToVecZero, v),
                ty,
            ),
        };
        f.alloc_value(InstRec::store(p.alias, p.base, p.offset, value), unit);
        p.last
    })
}
