//! Frame storage, loads and stores, and small constant-size memory routines.

use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{self, InstBuilder, MemFlagsData, StackSlotData, StackSlotKind, Value};
use cranelift_codegen::ir::{Type, types};
use kfrc_body::{RuntimeComparison, SizeAlign, TyId, TypeOracle};
use kfrc_son::{NodeId, Opcode};

use super::{Exporter, LowerError, Scalar, integer_type};

/// Cranelift aligns the frame to sixteen bytes; stronger slot alignment is
/// reached by rounding the address inside an enlarged slot.
const FRAME_ALIGNMENT: u64 = 16;

/// The widest chunk a small copy moves at once: one SSE2 register.
const WIDEST_COPY_CHUNK: u64 = 16;
/// The widest chunk a small comparison combines: one general register.
const WIDEST_EQUALITY_CHUNK: u64 = 8;

/// Rust memory is addressable wherever the graph accesses it; alignment is a
/// property of the place, which may be packed.
pub(super) fn memory_flags() -> MemFlagsData {
    MemFlagsData::new().with_notrap()
}

/// Emit `with_aligned()` only when `proven_align` is provably >= `access_bytes`
/// (excluding packed structs, raw pointers, and unaligned offsets per RSU-6.1 / N6.1).
pub(super) fn memory_flags_for(proven_align: u64, access_bytes: u32) -> MemFlagsData {
    if access_bytes > 1 && proven_align >= u64::from(access_bytes) {
        MemFlagsData::new().with_notrap().with_aligned()
    } else {
        memory_flags()
    }
}

fn align_at_offset(base_align: u64, offset: u64) -> u64 {
    let base = base_align.max(1);
    if offset == 0 {
        base
    } else {
        base.min(1u64 << offset.trailing_zeros().min(63))
    }
}

/// Conservative lower bound on byte alignment of `place + extra_offset` in L.
/// Raw pointers, `#[repr(packed)]` (`align == 1`), and unknown bases return `1`.
pub(super) fn proven_alignment(
    graph: &kfrc_son::FunctionGraph,
    mut node: NodeId,
    extra_offset: u64,
) -> u64 {
    let mut offset = extra_offset;
    let mut dynamic_stride_align: Option<u64> = None;
    for _ in 0..16 {
        node = graph.resolve(node);
        match graph.op(node) {
            Opcode::LocalSlot => {
                let slot_align = graph
                    .stack_slots
                    .get(graph.payload(node) as usize)
                    .map_or(1, |l| l.align.max(1));
                let align = align_at_offset(slot_align, offset);
                return dynamic_stride_align.map_or(align, |s| align.min(s));
            }
            Opcode::SymbolAddress => {
                let Some((sym, addend)) = graph.symbols.get(graph.payload(node) as usize) else {
                    return 1;
                };
                let sym_align = graph.data_object(sym).map_or(1, |obj| obj.align.max(1));
                let align = align_at_offset(sym_align, offset.wrapping_add(*addend as u64));
                return dynamic_stride_align.map_or(align, |s| align.min(s));
            }
            Opcode::PtrOffset => {
                let delta = graph.resolve(graph.input(node, 1));
                if graph.op(delta) == Opcode::Const {
                    let Ok(step) = u64::try_from(graph.constant_value(delta)) else {
                        return 1;
                    };
                    offset = offset.wrapping_add(step);
                } else if graph.op(delta) == Opcode::Mul {
                    let a = graph.resolve(graph.input(delta, 0));
                    let b = graph.resolve(graph.input(delta, 1));
                    let factor = if graph.op(a) == Opcode::Const {
                        u64::try_from(graph.constant_value(a)).ok()
                    } else if graph.op(b) == Opcode::Const {
                        u64::try_from(graph.constant_value(b)).ok()
                    } else {
                        None
                    };
                    let Some(stride) = factor.filter(|&s| s > 0) else {
                        return 1;
                    };
                    let stride_align = 1u64 << stride.trailing_zeros().min(63);
                    dynamic_stride_align = Some(
                        dynamic_stride_align.map_or(stride_align, |prev| prev.min(stride_align)),
                    );
                } else if graph.op(delta) == Opcode::ShiftLeft {
                    let shift = graph.resolve(graph.input(delta, 1));
                    if graph.op(shift) != Opcode::Const {
                        return 1;
                    }
                    let amount = (graph.constant_value(shift) as u32).min(63);
                    let stride_align = 1u64 << amount;
                    dynamic_stride_align = Some(
                        dynamic_stride_align.map_or(stride_align, |prev| prev.min(stride_align)),
                    );
                } else {
                    return 1;
                }
                node = graph.input(node, 0);
            }
            Opcode::PointerCast => {
                node = graph.input(node, 0);
            }
            Opcode::Projection
                if !graph.inputs(node).is_empty()
                    && graph.resolve(graph.input(node, 0)) == graph.start => {
                let payload = graph.payload(node) as usize;
                if payload < 2 {
                    return 1;
                }
                let Some(ty) = graph.rust_type(node) else {
                    return 1;
                };
                let ref_align = match graph.oracle.shape(ty) {
                    kfrc_body::TypeShape::Reference { pointee, .. } => {
                        match graph.oracle.shape(*pointee) {
                            kfrc_body::TypeShape::Slice { element } => graph
                                .oracle
                                .size_align(*element)
                                .map_or(1, |l| l.align.max(1)),
                            kfrc_body::TypeShape::Str => 1,
                            _ => graph.oracle.size_align(*pointee).map_or(1, |l| l.align.max(1)),
                        }
                    }
                    _ => 1,
                };
                let align = align_at_offset(ref_align, offset);
                return dynamic_stride_align.map_or(align, |s| align.min(s));
            }
            _ => return 1,
        }
    }
    1
}

/// If `place + extra_offset` points to `width` bytes inside an immutable,
/// non-TLS local/unnamed `DataObject` with no overlapping relocations, returns
/// those constant bytes so reads materialize as pure constants (enabling DCE
/// and constant folding without `.rodata` loads).
fn const_rodata_bytes(
    graph: &kfrc_son::FunctionGraph,
    mut node: NodeId,
    extra_offset: u64,
    width: usize,
) -> Option<&[u8]> {
    let mut offset = i128::from(extra_offset);
    for _ in 0..16 {
        node = graph.resolve(node);
        match graph.op(node) {
            Opcode::SymbolAddress => {
                let (sym, addend) = graph.symbols.get(graph.payload(node) as usize)?;
                let obj = graph.data_object(sym)?;
                if obj.writable || obj.thread_local {
                    return None;
                }
                if !obj.unnamed_address && !matches!(obj.binding, kfrc_body::DataBinding::Local) {
                    return None;
                }
                let start = usize::try_from(offset.checked_add(i128::from(*addend))?).ok()?;
                let end = start.checked_add(width)?;
                if end > obj.bytes.len() {
                    return None;
                }
                let start_u64 = start as u64;
                let end_u64 = end as u64;
                if obj
                    .relocations
                    .iter()
                    .any(|r| r.offset < end_u64 && r.offset.saturating_add(8) > start_u64)
                {
                    return None;
                }
                return Some(&obj.bytes[start..end]);
            }
            Opcode::PtrOffset => {
                let delta = graph.resolve(graph.input(node, 1));
                if graph.op(delta) != Opcode::Const {
                    return None;
                }
                let step = graph.constant_value(delta) as u64 as i64;
                offset = offset.checked_add(i128::from(step))?;
                node = graph.input(node, 0);
            }
            Opcode::PointerCast => {
                node = graph.input(node, 0);
            }
            _ => return None,
        }
    }
    None
}

/// Chunks `(offset, width)` covering exactly `[0, size)`. Widths are powers of
/// two up to `widest`. A tail that would need three or more chunks is covered
/// by two chunks of one width, the second ending at `size` and overlapping
/// the first. Every chunk lies inside the range.
pub(super) fn chunk_plan(size: u64, widest: u64) -> Vec<(u64, u64)> {
    let mut chunks = Vec::new();
    let mut offset = 0;
    while offset < size {
        let remaining = size - offset;
        let width = widest.min(1 << remaining.ilog2());
        let rest = remaining - width;
        if rest != 0 && rest < width && !rest.is_power_of_two() {
            chunks.push((offset, width));
            chunks.push((size - width, width));
            return chunks;
        }
        chunks.push((offset, width));
        offset += width;
    }
    chunks
}

impl Exporter<'_, '_> {
    /// A fresh frame allocation with `layout`, and its address.
    pub(super) fn new_stack_storage(&mut self, layout: SizeAlign) -> Result<Value, LowerError> {
        let (slot, align) = self.create_stack_slot(layout)?;
        Ok(self.stack_address(slot, align))
    }

    pub(super) fn new_stack_storage_of(&mut self, ty: TyId) -> Result<Value, LowerError> {
        let layout = self.layout_of(ty)?;
        self.new_stack_storage(layout)
    }

    pub(super) fn layout_of(&self, ty: TyId) -> Result<SizeAlign, LowerError> {
        self.graph.oracle.size_align(ty).ok_or_else(|| {
            LowerError::Unsupported(format!(
                "unsized value `{}`",
                self.graph.oracle.describe(ty)
            ))
        })
    }

    fn create_stack_slot(&mut self, layout: SizeAlign) -> Result<(ir::StackSlot, u64), LowerError> {
        let align = layout.align.max(1);
        if !align.is_power_of_two() {
            return Err(LowerError::Unsupported(format!(
                "stack alignment {align} is not a power of two"
            )));
        }
        let padding = if align > FRAME_ALIGNMENT { align } else { 0 };
        let size = layout
            .size
            .checked_add(padding)
            .and_then(|size| u32::try_from(size).ok())
            .ok_or_else(|| LowerError::Unsupported("frame allocation beyond 4 GiB".into()))?;
        let slot = self.builder.create_sized_stack_slot(StackSlotData::new(
            StackSlotKind::ExplicitSlot,
            size,
            align.min(FRAME_ALIGNMENT).ilog2() as u8,
        ));
        Ok((slot, align))
    }

    fn stack_address(&mut self, slot: ir::StackSlot, align: u64) -> Value {
        let address = self.builder.ins().stack_addr(types::I64, slot, 0);
        if align <= FRAME_ALIGNMENT {
            return address;
        }
        let rounded = self.builder.ins().iadd_imm_u(address, (align - 1) as i64);
        self.builder.ins().band_imm_s(rounded, -(align as i64))
    }

    /// The address of a graph stack slot. Every use recomputes it from the
    /// frame; Cranelift folds it into the addressing mode of the access.
    pub(super) fn stack_slot_address(&mut self, index: usize) -> Result<Value, LowerError> {
        let layout =
            *self.graph.stack_slots.get(index).ok_or_else(|| {
                LowerError::Malformed(format!("stack slot {index} is not declared"))
            })?;
        let slot = match self.stack_slots[index] {
            Some(slot) => slot,
            None => {
                let (slot, _) = self.create_stack_slot(layout)?;
                self.stack_slots[index] = Some(slot);
                slot
            }
        };
        Ok(self.stack_address(slot, layout.align.max(1)))
    }

    pub(super) fn offset_address(&mut self, address: Value, offset: u64) -> Value {
        if offset == 0 {
            address
        } else {
            self.builder.ins().iadd_imm_u(address, offset as i64)
        }
    }

    pub(super) fn load_at(&mut self, ty: Type, address: Value, offset: u64) -> Value {
        self.load_at_flags(ty, address, offset, memory_flags())
    }

    pub(super) fn load_at_flags(
        &mut self,
        ty: Type,
        address: Value,
        offset: u64,
        flags: MemFlagsData,
    ) -> Value {
        match i32::try_from(offset) {
            Ok(displacement) => self
                .builder
                .ins()
                .load(ty, flags, address, displacement),
            Err(_) => {
                let address = self.offset_address(address, offset);
                self.builder.ins().load(ty, flags, address, 0)
            }
        }
    }

    pub(super) fn store_at(&mut self, value: Value, address: Value, offset: u64) {
        self.store_at_flags(value, address, offset, memory_flags());
    }

    pub(super) fn store_at_flags(
        &mut self,
        value: Value,
        address: Value,
        offset: u64,
        flags: MemFlagsData,
    ) {
        match i32::try_from(offset) {
            Ok(displacement) => {
                self.builder
                    .ins()
                    .store(flags, value, address, displacement);
            }
            Err(_) => {
                let address = self.offset_address(address, offset);
                self.builder.ins().store(flags, value, address, 0);
            }
        }
    }

    /// Little-endian integer of `count` (1..=8) object bytes, zero-extended
    /// to 64 bits. Only the named bytes are read.
    pub(super) fn load_raw_bytes(&mut self, address: Value, offset: u64, count: u8) -> Value {
        let mut result = None;
        for (chunk_offset, width) in chunk_plan(u64::from(count), 8) {
            let ty = integer_type((width * 8) as u8).expect("power-of-two chunk");
            let part = self.load_at(ty, address, offset + chunk_offset);
            let part = self.coerce(part, Scalar::ADDRESS, 64);
            let part = if chunk_offset == 0 {
                part
            } else {
                self.builder
                    .ins()
                    .ishl_imm_u(part, (chunk_offset * 8) as i64)
            };
            result = Some(match result {
                None => part,
                Some(previous) => self.builder.ins().bor(previous, part),
            });
        }
        result.unwrap_or_else(|| self.builder.ins().iconst(types::I64, 0))
    }

    /// Writes the low `count` (1..=8) bytes of a 64-bit `value`.
    pub(super) fn store_raw_bytes(&mut self, address: Value, offset: u64, count: u8, value: Value) {
        for (chunk_offset, width) in chunk_plan(u64::from(count), 8) {
            let part = if chunk_offset == 0 {
                value
            } else {
                self.builder
                    .ins()
                    .ushr_imm_u(value, (chunk_offset * 8) as i64)
            };
            let part = self.coerce(part, Scalar::ADDRESS, (width * 8) as u8);
            self.store_at(part, address, offset + chunk_offset);
        }
    }

    fn const_value_from_rodata(
        &mut self,
        place: NodeId,
        offset: u64,
        ty: Type,
    ) -> Option<Value> {
        let width = ty.bytes() as usize;
        let bytes = const_rodata_bytes(self.graph, place, offset, width)?;
        match ty {
            types::I8 => Some(self.builder.ins().iconst(types::I8, i64::from(bytes[0]))),
            types::I16 => {
                let v = u16::from_le_bytes(bytes.try_into().ok()?);
                Some(self.builder.ins().iconst(types::I16, i64::from(v)))
            }
            types::I32 => {
                let v = u32::from_le_bytes(bytes.try_into().ok()?);
                Some(self.builder.ins().iconst(types::I32, i64::from(v)))
            }
            types::I64 => {
                let v = u64::from_le_bytes(bytes.try_into().ok()?);
                Some(self.builder.ins().iconst(types::I64, v as i64))
            }
            types::F32 => {
                let v = f32::from_le_bytes(bytes.try_into().ok()?);
                Some(self.builder.ins().f32const(v))
            }
            types::F64 => {
                let v = f64::from_le_bytes(bytes.try_into().ok()?);
                Some(self.builder.ins().f64const(v))
            }
            types::I128 => {
                let lo = u64::from_le_bytes(bytes[0..8].try_into().ok()?);
                let hi = u64::from_le_bytes(bytes[8..16].try_into().ok()?);
                let lo = self.builder.ins().iconst(types::I64, lo as i64);
                let hi = self.builder.ins().iconst(types::I64, hi as i64);
                Some(self.builder.ins().iconcat(lo, hi))
            }
            types::I8X16 => {
                let bits = u128::from_le_bytes(bytes.try_into().ok()?);
                Some(self.xmm_const(bits))
            }
            _ => None,
        }
    }

    /// The integer of `ty` at `offset` bytes from the address node `place`:
    /// a lane variable of promoted storage, or a memory load.
    pub(super) fn read_place(
        &mut self,
        place: NodeId,
        offset: u64,
        ty: Type,
    ) -> Result<Value, LowerError> {
        let place = self.graph.resolve(place);
        match self.promotion.place(place) {
            Some((storage, base)) => self.read_storage(storage, base + offset, ty),
            None => {
                if let Some(val) = self.const_value_from_rodata(place, offset, ty) {
                    return Ok(val);
                }
                let address = self.address(place)?;
                let align = proven_alignment(self.graph, place, offset);
                let flags = memory_flags_for(align, ty.bytes());
                Ok(self.load_at_flags(ty, address, offset, flags))
            }
        }
    }

    /// Writes an integer at `offset` bytes from the address node `place`.
    pub(super) fn write_place(
        &mut self,
        place: NodeId,
        offset: u64,
        value: Value,
    ) -> Result<(), LowerError> {
        let place = self.graph.resolve(place);
        match self.promotion.place(place) {
            Some((storage, base)) => {
                self.write_storage(storage, base + offset, value)?;
            }
            None => {
                let address = self.address(place)?;
                let align = proven_alignment(self.graph, place, offset);
                let ty = self.builder.func.dfg.value_type(value);
                let flags = memory_flags_for(align, ty.bytes());
                self.store_at_flags(value, address, offset, flags);
            }
        }
        Ok(())
    }

    /// The intersections of a byte range with its disjoint storage lanes.
    /// They must cover the entire access, without gaps or reading outside it.
    fn storage_parts(
        &self,
        storage: usize,
        offset: u64,
        ty: Type,
    ) -> Result<Vec<(super::promote::Lane, u64, u8)>, LowerError> {
        let end = offset
            .checked_add(u64::from(ty.bytes()))
            .ok_or_else(|| LowerError::Malformed("storage access range overflow".into()))?;
        let mut parts = Vec::new();
        let mut cursor = offset;
        for &lane in self.promotion.lanes(storage) {
            let start = lane.offset.max(offset);
            let stop = (lane.offset + u64::from(lane.bytes)).min(end);
            if start < stop {
                if start != cursor {
                    break;
                }
                parts.push((lane, start, (stop - start) as u8));
                cursor = stop;
            }
        }
        if cursor != end {
            return Err(LowerError::Malformed(format!(
                "promoted storage does not cover {} bytes at offset {offset}",
                ty.bytes()
            )));
        }
        Ok(parts)
    }

    /// Reassemble exactly the requested bytes, in x86's little-endian order.
    /// This is raw transport: reading an integer lane grants no Rust validity
    /// or pointer dereferenceability to the bits it contains.
    fn exact_xmm_lane(&self, storage: usize, offset: u64) -> Option<super::promote::Lane> {
        self.promotion
            .lanes(storage)
            .iter()
            .copied()
            .find(|lane| lane.offset == offset && lane.bytes == 16)
    }

    pub(super) fn read_storage(
        &mut self,
        storage: usize,
        offset: u64,
        ty: Type,
    ) -> Result<Value, LowerError> {
        if ty == types::I8X16 {
            if let Some(lane) = self.exact_xmm_lane(storage, offset) {
                return Ok(self.builder.use_var(lane.variable));
            }
            let bits = self.read_storage(storage, offset, types::I128)?;
            return Ok(self
                .builder
                .ins()
                .bitcast(types::I8X16, super::simd::simd_bitcast_flags(), bits));
        }
        if ty == types::I128 {
            if let Some(lane) = self.exact_xmm_lane(storage, offset) {
                let vec = self.builder.use_var(lane.variable);
                return Ok(self
                    .builder
                    .ins()
                    .bitcast(types::I128, super::simd::simd_bitcast_flags(), vec));
            }
            let lo = self.read_storage(storage, offset, types::I64)?;
            let hi = self.read_storage(storage, offset + 8, types::I64)?;
            return Ok(self.builder.ins().iconcat(lo, hi));
        }
        let int_ty = if ty.is_float() {
            integer_type(ty.bits() as u8)
                .ok_or_else(|| LowerError::Malformed("unsupported float storage width".into()))?
        } else {
            ty
        };
        let mut value = None;
        for (lane, start, count) in self.storage_parts(storage, offset, int_ty)? {
            let mut part = if lane.bytes == 16 {
                let rel = start - lane.offset;
                let vec = self.builder.use_var(lane.variable);
                if rel + u64::from(count) <= 8 {
                    let v64 = self.builder.ins().bitcast(
                        types::I64X2,
                        super::simd::simd_bitcast_flags(),
                        vec,
                    );
                    let mut half = self.builder.ins().extractlane(v64, 0);
                    if rel != 0 {
                        half = self.builder.ins().ushr_imm_u(half, (rel * 8) as i64);
                    }
                    half
                } else if rel >= 8 {
                    let v64 = self.builder.ins().bitcast(
                        types::I64X2,
                        super::simd::simd_bitcast_flags(),
                        vec,
                    );
                    let mut half = self.builder.ins().extractlane(v64, 1);
                    if rel > 8 {
                        half = self.builder.ins().ushr_imm_u(half, ((rel - 8) * 8) as i64);
                    }
                    half
                } else {
                    let bits128 = self.builder.ins().bitcast(
                        types::I128,
                        super::simd::simd_bitcast_flags(),
                        vec,
                    );
                    let shifted = self.builder.ins().ushr_imm_u(bits128, (rel * 8) as i64);
                    self.builder.ins().ireduce(types::I64, shifted)
                }
            } else {
                let mut part = self.builder.use_var(lane.variable);
                if start != lane.offset {
                    part = self
                        .builder
                        .ins()
                        .ushr_imm_u(part, ((start - lane.offset) * 8) as i64);
                }
                part
            };
            part = self.coerce(part, Scalar::ADDRESS, int_ty.bits() as u8);
            if u32::from(count) * 8 < int_ty.bits() {
                part = self
                    .builder
                    .ins()
                    .band_imm_u(part, ((1u64 << (count * 8)) - 1) as i64);
            }
            if start != offset {
                part = self
                    .builder
                    .ins()
                    .ishl_imm_u(part, ((start - offset) * 8) as i64);
            }
            value = Some(match value {
                None => part,
                Some(previous) => self.builder.ins().bor(previous, part),
            });
        }
        let bits = value.ok_or_else(|| LowerError::Malformed("empty storage access".into()))?;
        if ty.is_float() {
            Ok(self
                .builder
                .ins()
                .bitcast(ty, super::simd::simd_bitcast_flags(), bits))
        } else {
            Ok(bits)
        }
    }

    /// Replace only the named bytes. A narrow write preserves every other
    /// byte, including bytes initialized by an earlier wider access or copy.
    pub(super) fn write_storage(
        &mut self,
        storage: usize,
        offset: u64,
        value: Value,
    ) -> Result<(), LowerError> {
        let raw_ty = self.builder.func.dfg.value_type(value);
        if raw_ty == types::I8X16 {
            if let Some(lane) = self.exact_xmm_lane(storage, offset) {
                self.builder.def_var(lane.variable, value);
                return Ok(());
            }
            let bits =
                self.builder
                    .ins()
                    .bitcast(types::I128, super::simd::simd_bitcast_flags(), value);
            return self.write_storage(storage, offset, bits);
        }
        if raw_ty == types::I128 {
            if let Some(lane) = self.exact_xmm_lane(storage, offset) {
                let vec = self.builder.ins().bitcast(
                    types::I8X16,
                    super::simd::simd_bitcast_flags(),
                    value,
                );
                self.builder.def_var(lane.variable, vec);
                return Ok(());
            }
            let (lo, hi) = self.builder.ins().isplit(value);
            self.write_storage(storage, offset, lo)?;
            return self.write_storage(storage, offset + 8, hi);
        }
        let (value, ty) = if raw_ty.is_float() {
            let int_ty = integer_type(raw_ty.bits() as u8)
                .ok_or_else(|| LowerError::Malformed("unsupported float storage width".into()))?;
            let bits =
                self.builder
                    .ins()
                    .bitcast(int_ty, super::simd::simd_bitcast_flags(), value);
            (bits, int_ty)
        } else {
            (value, raw_ty)
        };
        for (lane, start, count) in self.storage_parts(storage, offset, ty)? {
            let mut part = value;
            if start != offset {
                part = self
                    .builder
                    .ins()
                    .ushr_imm_u(part, ((start - offset) * 8) as i64);
            }
            if lane.bytes == 16 {
                let rel = start - lane.offset;
                let part64 = self.coerce(part, Scalar::ADDRESS, 64);
                let prev_vec = self.builder.use_var(lane.variable);
                if rel + u64::from(count) <= 8 || rel >= 8 {
                    let half_idx = u8::from(rel >= 8);
                    let half_rel = rel % 8;
                    let v64 = self.builder.ins().bitcast(
                        types::I64X2,
                        super::simd::simd_bitcast_flags(),
                        prev_vec,
                    );
                    let new_half = if count == 8 {
                        part64
                    } else {
                        let shift = half_rel * 8;
                        let mask = (1u64 << (count * 8)) - 1;
                        let mut masked = self.builder.ins().band_imm_u(part64, mask as i64);
                        if shift != 0 {
                            masked = self.builder.ins().ishl_imm_u(masked, shift as i64);
                        }
                        let old_half = self.builder.ins().extractlane(v64, half_idx);
                        let preserved = self
                            .builder
                            .ins()
                            .band_imm_u(old_half, !(mask << shift) as i64);
                        self.builder.ins().bor(preserved, masked)
                    };
                    let updated = self.builder.ins().insertlane(v64, new_half, half_idx);
                    let updated_bytes = self.builder.ins().bitcast(
                        types::I8X16,
                        super::simd::simd_bitcast_flags(),
                        updated,
                    );
                    self.builder.def_var(lane.variable, updated_bytes);
                } else {
                    let lo_bytes = (8 - rel) as u8;
                    let hi_bytes = count - lo_bytes;
                    let v64 = self.builder.ins().bitcast(
                        types::I64X2,
                        super::simd::simd_bitcast_flags(),
                        prev_vec,
                    );
                    let lo_mask = (1u64 << (lo_bytes * 8)) - 1;
                    let lo_shift = rel * 8;
                    let lo_part = self.builder.ins().band_imm_u(part64, lo_mask as i64);
                    let lo_part = self.builder.ins().ishl_imm_u(lo_part, lo_shift as i64);
                    let old_lo = self.builder.ins().extractlane(v64, 0);
                    let kept_lo = self
                        .builder
                        .ins()
                        .band_imm_u(old_lo, !(lo_mask << lo_shift) as i64);
                    let new_lo = self.builder.ins().bor(kept_lo, lo_part);
                    let hi_mask = (1u64 << (hi_bytes * 8)) - 1;
                    let hi_part = self
                        .builder
                        .ins()
                        .ushr_imm_u(part64, (lo_bytes * 8) as i64);
                    let hi_part = self.builder.ins().band_imm_u(hi_part, hi_mask as i64);
                    let old_hi = self.builder.ins().extractlane(v64, 1);
                    let kept_hi = self.builder.ins().band_imm_u(old_hi, (!hi_mask) as i64);
                    let new_hi = self.builder.ins().bor(kept_hi, hi_part);
                    let updated = self.builder.ins().insertlane(v64, new_lo, 0);
                    let updated = self.builder.ins().insertlane(updated, new_hi, 1);
                    let updated_bytes = self.builder.ins().bitcast(
                        types::I8X16,
                        super::simd::simd_bitcast_flags(),
                        updated,
                    );
                    self.builder.def_var(lane.variable, updated_bytes);
                }
                continue;
            }
            part = self.coerce(part, Scalar::ADDRESS, lane.ty().bits() as u8);
            if count != lane.bytes {
                let shift = (start - lane.offset) * 8;
                let mask = (1u64 << (count * 8)) - 1;
                part = self.builder.ins().band_imm_u(part, mask as i64);
                if shift != 0 {
                    part = self.builder.ins().ishl_imm_u(part, shift as i64);
                }
                let previous = self.builder.use_var(lane.variable);
                let preserved = self
                    .builder
                    .ins()
                    .band_imm_u(previous, !(mask << shift) as i64);
                part = self.builder.ins().bor(preserved, part);
            }
            self.builder.def_var(lane.variable, part);
        }
        Ok(())
    }

    pub(super) fn emit_load(&mut self, node: NodeId) -> Result<(), LowerError> {
        // A load whose value nobody reads has no observable behaviour.
        let Some(result) = self.projection(node, 2) else {
            return Ok(());
        };
        let Some(ty) = self.scalar_of_node(result)?.ty() else {
            return Ok(());
        };
        let place = self.graph.resolve(self.graph.input(node, 1));
        if ty == types::I128 && self.simd_i128_loads.contains(&result) {
            if let Some((storage, base)) = self.promotion.place(place)
                && let Some(lane) = self.exact_xmm_lane(storage, base)
            {
                let vec = self.builder.use_var(lane.variable);
                self.cache_xmm(result, vec);
                return Ok(());
            }
            if self.promotion.place(place).is_none() {
                let vec = if let Some(val) = self.const_value_from_rodata(place, 0, types::I8X16) {
                    val
                } else {
                    let address = self.address(place)?;
                    let align = proven_alignment(self.graph, place, 0);
                    let flags = memory_flags_for(align, 16);
                    self.load_at_flags(types::I8X16, address, 0, flags)
                };
                self.cache_xmm(result, vec);
                return Ok(());
            }
        }
        let value = self.read_place(place, 0, ty)?;
        self.define(result, value);
        Ok(())
    }

    pub(super) fn emit_store(&mut self, node: NodeId) -> Result<(), LowerError> {
        let stored = self.graph.resolve(self.graph.input(node, 2));
        if self.scalar_of_node(stored)?.bits == 0 {
            return Ok(());
        }
        let place = self.graph.resolve(self.graph.input(node, 1));
        if let Some((storage, base)) = self.promotion.place(place) {
            if self.scalar_of_node(stored)?.bits == 128
                && let Some(lane) = self.exact_xmm_lane(storage, base)
            {
                let vec = self.as_xmm(stored, types::I8X16)?;
                self.builder.def_var(lane.variable, vec);
                return Ok(());
            }
        } else {
            if let Some(&vec) = self.xmm_values.get(&stored) {
                let address = self.address(place)?;
                let align = proven_alignment(self.graph, place, 0);
                let flags = memory_flags_for(align, 16);
                self.store_at_flags(vec, address, 0, flags);
                return Ok(());
            }
            if self.scalar_of_node(stored)?.ty() == Some(types::I128)
                && self.simd_i128_loads.contains(&stored)
            {
                let vec = self.as_xmm(stored, types::I8X16)?;
                let address = self.address(place)?;
                let align = proven_alignment(self.graph, place, 0);
                let flags = memory_flags_for(align, 16);
                self.store_at_flags(vec, address, 0, flags);
                return Ok(());
            }
        }
        let value = self.value(stored)?;
        self.write_place(place, 0, value)
    }

    /// Copies `size` bytes between storage that is either disjoint or the
    /// same: each chunk is read and written before the next.
    pub(super) fn copy_bytes(&mut self, destination: Value, source: Value, size: u64) {
        if size > self.options.max_unrolled_memory_bytes {
            self.call_runtime_copy("memmove", destination, source, size);
            return;
        }
        for (offset, width) in chunk_plan(size, WIDEST_COPY_CHUNK) {
            let ty = chunk_type(width);
            let value = self.load_at(ty, source, offset);
            self.store_at(value, destination, offset);
        }
    }

    fn call_runtime_copy(&mut self, name: &str, destination: Value, source: Value, size: u64) {
        let mut signature = ir::Signature::new(cranelift_codegen::isa::CallConv::SystemV);
        for _ in 0..3 {
            signature.params.push(ir::AbiParam::new(types::I64));
        }
        signature.returns.push(ir::AbiParam::new(types::I64));
        let signature = self.signature_reference(signature);
        let function = self.function_reference(name, signature);
        let size = self.builder.ins().iconst(types::I64, size as i64);
        self.builder
            .ins()
            .call(function, &[destination, source, size]);
    }

    /// A constant-size copy snapshots the entire source range before writing.
    /// Each side can have different lanes, or one side can be real memory.
    /// This also handles overlapping ranges within one promoted storage.
    pub(super) fn emit_lane_copy(&mut self, node: NodeId) -> Result<bool, LowerError> {
        let Some((destination, source, bytes)) = super::promote::constant_copy(self.graph, node)
        else {
            return Ok(false);
        };
        if self.promotion.place(destination).is_none() && self.promotion.place(source).is_none() {
            return Ok(false);
        }
        if destination == source {
            return Ok(true);
        }
        let has_xmm_lane = |node: NodeId| {
            self.promotion
                .place(node)
                .is_some_and(|(s, _)| self.promotion.lanes(s).iter().any(|l| l.bytes == 16))
        };
        let widest = if has_xmm_lane(destination) || has_xmm_lane(source) {
            16
        } else {
            8
        };
        let chunks = chunk_plan(bytes, widest);
        let mut values = Vec::with_capacity(chunks.len());
        for &(offset, width) in &chunks {
            values.push(self.read_place(source, offset, chunk_type(width))?);
        }
        for ((offset, _), value) in chunks.into_iter().zip(values) {
            self.write_place(destination, offset, value)?;
        }
        Ok(true)
    }

    /// `memmove`/`memcpy` of a small constant size becomes loads and stores.
    /// Every chunk is read before any is written, which keeps an overlapping
    /// `memmove` exact.
    pub(super) fn emit_small_copy(&mut self, node: NodeId) -> Result<bool, LowerError> {
        const MAX_BYTES: u64 = 64;
        let Some((destination_node, source_node, size)) =
            super::promote::constant_copy(self.graph, node)
        else {
            return Ok(false);
        };
        if size > MAX_BYTES {
            return Ok(false);
        }
        let destination = self.address(destination_node)?;
        let chunks = chunk_plan(size, WIDEST_COPY_CHUNK);
        let mut source_addr = None;
        let mut values = Vec::with_capacity(chunks.len());
        for &(offset, width) in &chunks {
            let ty = chunk_type(width);
            if let Some(val) = self.const_value_from_rodata(source_node, offset, ty) {
                values.push(val);
            } else {
                let src = match source_addr {
                    Some(addr) => addr,
                    None => {
                        let addr = self.address(source_node)?;
                        source_addr = Some(addr);
                        addr
                    }
                };
                values.push(self.load_at(ty, src, offset));
            }
        }
        for (&(offset, _), value) in chunks.iter().zip(values) {
            self.store_at(value, destination, offset);
        }
        if let Some(result) = self.projection(node, 2) {
            self.define(result, destination);
        }
        Ok(true)
    }

    /// An authenticated byte equality of a small constant size becomes loads,
    /// XORs and one comparison. A same-named user call carries no read
    /// contract and stays a call.
    pub(super) fn emit_small_equality(&mut self, node: NodeId) -> Result<bool, LowerError> {
        const MAX_BYTES: u64 = 32;
        let graph = self.graph;
        if graph.op(node) != Opcode::Call || graph.inputs(node).len() != 4 {
            return Ok(false);
        }
        let count = graph.resolve(graph.input(node, 3));
        if graph.runtime_comparison(graph.payload(node)) != Some(RuntimeComparison::Bcmp)
            || graph.op(count) != Opcode::Const
            || graph.constant_value(count) > u128::from(MAX_BYTES)
        {
            return Ok(false);
        }
        let size = graph.constant_value(count) as u64;
        let left = self.address(graph.input(node, 1))?;
        let right = self.address(graph.input(node, 2))?;
        let mut difference = None;
        for (offset, width) in chunk_plan(size, WIDEST_EQUALITY_CHUNK) {
            let ty = chunk_type(width);
            let a = self.load_at(ty, left, offset);
            let b = self.load_at(ty, right, offset);
            let chunk = self.builder.ins().bxor(a, b);
            let chunk = self.coerce(chunk, Scalar::ADDRESS, 64);
            difference = Some(match difference {
                None => chunk,
                Some(previous) => self.builder.ins().bor(previous, chunk),
            });
        }
        if let Some(result) = self.projection(node, 2) {
            let unequal = match difference {
                Some(difference) => self
                    .builder
                    .ins()
                    .icmp_imm_u(IntCC::NotEqual, difference, 0),
                None => self.builder.ins().iconst(types::I8, 0),
            };
            let scalar = self.scalar_of_node(result)?;
            let value = self.coerce(
                unequal,
                Scalar {
                    bits: 8,
                    signed: false,
                    float: false,
                },
                scalar.bits,
            );
            self.define(result, value);
        }
        Ok(true)
    }
}

fn chunk_type(width: u64) -> Type {
    match width {
        16 => types::I8X16,
        other => integer_type((other * 8) as u8).expect("power-of-two chunk"),
    }
}

#[cfg(test)]
mod tests {
    use super::chunk_plan;

    #[test]
    fn plans_cover_exactly_the_range_with_few_chunks() {
        for widest in [8, 16] {
            for size in 0..=128u64 {
                let chunks = chunk_plan(size, widest);
                let mut covered = vec![false; size as usize];
                for &(offset, width) in &chunks {
                    assert!(width.is_power_of_two() && width <= widest);
                    assert!(
                        offset + width <= size,
                        "size={size} chunk=({offset},{width})"
                    );
                    covered[offset as usize..(offset + width) as usize].fill(true);
                }
                assert!(covered.iter().all(|byte| *byte), "size={size}");
                let full = size / widest;
                assert!(chunks.len() as u64 <= full + 2, "size={size}: {chunks:?}");
            }
        }
        assert_eq!(chunk_plan(7, 8), vec![(0, 4), (3, 4)]);
        assert_eq!(chunk_plan(15, 8), vec![(0, 8), (7, 8)]);
        assert_eq!(chunk_plan(31, 16), vec![(0, 16), (15, 16)]);
        assert_eq!(chunk_plan(24, 16), vec![(0, 16), (16, 8)]);
        assert_eq!(chunk_plan(3, 8), vec![(0, 2), (2, 1)]);
        assert_eq!(chunk_plan(23, 16), vec![(0, 16), (7, 16)]);
    }

    #[test]
    fn proven_alignment_respects_slots_refs_offsets_and_n6_1_packed_or_raw() {
        use super::{memory_flags_for, proven_alignment};
        use kfrc_body::{
            FunctionAbi, IntegerWidth, Mutability, PassMode, RecordedTypes, SizeAlign, TypeShape,
        };
        use kfrc_son::{FunctionGraph, GraphLevel, NodeId, Opcode, ValueType};

        let mut types = RecordedTypes::new();
        let u64_ty = types.intern(
            TypeShape::Int {
                width: IntegerWidth::W64,
                signed: false,
            },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let packed_ty = types.intern(
            TypeShape::Adt {
                name: "Packed".into(),
            },
            Some(SizeAlign { size: 8, align: 1 }),
        );
        let ref_u64 = types.intern(
            TypeShape::Reference {
                mutability: Mutability::Not,
                pointee: u64_ty,
            },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let ref_packed = types.intern(
            TypeShape::Reference {
                mutability: Mutability::Not,
                pointee: packed_ty,
            },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let raw_u64 = types.intern(
            TypeShape::RawPointer {
                mutability: Mutability::Not,
                pointee: u64_ty,
            },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let usize_ty = types.intern(
            TypeShape::Int {
                width: IntegerWidth::Pointer,
                signed: false,
            },
            Some(SizeAlign { size: 8, align: 8 }),
        );

        let mut graph = FunctionGraph::new(
            "align_test",
            FunctionAbi {
                args: vec![PassMode::Direct, PassMode::Direct, PassMode::Direct],
                ret: PassMode::Ignore,
                c_variadic: false,
            },
            types,
        );
        graph.level = GraphLevel::Layout;
        graph.start = graph.add_node(
            Opcode::Start,
            NodeId::NONE,
            &[],
            0,
            ValueType::Tuple(vec![
                ValueType::Control,
                ValueType::Effect,
                ValueType::Rust(ref_u64),
                ValueType::Rust(ref_packed),
                ValueType::Rust(raw_u64),
            ]),
        );
        graph.stack_slots.push(SizeAlign {
            size: 32,
            align: 16,
        });
        graph.stack_slots.push(SizeAlign { size: 8, align: 1 });
        let slot16 = graph.add_node(
            Opcode::LocalSlot,
            NodeId::NONE,
            &[],
            0,
            ValueType::Rust(raw_u64),
        );
        let slot1 = graph.add_node(
            Opcode::LocalSlot,
            NodeId::NONE,
            &[],
            1,
            ValueType::Rust(raw_u64),
        );
        let p_ref = graph.add_node(
            Opcode::Projection,
            NodeId::NONE,
            &[graph.start],
            2,
            ValueType::Rust(ref_u64),
        );
        let p_packed = graph.add_node(
            Opcode::Projection,
            NodeId::NONE,
            &[graph.start],
            3,
            ValueType::Rust(ref_packed),
        );
        let p_raw = graph.add_node(
            Opcode::Projection,
            NodeId::NONE,
            &[graph.start],
            4,
            ValueType::Rust(raw_u64),
        );
        let off4 = graph.add_constant(4, usize_ty);
        let slot16_plus_4 = graph.add_node(
            Opcode::PtrOffset,
            NodeId::NONE,
            &[slot16, off4],
            0,
            ValueType::Rust(raw_u64),
        );

        assert_eq!(proven_alignment(&graph, slot16, 0), 16);
        assert_eq!(proven_alignment(&graph, slot16, 16), 16);
        assert_eq!(proven_alignment(&graph, slot16_plus_4, 0), 4);
        assert_eq!(proven_alignment(&graph, p_ref, 0), 8);
        // N6.1 negative cases: packed slot, &Packed ref, and raw *const u64 stay align=1!
        assert_eq!(proven_alignment(&graph, slot1, 0), 1);
        assert_eq!(proven_alignment(&graph, p_packed, 0), 1);
        assert_eq!(proven_alignment(&graph, p_raw, 0), 1);
        assert!(memory_flags_for(16, 16).aligned());
        assert!(!memory_flags_for(4, 8).aligned());
        assert!(!memory_flags_for(1, 8).aligned());
    }

    #[test]
    fn const_rodata_bytes_respects_immutability_relocs_and_offsets() {
        use super::const_rodata_bytes;
        use kfrc_body::{
            DataBinding, DataObject, DataRelocation, FunctionAbi, IntegerWidth, Mutability,
            PassMode, RecordedTypes, SizeAlign, TypeShape,
        };
        use kfrc_son::{FunctionGraph, GraphLevel, NodeId, Opcode, ValueType};

        let mut types = RecordedTypes::new();
        let u8_ty = types.intern(
            TypeShape::Int {
                width: IntegerWidth::W8,
                signed: false,
            },
            Some(SizeAlign { size: 1, align: 1 }),
        );
        let usize_ty = types.intern(
            TypeShape::Int {
                width: IntegerWidth::Pointer,
                signed: false,
            },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let ptr_u8 = types.intern(
            TypeShape::RawPointer {
                pointee: u8_ty,
                mutability: Mutability::Not,
            },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let mut graph = FunctionGraph::new(
            "rodata_test",
            FunctionAbi {
                args: vec![],
                ret: PassMode::Ignore,
                c_variadic: false,
            },
            types,
        );
        graph.level = GraphLevel::Layout;
        let bytes: Vec<u8> = (0u8..24).collect();
        graph.data_objects.push(DataObject {
            symbol: "ro_local".into(),
            binding: DataBinding::Local,
            bytes: bytes.clone(),
            align: 16,
            writable: false,
            thread_local: false,
            unnamed_address: false,
            relocations: vec![DataRelocation {
                offset: 16,
                target: "other".into(),
                addend: 0,
            }],
        });
        graph.data_objects.push(DataObject {
            symbol: "rw_local".into(),
            binding: DataBinding::Local,
            bytes: bytes.clone(),
            align: 8,
            writable: true,
            thread_local: false,
            unnamed_address: true,
            relocations: vec![],
        });
        graph.data_objects.push(DataObject {
            symbol: "tls_local".into(),
            binding: DataBinding::Local,
            bytes: bytes.clone(),
            align: 8,
            writable: false,
            thread_local: true,
            unnamed_address: true,
            relocations: vec![],
        });
        graph.data_objects.push(DataObject {
            symbol: "weak_named".into(),
            binding: DataBinding::Weak { hidden: false },
            bytes,
            align: 8,
            writable: false,
            thread_local: false,
            unnamed_address: false,
            relocations: vec![],
        });

        let sym_ro = graph.symbols.len() as u32;
        graph.symbols.push(("ro_local".into(), 0));
        let sym_rw = graph.symbols.len() as u32;
        graph.symbols.push(("rw_local".into(), 0));
        let sym_tls = graph.symbols.len() as u32;
        graph.symbols.push(("tls_local".into(), 0));
        let sym_weak = graph.symbols.len() as u32;
        graph.symbols.push(("weak_named".into(), 0));
        let n_ro = graph.add_node(
            Opcode::SymbolAddress,
            NodeId::NONE,
            &[],
            sym_ro,
            ValueType::Rust(ptr_u8),
        );
        let n_rw = graph.add_node(
            Opcode::SymbolAddress,
            NodeId::NONE,
            &[],
            sym_rw,
            ValueType::Rust(ptr_u8),
        );
        let n_tls = graph.add_node(
            Opcode::SymbolAddress,
            NodeId::NONE,
            &[],
            sym_tls,
            ValueType::Rust(ptr_u8),
        );
        let n_weak = graph.add_node(
            Opcode::SymbolAddress,
            NodeId::NONE,
            &[],
            sym_weak,
            ValueType::Rust(ptr_u8),
        );
        let off4 = graph.add_constant(4, usize_ty);
        let n_ro_plus_4 = graph.add_node(
            Opcode::PtrOffset,
            NodeId::NONE,
            &[n_ro, off4],
            0,
            ValueType::Rust(ptr_u8),
        );

        assert_eq!(const_rodata_bytes(&graph, n_ro, 0, 16), Some(&[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15][..]));
        assert_eq!(const_rodata_bytes(&graph, n_ro_plus_4, 2, 4), Some(&[6, 7, 8, 9][..]));
        // Overlapping relocation at [16, 24) must reject reads touching it.
        assert_eq!(const_rodata_bytes(&graph, n_ro, 12, 8), None);
        assert_eq!(const_rodata_bytes(&graph, n_ro, 16, 8), None);
        // Out of bounds, writable, TLS, and non-unnamed weak globals must reject.
        assert_eq!(const_rodata_bytes(&graph, n_ro, 20, 8), None);
        assert_eq!(const_rodata_bytes(&graph, n_rw, 0, 8), None);
        assert_eq!(const_rodata_bytes(&graph, n_tls, 0, 8), None);
        assert_eq!(const_rodata_bytes(&graph, n_weak, 0, 8), None);
    }
}
