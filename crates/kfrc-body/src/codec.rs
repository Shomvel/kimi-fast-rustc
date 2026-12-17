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
use crate::fx_hash::{HashMap, HashSet};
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
    pub fn write_var_u64(&mut self, v: u64) {
        write_var_u64_raw(&mut self.body, v);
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
            return Err(format!(
                "kfrc-ir codec: unreasonable string table size {n_strings}"
            ));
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
        u16::try_from(self.read_var_u64()?).map_err(|_| "kfrc-ir codec: u16 overflow".to_owned())
    }

    #[inline]
    pub fn read_u32(&mut self) -> Result<u32, String> {
        u32::try_from(self.read_var_u64()?).map_err(|_| "kfrc-ir codec: u32 overflow".to_owned())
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

/// One field on the versioned IR wire. The order of record fields and
/// numeric enum tags is part of the format, independent of Rust layout.
pub trait Wire: Sized {
    /// Older fields use distinct diagnostics for invalid presence bytes.
    const PRESENCE: &'static str = "Option tag";
    fn encode(&self, w: &mut BinWriter);
    fn decode(r: &mut BinReader<'_>) -> Result<Self, String>;
}

macro_rules! scalar {
    ($($ty:ty => $write:ident, $read:ident;)*) => {$(
        impl Wire for $ty {
            #[inline]
            fn encode(&self, w: &mut BinWriter) { w.$write(*self) }
            #[inline]
            fn decode(r: &mut BinReader<'_>) -> Result<Self, String> { r.$read() }
        }
    )*};
}

scalar! {
    bool => write_bool, read_bool;
    u8 => write_u8, read_u8;
    u16 => write_u16, read_u16;
    u32 => write_u32, read_u32;
    u64 => write_u64, read_u64;
    u128 => write_u128, read_u128;
    i64 => write_i64, read_i64;
    usize => write_usize, read_usize;
}

impl Wire for String {
    fn encode(&self, w: &mut BinWriter) {
        w.write_str(self)
    }
    fn decode(r: &mut BinReader<'_>) -> Result<Self, String> {
        r.read_str()
    }
}

impl<T: Wire> Wire for Option<T> {
    fn encode(&self, w: &mut BinWriter) {
        w.write_bool(self.is_some());
        if let Some(value) = self {
            value.encode(w);
        }
    }

    fn decode(r: &mut BinReader<'_>) -> Result<Self, String> {
        r.read_option(T::PRESENCE)
    }
}

impl BinReader<'_> {
    pub fn read_option<T: Wire>(&mut self, label: &str) -> Result<Option<T>, String> {
        match self.read_u8()? {
            0 => Ok(None),
            1 => T::decode(self).map(Some),
            t => Err(format!("kfrc-ir codec: bad {label} {t}")),
        }
    }
}

impl<T: Wire> Wire for Vec<T> {
    fn encode(&self, w: &mut BinWriter) {
        w.write_usize(self.len());
        for value in self {
            value.encode(w);
        }
    }

    fn decode(r: &mut BinReader<'_>) -> Result<Self, String> {
        let len = r.read_usize()?;
        let mut values = Vec::with_capacity(len.min(r.remaining()));
        for _ in 0..len {
            values.push(T::decode(r)?);
        }
        Ok(values)
    }
}

impl<A: Wire, B: Wire> Wire for (A, B) {
    fn encode(&self, w: &mut BinWriter) {
        self.0.encode(w);
        self.1.encode(w);
    }

    fn decode(r: &mut BinReader<'_>) -> Result<Self, String> {
        Ok((A::decode(r)?, B::decode(r)?))
    }
}

impl<T: Wire> Wire for [T; 2] {
    fn encode(&self, w: &mut BinWriter) {
        self[0].encode(w);
        self[1].encode(w);
    }

    fn decode(r: &mut BinReader<'_>) -> Result<Self, String> {
        Ok([T::decode(r)?, T::decode(r)?])
    }
}

impl Wire for std::ops::RangeInclusive<u32> {
    fn encode(&self, w: &mut BinWriter) {
        w.write_u32(*self.start());
        w.write_u32(*self.end());
    }

    fn decode(r: &mut BinReader<'_>) -> Result<Self, String> {
        Ok(r.read_u32()?..=r.read_u32()?)
    }
}

// These macros are shared with kfrc-cfg-ir. Requiring exhaustive patterns
// keeps additions to a record or variant from silently dropping fields.
#[doc(hidden)]
#[macro_export]
macro_rules! wire_record {
    ($ty:ty $(, $label:literal)? => $($field:tt),+ $(,)?) => {
        impl $crate::codec::Wire for $ty {
            $(const PRESENCE: &'static str = $label;)?
            fn encode(&self, w: &mut $crate::codec::BinWriter) {
                $($crate::codec::Wire::encode(&self.$field, w);)+
            }
            fn decode(r: &mut $crate::codec::BinReader<'_>) -> Result<Self, String> {
                Ok(Self { $($field: $crate::codec::Wire::decode(r)?),+ })
            }
        }
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! wire_enum {
    (@read $r:ident) => { $crate::codec::Wire::decode($r)? };
    (@read $r:ident, $label:literal) => { $r.read_option($label)? };
    ($ty:ty, $label:literal {
        $($tag:literal => $variant:ident $(($item:ident))?
            $({$($field:ident $(: $presence:literal)?),*})?),+ $(,)?
    }) => {
        impl $crate::codec::Wire for $ty {
            fn encode(&self, w: &mut $crate::codec::BinWriter) {
                match self {
                    $(Self::$variant $(($item))? $({$($field),*})? => {
                        w.write_u8($tag);
                        $($crate::codec::Wire::encode($item, w);)?
                        $($($crate::codec::Wire::encode($field, w);)*)?
                    })+
                }
            }
            #[deny(unreachable_patterns)]
            fn decode(r: &mut $crate::codec::BinReader<'_>) -> Result<Self, String> {
                match r.read_u8()? {
                    $($tag => Ok(Self::$variant
                        $(({ let $item = $crate::codec::Wire::decode(r)?; $item }))?
                        $({$($field: $crate::wire_enum!(@read r $(, $presence)?)),*})?
                    ),)+
                    t => Err(format!("kfrc-ir codec: bad {} {t}", $label)),
                }
            }
        }
    };
}

wire_record!(TyId => 0);
wire_record!(SizeAlign, "layout option" => size, align);
wire_record!(FieldLayout => ty, offset);
wire_record!(AggregateLayout => fields, variants);
wire_record!(EnumLayout => tag, encoding);
wire_record!(VectorLayout => element, lanes);
wire_record!(SemanticAggregate => fields, variants);
wire_record!(ScalarAbi => bits, extension, is_float);
wire_record!(CastLane, "CastLane tag" => offset, bytes, is_float);
wire_record!(CastAbi => size, lanes, consecutive, pad_i32, extension);
wire_record!(FunctionAbi => args, ret, c_variadic);
wire_record!(DataRelocation => offset, target, addend);
wire_record!(SemanticLoopHint => kind, header_bb, step_bytes);

wire_enum!(Mutability, "Mutability tag" { 0 => Not, 1 => Mut });
wire_enum!(IntegerWidth, "IntegerWidth tag" {
    0 => W8, 1 => W16, 2 => W32, 3 => W64, 4 => W128, 5 => Pointer,
});
wire_enum!(TypeShape, "TypeShape tag" {
    0 => Param { index, name },
    1 => Bool,
    2 => Char,
    3 => Int { width, signed },
    4 => Float { bits },
    5 => Simd { element, lanes, nominal },
    6 => Unit,
    7 => Never,
    8 => Tuple(elems),
    9 => Array { element, length },
    10 => Slice { element },
    11 => Str,
    12 => Reference { mutability, pointee },
    13 => RawPointer { mutability, pointee },
    14 => PlaceAddress { pointee },
    15 => Adt { name },
    16 => FunctionItem { name },
    17 => Other { name },
});
wire_enum!(TagEncoding, "TagEncoding tag" {
    0 => Empty,
    1 => Single { variant, discriminant },
    2 => Direct { discriminants },
    3 => Niche { untagged_variant, niche_variants, niche_start },
});
wire_enum!(ScalarValidity, "ScalarValidity tag" {
    0 => Scalar(range),
    1 => Pair { first, second, second_offset },
});
wire_enum!(FieldPerm, "FieldPerm tag" { 0 => None, 1 => Frozen, 2 => Unique });
wire_enum!(CastExtension, "CastExtension tag" { 0 => None, 1 => Zero, 2 => Sign });
wire_enum!(PassMode, "PassMode tag" {
    0 => Ignore,
    1 => Direct,
    2 => DirectScalar(abi),
    3 => Pair,
    4 => ScalarPair(pair),
    5 => Vector { bytes },
    6 => Cast(cast),
    7 => Indirect,
    8 => IndirectOnStack,
});
wire_enum!(DataBinding, "DataBinding tag" {
    0 => Local, 1 => Global { hidden }, 2 => Weak { hidden },
});
wire_enum!(BitCountKind, "BitCountKind" {
    0 => Ones, 1 => LeadingZeros, 2 => TrailingZeros,
});
wire_enum!(FunnelDirection, "FunnelDirection" { 0 => Left, 1 => Right });
wire_enum!(IntegerIntrinsic, "IntegerIntrinsic" {
    0 => BitCount { kind, zero_poison },
    1 => ByteSwap,
    2 => BitReverse,
    3 => FunnelShift { direction, amount_in_range },
    4 => SaturatingAdd,
    5 => SaturatingSub,
});
wire_enum!(HeapAllocKind, "HeapAllocKind" {
    0 => BoxedObject, 1 => GrowableBuf, 2 => RawBytes,
});
wire_enum!(SemanticLoopKind, "SemanticLoopKind" {
    0 => CountedSlice, 1 => ChunksExact, 2 => Windows,
    3 => SliceIter, 4 => SliceCopyFromSlice, 5 => SliceEqCmp,
});
wire_enum!(AsmReg, "AsmReg" {
    0 => Gpr(n), 1 => Xmm(n), 2 => Ymm(n), 3 => Zmm(n), 4 => OtherClobber,
});
wire_enum!(AsmRegClass, "AsmRegClass" {
    0 => Reg, 1 => RegAbcd, 2 => RegByte, 3 => XmmReg, 4 => YmmReg, 5 => ZmmReg,
});
wire_enum!(AsmRegSpec, "AsmRegSpec" { 0 => Explicit(reg), 1 => Class(class) });

impl Wire for ScalarValidRange {
    fn encode(&self, w: &mut BinWriter) {
        w.write_u8(self.bits());
        w.write_u128(self.start());
        w.write_u128(self.end());
    }

    fn decode(r: &mut BinReader<'_>) -> Result<Self, String> {
        let bits = r.read_u8()?;
        let start = r.read_u128()?;
        let end = r.read_u128()?;
        Self::new(bits, start, end).ok_or_else(|| {
            format!("kfrc-ir codec: invalid ScalarValidRange ({bits}, {start}, {end})")
        })
    }
}

// Keep the original by-value and borrowed public codec entry points.
macro_rules! codec_api {
    ($($encode:ident, $decode:ident, $arg:ty => $ty:ty;)*) => {$(
        pub fn $encode(w: &mut BinWriter, value: $arg) { value.encode(w); }
        pub fn $decode(r: &mut BinReader<'_>) -> Result<$ty, String> { Wire::decode(r) }
    )*};
}

codec_api! {
    encode_ty_id, decode_ty_id, TyId => TyId;
    encode_mutability, decode_mutability, Mutability => Mutability;
    encode_type_shape, decode_type_shape, &TypeShape => TypeShape;
    encode_size_align, decode_size_align, SizeAlign => SizeAlign;
    encode_field_layout, decode_field_layout, FieldLayout => FieldLayout;
    encode_aggregate_layout, decode_aggregate_layout, &AggregateLayout => AggregateLayout;
    encode_enum_layout, decode_enum_layout, &EnumLayout => EnumLayout;
    encode_vector_layout, decode_vector_layout, VectorLayout => VectorLayout;
    encode_semantic_aggregate, decode_semantic_aggregate, &SemanticAggregate => SemanticAggregate;
    encode_scalar_validity, decode_scalar_validity, ScalarValidity => ScalarValidity;
    encode_field_perm, decode_field_perm, FieldPerm => FieldPerm;
    encode_pass_mode, decode_pass_mode, PassMode => PassMode;
    encode_function_abi, decode_function_abi, &FunctionAbi => FunctionAbi;
    encode_data_binding, decode_data_binding, DataBinding => DataBinding;
    encode_integer_intrinsic, decode_integer_intrinsic, &IntegerIntrinsic => IntegerIntrinsic;
    encode_semantic_loop_hint, decode_semantic_loop_hint, SemanticLoopHint => SemanticLoopHint;
    encode_asm_reg_spec, decode_asm_reg_spec, AsmRegSpec => AsmRegSpec;
}

// Packed flags, byte blobs and character sentinels have custom encodings.
macro_rules! packed {
    ($ty:ty, $write:ident, $read:ident) => {
        impl Wire for $ty {
            fn encode(&self, w: &mut BinWriter) {
                $write(w, *self);
            }
            fn decode(r: &mut BinReader<'_>) -> Result<Self, String> {
                $read(r)
            }
        }
    };
}

packed!(
    HeapAllocDecl,
    encode_heap_alloc_decl,
    decode_heap_alloc_decl
);
packed!(AsmOptions, encode_asm_options, decode_asm_options);

impl Wire for AsmTemplatePiece {
    fn encode(&self, w: &mut BinWriter) {
        encode_asm_template_piece(w, self);
    }
    fn decode(r: &mut BinReader<'_>) -> Result<Self, String> {
        decode_asm_template_piece(r)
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
    obj.relocations.encode(w);
}

pub fn decode_data_object(r: &mut BinReader<'_>) -> Result<DataObject, String> {
    let symbol = r.read_str()?;
    let binding = decode_data_binding(r)?;
    let bytes = Arc::new(r.read_bytes()?);
    let align = r.read_u64()?;
    let flags = r.read_u8()?;
    let relocations = Vec::decode(r)?;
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

pub fn encode_heap_alloc_decl(w: &mut BinWriter, d: HeapAllocDecl) {
    d.kind.encode(w);
    d.elem_ty.encode(w);
    let flags = u8::from(d.zeroed)
        | (u8::from(d.elem_needs_drop) << 1)
        | (u8::from(d.elidable_std_alloc) << 2);
    w.write_u8(flags);
    d.alloc_sym.encode(w);
}

pub fn decode_heap_alloc_decl(r: &mut BinReader<'_>) -> Result<HeapAllocDecl, String> {
    let kind = HeapAllocKind::decode(r)?;
    let elem_ty = Option::decode(r)?;
    let flags = r.read_u8()?;
    let alloc_sym = Option::decode(r)?;
    Ok(HeapAllocDecl {
        kind,
        elem_ty,
        zeroed: (flags & 1) != 0,
        elem_needs_drop: (flags & 2) != 0,
        elidable_std_alloc: (flags & 4) != 0,
        alloc_sym,
    })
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

// Sort by type ID for a stable stream independent of hash table order.
impl<T: Wire> Wire for HashMap<TyId, T> {
    fn encode(&self, w: &mut BinWriter) {
        let mut entries: Vec<_> = self.iter().collect();
        entries.sort_unstable_by_key(|(ty, _)| ty.0);
        w.write_usize(entries.len());
        for (ty, value) in entries {
            ty.encode(w);
            value.encode(w);
        }
    }

    fn decode(r: &mut BinReader<'_>) -> Result<Self, String> {
        let mut map = Self::default();
        for _ in 0..r.read_usize()? {
            map.insert(TyId::decode(r)?, T::decode(r)?);
        }
        Ok(map)
    }
}

impl Wire for HashSet<TyId> {
    fn encode(&self, w: &mut BinWriter) {
        let mut keys: Vec<_> = self.iter().copied().collect();
        keys.sort_unstable();
        keys.encode(w);
    }

    fn decode(r: &mut BinReader<'_>) -> Result<Self, String> {
        let n = r.read_usize()?;
        let mut set = Self::with_capacity_and_hasher(n.min(r.remaining()), Default::default());
        for _ in 0..n {
            set.insert(TyId::decode(r)?);
        }
        Ok(set)
    }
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
