//! Reference interpreter for `kfrc-cfg` S-IR and L-IR.
//!
//! Used for differential testing: verifies that every optimization pass (inlining,
//! aggregate/variant folding, alias forwarding, BCE, LICM, heap-to-stack elision,
//! layout lowering) preserves exact observable semantics.

use std::fmt;

use kfrc_body::fx_hash::HashMap;
use kfrc_body::{BinaryOp, CastKind, TypeOracle, UnaryOp};

use crate::ir::{
    BlockId, ConstData, Function, Opcode, Terminator, TrapKind, ValueId, decode_binop, decode_cast,
    decode_unop,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EvalValue {
    Unit,
    Scalar(u64),
    Scalar128(u128),
    Vec256([u8; 32]),
    Vec512([u8; 64]),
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
            Self::Scalar128(v) => Ok(*v as u64),
            Self::Vec256(b) => Ok(u64::from_le_bytes(b[0..8].try_into().unwrap())),
            Self::Vec512(b) => Ok(u64::from_le_bytes(b[0..8].try_into().unwrap())),
            Self::Unit => Ok(0),
            other => Err(EvalError::TypeMismatch(format!(
                "expected scalar, got {other:?}"
            ))),
        }
    }

    pub fn as_u128(&self) -> Result<u128, EvalError> {
        match self {
            Self::Scalar128(v) => Ok(*v),
            Self::Scalar(v) => Ok(u128::from(*v)),
            Self::Vec256(b) => Ok(u128::from_le_bytes(b[0..16].try_into().unwrap())),
            Self::Vec512(b) => Ok(u128::from_le_bytes(b[0..16].try_into().unwrap())),
            Self::Aggregate(f) if f.len() == 2 => {
                let lo = f[0].as_u64()?;
                let hi = f[1].as_u64()?;
                Ok(u128::from(lo) | (u128::from(hi) << 64))
            }
            Self::Unit => Ok(0),
            other => Err(EvalError::TypeMismatch(format!(
                "expected 128-bit scalar, got {other:?}"
            ))),
        }
    }

    pub fn to_vec_bytes(&self, len: usize) -> Result<Vec<u8>, EvalError> {
        match (self, len) {
            (Self::Vec512(b), 64) => Ok(b.to_vec()),
            (Self::Vec256(b), 32) => Ok(b.to_vec()),
            (_, 16) => Ok(self.as_u128()?.to_le_bytes().to_vec()),
            (Self::Scalar(v), l) => {
                let mut out = vec![0u8; l];
                let bs = v.to_le_bytes();
                let n = l.min(8);
                out[..n].copy_from_slice(&bs[..n]);
                Ok(out)
            }
            (other, _) => Err(EvalError::TypeMismatch(format!(
                "expected {len}-byte vector, got {other:?}"
            ))),
        }
    }

    pub fn from_vec_bytes(bytes: &[u8]) -> Result<Self, EvalError> {
        match bytes.len() {
            16 => {
                let mut b = [0u8; 16];
                b.copy_from_slice(bytes);
                Ok(Self::Scalar128(u128::from_le_bytes(b)))
            }
            32 => {
                let mut b = [0u8; 32];
                b.copy_from_slice(bytes);
                Ok(Self::Vec256(b))
            }
            64 => {
                let mut b = [0u8; 64];
                b.copy_from_slice(bytes);
                Ok(Self::Vec512(b))
            }
            n => Err(EvalError::Unsupported(format!(
                "unsupported vector byte width {n}"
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
    Unsupported(String),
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
        let a = usize::try_from(addr).map_err(|_| EvalError::MemoryOutOfBounds(addr))?;
        let end = a.checked_add(8).ok_or(EvalError::MemoryOutOfBounds(addr))?;
        if end > self.bytes.len() {
            return Err(EvalError::MemoryOutOfBounds(addr));
        }
        self.bytes[a..end].copy_from_slice(&val.to_le_bytes());
        Ok(())
    }

    pub fn read_u64(&self, addr: u64) -> Result<u64, EvalError> {
        let a = usize::try_from(addr).map_err(|_| EvalError::MemoryOutOfBounds(addr))?;
        let end = a.checked_add(8).ok_or(EvalError::MemoryOutOfBounds(addr))?;
        if end > self.bytes.len() {
            return Err(EvalError::MemoryOutOfBounds(addr));
        }
        let mut buf = [0u8; 8];
        buf.copy_from_slice(&self.bytes[a..end]);
        Ok(u64::from_le_bytes(buf))
    }

    pub fn write_bytes(&mut self, addr: u64, data: &[u8]) -> Result<(), EvalError> {
        let a = usize::try_from(addr).map_err(|_| EvalError::MemoryOutOfBounds(addr))?;
        let end = a
            .checked_add(data.len())
            .ok_or(EvalError::MemoryOutOfBounds(addr))?;
        if end > self.bytes.len() {
            return Err(EvalError::MemoryOutOfBounds(addr));
        }
        self.bytes[a..end].copy_from_slice(data);
        Ok(())
    }

    pub fn read_bytes(&self, addr: u64, len: usize) -> Result<&[u8], EvalError> {
        let a = usize::try_from(addr).map_err(|_| EvalError::MemoryOutOfBounds(addr))?;
        let end = a.checked_add(len).ok_or(EvalError::MemoryOutOfBounds(addr))?;
        if end > self.bytes.len() {
            return Err(EvalError::MemoryOutOfBounds(addr));
        }
        Ok(&self.bytes[a..end])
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
    let mut vals: Vec<Option<EvalValue>> = vec![None; func.num_insts()];
    for (i, &p) in func.param_values.iter().enumerate() {
        vals[p.index()] = Some(args.get(i).cloned().unwrap_or(EvalValue::Scalar(0)));
    }
    let slot_addrs: Vec<u64> = func
        .slots
        .iter()
        .map(|s| mem.alloc(s.size.max(8) as usize, s.align.max(8) as usize))
        .collect();
    let mut data_addrs: HashMap<&str, u64> = HashMap::default();
    for obj in &func.data_objects {
        let sz = obj.bytes.len().max(1);
        let align = (obj.align as usize).clamp(1, 64);
        let addr = mem.alloc(sz, align);
        if !obj.bytes.is_empty() {
            let _ = mem.write_bytes(addr, &obj.bytes);
        }
        data_addrs.insert(obj.symbol.as_str(), addr);
    }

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
                    ConstData::Scalar(c) => {
                        if matches!(func.scalar_int_info(func.ty(v)), Some((128, _)))
                            || func.vec_width_bits(func.ty(v)) == Some(128)
                        {
                            EvalValue::Scalar128(*c)
                        } else {
                            EvalValue::Scalar(*c as u64)
                        }
                    }
                    ConstData::ZeroSized => EvalValue::Unit,
                    ConstData::VecZero => match func.vec_width_bits(func.ty(v)) {
                        Some(256) => EvalValue::Vec256([0u8; 32]),
                        Some(512) => EvalValue::Vec512([0u8; 64]),
                        _ => EvalValue::Scalar128(0),
                    },
                    ConstData::SymbolAddress { symbol, addend } => {
                        let base = func
                            .symbols
                            .get(symbol.index())
                            .and_then(|s| data_addrs.get(s.as_str()).copied())
                            .unwrap_or(0);
                        EvalValue::Scalar(base.wrapping_add(*addend as u64))
                    }
                },
                Opcode::SymbolAddr => {
                    let base = func
                        .symbols
                        .get(rec.aux as usize)
                        .and_then(|s| data_addrs.get(s.as_str()).copied())
                        .unwrap_or(0);
                    EvalValue::Scalar(base)
                }
                Opcode::Copy | Opcode::Opaque => get(ValueId(rec.a), &vals)?,
                Opcode::BinOp => {
                    let signed = rec.is_signed();
                    let lhs_ty = func.ty(ValueId(rec.a));
                    let op = decode_binop(rec.aux);
                    if let Some((128, _)) = func.scalar_int_info(lhs_ty) {
                        let l = get(ValueId(rec.a), &vals)?.as_u128()?;
                        let r = get(ValueId(rec.b), &vals)?.as_u128()?;
                        eval_binop_128(op, l, r, signed)?
                    } else {
                        let l = get(ValueId(rec.a), &vals)?.as_u64()?;
                        let r = get(ValueId(rec.b), &vals)?.as_u64()?;
                        let out = if let Some((bits, _)) = func.scalar_int_info(lhs_ty)
                            && bits <= 64
                        {
                            eval_binop_typed(op, l, r, bits, signed)?
                        } else {
                            eval_binop(op, l, r, signed)?
                        };
                        EvalValue::Scalar(out)
                    }
                }
                Opcode::CheckedBinOp => {
                    let l = get(ValueId(rec.a), &vals)?.as_u64()?;
                    let r = get(ValueId(rec.b), &vals)?.as_u64()?;
                    let (bits, ty_signed) = func
                        .scalar_int_info(func.ty(ValueId(rec.a)))
                        .unwrap_or((64, rec.is_signed()));
                    let signed = rec.is_signed() || ty_signed;
                    let (res, ovf) = eval_checked_binop_typed(
                        decode_binop(rec.aux),
                        l,
                        r,
                        bits,
                        signed,
                    )
                    .unwrap_or_else(|| eval_checked_binop(decode_binop(rec.aux), l, r, signed));
                    EvalValue::Aggregate(vec![
                        EvalValue::Scalar(res),
                        EvalValue::Scalar(u64::from(ovf)),
                    ])
                }
                Opcode::UnaryOp => {
                    if let Some((128, _)) = func.scalar_int_info(func.ty(v)) {
                        let x = get(ValueId(rec.a), &vals)?.as_u128()?;
                        let out = match decode_unop(rec.aux) {
                            UnaryOp::Not => !x,
                            UnaryOp::Neg => (x as i128).wrapping_neg() as u128,
                            UnaryOp::PtrMetadata => x,
                        };
                        EvalValue::Scalar128(out)
                    } else {
                        let x = get(ValueId(rec.a), &vals)?.as_u64()?;
                        let out = eval_unop_typed(
                            decode_unop(rec.aux),
                            x,
                            func.types.shape(func.ty(v)),
                        )
                        .unwrap_or_else(|| match decode_unop(rec.aux) {
                            UnaryOp::Not => !x,
                            UnaryOp::Neg => (x as i64).wrapping_neg() as u64,
                            UnaryOp::PtrMetadata => x,
                        });
                        EvalValue::Scalar(out)
                    }
                }
                Opcode::Cast => {
                    let src_val = get(ValueId(rec.a), &vals)?;
                    let dst_info = func.scalar_int_info(func.ty(v));
                    let src_info = func.scalar_int_info(func.ty(ValueId(rec.a)));
                    match decode_cast(rec.aux) {
                        CastKind::IntToInt => {
                            if let Some((128, _)) = dst_info {
                                let raw = match src_info {
                                    Some((128, _)) => src_val.as_u128()?,
                                    Some((bits, true)) => {
                                        let s = mask_or_sext(src_val.as_u64()?, bits, true) as i64;
                                        (s as i128) as u128
                                    }
                                    Some((bits, _)) => {
                                        u128::from(mask_or_sext(src_val.as_u64()?, bits, false))
                                    }
                                    None => src_val.as_u128()?,
                                };
                                EvalValue::Scalar128(raw)
                            } else if let Some((bits, signed)) = dst_info {
                                let x = src_val.as_u64()?;
                                EvalValue::Scalar(mask_or_sext(x, bits, signed))
                            } else {
                                EvalValue::Scalar(src_val.as_u64()?)
                            }
                        }
                        CastKind::Transmute => {
                            if let Some(bits) = func.vec_width_bits(func.ty(v)) {
                                let bytes = src_val.to_vec_bytes(usize::from(bits / 8))?;
                                EvalValue::from_vec_bytes(&bytes)?
                            } else if matches!(dst_info, Some((128, _)))
                                || func
                                    .types
                                    .size_align(func.ty(v))
                                    .is_some_and(|sa| sa.size > 8 && sa.size <= 16)
                            {
                                EvalValue::Scalar128(src_val.as_u128()?)
                            } else {
                                EvalValue::Scalar(src_val.as_u64()?)
                            }
                        }
                        CastKind::IntToFloat => {
                            let (src_bits, src_signed) = src_info.unwrap_or((64, false));
                            let raw = mask_or_sext(src_val.as_u64()?, src_bits, src_signed);
                            match func.types.shape(func.ty(v)) {
                                kfrc_body::TypeShape::Float { bits: 32 } => {
                                    let f = if src_signed {
                                        (raw as i64) as f32
                                    } else {
                                        raw as f32
                                    };
                                    EvalValue::Scalar(u64::from(f.to_bits()))
                                }
                                _ => {
                                    let f = if src_signed {
                                        (raw as i64) as f64
                                    } else {
                                        raw as f64
                                    };
                                    EvalValue::Scalar(f.to_bits())
                                }
                            }
                        }
                        _ => EvalValue::Scalar(src_val.as_u64()?),
                    }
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
                    EvalValue::Scalar(s) => EvalValue::Scalar(
                        crate::abi::scalar_discriminant(func, func.ty(ValueId(rec.a)), func.ty(v), s)
                            .unwrap_or(s),
                    ),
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
                    let load_ty = func.ty(v);
                    let bytes = func.types.size_align(load_ty).map_or(8, |sa| sa.size as usize);
                    match bytes {
                        0 => EvalValue::Unit,
                        1 => {
                            let b = mem.read_bytes(addr, 1)?[0];
                            let signed = matches!(func.scalar_int_info(load_ty), Some((_, true)));
                            EvalValue::Scalar(if signed { (b as i8) as i64 as u64 } else { u64::from(b) })
                        }
                        2 => {
                            let bs = mem.read_bytes(addr, 2)?;
                            let raw = u16::from_le_bytes([bs[0], bs[1]]);
                            let signed = matches!(func.scalar_int_info(load_ty), Some((_, true)));
                            EvalValue::Scalar(if signed { (raw as i16) as i64 as u64 } else { u64::from(raw) })
                        }
                        4 => {
                            let bs = mem.read_bytes(addr, 4)?;
                            let raw = u32::from_le_bytes([bs[0], bs[1], bs[2], bs[3]]);
                            let signed = matches!(func.scalar_int_info(load_ty), Some((_, true)));
                            EvalValue::Scalar(if signed { (raw as i32) as i64 as u64 } else { u64::from(raw) })
                        }
                        16 => {
                            let bs = mem.read_bytes(addr, 16)?;
                            let mut buf = [0u8; 16];
                            buf.copy_from_slice(bs);
                            let raw = u128::from_le_bytes(buf);
                            if matches!(func.scalar_int_info(load_ty), Some((128, _)))
                                || func.vec_width_bits(load_ty) == Some(128)
                            {
                                EvalValue::Scalar128(raw)
                            } else {
                                EvalValue::Aggregate(vec![
                                    EvalValue::Scalar(raw as u64),
                                    EvalValue::Scalar((raw >> 64) as u64),
                                ])
                            }
                        }
                        32 if func.vec_width_bits(load_ty) == Some(256) => {
                            let bs = mem.read_bytes(addr, 32)?;
                            EvalValue::from_vec_bytes(bs)?
                        }
                        64 if func.vec_width_bits(load_ty) == Some(512) => {
                            let bs = mem.read_bytes(addr, 64)?;
                            EvalValue::from_vec_bytes(bs)?
                        }
                        _ => EvalValue::Scalar(mem.read_u64(addr)?),
                    }
                }
                Opcode::Store => {
                    stats.stores_executed += 1;
                    let addr = get(ValueId(rec.a), &vals)?.as_u64()?.wrapping_add(u64::from(rec.aux));
                    let val_id = ValueId(rec.b);
                    let val = get(val_id, &vals)?;
                    let store_ty = func.ty(val_id);
                    let bytes = func.types.size_align(store_ty).map_or(8, |sa| sa.size as usize);
                    match bytes {
                        0 => {}
                        1 => mem.write_bytes(addr, &[val.as_u64()? as u8])?,
                        2 => mem.write_bytes(addr, &(val.as_u64()? as u16).to_le_bytes())?,
                        4 => mem.write_bytes(addr, &(val.as_u64()? as u32).to_le_bytes())?,
                        16 => {
                            let raw = val.as_u128()?;
                            mem.write_bytes(addr, &raw.to_le_bytes())?;
                        }
                        32 if func.vec_width_bits(store_ty) == Some(256) => {
                            let bs = val.to_vec_bytes(32)?;
                            mem.write_bytes(addr, &bs)?;
                        }
                        64 if func.vec_width_bits(store_ty) == Some(512) => {
                            let bs = val.to_vec_bytes(64)?;
                            mem.write_bytes(addr, &bs)?;
                        }
                        _ => mem.write_u64(addr, val.as_u64()?)?,
                    }
                    EvalValue::Unit
                }
                Opcode::CopyBytes => {
                    let args = func.extra_slice(rec.a, rec.b);
                    if args.len() >= 3 {
                        let dst = get(ValueId(args[0]), &vals)?.as_u64()?;
                        let src = get(ValueId(args[1]), &vals)?.as_u64()?;
                        let count = get(ValueId(args[2]), &vals)?.as_u64()?;
                        let total = (count as usize).saturating_mul(rec.aux as usize);
                        if total > 0 {
                            let tmp = mem.read_bytes(src, total)?.to_vec();
                            mem.write_bytes(dst, &tmp)?;
                        }
                    }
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
                Opcode::HeapFree | Opcode::Escape | Opcode::StorageLive | Opcode::StorageDead => {
                    EvalValue::Unit
                }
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
                    EvalValue::Scalar128(v128) => {
                        if rec.aux == 0 {
                            EvalValue::Scalar(v128 as u64)
                        } else {
                            EvalValue::Scalar((v128 >> 64) as u64)
                        }
                    }
                    other => other,
                },
                Opcode::PackWords => {
                    let a = get(ValueId(rec.a), &vals)?;
                    let b = get(ValueId(rec.b), &vals)?;
                    if matches!(func.scalar_int_info(func.ty(v)), Some((128, _))) {
                        let lo = a.as_u64()?;
                        let hi = b.as_u64()?;
                        EvalValue::Scalar128(u128::from(lo) | (u128::from(hi) << 64))
                    } else {
                        EvalValue::Aggregate(vec![a, b])
                    }
                }
                Opcode::IntIntrinsic => {
                    let intr = &func.intrinsics[rec.aux as usize];
                    let ops = func.extra_slice(rec.a, rec.b);
                    let bits = func
                        .scalar_int_info(func.ty(v))
                        .map_or(64, |(b, _)| b);
                    let a0 = ops
                        .first()
                        .map(|&id| get(ValueId(id), &vals))
                        .transpose()?
                        .and_then(|x| x.as_u64().ok())
                        .unwrap_or(0);
                    let res = match intr {
                        kfrc_body::IntegerIntrinsic::ByteSwap => match bits {
                            16 => u64::from((a0 as u16).swap_bytes()),
                            32 => u64::from((a0 as u32).swap_bytes()),
                            64 => a0.swap_bytes(),
                            _ => a0 & 0xff,
                        },
                        kfrc_body::IntegerIntrinsic::BitReverse => match bits {
                            8 => u64::from((a0 as u8).reverse_bits()),
                            16 => u64::from((a0 as u16).reverse_bits()),
                            32 => u64::from((a0 as u32).reverse_bits()),
                            _ => a0.reverse_bits(),
                        },
                        kfrc_body::IntegerIntrinsic::BitCount { kind, .. } => match kind {
                            kfrc_body::BitCountKind::Ones => {
                                let mask = if bits >= 64 { u64::MAX } else { (1u64 << bits) - 1 };
                                u64::from((a0 & mask).count_ones())
                            }
                            kfrc_body::BitCountKind::LeadingZeros => match bits {
                                8 => u64::from((a0 as u8).leading_zeros()),
                                16 => u64::from((a0 as u16).leading_zeros()),
                                32 => u64::from((a0 as u32).leading_zeros()),
                                _ => u64::from(a0.leading_zeros()),
                            },
                            kfrc_body::BitCountKind::TrailingZeros => match bits {
                                8 => u64::from((a0 as u8).trailing_zeros()),
                                16 => u64::from((a0 as u16).trailing_zeros()),
                                32 => u64::from((a0 as u32).trailing_zeros()),
                                _ => u64::from(a0.trailing_zeros()),
                            },
                        },
                        kfrc_body::IntegerIntrinsic::FunnelShift { direction, .. }
                            if ops.len() >= 3 =>
                        {
                            let a1 = get(ValueId(ops[1]), &vals)?.as_u64()?;
                            let amt = (get(ValueId(ops[2]), &vals)?.as_u64()? as u32)
                                & (u32::from(bits).saturating_sub(1));
                            let mask = if bits >= 64 { u64::MAX } else { (1u64 << bits) - 1 };
                            let hi = a0 & mask;
                            let lo = a1 & mask;
                            if amt == 0 {
                                match direction {
                                    kfrc_body::FunnelDirection::Left => hi,
                                    kfrc_body::FunnelDirection::Right => lo,
                                }
                            } else {
                                match direction {
                                    kfrc_body::FunnelDirection::Left => {
                                        ((hi << amt) | (lo >> (u32::from(bits) - amt))) & mask
                                    }
                                    kfrc_body::FunnelDirection::Right => {
                                        ((lo >> amt) | (hi << (u32::from(bits) - amt))) & mask
                                    }
                                }
                            }
                        }
                        other => {
                            return Err(EvalError::Unsupported(format!(
                                "integer intrinsic {other:?} (arity {})",
                                ops.len()
                            )));
                        }
                    };
                    EvalValue::Scalar(res)
                }
                Opcode::VecUnary | Opcode::VecBinOp | Opcode::VecOp3 => {
                    let sop = crate::ir::decode_simd_op(rec.aux);
                    let (a_id, b_id, c_id) = match rec.op {
                        Opcode::VecUnary => (ValueId(rec.a), None, None),
                        Opcode::VecBinOp => (ValueId(rec.a), Some(ValueId(rec.b)), None),
                        Opcode::VecOp3 => {
                            let ops = func.extra_slice(rec.a, rec.b);
                            (
                                ValueId(ops[0]),
                                ops.get(1).copied().map(ValueId),
                                ops.get(2).copied().map(ValueId),
                            )
                        }
                        _ => unreachable!(),
                    };
                    let width_bits = if sop.is_scalar_result() {
                        func.vec_width_bits(func.ty(a_id)).unwrap_or(128)
                    } else {
                        func.vec_width_bits(func.ty(v))
                            .or_else(|| func.vec_width_bits(func.ty(a_id)))
                            .unwrap_or(128)
                    };
                    let width_bytes = usize::from(width_bits / 8);
                    let a_val = get(a_id, &vals)?;
                    let b_val = b_id.map(|id| get(id, &vals)).transpose()?;
                    let c_val = c_id.map(|id| get(id, &vals)).transpose()?;
                    if sop == kfrc_body::Simd128Op::ScalarToVecZero {
                        let raw = a_val.as_u64()?;
                        let src_bytes = crate::summary::mem_access_bytes(func, func.ty(a_id))
                            .clamp(1, 8) as usize;
                        let mut out = vec![0u8; width_bytes];
                        let bs = raw.to_le_bytes();
                        out[..src_bytes].copy_from_slice(&bs[..src_bytes]);
                        EvalValue::from_vec_bytes(&out)?
                    } else if sop == kfrc_body::Simd128Op::ExtractLane0 {
                        let ab = a_val.to_vec_bytes(width_bytes)?;
                        let dst_bytes = crate::summary::mem_access_bytes(func, func.ty(v))
                            .clamp(1, 8) as usize;
                        let mut le = [0u8; 8];
                        le[..dst_bytes].copy_from_slice(&ab[..dst_bytes]);
                        let signed = matches!(func.scalar_int_info(func.ty(v)), Some((_, true)));
                        EvalValue::Scalar(mask_or_sext(
                            u64::from_le_bytes(le),
                            (dst_bytes * 8) as u8,
                            signed,
                        ))
                    } else if sop == kfrc_body::Simd128Op::ZeroExt128To256 {
                        let ab = a_val.to_vec_bytes(16)?;
                        let mut out = vec![0u8; width_bytes];
                        out[0..16].copy_from_slice(&ab);
                        EvalValue::from_vec_bytes(&out)?
                    } else if sop == kfrc_body::Simd128Op::Broadcast128 {
                        let ab = a_val.to_vec_bytes(16)?;
                        let mut out = vec![0u8; width_bytes];
                        for chunk in out.chunks_exact_mut(16) {
                            chunk.copy_from_slice(&ab);
                        }
                        EvalValue::from_vec_bytes(&out)?
                    } else if let kfrc_body::Simd128Op::Extract128(imm) = sop {
                        let src_bytes = func
                            .vec_width_bits(func.ty(ValueId(rec.a)))
                            .unwrap_or(256) as usize
                            / 8;
                        let ab = a_val.to_vec_bytes(src_bytes)?;
                        let mask = (src_bytes / 16).saturating_sub(1) as u8;
                        let base = usize::from(imm & mask) * 16;
                        EvalValue::from_vec_bytes(&ab[base..base + 16])?
                    } else if let kfrc_body::Simd128Op::Insert128(imm) = sop {
                        let mut out = a_val.to_vec_bytes(32)?;
                        let bb = b_val
                            .as_ref()
                            .ok_or_else(|| EvalError::Unsupported("Insert128 missing rhs".into()))?
                            .to_vec_bytes(16)?;
                        let base = if (imm & 1) == 0 { 0 } else { 16 };
                        out[base..base + 16].copy_from_slice(&bb);
                        EvalValue::from_vec_bytes(&out)?
                    } else {
                        eval_simd_op(sop, width_bytes, &a_val, b_val.as_ref(), c_val.as_ref())?
                    }
                }
                other => {
                    return Err(EvalError::Unsupported(format!("opcode {other:?}")));
                }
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

/// Width-aware checked binary arithmetic (`AddWithOverflow`/`SubWithOverflow`/`MulWithOverflow`)
/// returning `(wrapped_result, overflowed)` with canonical sign/zero extension for `bits` in
/// `{8, 16, 32, 64}`.
pub fn eval_checked_binop_typed(
    op: BinaryOp,
    l: u64,
    r: u64,
    bits: u8,
    signed: bool,
) -> Option<(u64, bool)> {
    if !matches!(
        op,
        BinaryOp::AddWithOverflow | BinaryOp::SubWithOverflow | BinaryOp::MulWithOverflow
    ) {
        return None;
    }
    let res = match (bits, signed, op) {
        (8, false, BinaryOp::AddWithOverflow) => {
            let (v, o) = (l as u8).overflowing_add(r as u8);
            (u64::from(v), o)
        }
        (8, false, BinaryOp::SubWithOverflow) => {
            let (v, o) = (l as u8).overflowing_sub(r as u8);
            (u64::from(v), o)
        }
        (8, false, BinaryOp::MulWithOverflow) => {
            let (v, o) = (l as u8).overflowing_mul(r as u8);
            (u64::from(v), o)
        }
        (16, false, BinaryOp::AddWithOverflow) => {
            let (v, o) = (l as u16).overflowing_add(r as u16);
            (u64::from(v), o)
        }
        (16, false, BinaryOp::SubWithOverflow) => {
            let (v, o) = (l as u16).overflowing_sub(r as u16);
            (u64::from(v), o)
        }
        (16, false, BinaryOp::MulWithOverflow) => {
            let (v, o) = (l as u16).overflowing_mul(r as u16);
            (u64::from(v), o)
        }
        (32, false, BinaryOp::AddWithOverflow) => {
            let (v, o) = (l as u32).overflowing_add(r as u32);
            (u64::from(v), o)
        }
        (32, false, BinaryOp::SubWithOverflow) => {
            let (v, o) = (l as u32).overflowing_sub(r as u32);
            (u64::from(v), o)
        }
        (32, false, BinaryOp::MulWithOverflow) => {
            let (v, o) = (l as u32).overflowing_mul(r as u32);
            (u64::from(v), o)
        }
        (64, false, _) => eval_checked_binop(op, l, r, false),
        (8, true, BinaryOp::AddWithOverflow) => {
            let (v, o) = (l as i8).overflowing_add(r as i8);
            (i64::from(v) as u64, o)
        }
        (8, true, BinaryOp::SubWithOverflow) => {
            let (v, o) = (l as i8).overflowing_sub(r as i8);
            (i64::from(v) as u64, o)
        }
        (8, true, BinaryOp::MulWithOverflow) => {
            let (v, o) = (l as i8).overflowing_mul(r as i8);
            (i64::from(v) as u64, o)
        }
        (16, true, BinaryOp::AddWithOverflow) => {
            let (v, o) = (l as i16).overflowing_add(r as i16);
            (i64::from(v) as u64, o)
        }
        (16, true, BinaryOp::SubWithOverflow) => {
            let (v, o) = (l as i16).overflowing_sub(r as i16);
            (i64::from(v) as u64, o)
        }
        (16, true, BinaryOp::MulWithOverflow) => {
            let (v, o) = (l as i16).overflowing_mul(r as i16);
            (i64::from(v) as u64, o)
        }
        (32, true, BinaryOp::AddWithOverflow) => {
            let (v, o) = (l as i32).overflowing_add(r as i32);
            (i64::from(v) as u64, o)
        }
        (32, true, BinaryOp::SubWithOverflow) => {
            let (v, o) = (l as i32).overflowing_sub(r as i32);
            (i64::from(v) as u64, o)
        }
        (32, true, BinaryOp::MulWithOverflow) => {
            let (v, o) = (l as i32).overflowing_mul(r as i32);
            (i64::from(v) as u64, o)
        }
        (64, true, _) => eval_checked_binop(op, l, r, true),
        _ => return None,
    };
    Some(res)
}

/// Width-aware integer binary evaluation respecting exact Rust bit-width wraparound
/// and canonical sign/zero extension for `bits` in `1..=64`.
pub fn eval_binop_typed(
    op: BinaryOp,
    l: u64,
    r: u64,
    bits: u8,
    signed: bool,
) -> Result<u64, EvalError> {
    if bits == 0 || bits > 64 {
        return Err(EvalError::TypeMismatch(format!("unsupported int width {bits}")));
    }
    if bits == 64 {
        return eval_binop(op, l, r, signed);
    }
    let ln = mask_or_sext(l, bits, signed);
    let is_shift = matches!(
        op,
        BinaryOp::Shl | BinaryOp::ShlUnchecked | BinaryOp::Shr | BinaryOp::ShrUnchecked
    );
    let rn = if is_shift {
        let mask = if bits.is_power_of_two() {
            u64::from(bits - 1)
        } else {
            0
        };
        r & mask
    } else {
        mask_or_sext(r, bits, signed)
    };
    let raw = match op {
        BinaryOp::Shl | BinaryOp::ShlUnchecked => ln.wrapping_shl(rn as u32),
        BinaryOp::Shr | BinaryOp::ShrUnchecked => {
            if signed {
                (ln as i64).wrapping_shr(rn as u32) as u64
            } else {
                ln.wrapping_shr(rn as u32)
            }
        }
        _ => eval_binop(op, ln, rn, signed)?,
    };
    let is_bool_or_cmp = matches!(
        op,
        BinaryOp::Eq
            | BinaryOp::Ne
            | BinaryOp::Lt
            | BinaryOp::Le
            | BinaryOp::Gt
            | BinaryOp::Ge
            | BinaryOp::Cmp
    );
    if is_bool_or_cmp {
        Ok(raw)
    } else {
        Ok(mask_or_sext(raw, bits, signed))
    }
}

/// Width- and type-aware unary evaluation. Returns `None` for floats / 128-bit ints
/// so integer constant folding never corrupts non-64-bit-integer operations.
pub fn eval_unop_typed(op: UnaryOp, x: u64, shape: &kfrc_body::TypeShape) -> Option<u64> {
    match shape {
        kfrc_body::TypeShape::Bool => match op {
            UnaryOp::Not => Some((x & 1) ^ 1),
            UnaryOp::Neg => None,
            UnaryOp::PtrMetadata => Some(x & 1),
        },
        kfrc_body::TypeShape::Int { width, signed } => {
            let bits = width.bits(64);
            if bits > 64 {
                return None;
            }
            let xn = mask_or_sext(x, bits, *signed);
            match op {
                UnaryOp::Not => Some(mask_or_sext(!xn, bits, *signed)),
                UnaryOp::Neg => Some(mask_or_sext((xn as i64).wrapping_neg() as u64, bits, *signed)),
                UnaryOp::PtrMetadata => Some(xn),
            }
        }
        kfrc_body::TypeShape::Char => match op {
            UnaryOp::Not => Some(mask_or_sext(!x, 32, false)),
            UnaryOp::Neg => None,
            UnaryOp::PtrMetadata => Some(mask_or_sext(x, 32, false)),
        },
        kfrc_body::TypeShape::Float { .. } => None,
        _ => match op {
            UnaryOp::PtrMetadata => Some(x),
            _ => None,
        },
    }
}

pub fn mask_or_sext(val: u64, bits: u8, signed: bool) -> u64 {
    if bits == 0 {
        return 0;
    }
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

fn eval_binop_128(op: BinaryOp, l: u128, r: u128, signed: bool) -> Result<EvalValue, EvalError> {
    Ok(match op {
        BinaryOp::Add | BinaryOp::AddUnchecked | BinaryOp::AddWithOverflow => {
            EvalValue::Scalar128(l.wrapping_add(r))
        }
        BinaryOp::Sub | BinaryOp::SubUnchecked | BinaryOp::SubWithOverflow => {
            EvalValue::Scalar128(l.wrapping_sub(r))
        }
        BinaryOp::Mul | BinaryOp::MulUnchecked | BinaryOp::MulWithOverflow => {
            EvalValue::Scalar128(l.wrapping_mul(r))
        }
        BinaryOp::Div | BinaryOp::DivExact => {
            if r == 0 {
                return Err(EvalError::Trap(TrapKind::DivByZero));
            }
            if signed {
                EvalValue::Scalar128((l as i128).wrapping_div(r as i128) as u128)
            } else {
                EvalValue::Scalar128(l / r)
            }
        }
        BinaryOp::Rem => {
            if r == 0 {
                return Err(EvalError::Trap(TrapKind::DivByZero));
            }
            if signed {
                EvalValue::Scalar128((l as i128).wrapping_rem(r as i128) as u128)
            } else {
                EvalValue::Scalar128(l % r)
            }
        }
        BinaryOp::BitAnd => EvalValue::Scalar128(l & r),
        BinaryOp::BitOr | BinaryOp::BitOrDisjoint => EvalValue::Scalar128(l | r),
        BinaryOp::BitXor => EvalValue::Scalar128(l ^ r),
        BinaryOp::Shl | BinaryOp::ShlUnchecked => {
            EvalValue::Scalar128(l.wrapping_shl((r & 127) as u32))
        }
        BinaryOp::Shr | BinaryOp::ShrUnchecked => {
            if signed {
                EvalValue::Scalar128((l as i128).wrapping_shr((r & 127) as u32) as u128)
            } else {
                EvalValue::Scalar128(l.wrapping_shr((r & 127) as u32))
            }
        }
        BinaryOp::Eq => EvalValue::Scalar(u64::from(l == r)),
        BinaryOp::Ne => EvalValue::Scalar(u64::from(l != r)),
        BinaryOp::Lt => EvalValue::Scalar(u64::from(if signed {
            (l as i128) < (r as i128)
        } else {
            l < r
        })),
        BinaryOp::Le => EvalValue::Scalar(u64::from(if signed {
            (l as i128) <= (r as i128)
        } else {
            l <= r
        })),
        BinaryOp::Gt => EvalValue::Scalar(u64::from(if signed {
            (l as i128) > (r as i128)
        } else {
            l > r
        })),
        BinaryOp::Ge => EvalValue::Scalar(u64::from(if signed {
            (l as i128) >= (r as i128)
        } else {
            l >= r
        })),
        BinaryOp::Cmp => {
            let ord = if signed {
                (l as i128).cmp(&(r as i128))
            } else {
                l.cmp(&r)
            };
            EvalValue::Scalar(match ord {
                std::cmp::Ordering::Less => (-1i64) as u64,
                std::cmp::Ordering::Equal => 0,
                std::cmp::Ordering::Greater => 1,
            })
        }
        BinaryOp::Offset => EvalValue::Scalar128(l.wrapping_add(r)),
    })
}

/// PSADBW reduces eight unsigned byte differences into one 64-bit lane.
pub fn sad_bw(a: u64, b: u64) -> u64 {
    a.to_le_bytes().into_iter().zip(b.to_le_bytes())
        .map(|(x, y)| u64::from(x.abs_diff(y)))
        .sum()
}

/// One PMADDUBSW result: unsigned bytes times signed bytes, saturated
/// *after* summing adjacent products. Operand order is significant.
pub fn madd_ub_sw(a: u64, b: u64) -> u64 {
    let lo = i32::from(a as u8) * i32::from(b as i8);
    let hi = i32::from((a >> 8) as u8) * i32::from((b >> 8) as i8);
    (lo + hi).clamp(i16::MIN.into(), i16::MAX.into()) as u16 as u64
}

/// PMADDWD wraps when both products are (-32768) * (-32768).
pub fn madd_wd(a: u64, b: u64) -> u64 {
    let lo = i32::from(a as i16) * i32::from(b as i16);
    let hi = i32::from((a >> 16) as i16) * i32::from((b >> 16) as i16);
    u64::from(lo.wrapping_add(hi) as u32)
}

fn eval_simd_op(
    sop: kfrc_body::SimdOp,
    width_bytes: usize,
    a: &EvalValue,
    b: Option<&EvalValue>,
    _c: Option<&EvalValue>,
) -> Result<EvalValue, EvalError> {
    use kfrc_body::Simd128Op;
    match sop {
        Simd128Op::Splat8 => {
            let byte = a.as_u64()? as u8;
            return EvalValue::from_vec_bytes(&vec![byte; width_bytes]);
        }
        Simd128Op::Splat16 => {
            let bs = (a.as_u64()? as u16).to_le_bytes();
            let mut out = vec![0u8; width_bytes];
            for ch in out.chunks_exact_mut(2) {
                ch.copy_from_slice(&bs);
            }
            return EvalValue::from_vec_bytes(&out);
        }
        Simd128Op::Splat32 => {
            let bs = (a.as_u64()? as u32).to_le_bytes();
            let mut out = vec![0u8; width_bytes];
            for ch in out.chunks_exact_mut(4) {
                ch.copy_from_slice(&bs);
            }
            return EvalValue::from_vec_bytes(&out);
        }
        Simd128Op::Splat64 => {
            let bs = a.as_u64()?.to_le_bytes();
            let mut out = vec![0u8; width_bytes];
            for ch in out.chunks_exact_mut(8) {
                ch.copy_from_slice(&bs);
            }
            return EvalValue::from_vec_bytes(&out);
        }
        Simd128Op::Bitmask8 => {
            let ab = a.to_vec_bytes(width_bytes)?;
            let mut mask = 0u64;
            for (i, &byte) in ab.iter().enumerate() {
                if (byte & 0x80) != 0 {
                    mask |= 1u64 << i;
                }
            }
            return Ok(EvalValue::Scalar(mask));
        }
        Simd128Op::Bitmask16 => {
            let ab = a.to_vec_bytes(width_bytes)?;
            let mut mask = 0u64;
            for (i, ch) in ab.chunks_exact(2).enumerate() {
                if (ch[1] & 0x80) != 0 {
                    mask |= 1u64 << i;
                }
            }
            return Ok(EvalValue::Scalar(mask));
        }
        Simd128Op::Bitmask32 => {
            let ab = a.to_vec_bytes(width_bytes)?;
            let mut mask = 0u64;
            for (i, ch) in ab.chunks_exact(4).enumerate() {
                if (ch[3] & 0x80) != 0 {
                    mask |= 1u64 << i;
                }
            }
            return Ok(EvalValue::Scalar(mask));
        }
        Simd128Op::Bitmask64 => {
            let ab = a.to_vec_bytes(width_bytes)?;
            let mut mask = 0u64;
            for (i, ch) in ab.chunks_exact(8).enumerate() {
                if (ch[7] & 0x80) != 0 {
                    mask |= 1u64 << i;
                }
            }
            return Ok(EvalValue::Scalar(mask));
        }
        _ => {}
    }

    let ab = a.to_vec_bytes(width_bytes)?;
    let bb = match b {
        Some(v) => v.to_vec_bytes(width_bytes)?,
        None => vec![0u8; width_bytes],
    };
    let lane_op = |w: usize, f: fn(u64, u64) -> u64| -> Vec<u8> {
        let mut out = vec![0u8; width_bytes];
        for off in (0..width_bytes).step_by(w) {
            let mut la = [0u8; 8];
            let mut lb = [0u8; 8];
            la[..w].copy_from_slice(&ab[off..off + w]);
            lb[..w].copy_from_slice(&bb[off..off + w]);
            let r = f(u64::from_le_bytes(la), u64::from_le_bytes(lb)).to_le_bytes();
            out[off..off + w].copy_from_slice(&r[..w]);
        }
        out
    };
    let out = match sop {
        Simd128Op::BitAnd => ab.iter().zip(bb.iter()).map(|(&x, &y)| x & y).collect(),
        Simd128Op::BitOr => ab.iter().zip(bb.iter()).map(|(&x, &y)| x | y).collect(),
        Simd128Op::BitXor => ab.iter().zip(bb.iter()).map(|(&x, &y)| x ^ y).collect(),
        Simd128Op::Add8 => lane_op(1, u64::wrapping_add),
        Simd128Op::Add16 => lane_op(2, u64::wrapping_add),
        Simd128Op::Add32 => lane_op(4, u64::wrapping_add),
        Simd128Op::Add64 => lane_op(8, u64::wrapping_add),
        Simd128Op::Sub8 => lane_op(1, u64::wrapping_sub),
        Simd128Op::Sub16 => lane_op(2, u64::wrapping_sub),
        Simd128Op::Sub32 => lane_op(4, u64::wrapping_sub),
        Simd128Op::Sub64 => lane_op(8, u64::wrapping_sub),
        Simd128Op::MulLo16 => lane_op(2, u64::wrapping_mul),
        Simd128Op::MulHiU16 => lane_op(2, |x, y| (x * y) >> 16),
        Simd128Op::PmaddUbSw => lane_op(2, madd_ub_sw),
        Simd128Op::PmaddWd => lane_op(4, madd_wd),
        Simd128Op::SatSubU8 => lane_op(1, u64::saturating_sub),
        Simd128Op::SatSubU16 => lane_op(2, u64::saturating_sub),
        Simd128Op::SatSubS8 => lane_op(1, |x, y| (x as i8).saturating_sub(y as i8) as u64),
        Simd128Op::SatSubS16 => lane_op(2, |x, y| (x as i16).saturating_sub(y as i16) as u64),
        Simd128Op::CmpEq8 => lane_op(1, |x, y| if x == y { 0xff } else { 0 }),
        Simd128Op::CmpEq16 => lane_op(2, |x, y| if x == y { 0xffff } else { 0 }),
        Simd128Op::CmpEq32 => lane_op(4, |x, y| if x == y { 0xffff_ffff } else { 0 }),
        Simd128Op::CmpEq64 => lane_op(8, |x, y| if x == y { u64::MAX } else { 0 }),
        Simd128Op::CmpGtS8 => lane_op(1, |x, y| if (x as i8) > (y as i8) { 0xff } else { 0 }),
        Simd128Op::CmpGtS16 => lane_op(2, |x, y| if (x as i16) > (y as i16) { 0xffff } else { 0 }),
        Simd128Op::CmpGtS32 => {
            lane_op(4, |x, y| if (x as i32) > (y as i32) { 0xffff_ffff } else { 0 })
        }
        Simd128Op::CmpLtS8 => lane_op(1, |x, y| if (x as i8) < (y as i8) { 0xff } else { 0 }),
        Simd128Op::CmpLtS16 => lane_op(2, |x, y| if (x as i16) < (y as i16) { 0xffff } else { 0 }),
        Simd128Op::CmpLtS32 => {
            lane_op(4, |x, y| if (x as i32) < (y as i32) { 0xffff_ffff } else { 0 })
        }
        Simd128Op::CmpGtU8 => lane_op(1, |x, y| if (x as u8) > (y as u8) { 0xff } else { 0 }),
        Simd128Op::CmpGtU16 => lane_op(2, |x, y| if (x as u16) > (y as u16) { 0xffff } else { 0 }),
        Simd128Op::CmpGtU32 => {
            lane_op(4, |x, y| if (x as u32) > (y as u32) { 0xffff_ffff } else { 0 })
        }
        Simd128Op::CmpLtU8 => lane_op(1, |x, y| if (x as u8) < (y as u8) { 0xff } else { 0 }),
        Simd128Op::CmpLtU16 => lane_op(2, |x, y| if (x as u16) < (y as u16) { 0xffff } else { 0 }),
        Simd128Op::CmpLtU32 => {
            lane_op(4, |x, y| if (x as u32) < (y as u32) { 0xffff_ffff } else { 0 })
        }
        Simd128Op::MinU8 => lane_op(1, |x, y| (x as u8).min(y as u8) as u64),
        Simd128Op::MaxU8 => lane_op(1, |x, y| (x as u8).max(y as u8) as u64),
        Simd128Op::MinS8 => lane_op(1, |x, y| ((x as i8).min(y as i8) as u8) as u64),
        Simd128Op::MaxS8 => lane_op(1, |x, y| ((x as i8).max(y as i8) as u8) as u64),
        Simd128Op::PermD if width_bytes == 32 => {
            let mut res = vec![0; width_bytes];
            for off in (0..width_bytes).step_by(4) {
                let src = usize::from(ab[off] & 7) * 4;
                res[off..off + 4].copy_from_slice(&bb[src..src + 4]);
            }
            res
        }
        Simd128Op::Perm2x128(imm) if width_bytes == 32 => {
            let mut res = vec![0; 32];
            for (dst, sel) in res.chunks_exact_mut(16).zip([imm, imm >> 4]) {
                if sel & 8 == 0 {
                    let src = if sel & 2 == 0 { &ab } else { &bb };
                    let start = usize::from(sel & 1) * 16;
                    dst.copy_from_slice(&src[start..start + 16]);
                }
            }
            res
        }
        Simd128Op::Pshufb => {
            let mut res = vec![0u8; width_bytes];
            for lane_base in (0..width_bytes).step_by(16) {
                for i in 0..16 {
                    let ctl = bb[lane_base + i];
                    res[lane_base + i] = if (ctl & 0x80) != 0 {
                        0
                    } else {
                        ab[lane_base + usize::from(ctl & 0x0f)]
                    };
                }
            }
            res
        }
        Simd128Op::PsadBw => lane_op(8, sad_bw),
        Simd128Op::ShrU16Imm(imm) => {
            let mut res = vec![0u8; width_bytes];
            for off in (0..width_bytes).step_by(2) {
                let v = u16::from_le_bytes([ab[off], ab[off + 1]]);
                let r = if imm >= 16 { 0 } else { v >> imm };
                res[off..off + 2].copy_from_slice(&r.to_le_bytes());
            }
            res
        }
        Simd128Op::Shl16Imm(imm) => {
            let mut res = vec![0u8; width_bytes];
            for off in (0..width_bytes).step_by(2) {
                let v = u16::from_le_bytes([ab[off], ab[off + 1]]);
                let r = if imm >= 16 { 0 } else { v << imm };
                res[off..off + 2].copy_from_slice(&r.to_le_bytes());
            }
            res
        }
        Simd128Op::ShrU32Imm(imm) => {
            let mut res = vec![0u8; width_bytes];
            for off in (0..width_bytes).step_by(4) {
                let v = u32::from_le_bytes([ab[off], ab[off + 1], ab[off + 2], ab[off + 3]]);
                let r = if imm >= 32 { 0 } else { v >> imm };
                res[off..off + 4].copy_from_slice(&r.to_le_bytes());
            }
            res
        }
        Simd128Op::Shl32Imm(imm) => {
            let mut res = vec![0u8; width_bytes];
            for off in (0..width_bytes).step_by(4) {
                let v = u32::from_le_bytes([ab[off], ab[off + 1], ab[off + 2], ab[off + 3]]);
                let r = if imm >= 32 { 0 } else { v << imm };
                res[off..off + 4].copy_from_slice(&r.to_le_bytes());
            }
            res
        }
        Simd128Op::ShrU64Imm(imm) => {
            let mut res = vec![0u8; width_bytes];
            for off in (0..width_bytes).step_by(8) {
                let v = u64::from_le_bytes(ab[off..off + 8].try_into().unwrap());
                let r = if imm >= 64 { 0 } else { v >> imm };
                res[off..off + 8].copy_from_slice(&r.to_le_bytes());
            }
            res
        }
        Simd128Op::Shl64Imm(imm) => {
            let mut res = vec![0u8; width_bytes];
            for off in (0..width_bytes).step_by(8) {
                let v = u64::from_le_bytes(ab[off..off + 8].try_into().unwrap());
                let r = if imm >= 64 { 0 } else { v << imm };
                res[off..off + 8].copy_from_slice(&r.to_le_bytes());
            }
            res
        }
        Simd128Op::Palignr(imm) => {
            let mut res = vec![0u8; width_bytes];
            let sh = usize::from(imm);
            for lane_base in (0..width_bytes).step_by(16) {
                let mut cat = [0u8; 32];
                cat[0..16].copy_from_slice(&bb[lane_base..lane_base + 16]);
                cat[16..32].copy_from_slice(&ab[lane_base..lane_base + 16]);
                for i in 0..16 {
                    res[lane_base + i] = if i + sh < 32 { cat[i + sh] } else { 0 };
                }
            }
            res
        }
        Simd128Op::Pshufd(imm) => {
            let mut res = vec![0u8; width_bytes];
            for lane_base in (0..width_bytes).step_by(16) {
                for dst_dw in 0..4usize {
                    let src_dw = usize::from((imm >> (dst_dw * 2)) & 3);
                    let d = lane_base + dst_dw * 4;
                    let s = lane_base + src_dw * 4;
                    res[d..d + 4].copy_from_slice(&ab[s..s + 4]);
                }
            }
            res
        }
        Simd128Op::Pslldq(imm) => {
            let mut res = vec![0u8; width_bytes];
            let sh = usize::from(imm).min(16);
            for lane_base in (0..width_bytes).step_by(16) {
                for i in sh..16 {
                    res[lane_base + i] = ab[lane_base + i - sh];
                }
            }
            res
        }
        Simd128Op::Psrldq(imm) => {
            let mut res = vec![0u8; width_bytes];
            let sh = usize::from(imm).min(16);
            for lane_base in (0..width_bytes).step_by(16) {
                for i in 0..(16 - sh) {
                    res[lane_base + i] = ab[lane_base + i + sh];
                }
            }
            res
        }
        Simd128Op::UnpackLo8 | Simd128Op::UnpackLo16 | Simd128Op::UnpackHi8 | Simd128Op::UnpackHi16 => {
            let width = if matches!(sop, Simd128Op::UnpackLo8 | Simd128Op::UnpackHi8) { 1 } else { 2 };
            let offset = if matches!(sop, Simd128Op::UnpackHi8 | Simd128Op::UnpackHi16) { 8 } else { 0 };
            let mut res = vec![0u8; width_bytes];
            for lane in (0..width_bytes).step_by(16) {
                for i in (0..8).step_by(width) {
                    let dst = lane + 2 * i;
                    res[dst..dst+width].copy_from_slice(&ab[lane+offset+i..lane+offset+i+width]);
                    res[dst+width..dst+2*width].copy_from_slice(&bb[lane+offset+i..lane+offset+i+width]);
                }
            }
            res
        }
        Simd128Op::PunpcklQdq => {
            let mut res = vec![0u8; width_bytes];
            for lane_base in (0..width_bytes).step_by(16) {
                res[lane_base..lane_base + 8].copy_from_slice(&ab[lane_base..lane_base + 8]);
                res[lane_base + 8..lane_base + 16].copy_from_slice(&bb[lane_base..lane_base + 8]);
            }
            res
        }
        Simd128Op::PunpckhQdq => {
            let mut res = vec![0u8; width_bytes];
            for lane_base in (0..width_bytes).step_by(16) {
                res[lane_base..lane_base + 8].copy_from_slice(&ab[lane_base + 8..lane_base + 16]);
                res[lane_base + 8..lane_base + 16]
                    .copy_from_slice(&bb[lane_base + 8..lane_base + 16]);
            }
            res
        }
        other => {
            return Err(EvalError::Unsupported(format!("simd op {other:?}")));
        }
    };
    EvalValue::from_vec_bytes(&out)
}
