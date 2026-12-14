use super::*;

/// L48: Explicit pointer metadata carried alongside a `place_address_with_meta` walk.
#[derive(Clone, Copy, Debug)]
pub(super) enum PlaceMeta {
    Thin,
    SliceLen(ValueId),
    VTable(ValueId),
}

impl PlaceMeta {
    pub(super) fn value(self) -> Option<ValueId> {
        match self {
            Self::Thin => None,
            Self::SliceLen(v) | Self::VTable(v) => Some(v),
        }
    }
}

impl<'a> BlockLowerCtx<'a> {
    fn checked_elem_stride(&self, elem_ty: TyId, ctx: &str) -> Result<u64, BuildError> {
        self.func
            .types
            .size_align(elem_ty)
            .map(|sa| sa.size)
            .ok_or_else(|| {
                BuildError::new(format!(
                    "L48: unknown element layout for {elem_ty:?} in {ctx}"
                ))
            })
    }

    fn classify_meta(&self, pointee: TyId, val: ValueId) -> PlaceMeta {
        match self.func.types.shape(pointee) {
            TypeShape::Slice { .. } | TypeShape::Str => PlaceMeta::SliceLen(val),
            _ => {
                if self.func.types.semantic().static_slice_tail(pointee).is_some() {
                    PlaceMeta::SliceLen(val)
                } else {
                    PlaceMeta::VTable(val)
                }
            }
        }
    }

    pub(super) fn operand_ty(&self, op: &Operand) -> TyId {
        match op {
            Operand::Copy(p) | Operand::Move(p) => self.place_ty(*p),
            Operand::Constant(cid) => self.body.constant(*cid).ty,
        }
    }

    pub(super) fn can_place_address(&self, place: Place) -> bool {
        if self.local_slots[place.local.index()].is_some() {
            return true;
        }
        matches!(
            self.body.projection(place.projection).first(),
            Some(ProjectionElem::Deref)
        )
    }

    pub(super) fn field_addr(&mut self, base: ValueId, alias: AliasDomain, offset: u64, pointee: TyId) -> ValueId {
        if offset == 0 {
            return base;
        }
        let addr_ty = self
            .func
            .types
            
            .intern_shape(TypeShape::PlaceAddress { pointee });
        self.func.append_inst(
            self.bb,
            InstRec::new(Opcode::FieldAddr, alias, offset as u32, base.0, 0),
            addr_ty,
            ValueFact::NonNull,
        )
    }

    pub(super) fn emit_copy_bytes(&mut self, dst: ValueId, src: ValueId, byte_len: u64, dst_alias: AliasDomain) {
        self.emit_copy_bytes_with_flags(dst, src, byte_len, dst_alias, 0);
    }

    fn emit_copy_bytes_with_flags(&mut self, dst: ValueId, src: ValueId, byte_len: u64, dst_alias: AliasDomain, flags: u8) {
        if byte_len == 0 {
            return;
        }
        let cid = self.func.add_const(ConstData::Scalar(u128::from(byte_len)));
        let cnt = self.func.append_inst(
            self.bb,
            InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
            self.usize_ty,
            ValueFact::Const(byte_len),
        );
        let (start, len) = self.func.push_extra(&[dst.0, src.0, cnt.0]);
        let dom = if dst_alias.is_none() {
            AliasDomain::SHARED_UNKNOWN
        } else {
            dst_alias
        };
        let mut copy = InstRec::new(Opcode::CopyBytes, dom, 1, start, len);
        copy.flags |= flags;
        self.func.append_inst(
            self.bb,
            copy,
            self.unit_ty,
            ValueFact::Unknown,
        );
    }

    pub(super) fn store_operand_to_addr(
        &mut self,
        op: &Operand,
        dst_addr: ValueId,
        dst_ty: TyId,
        dst_alias: AliasDomain,
    ) -> Result<(), BuildError> {
        let sz = self.func.types.size_align(dst_ty).map_or(8, |sa| sa.size);
        if sz == 0 {
            return Ok(());
        }
        if !can_be_pure_ssa(&self.func.types, dst_ty)
            && let Operand::Copy(p) | Operand::Move(p) = op
            && self.can_place_address(*p)
        {
            let (src_addr, _) = self.place_address(*p)?;
            use crate::ir::inst_flags::{MOVED_SOURCE, TYPED_COPY};
            let flags = if self.place_ty(*p) != dst_ty { 0 }
                else if matches!(op, Operand::Move(_)) { TYPED_COPY | MOVED_SOURCE }
                else { TYPED_COPY };
            self.emit_copy_bytes_with_flags(dst_addr, src_addr, sz, dst_alias, flags);
            return Ok(());
        }
        let val = self.lower_operand(op)?;
        self.func.append_inst(
            self.bb,
            InstRec::new(Opcode::Store, dst_alias, 0, dst_addr.0, val.0),
            self.unit_ty,
            ValueFact::Unknown,
        );
        Ok(())
    }

    pub(super) fn write_discriminant_to_addr(
        &mut self,
        addr: ValueId,
        enum_ty: TyId,
        variant: u32,
        alias: AliasDomain,
    ) {
        let Some(el) = self.func.types.enum_layout(enum_ty).cloned() else {
            return;
        };
        let Some(tag) = el.tag else {
            return;
        };
        let tag_bits = match &el.encoding {
            TagEncoding::Empty | TagEncoding::Single { .. } => return,
            TagEncoding::Direct { discriminants } => {
                discriminants.get(variant as usize).copied().unwrap_or(u128::from(variant))
            }
            TagEncoding::Niche {
                untagged_variant, ..
            } => {
                if variant == *untagged_variant {
                    return;
                }
                let Some(bits) = crate::abi::encode_niche_tag(&self.func.types, enum_ty, variant)
                else {
                    return;
                };
                bits
            }
        };
        let tag_addr = self.field_addr(addr, alias, tag.offset, tag.ty);
        let cid = self.func.add_const(ConstData::Scalar(tag_bits));
        let tag_val = self.func.append_inst(
            self.bb,
            InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
            tag.ty,
            ValueFact::Const(tag_bits as u64),
        );
        self.func.append_inst(
            self.bb,
            InstRec::new(Opcode::Store, alias, 0, tag_addr.0, tag_val.0),
            self.unit_ty,
            ValueFact::Unknown,
        );
    }

    pub(super) fn read_discriminant_from_addr(
        &mut self,
        addr: ValueId,
        enum_ty: TyId,
        dst_ty: TyId,
        alias: AliasDomain,
    ) -> ValueId {
        let Some(el) = self.func.types.enum_layout(enum_ty).cloned() else {
            let cid = self.func.add_const(ConstData::Scalar(0));
            return self.func.append_inst(
                self.bb,
                InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                dst_ty,
                ValueFact::Const(0),
            );
        };
        match &el.encoding {
            TagEncoding::Empty => {
                let cid = self.func.add_const(ConstData::Scalar(0));
                self.func.append_inst(
                    self.bb,
                    InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                    dst_ty,
                    ValueFact::Const(0),
                )
            }
            TagEncoding::Single { discriminant, .. } => {
                let dval = crate::abi::normalize_disc_for_ty(self.func, dst_ty, *discriminant);
                let cid = self.func.add_const(ConstData::Scalar(u128::from(dval)));
                self.func.append_inst(
                    self.bb,
                    InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                    dst_ty,
                    ValueFact::Const(dval),
                )
            }
            TagEncoding::Direct { .. } => {
                let Some(tag) = el.tag else {
                    let cid = self.func.add_const(ConstData::Scalar(0));
                    return self.func.append_inst(
                        self.bb,
                        InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                        dst_ty,
                        ValueFact::Const(0),
                    );
                };
                let tag_addr = self.field_addr(addr, alias, tag.offset, tag.ty);
                let raw = self.func.append_inst(
                    self.bb,
                    InstRec::new(Opcode::Load, alias, 0, tag_addr.0, 0),
                    tag.ty,
                    ValueFact::Unknown,
                );
                if tag.ty == dst_ty {
                    raw
                } else {
                    // L30: `Opcode::Cast` leaves `inst_flags::SIGNED` cleared.
                    let rec = InstRec::new(
                        Opcode::Cast,
                        AliasDomain::NONE,
                        encode_cast(kfrc_body::CastKind::IntToInt),
                        raw.0,
                        0,
                    );
                    self.func
                        .append_inst(self.bb, rec, dst_ty, ValueFact::Unknown)
                }
            }
            TagEncoding::Niche {
                untagged_variant,
                niche_variants,
                niche_start,
            } => {
                let Some(tag) = el.tag else {
                    let disc = self
                        .func
                        .types
                        .semantic()
                        .discriminant(enum_ty, *untagged_variant)
                        .unwrap_or(u128::from(*untagged_variant));
                    let cid = self.func.add_const(ConstData::Scalar(disc));
                    return self.func.append_inst(
                        self.bb,
                        InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                        dst_ty,
                        ValueFact::Const(disc as u64),
                    );
                };
                let tag_sz = self.func.types.size_align(tag.ty).map_or(8, |sa| sa.size);
                let tag_unsigned_ty = match tag_sz {
                    1 => self.func.types.intern_shape(TypeShape::Int {
                        width: kfrc_body::IntegerWidth::W8,
                        signed: false,
                    }),
                    2 => self.func.types.intern_shape(TypeShape::Int {
                        width: kfrc_body::IntegerWidth::W16,
                        signed: false,
                    }),
                    4 => self.func.types.intern_shape(TypeShape::Int {
                        width: kfrc_body::IntegerWidth::W32,
                        signed: false,
                    }),
                    _ => self.usize_ty,
                };
                let tag_addr = self.field_addr(addr, alias, tag.offset, tag_unsigned_ty);
                let raw = self.func.append_inst(
                    self.bb,
                    InstRec::new(Opcode::Load, alias, 0, tag_addr.0, 0),
                    tag_unsigned_ty,
                    ValueFact::Unknown,
                );
                let tag_mask = crate::abi::niche_tag_mask(&self.func.types, enum_ty);
                let bool_ty = self.func.types.intern_shape(TypeShape::Bool);
                let types_snapshot = std::mem::take(&mut self.func.types);
                let mut emitted = Vec::new();
                let disc_v = crate::abi::emit_niche_discriminant(
                    self.func,
                    &types_snapshot,
                    enum_ty,
                    dst_ty,
                    raw,
                    tag_unsigned_ty,
                    bool_ty,
                    tag_mask,
                    *untagged_variant,
                    niche_variants,
                    *niche_start,
                    &mut emitted,
                );
                self.func.types = types_snapshot;
                self.func.blocks[self.bb.index()].insts.extend(emitted);
                disc_v
            }
        }
    }


    pub(super) fn read_local_value(&mut self, local: LocalId) -> Result<ValueId, BuildError> {
        let ty = self.body.locals[local.index()].ty;
        if let Some(slot) = self.local_slots[local.index()] {
            let alias = self.func.slots[slot.index()].alias;
            let addr_ty = self
                .func
                .types
                
                .intern_shape(TypeShape::PlaceAddress { pointee: ty });
            let addr = self.func.append_inst(
                self.bb,
                InstRec::new(Opcode::SlotAddr, alias, slot.0, 0, 0),
                addr_ty,
                ValueFact::NonNull,
            );
            Ok(self.func.append_inst(
                self.bb,
                InstRec::new(Opcode::Load, alias, 0, addr.0, 0),
                ty,
                ValueFact::Unknown,
            ))
        } else {
            Ok(self.env[local.index()]
                .unwrap_or_else(|| emit_undef_or_zero(self.func, self.bb, ty)))
        }
    }

    pub(super) fn read_place(&mut self, place: Place) -> Result<ValueId, BuildError> {
        let proj = self.body.projection(place.projection);
        if proj.is_empty() {
            return self.read_local_value(place.local);
        }

        // If local is in a StackSlot or projection contains Deref, compute address + Load
        // for the memory portion, and pure Field/VariantPayload for the value portion.
        let has_deref = proj.iter().any(|e| matches!(e, ProjectionElem::Deref));
        if self.local_slots[place.local.index()].is_none() && !has_deref {
            let mut val = self.read_local_value(place.local)?;
            let mut active_variant: Option<u32> = None;
            for elem in proj {
                match elem {
                    ProjectionElem::Downcast(v) => {
                        active_variant = Some(v.0);
                    }
                    ProjectionElem::Field(f, fty) => {
                        if let Some(var) = active_variant.take() {
                            val = self.func.append_inst(
                                self.bb,
                                InstRec::new(
                                    Opcode::VariantPayload,
                                    AliasDomain::NONE,
                                    var,
                                    val.0,
                                    f.0,
                                ),
                                *fty,
                                ValueFact::Unknown,
                            );
                        } else {
                            val = self.func.append_inst(
                                self.bb,
                                InstRec::new(Opcode::Field, AliasDomain::NONE, f.0, val.0, 0),
                                *fty,
                                ValueFact::Unknown,
                            );
                        }
                    }
                    ProjectionElem::ConstantIndex { offset, .. } => {
                        let elem_ty = match self.func.types.shape(self.func.ty(val)) {
                            TypeShape::Array { element, .. }
                            | TypeShape::Simd { element, .. } => *element,
                            _ => self.usize_ty,
                        };
                        val = self.func.append_inst(
                            self.bb,
                            InstRec::new(
                                Opcode::Field,
                                AliasDomain::NONE,
                                *offset as u32,
                                val.0,
                                0,
                            ),
                            elem_ty,
                            ValueFact::Unknown,
                        );
                    }
                    _ => {
                        return Err(BuildError::new(format!(
                            "unexpected projection {elem:?} on pure SSA local"
                        )));
                    }
                }
            }
            return Ok(val);
        }

        let (addr, alias) = self.place_address(place)?;
        let ty = self.place_ty(place);
        Ok(self.func.append_inst(
            self.bb,
            InstRec::new(Opcode::Load, alias, 0, addr.0, 0),
            ty,
            ValueFact::Unknown,
        ))
    }

    pub(super) fn write_place(&mut self, place: Place, val: ValueId) -> Result<(), BuildError> {
        let proj = self.body.projection(place.projection);
        if proj.is_empty() && self.local_slots[place.local.index()].is_none() {
            self.env[place.local.index()] = Some(val);
            return Ok(());
        }

        // Single-level pure SSA field update: `_x.f = val` -> `_x = UpdateField(_x, f, val)`.
        if self.local_slots[place.local.index()].is_none()
            && proj.len() == 1
            && let ProjectionElem::Field(f, _) = proj[0]
        {
            let base = self.read_local_value(place.local)?;
            let ty = self.body.locals[place.local.index()].ty;
            let updated = self.func.append_inst(
                self.bb,
                InstRec::new(Opcode::UpdateField, AliasDomain::NONE, f.0, base.0, val.0),
                ty,
                ValueFact::Unknown,
            );
            self.env[place.local.index()] = Some(updated);
            return Ok(());
        }

        let (addr, alias) = self.place_address(place)?;
        self.func.append_inst(
            self.bb,
            InstRec::new(Opcode::Store, alias, 0, addr.0, val.0),
            self.unit_ty,
            ValueFact::Unknown,
        );
        Ok(())
    }

    pub(super) fn place_address(&mut self, place: Place) -> Result<(ValueId, AliasDomain), BuildError> {
        let (addr, _, alias) = self.place_address_with_meta(place)?;
        Ok((addr, alias))
    }

    pub(super) fn place_address_with_meta(
        &mut self,
        place: Place,
    ) -> Result<(ValueId, PlaceMeta, AliasDomain), BuildError> {
        let proj = self.body.projection(place.projection);
        let mut cur_ty = self.body.locals[place.local.index()].ty;
        let mut entry_shared_ref = false;
        let (mut addr, mut meta, mut alias, start_idx) =
            if let Some(slot) = self.local_slots[place.local.index()] {
                let alias = self.func.slots[slot.index()].alias;
                let addr_ty = self
                    .func
                    .types
                    .intern_shape(TypeShape::PlaceAddress { pointee: cur_ty });
                let a = self.func.append_inst(
                    self.bb,
                    InstRec::new(Opcode::SlotAddr, alias, slot.0, 0, 0),
                    addr_ty,
                    ValueFact::NonNull,
                );
                (a, PlaceMeta::Thin, alias, 0usize)
            } else if matches!(proj.first(), Some(ProjectionElem::Deref)) {
                let ptr = self.read_local_value(place.local)?;
                let dom = self.func.ptr_access_alias(ptr);
                entry_shared_ref = !crate::PassEnv::get().is_disabled("field_level_freeze")
                    && self.func.inst(ptr).op == Opcode::Param
                    && matches!(
                        self.func.types.shape(self.func.ty(ptr)),
                        TypeShape::Reference {
                            mutability: kfrc_body::Mutability::Not,
                            ..
                        }
                    );
                let is_wide = self
                    .func
                    .types
                    .size_align(cur_ty)
                    .is_some_and(|sa| sa.size > 8);
                let pointee = match self.func.types.shape(cur_ty) {
                    TypeShape::Reference { pointee, .. }
                    | TypeShape::RawPointer { pointee, .. }
                    | TypeShape::PlaceAddress { pointee } => *pointee,
                    _ => cur_ty,
                };
                let (thin_ptr, m) = if is_wide {
                    let p_ty = self
                        .func
                        .types
                        .intern_shape(TypeShape::PlaceAddress { pointee });
                    let tp = self.func.append_inst(
                        self.bb,
                        InstRec::new(Opcode::SlicePtr, dom, 0, ptr.0, 0),
                        p_ty,
                        ValueFact::NonNull,
                    );
                    let ml = self.func.append_inst(
                        self.bb,
                        InstRec::new(Opcode::SliceLen, AliasDomain::NONE, 0, ptr.0, 0),
                        self.usize_ty,
                        ValueFact::Unknown,
                    );
                    (tp, self.classify_meta(pointee, ml))
                } else {
                    (ptr, PlaceMeta::Thin)
                };
                cur_ty = pointee;
                (thin_ptr, m, dom, 1usize)
            } else {
                return Err(BuildError::new(format!(
                    "cannot take address of pure SSA local _{}",
                    place.local.0
                )));
            };

        let mut active_variant: Option<u32> = None;
        let mut pending_field_perm = kfrc_body::FieldPerm::None;
        let mut pending_field_key: Option<(u32, u32)> = None;
        for (step, elem) in proj[start_idx..].iter().enumerate() {
            match elem {
                ProjectionElem::Deref => {
                    let ptr_val = self.func.append_inst(
                        self.bb,
                        InstRec::new(Opcode::Load, alias, 0, addr.0, 0),
                        cur_ty,
                        ValueFact::Unknown,
                    );
                    // B1 (`rust-semantics.md`): Apply producer-certified `FieldPerm` when
                    // dereferencing a struct's `&T` (`T: Freeze`) or `&mut T`/`Box<T, Global>` (`T: Unpin`).
                    let deref_alias = match pending_field_perm {
                        kfrc_body::FieldPerm::Frozen => {
                            let id = *self.frozen_counter;
                            *self.frozen_counter = self.frozen_counter.saturating_add(1);
                            AliasDomain::frozen(id)
                        }
                        kfrc_body::FieldPerm::Unique if !alias.is_shared_unknown() => {
                            if let Some(fkey) = pending_field_key {
                                // Share ONE deterministic `Unique` ID per `(local, field)` so repeated
                                // dereferences of `*self.boxed_field` properly alias each other!
                                *self.field_unique_domains.entry(fkey).or_insert_with(|| {
                                    let id = *self.unique_counter;
                                    *self.unique_counter = self.unique_counter.saturating_add(1);
                                    AliasDomain::unique(id)
                                })
                            } else {
                                AliasDomain::SHARED_UNKNOWN
                            }
                        }
                        _ => AliasDomain::SHARED_UNKNOWN,
                    };
                    let keep_entry_shared_ref = entry_shared_ref
                        && alias.is_frozen_or_const()
                        && matches!(
                            self.func.types.shape(cur_ty),
                            TypeShape::Reference {
                                mutability: kfrc_body::Mutability::Not,
                                ..
                            }
                        );
                    pending_field_perm = kfrc_body::FieldPerm::None;
                    pending_field_key = None;
                    entry_shared_ref = keep_entry_shared_ref;
                    let is_wide = self
                        .func
                        .types
                        .size_align(cur_ty)
                        .is_some_and(|sa| sa.size > 8);
                    cur_ty = match self.func.types.shape(cur_ty) {
                        TypeShape::Reference { pointee, .. }
                        | TypeShape::RawPointer { pointee, .. }
                        | TypeShape::PlaceAddress { pointee } => *pointee,
                        _ => cur_ty,
                    };
                    if is_wide {
                        let p_ty = self
                            .func
                            .types
                            .intern_shape(TypeShape::PlaceAddress { pointee: cur_ty });
                        addr = self.func.append_inst(
                            self.bb,
                            InstRec::new(Opcode::SlicePtr, deref_alias, 0, ptr_val.0, 0),
                            p_ty,
                            ValueFact::NonNull,
                        );
                        let ml = self.func.append_inst(
                            self.bb,
                            InstRec::new(Opcode::SliceLen, AliasDomain::NONE, 0, ptr_val.0, 0),
                            self.usize_ty,
                            ValueFact::Unknown,
                        );
                        meta = self.classify_meta(cur_ty, ml);
                    } else {
                        addr = ptr_val;
                        meta = PlaceMeta::Thin;
                    }
                    alias = deref_alias;
                }
                ProjectionElem::Downcast(v) => {
                    active_variant = Some(v.0);
                    pending_field_perm = kfrc_body::FieldPerm::None;
                    pending_field_key = None;
                    entry_shared_ref = false;
                }
                ProjectionElem::Field(f, fty) => {
                    let var = active_variant.take();
                    if self.func.types.is_union(cur_ty) || self.func.types.is_unsafe_cell(cur_ty) {
                        entry_shared_ref = false;
                    }
                    if var.is_none() && !self.func.types.is_union(cur_ty) {
                        pending_field_perm = self.func.types.field_perm(cur_ty, f.0 as usize);
                        pending_field_key = if step == 0 {
                            Some((place.local.0, f.0))
                        } else {
                            None
                        };
                        // L2-1 (`rust_semantic_lattice_plan.md`): Field-level `Freeze` on entry
                        // Protector `&T` params (e.g. `regex_syntax::ast::Parser` which has a
                        // `Cell<Position>` field making `Parser: !Freeze`, while `pattern` /
                        // `nest_limit` / `ignore_whitespace` are `Freeze` and outside `UnsafeCell`).
                        if entry_shared_ref
                            && alias.is_shared_unknown()
                            && self.func.types.is_field_freeze(cur_ty, f.0 as usize)
                        {
                            let fkey = (place.local.0, cur_ty.0, f.0);
                            let fdom = *self.field_frozen_domains.entry(fkey).or_insert_with(|| {
                                let id = *self.frozen_counter;
                                *self.frozen_counter = self.frozen_counter.saturating_add(1);
                                let d = AliasDomain::frozen(id);
                                if !crate::PassEnv::get().is_disabled("entry_protector_domains")
                                    && id < 64
                                {
                                    self.func.protected_frozen_mask |= 1u64 << id;
                                }
                                d
                            });
                            alias = fdom;
                        }
                    } else {
                        pending_field_perm = kfrc_body::FieldPerm::None;
                        pending_field_key = None;
                    }
                    let offset = self.field_byte_offset(cur_ty, var, f.0);
                    let addr_ty = self
                        .func
                        .types
                        .intern_shape(TypeShape::PlaceAddress { pointee: *fty });
                    if offset != 0 {
                        addr = self.func.append_inst(
                            self.bb,
                            InstRec::new(Opcode::FieldAddr, alias, offset as u32, addr.0, 0),
                            addr_ty,
                            ValueFact::NonNull,
                        );
                    }
                    if !self.func.types.semantic().requires_pointer_metadata(*fty) {
                        meta = PlaceMeta::Thin;
                    }
                    cur_ty = *fty;
                }
                ProjectionElem::Index(idx_local) => {
                    let idx_val = self.read_local_value(*idx_local)?;
                    let elem_ty = match self.func.types.shape(cur_ty) {
                        TypeShape::Array { element, .. }
                        | TypeShape::Slice { element }
                        | TypeShape::Simd { element, .. } => *element,
                        _ => {
                            return Err(BuildError::new(format!(
                                "L48: Index projection on non-indexable type {cur_ty:?}"
                            )));
                        }
                    };
                    let stride = self.checked_elem_stride(elem_ty, "Index")?;
                    if stride != 0 {
                        let addr_ty = self
                            .func
                            .types
                            .intern_shape(TypeShape::PlaceAddress { pointee: elem_ty });
                        addr = self.func.append_inst(
                            self.bb,
                            InstRec::new(Opcode::IndexAddr, alias, stride as u32, addr.0, idx_val.0),
                            addr_ty,
                            ValueFact::NonNull,
                        );
                    }
                    meta = PlaceMeta::Thin;
                    cur_ty = elem_ty;
                }
                ProjectionElem::ConstantIndex {
                    offset, from_end, ..
                } => {
                    let elem_ty = match self.func.types.shape(cur_ty) {
                        TypeShape::Array { element, .. }
                        | TypeShape::Slice { element }
                        | TypeShape::Simd { element, .. } => *element,
                        _ => {
                            return Err(BuildError::new(format!(
                                "L48: ConstantIndex projection on non-indexable type {cur_ty:?}"
                            )));
                        }
                    };
                    let stride = self.checked_elem_stride(elem_ty, "ConstantIndex")?;
                    if stride != 0 {
                        if *from_end {
                            if let TypeShape::Array { length, .. } = self.func.types.shape(cur_ty) {
                                let idx = length.saturating_sub(*offset);
                                let byte_off = (idx * stride) as u32;
                                if byte_off != 0 {
                                    let addr_ty = self
                                        .func
                                        .types
                                        .intern_shape(TypeShape::PlaceAddress { pointee: elem_ty });
                                    addr = self.func.append_inst(
                                        self.bb,
                                        InstRec::new(Opcode::FieldAddr, alias, byte_off, addr.0, 0),
                                        addr_ty,
                                        ValueFact::NonNull,
                                    );
                                }
                            } else {
                                let slen = meta.value().ok_or_else(|| {
                                    BuildError::new(
                                        "L48: ConstantIndex(from_end) on slice missing metadata",
                                    )
                                })?;
                                let ocid =
                                    self.func.add_const(ConstData::Scalar(u128::from(*offset)));
                                let oc = self.func.append_inst(
                                    self.bb,
                                    InstRec::new(Opcode::Const, AliasDomain::NONE, ocid.0, 0, 0),
                                    self.usize_ty,
                                    ValueFact::Const(*offset),
                                );
                                let idx_val =
                                    self.emit_binop(BinaryOp::Sub, slen, oc, self.usize_ty);
                                let addr_ty = self
                                    .func
                                    .types
                                    .intern_shape(TypeShape::PlaceAddress { pointee: elem_ty });
                                addr = self.func.append_inst(
                                    self.bb,
                                    InstRec::new(
                                        Opcode::IndexAddr,
                                        alias,
                                        stride as u32,
                                        addr.0,
                                        idx_val.0,
                                    ),
                                    addr_ty,
                                    ValueFact::NonNull,
                                );
                            }
                        } else {
                            let byte_off = (*offset * stride) as u32;
                            if byte_off != 0 {
                                let addr_ty = self
                                    .func
                                    .types
                                    .intern_shape(TypeShape::PlaceAddress { pointee: elem_ty });
                                addr = self.func.append_inst(
                                    self.bb,
                                    InstRec::new(Opcode::FieldAddr, alias, byte_off, addr.0, 0),
                                    addr_ty,
                                    ValueFact::NonNull,
                                );
                            }
                        }
                    }
                    meta = PlaceMeta::Thin;
                    cur_ty = elem_ty;
                }
                ProjectionElem::Subslice {
                    from,
                    to,
                    from_end,
                    result_ty,
                } => {
                    let elem_ty = match self.func.types.shape(cur_ty) {
                        TypeShape::Array { element, .. } | TypeShape::Slice { element } => *element,
                        _ => {
                            return Err(BuildError::new(format!(
                                "L48: Subslice projection on non-slice/array type {cur_ty:?}"
                            )));
                        }
                    };
                    let stride = self.checked_elem_stride(elem_ty, "Subslice")?;
                    let byte_off = (*from * stride) as u32;
                    if byte_off != 0 {
                        let addr_ty = self.func.types.intern_shape(TypeShape::PlaceAddress {
                            pointee: *result_ty,
                        });
                        addr = self.func.append_inst(
                            self.bb,
                            InstRec::new(Opcode::FieldAddr, alias, byte_off, addr.0, 0),
                            addr_ty,
                            ValueFact::NonNull,
                        );
                    }
                    if self.func.types.semantic().requires_pointer_metadata(*result_ty) {
                        let new_len = if *from_end {
                            let arr_len = if let TypeShape::Array { length, .. } =
                                self.func.types.shape(cur_ty)
                            {
                                Some(*length)
                            } else {
                                None
                            };
                            let orig_len = if let Some(length) = arr_len {
                                let cid =
                                    self.func.add_const(ConstData::Scalar(u128::from(length)));
                                self.func.append_inst(
                                    self.bb,
                                    InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                                    self.usize_ty,
                                    ValueFact::Const(length),
                                )
                            } else {
                                meta.value().ok_or_else(|| {
                                    BuildError::new(
                                        "L48: Subslice(from_end) on slice missing metadata",
                                    )
                                })?
                            };
                            let trim = from.saturating_add(*to);
                            if trim == 0 {
                                orig_len
                            } else {
                                let tcid = self.func.add_const(ConstData::Scalar(u128::from(trim)));
                                let tc = self.func.append_inst(
                                    self.bb,
                                    InstRec::new(Opcode::Const, AliasDomain::NONE, tcid.0, 0, 0),
                                    self.usize_ty,
                                    ValueFact::Const(trim),
                                );
                                self.emit_binop(BinaryOp::Sub, orig_len, tc, self.usize_ty)
                            }
                        } else {
                            let fixed = to.saturating_sub(*from);
                            let cid = self.func.add_const(ConstData::Scalar(u128::from(fixed)));
                            self.func.append_inst(
                                self.bb,
                                InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                                self.usize_ty,
                                ValueFact::Const(fixed),
                            )
                        };
                        meta = PlaceMeta::SliceLen(new_len);
                    } else {
                        meta = PlaceMeta::Thin;
                    }
                    cur_ty = *result_ty;
                }
            }
        }
        Ok((addr, meta, alias))
    }

    pub(super) fn try_emit_uniform_splat_stores(
        &mut self,
        ops: &[Operand],
        elem_ty: TyId,
        stride: u64,
        dst_addr: ValueId,
        dst_alias: AliasDomain,
    ) -> Result<bool, BuildError> {
        let total_bytes = (ops.len() as u64).saturating_mul(stride);
        if ops.len() < 2
            || !matches!(stride, 1 | 2 | 4)
            || total_bytes < 8
            || total_bytes > 64
            || !total_bytes.is_multiple_of(8)
            || !matches!(
                self.func.types.shape(elem_ty),
                TypeShape::Int { .. } | TypeShape::Bool
            )
        {
            return Ok(false);
        }
        let first = &ops[0];
        if !ops[1..].iter().all(|o| o == first) {
            return Ok(false);
        }
        let elem_val = self.lower_operand(first)?;
        self.emit_word_splat_stores(elem_val, stride, total_bytes, dst_addr, dst_alias);
        Ok(true)
    }

    /// Broadcast a 1/2/4-byte integer element into a 64-bit word via a single multiply
    /// (`(elem & mask) * 0x0101_0101_0101_0101`) and emit `total_bytes / 8` aligned 8-byte stores.
    /// Replaces 16/32-byte scalar store storms in `_mm_set1_epi8` / `_mm256_set1_epi8` and
    /// eliminates x86-64 Store-to-Load Forwarding stalls.
    pub(super) fn emit_word_splat_stores(
        &mut self,
        elem_val: ValueId,
        stride: u64,
        total_bytes: u64,
        dst_addr: ValueId,
        dst_alias: AliasDomain,
    ) {
        let u64_ty = self.func.types.intern(
            TypeShape::Int {
                width: kfrc_body::IntegerWidth::W64,
                signed: false,
            },
            Some(kfrc_body::SizeAlign { size: 8, align: 8 }),
        );
        let widened = self.func.append_inst(
            self.bb,
            InstRec::new(
                Opcode::Cast,
                AliasDomain::NONE,
                encode_cast(CastKind::IntToInt),
                elem_val.0,
                0,
            ),
            u64_ty,
            ValueFact::Unknown,
        );
        let (mask_val, mult_val) = match stride {
            1 => (0xffu64, 0x0101_0101_0101_0101u64),
            2 => (0xffffu64, 0x0001_0001_0001_0001u64),
            _ => (0xffff_ffffu64, 0x0000_0001_0000_0001u64),
        };
        let mcid = self.func.add_const(ConstData::Scalar(u128::from(mask_val)));
        let mask_c = self.func.append_inst(
            self.bb,
            InstRec::new(Opcode::Const, AliasDomain::NONE, mcid.0, 0, 0),
            u64_ty,
            ValueFact::Const(mask_val),
        );
        let masked = self.emit_binop(BinaryOp::BitAnd, widened, mask_c, u64_ty);
        let kcid = self.func.add_const(ConstData::Scalar(u128::from(mult_val)));
        let mult_c = self.func.append_inst(
            self.bb,
            InstRec::new(Opcode::Const, AliasDomain::NONE, kcid.0, 0, 0),
            u64_ty,
            ValueFact::Const(mult_val),
        );
        let word = self.emit_binop(BinaryOp::Mul, masked, mult_c, u64_ty);
        let mut off = 0u64;
        while off < total_bytes {
            let faddr = self.field_addr(dst_addr, dst_alias, off, u64_ty);
            self.func.append_inst(
                self.bb,
                InstRec::new(Opcode::Store, dst_alias, 0, faddr.0, word.0),
                self.unit_ty,
                ValueFact::Unknown,
            );
            off += 8;
        }
    }

    pub(super) fn field_byte_offset(&self, ty: TyId, variant: Option<u32>, field: u32) -> u64 {
        if let Some(agg) = self.func.types.aggregate(ty) {
            if let Some(v) = variant {
                if let Some(fields) = agg.variants.get(v as usize)
                    && let Some(fl) = fields.get(field as usize)
                {
                    return fl.offset;
                }
            } else if let Some(fl) = agg.fields.get(field as usize) {
                return fl.offset;
            }
        }
        u64::from(field) * 8
    }

    pub(super) fn place_ty(&self, place: Place) -> TyId {
        let mut ty = self.body.locals[place.local.index()].ty;
        for elem in self.body.projection(place.projection) {
            ty = match elem {
                ProjectionElem::Deref => match self.func.types.shape(ty) {
                    TypeShape::Reference { pointee, .. }
                    | TypeShape::RawPointer { pointee, .. }
                    | TypeShape::PlaceAddress { pointee } => *pointee,
                    _ => ty,
                },
                ProjectionElem::Field(_, fty) => *fty,
                ProjectionElem::Index(_) | ProjectionElem::ConstantIndex { .. } => {
                    match self.func.types.shape(ty) {
                        TypeShape::Array { element, .. } | TypeShape::Slice { element } => *element,
                        _ => ty,
                    }
                }
                ProjectionElem::Subslice { result_ty, .. } => *result_ty,
                ProjectionElem::Downcast(_) => ty,
            };
        }
        ty
    }
}
