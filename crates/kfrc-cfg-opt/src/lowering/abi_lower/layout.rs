//! Materialize layout-sensitive values in machine words or a typed temporary.
//! All offsets below are byte offsets except explicit ExtractWord indices.
use super::*;
use kfrc_body::{EnumLayout, FieldLayout};

pub(super) struct Layout<'a> {
    pub types: &'a RecordedTypes,
    pub word: TyId,
    pub unit: TyId,
    pub ptr: TyId,
}

struct Builder<'a> {
    func: &'a mut Function,
    out: &'a mut Vec<ValueId>,
    layout: &'a Layout<'a>,
}

#[derive(Clone, Copy)]
struct Slot {
    addr: ValueId,
    alias: AliasDomain,
    size: u32,
}

impl Layout<'_> {
    pub(super) fn lower(
        &self,
        func: &mut Function,
        v: ValueId,
        rec: InstRec,
        out: &mut Vec<ValueId>,
    ) {
        let mut b = Builder {
            func,
            out,
            layout: self,
        };
        match rec.op {
            Opcode::MakeVariant => b.variant(v, rec),
            Opcode::Discriminant => b.discriminant(v, ValueId(rec.a)),
            Opcode::VariantPayload => b.payload(v, rec),
            Opcode::Field => b.field(v, rec),
            Opcode::MakeAggregate => b.aggregate(v, rec, None),
            Opcode::UpdateField => b.update_field(v, rec),
            _ => unreachable!(),
        }
        out.push(v);
    }

    /// ABI pair offsets can differ from natural eightbyte boundaries.
    fn words(&self, ty: TyId) -> Option<[FieldLayout; 2]> {
        let size = self.types.size_align(ty)?.size;
        if !(9..=16).contains(&size) || Function::vec_width_bits_in(self.types, ty).is_some() {
            return None;
        }
        Some(self.types.abi_pair(ty).unwrap_or([
            FieldLayout {
                ty: self.word,
                offset: 0,
            },
            FieldLayout {
                ty: self.word,
                offset: 8,
            },
        ]))
    }

    fn tag_position(&self, ty: TyId, offset: u64) -> (u32, u64) {
        if let Some([lo, hi]) = self.types.abi_pair(ty) {
            if offset >= hi.offset {
                (1, (offset - hi.offset) * 8)
            } else {
                (0, (offset - lo.offset) * 8)
            }
        } else {
            ((offset / 8) as u32, (offset % 8) * 8)
        }
    }
}

impl Builder<'_> {
    fn emit(&mut self, inst: InstRec, ty: TyId) -> ValueId {
        let v = self.func.alloc_value(inst, ty);
        self.out.push(v);
        v
    }

    fn scalar(&mut self, bits: u128, ty: TyId) -> ValueId {
        let v = self.func.alloc_scalar(bits, ty);
        self.out.push(v);
        v
    }

    fn constant(&mut self, v: ValueId, data: ConstData) {
        let fact = match data {
            ConstData::Scalar(bits) => ValueFact::from_scalar(bits),
            ConstData::ZeroSized => ValueFact::Const(0),
            _ => unreachable!(),
        };
        let id = self.func.add_const(data);
        *self.func.inst_mut(v) = InstRec::new(Opcode::Const, AliasDomain::NONE, id.0, 0, 0);
        self.func.set_fact(v, fact);
    }

    fn copy(&mut self, v: ValueId, src: ValueId) {
        *self.func.inst_mut(v) =
            copy_or_bitcast_rec(self.func, self.layout.types, src, self.func.ty(v));
    }

    fn copy_with_fact(&mut self, v: ValueId, src: ValueId) {
        self.copy(v, src);
        if self.func.inst(v).op == Opcode::Copy {
            self.func.set_fact(v, self.func.fact(src));
        }
    }

    fn slot(&mut self, ty: TyId, size: u32, align: u32) -> Slot {
        let alias = AliasDomain::local(self.func.slots.len() as u32);
        let slot = self
            .func
            .add_slot(StackSlotDecl::new(ty, size, align, alias));
        let rec = InstRec::new(Opcode::SlotAddr, alias, slot.0, 0, 0);
        let addr = self
            .func
            .alloc_inst(rec, self.layout.ptr, ValueFact::NonNull);
        self.out.push(addr);
        Slot { addr, alias, size }
    }

    fn temp(&mut self, ty: TyId) -> Slot {
        let types = self.layout.types;
        let sa = types
            .size_align(ty)
            .unwrap_or(kfrc_body::SizeAlign { size: 16, align: 8 });
        let vector = Function::vec_width_bits_in(types, ty).is_some();
        // Leave space for a full high word in a 9..15 byte non-vector.
        let size = if !vector && (9..16).contains(&sa.size) {
            16
        } else {
            sa.size.max(1)
        };
        let align = sa.align.max(if vector { 16 } else { 8 });
        self.slot(ty, size as u32, align as u32)
    }

    fn clear_words(&mut self, slot: Slot) {
        let zero = self.scalar(0, self.layout.word);
        for i in 0..slot.size / 8 {
            self.emit(
                InstRec::store(slot.alias, slot.addr, i * 8, zero),
                self.layout.unit,
            );
        }
    }

    fn store(&mut self, slot: Slot, offset: u32, value: ValueId) {
        let ty = self.func.ty(value);
        if let Some(fields) = self.layout.words(ty) {
            for (i, field) in fields.into_iter().enumerate() {
                let word = self.emit(InstRec::extract_word(value, i as u32), field.ty);
                let off = offset + field.offset as u32;
                self.emit(
                    InstRec::store(slot.alias, slot.addr, off, word),
                    self.layout.unit,
                );
            }
        } else if self.layout.types.size_align(ty).is_none_or(|s| s.size > 0) {
            self.emit(
                InstRec::store(slot.alias, slot.addr, offset, value),
                self.layout.unit,
            );
        }
    }

    fn load(&mut self, v: ValueId, slot: Slot) {
        let inst = if let Some(fields) = self.layout.words(self.func.ty(v)) {
            let [lo, hi] = fields
                .map(|f| self.emit(InstRec::load(slot.alias, slot.addr, f.offset as u32), f.ty));
            InstRec::pack_words(lo, hi)
        } else {
            InstRec::load(slot.alias, slot.addr, 0)
        };
        *self.func.inst_mut(v) = inst;
    }

    /// Find the non-empty fields without copying the variable-length operand
    /// array. Keep logical indices for layout lookup and synthetic offsets.
    fn fields(&self, rec: InstRec) -> impl Iterator<Item = (u32, ValueId)> + '_ {
        self.func
            .extra_slice(rec.a, rec.b)
            .iter()
            .enumerate()
            .filter_map(|(i, &raw)| {
                let id = ValueId(raw);
                self.layout
                    .types
                    .size_align(self.func.ty(id))
                    .is_none_or(|s| s.size > 0)
                    .then_some((i as u32, id))
            })
    }

    // The input operands stay in extra. Emission below only allocates
    // registers, constants and stores, never new variable-length operands.
    fn store_fields(
        &mut self,
        slot: Slot,
        ty: TyId,
        rec: InstRec,
        variant: Option<u32>,
        tagged: bool,
    ) {
        for i in 0..rec.b {
            let field = ValueId(self.func.extra_slice(rec.a, rec.b)[i as usize]);
            let fallback = (i + u32::from(tagged)) * 8;
            let off = field_byte_offset_in(self.layout.types, ty, variant, i);
            self.store(slot, off.map_or(fallback, |n| n as u32), field);
        }
    }

    fn variant(&mut self, v: ValueId, rec: InstRec) {
        let types = self.layout.types;
        let word = self.layout.word;
        let ty = self.func.ty(v);
        let variant = rec.aux;
        let Some(layout) = types.enum_layout(ty) else {
            // Synthetic enums use a tag followed by whole payload words.
            let tag = encode_variant_tag(types, ty, variant);
            let tv = self.scalar(u128::from(tag), word);
            match self.func.extra_slice(rec.a, rec.b) {
                [] => {
                    *self.func.inst_mut(v) =
                        InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, tv.0, 0);
                    self.func.set_fact(v, ValueFact::Const(tag));
                }
                &[field] => *self.func.inst_mut(v) = InstRec::pack_words(tv, ValueId(field)),
                _ => {
                    let slot = self.temp(ty);
                    self.store(slot, 0, tv);
                    for i in 0..rec.b {
                        let field = self.func.extra_slice(rec.a, rec.b)[i as usize];
                        self.store(slot, (i + 1) * 8, ValueId(field));
                    }
                    self.load(v, slot);
                }
            }
            return;
        };
        if untagged(layout, variant) {
            self.aggregate(v, rec, Some(variant));
            return;
        }
        let FieldLayout { ty: tag_ty, offset } = layout.tag.unwrap_or(FieldLayout {
            ty: word,
            offset: 0,
        });
        let size = types.size_align(ty).map(|sa| sa.size);
        let (tag, clear) = match &layout.encoding {
            TagEncoding::Empty => return self.constant(v, ConstData::ZeroSized),
            TagEncoding::Single { .. } => unreachable!(),
            TagEncoding::Niche { .. } => {
                let bits = encode_niche_tag(types, ty, variant)
                    .unwrap_or_else(|| u128::from(encode_variant_tag(types, ty, variant)));
                if rec.b == 0 && size.is_some_and(|n| n <= 8) {
                    let val = (bits as u64) << ((offset % 8) * 8);
                    return self.constant(v, ConstData::Scalar(u128::from(val)));
                }
                if rec.b == 0 && matches!(size, Some(9..=16)) {
                    let (index, shift) = self.layout.tag_position(ty, offset);
                    let tag = self.scalar(u128::from((bits as u64) << shift), word);
                    let zero = self.scalar(0, word);
                    let (lo, hi) = if index == 0 { (tag, zero) } else { (zero, tag) };
                    *self.func.inst_mut(v) = InstRec::pack_words(lo, hi);
                    return;
                }
                (bits, false)
            }
            TagEncoding::Direct { .. } => {
                let bits = u128::from(encode_variant_tag(types, ty, variant));
                if offset == 0 {
                    let (first, second) = {
                        let mut fields = self.fields(rec);
                        (fields.next(), fields.next())
                    };
                    let Some((i, field)) = first else {
                        return self.constant(v, ConstData::Scalar(bits));
                    };
                    if second.is_none()
                        && matches!(size, Some(9..=16))
                        && field_byte_offset_in(types, ty, Some(variant), i).is_none_or(|o| o == 8)
                    {
                        let tag = self.scalar(bits, word);
                        *self.func.inst_mut(v) = InstRec::pack_words(tag, field);
                        return;
                    }
                }
                (bits, true)
            }
        };

        let slot = self.temp(ty);
        if clear {
            self.clear_words(slot);
        }
        let tv = self.scalar(tag, tag_ty);
        self.store(slot, offset as u32, tv);
        self.store_fields(slot, ty, rec, Some(variant), true);
        self.load(v, slot);
    }

    fn aggregate(&mut self, v: ValueId, rec: InstRec, variant: Option<u32>) {
        let ty = self.func.ty(v);
        let types = self.layout.types;
        let size = types.size_align(ty).map(|s| s.size);
        if size == Some(0) {
            return self.constant(v, ConstData::ZeroSized);
        }
        // Only one or two data fields can avoid materialization.
        let (first, second, third) = {
            let mut fields = self.fields(rec);
            (fields.next(), fields.next(), fields.next())
        };
        let Some((i, first)) = first else {
            return self.constant(v, ConstData::Scalar(0));
        };
        let offset = |i| field_byte_offset_in(types, ty, variant, i);
        if second.is_none() {
            let field_size = types.size_align(self.func.ty(first)).map(|s| s.size);
            if offset(i).is_none_or(|n| n == 0) && size.zip(field_size).is_none_or(|(a, b)| a == b)
            {
                return self.copy_with_fact(v, first);
            }
        } else if third.is_none()
            && let Some((j, second)) = second
            && let Some(pair) = self.layout.packable(ty)
        {
            let words = match pair {
                Packable::Synthetic => Some([first, second]),
                Packable::Recorded(fields) => {
                    let mut words = [None, None];
                    for (index, field) in [(i, first), (j, second)] {
                        if let Some(off) = offset(index)
                            && let Some(word) = self.word_at(&fields, off, field)
                        {
                            words[word] = Some(field);
                        }
                    }
                    words[0].zip(words[1]).map(|(a, b)| [a, b])
                }
            };
            if let Some([lo, hi]) = words {
                *self.func.inst_mut(v) = InstRec::pack_words(lo, hi);
                return;
            }
        }

        let slot = self.temp(ty);
        self.clear_words(slot);
        self.store_fields(slot, ty, rec, variant, false);
        self.load(v, slot);
    }

    fn word_at(&self, fields: &[FieldLayout; 2], off: u64, value: ValueId) -> Option<usize> {
        let types = self.layout.types;
        fields.iter().position(|field| {
            off == field.offset
                && types.size_align(field.ty).is_none_or(|expected| {
                    types
                        .size_align(self.func.ty(value))
                        .is_some_and(|s| s.size == expected.size)
                })
        })
    }

    fn update_field(&mut self, v: ValueId, rec: InstRec) {
        let (base, value) = (ValueId(rec.a), ValueId(rec.b));
        let types = self.layout.types;
        let ty = self.func.ty(v);
        let size = types.size_align(self.func.ty(value));
        if size.is_some_and(|s| s.size == 0) {
            return self.copy(v, base);
        }
        let off = field_byte_offset_in(types, ty, None, rec.aux).unwrap_or(u64::from(rec.aux) * 8);
        if off == 0 && size.is_some() && types.size_align(ty) == size {
            return self.copy(v, value);
        }
        let replaced = match self.layout.packable(ty) {
            Some(Packable::Recorded(fields)) => self
                .word_at(&fields, off, value)
                .map(|i| (i, fields[1 - i].ty)),
            Some(Packable::Synthetic) if rec.aux <= 1 => Some((rec.aux as usize, self.layout.word)),
            _ => None,
        };
        if let Some((index, other_ty)) = replaced {
            let other = self.emit(InstRec::extract_word(base, (1 - index) as u32), other_ty);
            let (lo, hi) = if index == 0 {
                (value, other)
            } else {
                (other, value)
            };
            *self.func.inst_mut(v) = InstRec::pack_words(lo, hi);
            return;
        }
        let slot = self.temp(ty);
        self.store(slot, 0, base);
        self.store(slot, off as u32, value);
        self.load(v, slot);
    }

    fn shift(&mut self, src: ValueId, bits: u64) -> ValueId {
        if bits == 0 {
            return src;
        }
        let word = self.layout.word;
        let amount = self.scalar(u128::from(bits), word);
        self.emit(InstRec::binop(BinaryOp::Shr, false, src.0, amount.0), word)
    }

    fn narrow(&mut self, v: ValueId, src: ValueId) {
        *self.func.inst_mut(v) = if self.func.ty(src) == self.func.ty(v) {
            InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, src.0, 0)
        } else {
            InstRec::cast(CastKind::IntToInt, src)
        };
    }

    fn discriminant(&mut self, v: ValueId, src: ValueId) {
        let types = self.layout.types;
        let ty = self.func.ty(src);
        let dst = self.func.ty(v);
        let Some(layout) = types.enum_layout(ty) else {
            *self.func.inst_mut(v) = InstRec::extract_word(src, 0);
            return;
        };
        let signed = match &layout.encoding {
            TagEncoding::Empty => {
                *self.func.inst_mut(v) = InstRec::extract_word(src, 0);
                return;
            }
            TagEncoding::Single { discriminant, .. } => {
                let bits = normalize_disc_for_ty_in(types, dst, *discriminant);
                return self.constant(v, ConstData::Scalar(u128::from(bits)));
            }
            TagEncoding::Direct { .. } => layout.tag.and_then(|tag| {
                kfrc_cfg_ir::ir::scalar_int_info_in(types, tag.ty)
                    .filter(|&(bits, signed)| signed && bits < 64)
                    .map(|_| tag.ty)
            }),
            TagEncoding::Niche { .. } => None,
        };
        let mask = niche_tag_mask(types, ty);
        let (index, shift) = self
            .layout
            .tag_position(ty, layout.tag.map_or(0, |t| t.offset));
        let extract = InstRec::extract_word(src, index);
        if matches!(layout.encoding, TagEncoding::Direct { .. })
            && shift == 0
            && mask == u64::MAX
            && signed.is_none()
        {
            *self.func.inst_mut(v) = extract;
            return;
        }

        let word = self.layout.word;
        let raw = self.emit(extract, word);
        let mut tag = self.shift(raw, shift);
        if let Some(signed_ty) = signed {
            // The type carries signedness; Cast must leave the SIGNED flag clear.
            let ext = self.emit(InstRec::cast(CastKind::IntToInt, tag), signed_ty);
            return self.copy(v, ext);
        }
        if mask != u64::MAX {
            let mv = self.scalar(u128::from(mask), word);
            tag = self.func.alloc_inst(
                InstRec::binop(BinaryOp::BitAnd, false, tag.0, mv.0),
                word,
                ValueFact::UnsignedRange { min: 0, max: mask },
            );
            self.out.push(tag);
        }
        if let TagEncoding::Niche {
            untagged_variant,
            niche_variants,
            niche_start,
        } = &layout.encoding
        {
            let disc = emit_niche_discriminant(
                self.func,
                types,
                ty,
                dst,
                tag,
                word,
                word,
                mask,
                *untagged_variant,
                niche_variants,
                *niche_start,
                self.out,
            );
            self.copy_with_fact(v, disc);
        } else if mask != u64::MAX {
            self.narrow(v, tag);
            self.func.set_fact(v, self.func.fact(tag));
        } else {
            self.copy(v, tag);
        }
    }

    fn extract(&mut self, v: ValueId, src: ValueId, off: u64) {
        let types = self.layout.types;
        let src_ty = self.func.ty(src);
        let dst_ty = self.func.ty(v);
        let src_size = types.size_align(src_ty).map(|s| s.size);
        let size = types.size_align(dst_ty).map_or(8, |s| s.size);
        if size == 0 {
            return self.constant(v, ConstData::ZeroSized);
        }
        if off == 0 && src_size == Some(size) {
            return self.copy(v, src);
        }
        let dst_vec = Function::vec_width_bits_in(types, dst_ty).is_some();
        if !dst_vec && let Some(fields) = types.abi_pair(src_ty) {
            for (i, field) in fields.into_iter().enumerate() {
                if off == field.offset && size == types.size_align(field.ty).map_or(8, |s| s.size) {
                    *self.func.inst_mut(v) = InstRec::extract_word(src, i as u32);
                    return;
                }
            }
        }
        if !dst_vec
            && src_size.is_some_and(|n| n <= 8)
            && off + size <= 8
            && is_gpr_scalar_or_ptr(types, dst_ty)
        {
            let raw = if off == 0 && is_gpr_scalar_or_ptr(types, src_ty) {
                src
            } else {
                self.emit(InstRec::extract_word(src, 0), self.layout.word)
            };
            let shifted = self.shift(raw, off * 8);
            return self.narrow(v, shifted);
        }
        let slot = self.temp(src_ty);
        self.store(slot, 0, src);
        *self.func.inst_mut(v) = InstRec::load(slot.alias, slot.addr, off as u32);
    }

    fn payload(&mut self, v: ValueId, rec: InstRec) {
        let types = self.layout.types;
        let src = ValueId(rec.a);
        let ty = self.func.ty(src);
        let dst = self.func.ty(v);
        if let Some(off) = field_byte_offset_in(types, ty, Some(rec.aux), rec.b) {
            return self.extract(v, src, off);
        }
        let untagged = types
            .enum_layout(ty)
            .is_some_and(|el| untagged(el, rec.aux));
        if untagged
            && rec.b == 0
            && (Function::vec_width_bits_in(types, dst).is_some()
                || types
                    .size_align(dst)
                    .zip(types.size_align(ty))
                    .is_some_and(|(a, b)| a.size == b.size))
        {
            return self.copy(v, src);
        }
        *self.func.inst_mut(v) = InstRec::extract_word(src, rec.b + u32::from(!untagged));
    }

    fn field(&mut self, v: ValueId, rec: InstRec) {
        let types = self.layout.types;
        let src = ValueId(rec.a);
        let ty = self.func.ty(src);
        let dst = self.func.ty(v);
        let dst_vec = Function::vec_width_bits_in(types, dst);
        let off = field_byte_offset_in(types, ty, None, rec.aux);
        if let Some(bits) = Function::vec_width_bits_in(types, ty) {
            if dst_vec == Some(bits) && off.is_none_or(|o| o == 0) {
                return self.copy(v, src);
            }
            // Vector lanes live in Bank 1. Never extract them as GPR words.
            let bytes = u32::from(bits / 8);
            let lane_off = match types.shape(ty) {
                TypeShape::Simd { element, .. } => {
                    let size = types.size_align(*element).map_or(8, |s| s.size);
                    u64::from(rec.aux).saturating_mul(size)
                }
                _ => off.unwrap_or(u64::from(rec.aux) * 8),
            };
            let slot = self.slot(ty, bytes, bytes);
            self.emit(
                InstRec::store(slot.alias, slot.addr, 0, src),
                self.layout.unit,
            );
            *self.func.inst_mut(v) = InstRec::load(slot.alias, slot.addr, lane_off as u32);
        } else if let Some(off) = off {
            self.extract(v, src, off);
        } else if dst_vec.is_some() && rec.aux == 0 && types.size_align(dst) == types.size_align(ty)
        {
            self.copy(v, src);
        } else {
            *self.func.inst_mut(v) = InstRec::extract_word(src, rec.aux);
        }
    }
}

/// Whole-word packing is stricter than loading a pair from a slot. In
/// particular, a recorded (0, 4) pair must use its exact memory layout.
enum Packable {
    Recorded([FieldLayout; 2]),
    Synthetic,
}

impl Layout<'_> {
    fn packable(&self, ty: TyId) -> Option<Packable> {
        if Function::vec_width_bits_in(self.types, ty).is_some() {
            return None;
        }
        if let Some(pair) = self.types.abi_pair(ty)
            && pair[0].offset == 0
            && pair[1].offset == 8
        {
            Some(Packable::Recorded(pair))
        } else if self.types.aggregate(ty).is_none()
            && self
                .types
                .size_align(ty)
                .is_none_or(|sa| (9..=16).contains(&sa.size))
        {
            Some(Packable::Synthetic)
        } else {
            None
        }
    }
}

fn untagged(layout: &EnumLayout, variant: u32) -> bool {
    match layout.encoding {
        TagEncoding::Single { .. } => true,
        TagEncoding::Niche {
            untagged_variant, ..
        } => variant == untagged_variant,
        _ => false,
    }
}
