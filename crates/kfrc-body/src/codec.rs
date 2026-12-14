//! Compact, bounds-checked, zero-dependency binary codec primitives for cross-process IR persistence.
//!
//! Features:
//! - Unsigned LEB128 varints (`u32`, `u64`, `usize`) and zigzag varints (`i64`) for compact IR pools.
//! - Per-stream string interning table (`StringPool`) so repeated Rust-mangled symbol names and
//!   nominal ADT labels are stored once per crate unit.
//! - Deterministic FNV-1a 64-bit integrity checksum framing (`KFRCIR\0\x01`).

use std::sync::Arc;

use crate::body::{
    AsmOptions, AsmReg, AsmRegClass, AsmRegSpec, AsmTemplatePiece, BitCountKind, DataBinding,
    DataObject, DataRelocation, FunctionAbi, FunnelDirection, IntegerIntrinsic,
};
use crate::fx_hash::HashMap;
use crate::oracle::{
    AggregateLayout, CastAbi, CastExtension, CastLane, EnumLayout, FieldLayout, FieldPerm,
    PassMode, RecordedTypes, ScalarAbi, SemanticAggregate, SizeAlign, TagEncoding, VectorLayout,
};
use crate::scalar_range::{ScalarValidRange, ScalarValidity};
use crate::types::{
    HeapAllocDecl, HeapAllocKind, IntegerWidth, Mutability, SemanticLoopHint, SemanticLoopKind,
    TyId, TypeShape,
};

/// Wire magic + format version for `.kfrc.ir` sections embedded inside `.rlib` ELF objects.
pub const KFRC_IR_MAGIC: &[u8; 8] = b"KFRCIR\x00\x01";

/// Fast 64-bit FNV-1a checksum over a byte slice.
#[inline]
pub fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Binary writer with automatic string interning.
///
/// Final layout produced by [`BinWriter::finish_framed`]:
/// `[KFRC_IR_MAGIC (8B)] [checksum: u64 LE] [string_table_len: varint] [strings...] [body...]`
#[derive(Default)]
pub struct BinWriter {
    body: Vec<u8>,
    strings: Vec<String>,
    str_map: HashMap<String, u32>,
}

impl BinWriter {
    pub fn with_capacity(cap: usize) -> Self {
        Self {
            body: Vec::with_capacity(cap),
            strings: Vec::with_capacity(256),
            str_map: HashMap::default(),
        }
    }

    #[inline]
    pub fn write_u8(&mut self, v: u8) {
        self.body.push(v);
    }

    #[inline]
    pub fn write_bool(&mut self, v: bool) {
        self.body.push(u8::from(v));
    }

    #[inline]
    pub fn write_u16(&mut self, v: u16) {
        self.write_var_u64(u64::from(v));
    }

    #[inline]
    pub fn write_u32(&mut self, v: u32) {
        self.write_var_u64(u64::from(v));
    }

    #[inline]
    pub fn write_u64(&mut self, v: u64) {
        self.write_var_u64(v);
    }

    #[inline]
    pub fn write_u64_fixed(&mut self, v: u64) {
        self.body.extend_from_slice(&v.to_le_bytes());
    }

    #[inline]
    pub fn write_i64(&mut self, v: i64) {
        let zz = ((v << 1) ^ (v >> 63)) as u64;
        self.write_var_u64(zz);
    }

    #[inline]
    pub fn write_u128(&mut self, v: u128) {
        self.write_var_u64(v as u64);
        self.write_var_u64((v >> 64) as u64);
    }

    #[inline]
    pub fn write_usize(&mut self, v: usize) {
        self.write_var_u64(v as u64);
    }

    #[inline]
    pub fn write_var_u64(&mut self, mut v: u64) {
        loop {
            let mut byte = (v & 0x7f) as u8;
            v >>= 7;
            if v != 0 {
                byte |= 0x80;
            }
            self.body.push(byte);
            if v == 0 {
                break;
            }
        }
    }

    #[inline]
    pub fn write_bytes(&mut self, bytes: &[u8]) {
        self.write_usize(bytes.len());
        self.body.extend_from_slice(bytes);
    }

    #[inline]
    pub fn write_str(&mut self, s: &str) {
        let id = if let Some(&existing) = self.str_map.get(s) {
            existing
        } else {
            let next = self.strings.len() as u32;
            self.strings.push(s.to_owned());
            self.str_map.insert(s.to_owned(), next);
            next
        };
        self.write_u32(id);
    }

    /// Assemble `[MAGIC][fnv1a_64(payload)][string_table + body]`.
    pub fn finish_framed(self) -> Vec<u8> {
        let mut payload = Vec::with_capacity(self.body.len() + self.strings.len() * 24 + 16);
        write_var_u64_raw(&mut payload, self.strings.len() as u64);
        for s in &self.strings {
            write_var_u64_raw(&mut payload, s.len() as u64);
            payload.extend_from_slice(s.as_bytes());
        }
        payload.extend_from_slice(&self.body);

        let checksum = fnv1a_64(&payload);
        let mut out = Vec::with_capacity(KFRC_IR_MAGIC.len() + 8 + payload.len());
        out.extend_from_slice(KFRC_IR_MAGIC);
        out.extend_from_slice(&checksum.to_le_bytes());
        out.extend_from_slice(&payload);
        out
    }
}

#[inline]
fn write_var_u64_raw(buf: &mut Vec<u8>, mut v: u64) {
    loop {
        let mut byte = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            byte |= 0x80;
        }
        buf.push(byte);
        if v == 0 {
            break;
        }
    }
}

/// Bounds-checked binary reader paired with [`BinWriter`].
pub struct BinReader<'a> {
    buf: &'a [u8],
    pos: usize,
    strings: Vec<String>,
}

impl<'a> BinReader<'a> {
    /// Validate magic header + FNV-1a checksum and decode the interned string table.
    pub fn open_framed(bytes: &'a [u8]) -> Result<Self, String> {
        if bytes.len() < KFRC_IR_MAGIC.len() + 8 {
            return Err("kfrc-ir codec: truncated header".to_owned());
        }
        if &bytes[..KFRC_IR_MAGIC.len()] != KFRC_IR_MAGIC {
            return Err("kfrc-ir codec: magic/version mismatch".to_owned());
        }
        let expected_ck = u64::from_le_bytes(
            bytes[8..16]
                .try_into()
                .map_err(|_| "kfrc-ir codec: bad checksum header".to_owned())?,
        );
        let payload = &bytes[16..];
        let actual_ck = fnv1a_64(payload);
        if actual_ck != expected_ck {
            return Err(format!(
                "kfrc-ir codec: checksum mismatch (expected {expected_ck:#x}, got {actual_ck:#x})"
            ));
        }

        let mut reader = Self {
            buf: payload,
            pos: 0,
            strings: Vec::new(),
        };
        let n_strings = reader.read_usize()?;
        if n_strings > 1_000_000 {
            return Err(format!("kfrc-ir codec: unreasonable string table size {n_strings}"));
        }
        let mut strings = Vec::with_capacity(n_strings);
        for _ in 0..n_strings {
            let raw = reader.read_bytes_slice()?;
            let s = std::str::from_utf8(raw)
                .map_err(|e| format!("kfrc-ir codec: invalid UTF-8 string: {e}"))?;
            strings.push(s.to_owned());
        }
        reader.strings = strings;
        Ok(reader)
    }

    #[inline]
    pub fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    #[inline]
    pub fn read_u8(&mut self) -> Result<u8, String> {
        let b = *self
            .buf
            .get(self.pos)
            .ok_or_else(|| "kfrc-ir codec: unexpected EOF (u8)".to_owned())?;
        self.pos += 1;
        Ok(b)
    }

    #[inline]
    pub fn read_bool(&mut self) -> Result<bool, String> {
        match self.read_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            other => Err(format!("kfrc-ir codec: invalid bool tag {other}")),
        }
    }

    #[inline]
    pub fn read_u16(&mut self) -> Result<u16, String> {
        u16::try_from(self.read_var_u64()?)
            .map_err(|_| "kfrc-ir codec: u16 overflow".to_owned())
    }

    #[inline]
    pub fn read_u32(&mut self) -> Result<u32, String> {
        u32::try_from(self.read_var_u64()?)
            .map_err(|_| "kfrc-ir codec: u32 overflow".to_owned())
    }

    #[inline]
    pub fn read_u64(&mut self) -> Result<u64, String> {
        self.read_var_u64()
    }

    #[inline]
    pub fn read_u64_fixed(&mut self) -> Result<u64, String> {
        let end = self
            .pos
            .checked_add(8)
            .ok_or_else(|| "kfrc-ir codec: offset overflow".to_owned())?;
        let slice = self
            .buf
            .get(self.pos..end)
            .ok_or_else(|| "kfrc-ir codec: unexpected EOF (u64_fixed)".to_owned())?;
        self.pos = end;
        Ok(u64::from_le_bytes(slice.try_into().unwrap()))
    }

    #[inline]
    pub fn read_i64(&mut self) -> Result<i64, String> {
        let zz = self.read_var_u64()?;
        Ok(((zz >> 1) as i64) ^ -((zz & 1) as i64))
    }

    #[inline]
    pub fn read_u128(&mut self) -> Result<u128, String> {
        let lo = u128::from(self.read_var_u64()?);
        let hi = u128::from(self.read_var_u64()?);
        Ok(lo | (hi << 64))
    }

    #[inline]
    pub fn read_usize(&mut self) -> Result<usize, String> {
        usize::try_from(self.read_var_u64()?)
            .map_err(|_| "kfrc-ir codec: usize overflow".to_owned())
    }

    #[inline]
    pub fn read_var_u64(&mut self) -> Result<u64, String> {
        let mut out = 0u64;
        let mut shift = 0u32;
        loop {
            let b = self.read_u8()?;
            if shift >= 64 || (shift == 63 && (b & 0x7f) > 1) {
                return Err("kfrc-ir codec: malformed varint".to_owned());
            }
            out |= u64::from(b & 0x7f) << shift;
            if (b & 0x80) == 0 {
                return Ok(out);
            }
            shift += 7;
        }
    }

    #[inline]
    pub fn read_bytes_slice(&mut self) -> Result<&'a [u8], String> {
        let len = self.read_usize()?;
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| "kfrc-ir codec: byte slice overflow".to_owned())?;
        let slice = self
            .buf
            .get(self.pos..end)
            .ok_or_else(|| "kfrc-ir codec: unexpected EOF (bytes)".to_owned())?;
        self.pos = end;
        Ok(slice)
    }

    #[inline]
    pub fn read_bytes(&mut self) -> Result<Vec<u8>, String> {
        Ok(self.read_bytes_slice()?.to_vec())
    }

    #[inline]
    pub fn read_str(&mut self) -> Result<String, String> {
        let id = self.read_u32()? as usize;
        self.strings
            .get(id)
            .cloned()
            .ok_or_else(|| format!("kfrc-ir codec: string id {id} out of bounds"))
    }
}

// --- `kfrc-body` domain encoders & decoders ---

pub fn encode_ty_id(w: &mut BinWriter, ty: TyId) {
    w.write_u32(ty.0);
}

pub fn decode_ty_id(r: &mut BinReader<'_>) -> Result<TyId, String> {
    Ok(TyId(r.read_u32()?))
}

pub fn encode_mutability(w: &mut BinWriter, m: Mutability) {
    w.write_u8(match m {
        Mutability::Not => 0,
        Mutability::Mut => 1,
    });
}

pub fn decode_mutability(r: &mut BinReader<'_>) -> Result<Mutability, String> {
    match r.read_u8()? {
        0 => Ok(Mutability::Not),
        1 => Ok(Mutability::Mut),
        t => Err(format!("kfrc-ir codec: bad Mutability tag {t}")),
    }
}

pub fn encode_type_shape(w: &mut BinWriter, s: &TypeShape) {
    match s {
        TypeShape::Param { index, name } => {
            w.write_u8(0);
            w.write_u32(*index);
            w.write_str(name);
        }
        TypeShape::Bool => w.write_u8(1),
        TypeShape::Char => w.write_u8(2),
        TypeShape::Int { width, signed } => {
            w.write_u8(3);
            w.write_u8(match width {
                IntegerWidth::W8 => 0,
                IntegerWidth::W16 => 1,
                IntegerWidth::W32 => 2,
                IntegerWidth::W64 => 3,
                IntegerWidth::W128 => 4,
                IntegerWidth::Pointer => 5,
            });
            w.write_bool(*signed);
        }
        TypeShape::Float { bits } => {
            w.write_u8(4);
            w.write_u8(*bits);
        }
        TypeShape::Simd {
            element,
            lanes,
            nominal,
        } => {
            w.write_u8(5);
            encode_ty_id(w, *element);
            w.write_u16(*lanes);
            match nominal {
                None => w.write_u8(0),
                Some(n) => {
                    w.write_u8(1);
                    w.write_str(n);
                }
            }
        }
        TypeShape::Unit => w.write_u8(6),
        TypeShape::Never => w.write_u8(7),
        TypeShape::Tuple(elems) => {
            w.write_u8(8);
            w.write_usize(elems.len());
            for &e in elems {
                encode_ty_id(w, e);
            }
        }
        TypeShape::Array { element, length } => {
            w.write_u8(9);
            encode_ty_id(w, *element);
            w.write_u64(*length);
        }
        TypeShape::Slice { element } => {
            w.write_u8(10);
            encode_ty_id(w, *element);
        }
        TypeShape::Str => w.write_u8(11),
        TypeShape::Reference {
            mutability,
            pointee,
        } => {
            w.write_u8(12);
            encode_mutability(w, *mutability);
            encode_ty_id(w, *pointee);
        }
        TypeShape::RawPointer {
            mutability,
            pointee,
        } => {
            w.write_u8(13);
            encode_mutability(w, *mutability);
            encode_ty_id(w, *pointee);
        }
        TypeShape::PlaceAddress { pointee } => {
            w.write_u8(14);
            encode_ty_id(w, *pointee);
        }
        TypeShape::Adt { name } => {
            w.write_u8(15);
            w.write_str(name);
        }
        TypeShape::FunctionItem { name } => {
            w.write_u8(16);
            w.write_str(name);
        }
        TypeShape::Other { name } => {
            w.write_u8(17);
            w.write_str(name);
        }
    }
}

pub fn decode_type_shape(r: &mut BinReader<'_>) -> Result<TypeShape, String> {
    match r.read_u8()? {
        0 => Ok(TypeShape::Param {
            index: r.read_u32()?,
            name: r.read_str()?,
        }),
        1 => Ok(TypeShape::Bool),
        2 => Ok(TypeShape::Char),
        3 => {
            let width = match r.read_u8()? {
                0 => IntegerWidth::W8,
                1 => IntegerWidth::W16,
                2 => IntegerWidth::W32,
                3 => IntegerWidth::W64,
                4 => IntegerWidth::W128,
                5 => IntegerWidth::Pointer,
                t => return Err(format!("kfrc-ir codec: bad IntegerWidth tag {t}")),
            };
            Ok(TypeShape::Int {
                width,
                signed: r.read_bool()?,
            })
        }
        4 => Ok(TypeShape::Float { bits: r.read_u8()? }),
        5 => {
            let element = decode_ty_id(r)?;
            let lanes = r.read_u16()?;
            let nominal = match r.read_u8()? {
                0 => None,
                1 => Some(r.read_str()?),
                t => return Err(format!("kfrc-ir codec: bad Option tag {t}")),
            };
            Ok(TypeShape::Simd {
                element,
                lanes,
                nominal,
            })
        }
        6 => Ok(TypeShape::Unit),
        7 => Ok(TypeShape::Never),
        8 => {
            let n = r.read_usize()?;
            let mut elems = Vec::with_capacity(n);
            for _ in 0..n {
                elems.push(decode_ty_id(r)?);
            }
            Ok(TypeShape::Tuple(elems))
        }
        9 => Ok(TypeShape::Array {
            element: decode_ty_id(r)?,
            length: r.read_u64()?,
        }),
        10 => Ok(TypeShape::Slice {
            element: decode_ty_id(r)?,
        }),
        11 => Ok(TypeShape::Str),
        12 => Ok(TypeShape::Reference {
            mutability: decode_mutability(r)?,
            pointee: decode_ty_id(r)?,
        }),
        13 => Ok(TypeShape::RawPointer {
            mutability: decode_mutability(r)?,
            pointee: decode_ty_id(r)?,
        }),
        14 => Ok(TypeShape::PlaceAddress {
            pointee: decode_ty_id(r)?,
        }),
        15 => Ok(TypeShape::Adt { name: r.read_str()? }),
        16 => Ok(TypeShape::FunctionItem { name: r.read_str()? }),
        17 => Ok(TypeShape::Other { name: r.read_str()? }),
        t => Err(format!("kfrc-ir codec: bad TypeShape tag {t}")),
    }
}

pub fn encode_size_align(w: &mut BinWriter, sa: SizeAlign) {
    w.write_u64(sa.size);
    w.write_u64(sa.align);
}

pub fn decode_size_align(r: &mut BinReader<'_>) -> Result<SizeAlign, String> {
    Ok(SizeAlign {
        size: r.read_u64()?,
        align: r.read_u64()?,
    })
}

pub fn encode_field_layout(w: &mut BinWriter, fl: FieldLayout) {
    encode_ty_id(w, fl.ty);
    w.write_u64(fl.offset);
}

pub fn decode_field_layout(r: &mut BinReader<'_>) -> Result<FieldLayout, String> {
    Ok(FieldLayout {
        ty: decode_ty_id(r)?,
        offset: r.read_u64()?,
    })
}

pub fn encode_aggregate_layout(w: &mut BinWriter, a: &AggregateLayout) {
    w.write_usize(a.fields.len());
    for &f in &a.fields {
        encode_field_layout(w, f);
    }
    w.write_usize(a.variants.len());
    for v in &a.variants {
        w.write_usize(v.len());
        for &f in v {
            encode_field_layout(w, f);
        }
    }
}

pub fn decode_aggregate_layout(r: &mut BinReader<'_>) -> Result<AggregateLayout, String> {
    let nf = r.read_usize()?;
    let mut fields = Vec::with_capacity(nf);
    for _ in 0..nf {
        fields.push(decode_field_layout(r)?);
    }
    let nv = r.read_usize()?;
    let mut variants = Vec::with_capacity(nv);
    for _ in 0..nv {
        let len = r.read_usize()?;
        let mut vf = Vec::with_capacity(len);
        for _ in 0..len {
            vf.push(decode_field_layout(r)?);
        }
        variants.push(vf);
    }
    Ok(AggregateLayout { fields, variants })
}

pub fn encode_enum_layout(w: &mut BinWriter, e: &EnumLayout) {
    match e.tag {
        None => w.write_u8(0),
        Some(fl) => {
            w.write_u8(1);
            encode_field_layout(w, fl);
        }
    }
    match &e.encoding {
        TagEncoding::Empty => w.write_u8(0),
        TagEncoding::Single {
            variant,
            discriminant,
        } => {
            w.write_u8(1);
            w.write_u32(*variant);
            w.write_u128(*discriminant);
        }
        TagEncoding::Direct { discriminants } => {
            w.write_u8(2);
            w.write_usize(discriminants.len());
            for &d in discriminants {
                w.write_u128(d);
            }
        }
        TagEncoding::Niche {
            untagged_variant,
            niche_variants,
            niche_start,
        } => {
            w.write_u8(3);
            w.write_u32(*untagged_variant);
            w.write_u32(*niche_variants.start());
            w.write_u32(*niche_variants.end());
            w.write_u128(*niche_start);
        }
    }
}

pub fn decode_enum_layout(r: &mut BinReader<'_>) -> Result<EnumLayout, String> {
    let tag = match r.read_u8()? {
        0 => None,
        1 => Some(decode_field_layout(r)?),
        t => return Err(format!("kfrc-ir codec: bad Option tag {t}")),
    };
    let encoding = match r.read_u8()? {
        0 => TagEncoding::Empty,
        1 => TagEncoding::Single {
            variant: r.read_u32()?,
            discriminant: r.read_u128()?,
        },
        2 => {
            let n = r.read_usize()?;
            let mut discriminants = Vec::with_capacity(n);
            for _ in 0..n {
                discriminants.push(r.read_u128()?);
            }
            TagEncoding::Direct { discriminants }
        }
        3 => {
            let untagged_variant = r.read_u32()?;
            let start = r.read_u32()?;
            let end = r.read_u32()?;
            let niche_start = r.read_u128()?;
            TagEncoding::Niche {
                untagged_variant,
                niche_variants: start..=end,
                niche_start,
            }
        }
        t => return Err(format!("kfrc-ir codec: bad TagEncoding tag {t}")),
    };
    Ok(EnumLayout { tag, encoding })
}

pub fn encode_vector_layout(w: &mut BinWriter, vl: VectorLayout) {
    encode_ty_id(w, vl.element);
    w.write_u32(vl.lanes);
}

pub fn decode_vector_layout(r: &mut BinReader<'_>) -> Result<VectorLayout, String> {
    Ok(VectorLayout {
        element: decode_ty_id(r)?,
        lanes: r.read_u32()?,
    })
}

pub fn encode_semantic_aggregate(w: &mut BinWriter, sa: &SemanticAggregate) {
    w.write_usize(sa.fields.len());
    for &f in &sa.fields {
        encode_ty_id(w, f);
    }
    w.write_usize(sa.variants.len());
    for v in &sa.variants {
        w.write_usize(v.len());
        for &f in v {
            encode_ty_id(w, f);
        }
    }
}

pub fn decode_semantic_aggregate(r: &mut BinReader<'_>) -> Result<SemanticAggregate, String> {
    let nf = r.read_usize()?;
    let mut fields = Vec::with_capacity(nf);
    for _ in 0..nf {
        fields.push(decode_ty_id(r)?);
    }
    let nv = r.read_usize()?;
    let mut variants = Vec::with_capacity(nv);
    for _ in 0..nv {
        let len = r.read_usize()?;
        let mut vf = Vec::with_capacity(len);
        for _ in 0..len {
            vf.push(decode_ty_id(r)?);
        }
        variants.push(vf);
    }
    Ok(SemanticAggregate { fields, variants })
}

fn encode_valid_range(w: &mut BinWriter, vr: ScalarValidRange) {
    w.write_u8(vr.bits());
    w.write_u128(vr.start());
    w.write_u128(vr.end());
}

fn decode_valid_range(r: &mut BinReader<'_>) -> Result<ScalarValidRange, String> {
    let bits = r.read_u8()?;
    let start = r.read_u128()?;
    let end = r.read_u128()?;
    ScalarValidRange::new(bits, start, end)
        .ok_or_else(|| format!("kfrc-ir codec: invalid ScalarValidRange ({bits}, {start}, {end})"))
}

pub fn encode_scalar_validity(w: &mut BinWriter, sv: ScalarValidity) {
    match sv {
        ScalarValidity::Scalar(vr) => {
            w.write_u8(0);
            encode_valid_range(w, vr);
        }
        ScalarValidity::Pair {
            first,
            second,
            second_offset,
        } => {
            w.write_u8(1);
            match first {
                None => w.write_u8(0),
                Some(vr) => {
                    w.write_u8(1);
                    encode_valid_range(w, vr);
                }
            }
            match second {
                None => w.write_u8(0),
                Some(vr) => {
                    w.write_u8(1);
                    encode_valid_range(w, vr);
                }
            }
            w.write_u64(second_offset);
        }
    }
}

pub fn decode_scalar_validity(r: &mut BinReader<'_>) -> Result<ScalarValidity, String> {
    match r.read_u8()? {
        0 => Ok(ScalarValidity::Scalar(decode_valid_range(r)?)),
        1 => {
            let first = match r.read_u8()? {
                0 => None,
                1 => Some(decode_valid_range(r)?),
                t => return Err(format!("kfrc-ir codec: bad Option tag {t}")),
            };
            let second = match r.read_u8()? {
                0 => None,
                1 => Some(decode_valid_range(r)?),
                t => return Err(format!("kfrc-ir codec: bad Option tag {t}")),
            };
            let second_offset = r.read_u64()?;
            Ok(ScalarValidity::Pair {
                first,
                second,
                second_offset,
            })
        }
        t => Err(format!("kfrc-ir codec: bad ScalarValidity tag {t}")),
    }
}

pub fn encode_field_perm(w: &mut BinWriter, p: FieldPerm) {
    w.write_u8(match p {
        FieldPerm::None => 0,
        FieldPerm::Frozen => 1,
        FieldPerm::Unique => 2,
    });
}

pub fn decode_field_perm(r: &mut BinReader<'_>) -> Result<FieldPerm, String> {
    match r.read_u8()? {
        0 => Ok(FieldPerm::None),
        1 => Ok(FieldPerm::Frozen),
        2 => Ok(FieldPerm::Unique),
        t => Err(format!("kfrc-ir codec: bad FieldPerm tag {t}")),
    }
}

fn encode_cast_ext(w: &mut BinWriter, ext: CastExtension) {
    w.write_u8(match ext {
        CastExtension::None => 0,
        CastExtension::Zero => 1,
        CastExtension::Sign => 2,
    });
}

fn decode_cast_ext(r: &mut BinReader<'_>) -> Result<CastExtension, String> {
    match r.read_u8()? {
        0 => Ok(CastExtension::None),
        1 => Ok(CastExtension::Zero),
        2 => Ok(CastExtension::Sign),
        t => Err(format!("kfrc-ir codec: bad CastExtension tag {t}")),
    }
}

fn encode_scalar_abi(w: &mut BinWriter, s: ScalarAbi) {
    w.write_u8(s.bits);
    encode_cast_ext(w, s.extension);
    w.write_bool(s.is_float);
}

fn decode_scalar_abi(r: &mut BinReader<'_>) -> Result<ScalarAbi, String> {
    Ok(ScalarAbi {
        bits: r.read_u8()?,
        extension: decode_cast_ext(r)?,
        is_float: r.read_bool()?,
    })
}

pub fn encode_pass_mode(w: &mut BinWriter, pm: PassMode) {
    match pm {
        PassMode::Ignore => w.write_u8(0),
        PassMode::Direct => w.write_u8(1),
        PassMode::DirectScalar(s) => {
            w.write_u8(2);
            encode_scalar_abi(w, s);
        }
        PassMode::Pair => w.write_u8(3),
        PassMode::ScalarPair([a, b]) => {
            w.write_u8(4);
            encode_scalar_abi(w, a);
            encode_scalar_abi(w, b);
        }
        PassMode::Vector { bytes } => {
            w.write_u8(5);
            w.write_u8(bytes);
        }
        PassMode::Cast(c) => {
            w.write_u8(6);
            w.write_u64(c.size);
            for lane in c.lanes {
                match lane {
                    None => w.write_u8(0),
                    Some(l) => {
                        w.write_u8(1);
                        w.write_u64(l.offset);
                        w.write_u8(l.bytes);
                        w.write_bool(l.is_float);
                    }
                }
            }
            w.write_bool(c.consecutive);
            w.write_bool(c.pad_i32);
            encode_cast_ext(w, c.extension);
        }
        PassMode::Indirect => w.write_u8(7),
        PassMode::IndirectOnStack => w.write_u8(8),
    }
}

pub fn decode_pass_mode(r: &mut BinReader<'_>) -> Result<PassMode, String> {
    match r.read_u8()? {
        0 => Ok(PassMode::Ignore),
        1 => Ok(PassMode::Direct),
        2 => Ok(PassMode::DirectScalar(decode_scalar_abi(r)?)),
        3 => Ok(PassMode::Pair),
        4 => Ok(PassMode::ScalarPair([
            decode_scalar_abi(r)?,
            decode_scalar_abi(r)?,
        ])),
        5 => Ok(PassMode::Vector { bytes: r.read_u8()? }),
        6 => {
            let size = r.read_u64()?;
            let mut lanes = [None; 2];
            for slot in &mut lanes {
                *slot = match r.read_u8()? {
                    0 => None,
                    1 => Some(CastLane {
                        offset: r.read_u64()?,
                        bytes: r.read_u8()?,
                        is_float: r.read_bool()?,
                    }),
                    t => return Err(format!("kfrc-ir codec: bad CastLane tag {t}")),
                };
            }
            Ok(PassMode::Cast(CastAbi {
                size,
                lanes,
                consecutive: r.read_bool()?,
                pad_i32: r.read_bool()?,
                extension: decode_cast_ext(r)?,
            }))
        }
        7 => Ok(PassMode::Indirect),
        8 => Ok(PassMode::IndirectOnStack),
        t => Err(format!("kfrc-ir codec: bad PassMode tag {t}")),
    }
}

pub fn encode_function_abi(w: &mut BinWriter, abi: &FunctionAbi) {
    w.write_usize(abi.args.len());
    for &a in &abi.args {
        encode_pass_mode(w, a);
    }
    encode_pass_mode(w, abi.ret);
    w.write_bool(abi.c_variadic);
}

pub fn decode_function_abi(r: &mut BinReader<'_>) -> Result<FunctionAbi, String> {
    let n = r.read_usize()?;
    let mut args = Vec::with_capacity(n);
    for _ in 0..n {
        args.push(decode_pass_mode(r)?);
    }
    Ok(FunctionAbi {
        args,
        ret: decode_pass_mode(r)?,
        c_variadic: r.read_bool()?,
    })
}

pub fn encode_data_binding(w: &mut BinWriter, b: DataBinding) {
    match b {
        DataBinding::Local => w.write_u8(0),
        DataBinding::Global { hidden } => {
            w.write_u8(1);
            w.write_bool(hidden);
        }
        DataBinding::Weak { hidden } => {
            w.write_u8(2);
            w.write_bool(hidden);
        }
    }
}

pub fn decode_data_binding(r: &mut BinReader<'_>) -> Result<DataBinding, String> {
    match r.read_u8()? {
        0 => Ok(DataBinding::Local),
        1 => Ok(DataBinding::Global {
            hidden: r.read_bool()?,
        }),
        2 => Ok(DataBinding::Weak {
            hidden: r.read_bool()?,
        }),
        t => Err(format!("kfrc-ir codec: bad DataBinding tag {t}")),
    }
}

pub fn encode_data_object(w: &mut BinWriter, obj: &DataObject) {
    w.write_str(&obj.symbol);
    encode_data_binding(w, obj.binding);
    w.write_bytes(&obj.bytes);
    w.write_u64(obj.align);
    let flags = u8::from(obj.writable)
        | (u8::from(obj.thread_local) << 1)
        | (u8::from(obj.unnamed_address) << 2);
    w.write_u8(flags);
    w.write_usize(obj.relocations.len());
    for rel in &obj.relocations {
        w.write_u64(rel.offset);
        w.write_str(&rel.target);
        w.write_i64(rel.addend);
    }
}

pub fn decode_data_object(r: &mut BinReader<'_>) -> Result<DataObject, String> {
    let symbol = r.read_str()?;
    let binding = decode_data_binding(r)?;
    let bytes = Arc::new(r.read_bytes()?);
    let align = r.read_u64()?;
    let flags = r.read_u8()?;
    let n_rel = r.read_usize()?;
    let mut relocations = Vec::with_capacity(n_rel);
    for _ in 0..n_rel {
        relocations.push(DataRelocation {
            offset: r.read_u64()?,
            target: r.read_str()?,
            addend: r.read_i64()?,
        });
    }
    Ok(DataObject {
        symbol,
        binding,
        bytes,
        align,
        writable: (flags & 1) != 0,
        thread_local: (flags & 2) != 0,
        unnamed_address: (flags & 4) != 0,
        relocations,
    })
}

pub fn encode_integer_intrinsic(w: &mut BinWriter, intr: &IntegerIntrinsic) {
    match intr {
        IntegerIntrinsic::BitCount { kind, zero_poison } => {
            w.write_u8(0);
            w.write_u8(match kind {
                BitCountKind::Ones => 0,
                BitCountKind::LeadingZeros => 1,
                BitCountKind::TrailingZeros => 2,
            });
            w.write_bool(*zero_poison);
        }
        IntegerIntrinsic::ByteSwap => w.write_u8(1),
        IntegerIntrinsic::BitReverse => w.write_u8(2),
        IntegerIntrinsic::FunnelShift {
            direction,
            amount_in_range,
        } => {
            w.write_u8(3);
            w.write_u8(match direction {
                FunnelDirection::Left => 0,
                FunnelDirection::Right => 1,
            });
            w.write_bool(*amount_in_range);
        }
        IntegerIntrinsic::SaturatingAdd => w.write_u8(4),
        IntegerIntrinsic::SaturatingSub => w.write_u8(5),
    }
}

pub fn decode_integer_intrinsic(r: &mut BinReader<'_>) -> Result<IntegerIntrinsic, String> {
    match r.read_u8()? {
        0 => {
            let kind = match r.read_u8()? {
                0 => BitCountKind::Ones,
                1 => BitCountKind::LeadingZeros,
                2 => BitCountKind::TrailingZeros,
                t => return Err(format!("kfrc-ir codec: bad BitCountKind {t}")),
            };
            Ok(IntegerIntrinsic::BitCount {
                kind,
                zero_poison: r.read_bool()?,
            })
        }
        1 => Ok(IntegerIntrinsic::ByteSwap),
        2 => Ok(IntegerIntrinsic::BitReverse),
        3 => {
            let direction = match r.read_u8()? {
                0 => FunnelDirection::Left,
                1 => FunnelDirection::Right,
                t => return Err(format!("kfrc-ir codec: bad FunnelDirection {t}")),
            };
            Ok(IntegerIntrinsic::FunnelShift {
                direction,
                amount_in_range: r.read_bool()?,
            })
        }
        4 => Ok(IntegerIntrinsic::SaturatingAdd),
        5 => Ok(IntegerIntrinsic::SaturatingSub),
        t => Err(format!("kfrc-ir codec: bad IntegerIntrinsic {t}")),
    }
}

pub fn encode_heap_alloc_decl(w: &mut BinWriter, d: HeapAllocDecl) {
    w.write_u8(d.kind as u8);
    match d.elem_ty {
        None => w.write_u8(0),
        Some(ty) => {
            w.write_u8(1);
            encode_ty_id(w, ty);
        }
    }
    let flags = u8::from(d.zeroed)
        | (u8::from(d.elem_needs_drop) << 1)
        | (u8::from(d.elidable_std_alloc) << 2);
    w.write_u8(flags);
    match d.alloc_sym {
        None => w.write_u8(0),
        Some(s) => {
            w.write_u8(1);
            w.write_u32(s);
        }
    }
}

pub fn decode_heap_alloc_decl(r: &mut BinReader<'_>) -> Result<HeapAllocDecl, String> {
    let kind = match r.read_u8()? {
        0 => HeapAllocKind::BoxedObject,
        1 => HeapAllocKind::GrowableBuf,
        2 => HeapAllocKind::RawBytes,
        t => return Err(format!("kfrc-ir codec: bad HeapAllocKind {t}")),
    };
    let elem_ty = match r.read_u8()? {
        0 => None,
        1 => Some(decode_ty_id(r)?),
        t => return Err(format!("kfrc-ir codec: bad Option tag {t}")),
    };
    let flags = r.read_u8()?;
    let alloc_sym = match r.read_u8()? {
        0 => None,
        1 => Some(r.read_u32()?),
        t => return Err(format!("kfrc-ir codec: bad Option tag {t}")),
    };
    Ok(HeapAllocDecl {
        kind,
        elem_ty,
        zeroed: (flags & 1) != 0,
        elem_needs_drop: (flags & 2) != 0,
        elidable_std_alloc: (flags & 4) != 0,
        alloc_sym,
    })
}

pub fn encode_semantic_loop_hint(w: &mut BinWriter, h: SemanticLoopHint) {
    w.write_u8(h.kind as u8);
    w.write_u32(h.header_bb);
    w.write_u32(h.step_bytes);
}

pub fn decode_semantic_loop_hint(r: &mut BinReader<'_>) -> Result<SemanticLoopHint, String> {
    let kind = match r.read_u8()? {
        0 => SemanticLoopKind::CountedSlice,
        1 => SemanticLoopKind::ChunksExact,
        2 => SemanticLoopKind::Windows,
        3 => SemanticLoopKind::SliceIter,
        4 => SemanticLoopKind::SliceCopyFromSlice,
        5 => SemanticLoopKind::SliceEqCmp,
        t => return Err(format!("kfrc-ir codec: bad SemanticLoopKind {t}")),
    };
    Ok(SemanticLoopHint {
        kind,
        header_bb: r.read_u32()?,
        step_bytes: r.read_u32()?,
    })
}

pub fn encode_asm_reg_spec(w: &mut BinWriter, spec: AsmRegSpec) {
    match spec {
        AsmRegSpec::Explicit(reg) => {
            w.write_u8(0);
            match reg {
                AsmReg::Gpr(n) => {
                    w.write_u8(0);
                    w.write_u8(n);
                }
                AsmReg::Xmm(n) => {
                    w.write_u8(1);
                    w.write_u8(n);
                }
                AsmReg::Ymm(n) => {
                    w.write_u8(2);
                    w.write_u8(n);
                }
                AsmReg::Zmm(n) => {
                    w.write_u8(3);
                    w.write_u8(n);
                }
                AsmReg::OtherClobber => w.write_u8(4),
            }
        }
        AsmRegSpec::Class(cls) => {
            w.write_u8(1);
            w.write_u8(match cls {
                AsmRegClass::Reg => 0,
                AsmRegClass::RegAbcd => 1,
                AsmRegClass::RegByte => 2,
                AsmRegClass::XmmReg => 3,
                AsmRegClass::YmmReg => 4,
                AsmRegClass::ZmmReg => 5,
            });
        }
    }
}

pub fn decode_asm_reg_spec(r: &mut BinReader<'_>) -> Result<AsmRegSpec, String> {
    match r.read_u8()? {
        0 => {
            let reg = match r.read_u8()? {
                0 => AsmReg::Gpr(r.read_u8()?),
                1 => AsmReg::Xmm(r.read_u8()?),
                2 => AsmReg::Ymm(r.read_u8()?),
                3 => AsmReg::Zmm(r.read_u8()?),
                4 => AsmReg::OtherClobber,
                t => return Err(format!("kfrc-ir codec: bad AsmReg {t}")),
            };
            Ok(AsmRegSpec::Explicit(reg))
        }
        1 => {
            let cls = match r.read_u8()? {
                0 => AsmRegClass::Reg,
                1 => AsmRegClass::RegAbcd,
                2 => AsmRegClass::RegByte,
                3 => AsmRegClass::XmmReg,
                4 => AsmRegClass::YmmReg,
                5 => AsmRegClass::ZmmReg,
                t => return Err(format!("kfrc-ir codec: bad AsmRegClass {t}")),
            };
            Ok(AsmRegSpec::Class(cls))
        }
        t => Err(format!("kfrc-ir codec: bad AsmRegSpec {t}")),
    }
}

pub fn encode_asm_template_piece(w: &mut BinWriter, p: &AsmTemplatePiece) {
    match p {
        AsmTemplatePiece::Str(s) => {
            w.write_u8(0);
            w.write_str(s);
        }
        AsmTemplatePiece::Placeholder {
            operand_idx,
            modifier,
        } => {
            w.write_u8(1);
            w.write_u16(*operand_idx);
            match modifier {
                None => w.write_u32(0),
                Some(c) => w.write_u32(u32::from(*c)),
            }
        }
    }
}

pub fn decode_asm_template_piece(r: &mut BinReader<'_>) -> Result<AsmTemplatePiece, String> {
    match r.read_u8()? {
        0 => Ok(AsmTemplatePiece::Str(r.read_str()?)),
        1 => {
            let operand_idx = r.read_u16()?;
            let raw_m = r.read_u32()?;
            let modifier = if raw_m == 0 {
                None
            } else {
                Some(
                    char::from_u32(raw_m)
                        .ok_or_else(|| format!("kfrc-ir codec: invalid char {raw_m}"))?,
                )
            };
            Ok(AsmTemplatePiece::Placeholder {
                operand_idx,
                modifier,
            })
        }
        t => Err(format!("kfrc-ir codec: bad AsmTemplatePiece {t}")),
    }
}

pub fn encode_asm_options(w: &mut BinWriter, o: AsmOptions) {
    let bits: u16 = u16::from(o.att_syntax)
        | (u16::from(o.preserves_flags) << 1)
        | (u16::from(o.pure) << 2)
        | (u16::from(o.nomem) << 3)
        | (u16::from(o.readonly) << 4)
        | (u16::from(o.noreturn) << 5)
        | (u16::from(o.nostack) << 6)
        | (u16::from(o.clobber_abi_c) << 7);
    w.write_u16(bits);
}

pub fn decode_asm_options(r: &mut BinReader<'_>) -> Result<AsmOptions, String> {
    let bits = r.read_u16()?;
    Ok(AsmOptions {
        att_syntax: (bits & (1 << 0)) != 0,
        preserves_flags: (bits & (1 << 1)) != 0,
        pure: (bits & (1 << 2)) != 0,
        nomem: (bits & (1 << 3)) != 0,
        readonly: (bits & (1 << 4)) != 0,
        noreturn: (bits & (1 << 5)) != 0,
        nostack: (bits & (1 << 6)) != 0,
        clobber_abi_c: (bits & (1 << 7)) != 0,
    })
}

/// Encode only the local layer of `RecordedTypes` (skipping `base`, which is encoded once per crate).
pub fn encode_recorded_types_layer(w: &mut BinWriter, rt: &RecordedTypes) {
    rt.encode_layer(w);
}

/// Decode a `RecordedTypes` layer, optionally attaching a shared crate-wide `Arc<RecordedTypes>` base.
pub fn decode_recorded_types_layer(
    r: &mut BinReader<'_>,
    base: Option<Arc<RecordedTypes>>,
) -> Result<RecordedTypes, String> {
    RecordedTypes::decode_layer(r, base)
}
