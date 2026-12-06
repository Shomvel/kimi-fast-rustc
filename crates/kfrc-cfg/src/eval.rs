//! Reference interpreter for `kfrc-cfg` S-IR and L-IR.
//!
//! Used for differential testing: verifies that every optimization pass (inlining,
//! aggregate/variant folding, alias forwarding, BCE, LICM, heap-to-stack elision,
//! layout lowering) preserves exact observable semantics.

use std::fmt;

use kfrc_body::fx_hash::HashMap;
use kfrc_body::{BinaryOp, CastKind, UnaryOp};

use crate::ir::{
    BlockId, ConstData, Function, Opcode, Terminator, TrapKind, ValueId, decode_binop, decode_cast,
    decode_unop,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EvalValue {
    Unit,
    Scalar(u64),
    Aggregate(Vec<EvalValue>),
    Variant {
        variant: u32,
        fields: Vec<EvalValue>,
    },
    Slice {
        ptr: u64,
        len: u64,
    },
}

impl EvalValue {
    pub fn as_u64(&self) -> Result<u64, EvalError> {
        match self {
            Self::Scalar(v) => Ok(*v),
            Self::Unit => Ok(0),
            other => Err(EvalError::TypeMismatch(format!(
                "expected scalar, got {other:?}"
            ))),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EvalError {
    StepLimitExceeded,
    Trap(TrapKind),
    Unreachable,
    UndefinedValue(ValueId),
    TypeMismatch(String),
    MemoryOutOfBounds(u64),
    UnknownCallee(String),
}

impl fmt::Display for EvalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for EvalError {}

/// Execution trace metrics returned alongside the result for benchmarking.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EvalStats {
    pub instructions_executed: u64,
    pub blocks_visited: u64,
    pub loads_executed: u64,
    pub stores_executed: u64,
    pub bounds_checks_executed: u64,
    pub heap_allocs_executed: u64,
    pub calls_executed: u64,
}

#[derive(Clone, Debug)]
pub struct EvalOutcome {
    pub value: EvalValue,
    pub stats: EvalStats,
}

/// Evaluate a single function with optional callee table and initial memory buffer.
pub fn eval_function(
    func: &Function,
    args: &[EvalValue],
    callees: &HashMap<String, &Function>,
) -> Result<EvalOutcome, EvalError> {
    let mut mem = Memory::new();
    let mut stats = EvalStats::default();
    let val = eval_with_memory(func, args, callees, &mut mem, &mut stats, 0)?;
    Ok(EvalOutcome { value: val, stats })
}

/// Evaluate with caller-provided memory (useful for slice/pointer inputs).
pub fn eval_function_with_memory(
    func: &Function,
    args: &[EvalValue],
    callees: &HashMap<String, &Function>,
    mem: &mut Memory,
) -> Result<EvalOutcome, EvalError> {
    let mut stats = EvalStats::default();
    let val = eval_with_memory(func, args, callees, mem, &mut stats, 0)?;
    Ok(EvalOutcome { value: val, stats })
}

/// Simple flat byte-addressable virtual memory for stack slots, slices, and heap allocs.
#[derive(Clone, Debug)]
pub struct Memory {
    bytes: Vec<u8>,
}

impl Memory {
    pub fn new() -> Self {
        // Reserve page 0 (0..64) so address 0 is null.
        Self { bytes: vec![0; 64] }
    }

    pub fn alloc(&mut self, size: usize, align: usize) -> u64 {
        let align = align.max(1);
        let rem = self.bytes.len() % align;
        if rem != 0 {
            self.bytes.resize(self.bytes.len() + (align - rem), 0);
        }
        let addr = self.bytes.len() as u64;
        self.bytes.resize(self.bytes.len() + size.max(1), 0);
        addr
    }

    pub fn write_u64(&mut self, addr: u64, val: u64) -> Result<(), EvalError> {
        let a = addr as usize;
        if a + 8 > self.bytes.len() {
            return Err(EvalError::MemoryOutOfBounds(addr));
        }
        self.bytes[a..a + 8].copy_from_slice(&val.to_le_bytes());
        Ok(())
    }

    pub fn read_u64(&self, addr: u64) -> Result<u64, EvalError> {
        let a = addr as usize;
        if a + 8 > self.bytes.len() {
            return Err(EvalError::MemoryOutOfBounds(addr));
        }
        let mut buf = [0u8; 8];
        buf.copy_from_slice(&self.bytes[a..a + 8]);
        Ok(u64::from_le_bytes(buf))
    }

    pub fn write_bytes(&mut self, addr: u64, data: &[u8]) -> Result<(), EvalError> {
        let a = addr as usize;
        if a + data.len() > self.bytes.len() {
            return Err(EvalError::MemoryOutOfBounds(addr));
        }
        self.bytes[a..a + data.len()].copy_from_slice(data);
        Ok(())
    }

    pub fn read_bytes(&self, addr: u64, len: usize) -> Result<&[u8], EvalError> {
        let a = addr as usize;
        if a + len > self.bytes.len() {
            return Err(EvalError::MemoryOutOfBounds(addr));
        }
        Ok(&self.bytes[a..a + len])
    }
}

impl Default for Memory {
    fn default() -> Self {
        Self::new()
    }
}

fn eval_with_memory(
    func: &Function,
    args: &[EvalValue],
    callees: &HashMap<String, &Function>,
    mem: &mut Memory,
    stats: &mut EvalStats,
    depth: usize,
) -> Result<EvalValue, EvalError> {
    if depth > 128 {
        return Err(EvalError::StepLimitExceeded);
    }
    let mut vals: Vec<Option<EvalValue>> = vec![None; func.insts.len()];
    for (i, &p) in func.param_values.iter().enumerate() {
        vals[p.index()] = Some(args.get(i).cloned().unwrap_or(EvalValue::Scalar(0)));
    }
    let slot_addrs: Vec<u64> = func
        .slots
        .iter()
        .map(|s| mem.alloc(s.size.max(8) as usize, s.align.max(8) as usize))
        .collect();

    let mut cur_bb = BlockId(0);
    let mut steps = 0usize;

    loop {
        stats.blocks_visited += 1;
        let block = &func.blocks[cur_bb.index()];
        for &v in &block.insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            steps += 1;
            if steps > 1_000_000 {
                return Err(EvalError::StepLimitExceeded);
            }
            stats.instructions_executed += 1;

            let get = |id: ValueId, vals: &[Option<EvalValue>]| -> Result<EvalValue, EvalError> {
                vals.get(id.index())
                    .and_then(|o| o.clone())
                    .ok_or(EvalError::UndefinedValue(id))
            };

            let result = match rec.op {
                Opcode::Const => match &func.consts[rec.aux as usize] {
                    ConstData::Scalar(c) => EvalValue::Scalar(*c as u64),
                    ConstData::ZeroSized => EvalValue::Unit,
                    ConstData::SymbolAddress { addend, .. } => EvalValue::Scalar(*addend as u64),
                },
                Opcode::Copy | Opcode::Opaque => get(ValueId(rec.a), &vals)?,
                Opcode::BinOp => {
                    let l = get(ValueId(rec.a), &vals)?.as_u64()?;
                    let r = get(ValueId(rec.b), &vals)?.as_u64()?;
                    let signed = rec.is_signed();
                    let out = eval_binop(decode_binop(rec.aux), l, r, signed)?;
                    EvalValue::Scalar(out)
                }
                Opcode::CheckedBinOp => {
                    let l = get(ValueId(rec.a), &vals)?.as_u64()?;
                    let r = get(ValueId(rec.b), &vals)?.as_u64()?;
                    let signed = rec.is_signed();
                    let (res, ovf) = eval_checked_binop(decode_binop(rec.aux), l, r, signed);
                    EvalValue::Aggregate(vec![EvalValue::Scalar(res), EvalValue::Scalar(u64::from(ovf))])
                }
                Opcode::UnaryOp => {
                    let x = get(ValueId(rec.a), &vals)?.as_u64()?;
                    let out = match decode_unop(rec.aux) {
                        UnaryOp::Not => !x,
                        UnaryOp::Neg => (x as i64).wrapping_neg() as u64,
                        UnaryOp::PtrMetadata => x,
                    };
                    EvalValue::Scalar(out)
                }
                Opcode::Cast => {
                    let x = get(ValueId(rec.a), &vals)?.as_u64()?;
                    let out = match decode_cast(rec.aux) {
                        CastKind::IntToInt => {
                            if let Some((bits, signed)) = func.scalar_int_info(func.ty(v)) {
                                mask_or_sext(x, bits, signed && rec.is_signed())
                            } else {
                                x
                            }
                        }
                        _ => x,
                    };
                    EvalValue::Scalar(out)
                }
                Opcode::Select => {
                    let c = get(ValueId(rec.aux), &vals)?.as_u64()?;
                    if c != 0 {
                        get(ValueId(rec.a), &vals)?
                    } else {
                        get(ValueId(rec.b), &vals)?
                    }
                }
                Opcode::MakeAggregate => {
                    let mut fields = Vec::with_capacity(rec.b as usize);
                    for &raw in func.extra_slice(rec.a, rec.b) {
                        fields.push(get(ValueId(raw), &vals)?);
                    }
                    EvalValue::Aggregate(fields)
                }
                Opcode::Field => {
                    let agg = get(ValueId(rec.a), &vals)?;
                    match agg {
                        EvalValue::Aggregate(fields) => fields
                            .get(rec.aux as usize)
                            .cloned()
                            .ok_or_else(|| EvalError::TypeMismatch("field out of range".into()))?,
                        EvalValue::Slice { ptr, len } => {
                            if rec.aux == 0 {
                                EvalValue::Scalar(ptr)
                            } else {
                                EvalValue::Scalar(len)
                            }
                        }
                        other => {
                            return Err(EvalError::TypeMismatch(format!(
                                "Field on non-aggregate {other:?}"
                            )));
                        }
                    }
                }
                Opcode::UpdateField => {
                    let mut fields = match get(ValueId(rec.a), &vals)? {
                        EvalValue::Aggregate(f) => f,
                        _ => vec![EvalValue::Scalar(0); rec.aux as usize + 1],
                    };
                    let idx = rec.aux as usize;
                    if idx >= fields.len() {
                        fields.resize(idx + 1, EvalValue::Scalar(0));
                    }
                    fields[idx] = get(ValueId(rec.b), &vals)?;
                    EvalValue::Aggregate(fields)
                }
                Opcode::MakeVariant => {
                    let mut fields = Vec::with_capacity(rec.b as usize);
                    for &raw in func.extra_slice(rec.a, rec.b) {
                        fields.push(get(ValueId(raw), &vals)?);
                    }
                    EvalValue::Variant {
                        variant: rec.aux,
                        fields,
                    }
                }
                Opcode::Discriminant => match get(ValueId(rec.a), &vals)? {
                    EvalValue::Variant { variant, .. } => {
                        let disc = func
                            .types
                            .semantic()
                            .discriminant(func.ty(ValueId(rec.a)), variant)
                            .unwrap_or(u128::from(variant));
                        EvalValue::Scalar(disc as u64)
                    }
                    EvalValue::Scalar(s) => EvalValue::Scalar(s),
                    other => {
                        return Err(EvalError::TypeMismatch(format!(
                            "Discriminant on {other:?}"
                        )));
                    }
                },
                Opcode::VariantPayload => match get(ValueId(rec.a), &vals)? {
                    EvalValue::Variant { fields, .. } => fields
                        .get(rec.b as usize)
                        .cloned()
                        .unwrap_or(EvalValue::Scalar(0)),
                    other => {
                        return Err(EvalError::TypeMismatch(format!(
                            "VariantPayload on {other:?}"
                        )));
                    }
                },
                Opcode::MakeSlice => {
                    let ptr = get(ValueId(rec.a), &vals)?.as_u64()?;
                    let len = get(ValueId(rec.b), &vals)?.as_u64()?;
                    EvalValue::Slice { ptr, len }
                }
                Opcode::SlicePtr => match get(ValueId(rec.a), &vals)? {
                    EvalValue::Slice { ptr, .. } => EvalValue::Scalar(ptr),
                    EvalValue::Aggregate(f) if !f.is_empty() => f[0].clone(),
                    EvalValue::Scalar(p) => EvalValue::Scalar(p),
                    other => return Err(EvalError::TypeMismatch(format!("SlicePtr on {other:?}"))),
                },
                Opcode::SliceLen => match get(ValueId(rec.a), &vals)? {
                    EvalValue::Slice { len, .. } => EvalValue::Scalar(len),
                    EvalValue::Aggregate(f) if f.len() >= 2 => f[1].clone(),
                    other => return Err(EvalError::TypeMismatch(format!("SliceLen on {other:?}"))),
                },
                Opcode::SlotAddr => EvalValue::Scalar(slot_addrs[rec.aux as usize]),
                Opcode::FieldAddr => {
                    let base = get(ValueId(rec.a), &vals)?.as_u64()?;
                    EvalValue::Scalar(base.wrapping_add(u64::from(rec.aux)))
                }
                Opcode::IndexAddr => {
                    let base = get(ValueId(rec.a), &vals)?.as_u64()?;
                    let idx = get(ValueId(rec.b), &vals)?.as_u64()?;
                    EvalValue::Scalar(base.wrapping_add(idx.wrapping_mul(u64::from(rec.aux))))
                }
                Opcode::Load => {
                    stats.loads_executed += 1;
                    let addr = get(ValueId(rec.a), &vals)?.as_u64()?.wrapping_add(u64::from(rec.aux));
                    EvalValue::Scalar(mem.read_u64(addr)?)
                }
                Opcode::Store => {
                    stats.stores_executed += 1;
                    let addr = get(ValueId(rec.a), &vals)?.as_u64()?.wrapping_add(u64::from(rec.aux));
                    let val = get(ValueId(rec.b), &vals)?.as_u64()?;
                    mem.write_u64(addr, val)?;
                    EvalValue::Unit
                }
                Opcode::BoundsCheck => {
                    stats.bounds_checks_executed += 1;
                    let idx = get(ValueId(rec.a), &vals)?.as_u64()?;
                    let len = get(ValueId(rec.b), &vals)?.as_u64()?;
                    if idx >= len {
                        return Err(EvalError::Trap(TrapKind::BoundsCheck));
                    }
                    EvalValue::Unit
                }
                Opcode::Assume => {
                    let c = get(ValueId(rec.a), &vals)?.as_u64()?;
                    if c == 0 {
                        return Err(EvalError::Unreachable);
                    }
                    EvalValue::Unit
                }
                Opcode::HeapAlloc => {
                    stats.heap_allocs_executed += 1;
                    let size = get(ValueId(rec.a), &vals)?.as_u64()? as usize;
                    let align = get(ValueId(rec.b), &vals)?.as_u64()? as usize;
                    EvalValue::Scalar(mem.alloc(size, align))
                }
                Opcode::HeapFree | Opcode::Fence | Opcode::Escape => EvalValue::Unit,
                Opcode::Call => {
                    stats.calls_executed += 1;
                    let callee_name = &func.callees[rec.aux as usize].symbol;
                    let callee_fn = callees
                        .get(callee_name.as_str())
                        .copied()
                        .ok_or_else(|| EvalError::UnknownCallee(callee_name.clone()))?;
                    let mut cargs = Vec::with_capacity(rec.b as usize);
                    for &raw in func.extra_slice(rec.a, rec.b) {
                        cargs.push(get(ValueId(raw), &vals)?);
                    }
                    eval_with_memory(callee_fn, &cargs, callees, mem, stats, depth + 1)?
                }
                Opcode::ExtractWord => match get(ValueId(rec.a), &vals)? {
                    EvalValue::Aggregate(f) => f
                        .get(rec.aux as usize)
                        .cloned()
                        .unwrap_or(EvalValue::Scalar(0)),
                    other => other,
                },
                Opcode::PackWords => {
                    let a = get(ValueId(rec.a), &vals)?;
                    let b = get(ValueId(rec.b), &vals)?;
                    EvalValue::Aggregate(vec![a, b])
                }
                _ => EvalValue::Unit,
            };
            vals[v.index()] = Some(result);
        }

        let next_target = match &block.term {
            Terminator::Goto(t) => *t,
            Terminator::Branch {
                cond,
                then_target,
                else_target,
            } => {
                let c = vals[cond.index()]
                    .as_ref()
                    .ok_or(EvalError::UndefinedValue(*cond))?
                    .as_u64()?;
                if c != 0 { *then_target } else { *else_target }
            }
            Terminator::Switch {
                discriminant,
                cases,
                otherwise,
            } => {
                let d = vals[discriminant.index()]
                    .as_ref()
                    .ok_or(EvalError::UndefinedValue(*discriminant))?
                    .as_u64()?;
                cases
                    .iter()
                    .find(|&&(k, _)| k == d)
                    .map_or(*otherwise, |&(_, t)| t)
            }
            Terminator::Return(Some(v)) => {
                return vals[v.index()]
                    .clone()
                    .ok_or(EvalError::UndefinedValue(*v));
            }
            Terminator::Return(None) => return Ok(EvalValue::Unit),
            Terminator::Trap { reason } => return Err(EvalError::Trap(*reason)),
            Terminator::Unreachable => return Err(EvalError::Unreachable),
        };

        // Evaluate block arguments simultaneously before overwriting destination params.
        let arg_ids = func.edge_arg_slice(next_target.args);
        let mut incoming = Vec::with_capacity(arg_ids.len());
        for &aid in arg_ids {
            incoming.push(
                vals[aid.index()]
                    .clone()
                    .ok_or(EvalError::UndefinedValue(aid))?,
            );
        }
        let dst_params = &func.blocks[next_target.block.index()].params;
        for (&pid, val) in dst_params.iter().zip(incoming) {
            vals[pid.index()] = Some(val);
        }
        cur_bb = next_target.block;
    }
}

pub fn eval_binop(op: BinaryOp, l: u64, r: u64, signed: bool) -> Result<u64, EvalError> {
    Ok(match op {
        BinaryOp::Add | BinaryOp::AddUnchecked | BinaryOp::Offset => l.wrapping_add(r),
        BinaryOp::Sub | BinaryOp::SubUnchecked => l.wrapping_sub(r),
        BinaryOp::Mul | BinaryOp::MulUnchecked => l.wrapping_mul(r),
        BinaryOp::Div | BinaryOp::DivExact => {
            if r == 0 {
                return Err(EvalError::Trap(TrapKind::DivByZero));
            }
            if signed {
                (l as i64).wrapping_div(r as i64) as u64
            } else {
                l / r
            }
        }
        BinaryOp::Rem => {
            if r == 0 {
                return Err(EvalError::Trap(TrapKind::DivByZero));
            }
            if signed {
                (l as i64).wrapping_rem(r as i64) as u64
            } else {
                l % r
            }
        }
        BinaryOp::BitXor => l ^ r,
        BinaryOp::BitAnd => l & r,
        BinaryOp::BitOr | BinaryOp::BitOrDisjoint => l | r,
        BinaryOp::Shl | BinaryOp::ShlUnchecked => l.wrapping_shl(r as u32),
        BinaryOp::Shr | BinaryOp::ShrUnchecked => {
            if signed {
                (l as i64).wrapping_shr(r as u32) as u64
            } else {
                l.wrapping_shr(r as u32)
            }
        }
        BinaryOp::Eq => u64::from(l == r),
        BinaryOp::Ne => u64::from(l != r),
        BinaryOp::Lt => u64::from(if signed { (l as i64) < (r as i64) } else { l < r }),
        BinaryOp::Le => u64::from(if signed { (l as i64) <= (r as i64) } else { l <= r }),
        BinaryOp::Gt => u64::from(if signed { (l as i64) > (r as i64) } else { l > r }),
        BinaryOp::Ge => u64::from(if signed { (l as i64) >= (r as i64) } else { l >= r }),
        BinaryOp::Cmp => {
            let ord = if signed {
                (l as i64).cmp(&(r as i64))
            } else {
                l.cmp(&r)
            };
            match ord {
                std::cmp::Ordering::Less => (-1i64) as u64,
                std::cmp::Ordering::Equal => 0,
                std::cmp::Ordering::Greater => 1,
            }
        }
        BinaryOp::AddWithOverflow | BinaryOp::SubWithOverflow | BinaryOp::MulWithOverflow => {
            eval_checked_binop(op, l, r, signed).0
        }
    })
}

fn eval_checked_binop(op: BinaryOp, l: u64, r: u64, signed: bool) -> (u64, bool) {
    match (op, signed) {
        (BinaryOp::AddWithOverflow, true) => {
            let (v, o) = (l as i64).overflowing_add(r as i64);
            (v as u64, o)
        }
        (BinaryOp::AddWithOverflow, false) => l.overflowing_add(r),
        (BinaryOp::SubWithOverflow, true) => {
            let (v, o) = (l as i64).overflowing_sub(r as i64);
            (v as u64, o)
        }
        (BinaryOp::SubWithOverflow, false) => l.overflowing_sub(r),
        (BinaryOp::MulWithOverflow, true) => {
            let (v, o) = (l as i64).overflowing_mul(r as i64);
            (v as u64, o)
        }
        (BinaryOp::MulWithOverflow, false) => l.overflowing_mul(r),
        _ => (l, false),
    }
}

fn mask_or_sext(val: u64, bits: u8, signed: bool) -> u64 {
    if bits >= 64 {
        return val;
    }
    let mask = (1u64 << bits) - 1;
    let masked = val & mask;
    if signed && (masked & (1u64 << (bits - 1))) != 0 {
        masked | !mask
    } else {
        masked
    }
}
