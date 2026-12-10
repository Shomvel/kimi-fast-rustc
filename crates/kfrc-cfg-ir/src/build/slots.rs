use kfrc_body::{
    AggregateKind, BlockId as BodyBlockId, Body, Callee, ConstantKind, LocalId, Operand, PassMode, Place,
    ProjectionElem, RecordedTypes, Rvalue, StatementKind, TagEncoding, Terminator as BodyTerm,
    TyId, TypeOracle, TypeShape,
};

pub(super) fn is_primitive_scalar(types: &RecordedTypes, ty: TyId) -> bool {
    let sem = types.semantic();
    if sem.is_union(ty) || sem.maybe_uninit_inner(ty).is_some() || sem.is_enum(ty) {
        return false;
    }
    if sem.is_vector(ty) {
        return true;
    }
    matches!(
        types.shape(ty),
        TypeShape::Int { .. }
            | TypeShape::Float { .. }
            | TypeShape::Bool
            | TypeShape::Char
            | TypeShape::Unit
            | TypeShape::Never
            | TypeShape::FunctionItem { .. }
            | TypeShape::Reference { .. }
            | TypeShape::RawPointer { .. }
            | TypeShape::PlaceAddress { .. }
    ) || (matches!(types.shape(ty), TypeShape::Other { .. })
        && !types.aggregate(ty).is_some()
        && types.size_align(ty).is_some_and(|sa| sa.size <= 8))
}

/// Returns `true` iff values of type `ty` can be represented bit-exactly in 1 or 2 SSA words
/// without a `StackSlot`. Any aggregate with sub-word packing, >2 fields, >16B size, arrays,
/// unions, or non-standard enum tag layouts uses a `StackSlot` with exact byte offsets (which
/// `opt/forward.rs`'s Field-Level SROA + Mem2Reg then promotes back into SSA registers).
pub(super) fn can_be_pure_ssa(types: &RecordedTypes, ty: TyId) -> bool {
    let sem = types.semantic();
    if sem.is_union(ty) || sem.maybe_uninit_inner(ty).is_some() {
        return false;
    }
    if crate::ir::Function::vec_width_bits_in(types, ty).is_some() {
        return true;
    }
    if let Some(sa) = types.size_align(ty) {
        if sa.size == 0 {
            return true;
        }
        if sa.size > 16 {
            return false;
        }
    }
    if sem.is_vector(ty) {
        return true;
    }
    match types.shape(ty) {
        TypeShape::Int { .. }
        | TypeShape::Float { .. }
        | TypeShape::Bool
        | TypeShape::Char
        | TypeShape::Unit
        | TypeShape::Never
        | TypeShape::FunctionItem { .. }
        | TypeShape::Reference { .. }
        | TypeShape::RawPointer { .. }
        | TypeShape::PlaceAddress { .. } => true,
        TypeShape::Other { .. } => {
            !types.aggregate(ty).is_some()
                && !sem.is_enum(ty)
                && types.size_align(ty).is_some_and(|sa| sa.size <= 8)
        }
        TypeShape::Array { .. } => false,
        TypeShape::Tuple(elems) => {
            if elems.len() == 2
                && types.size_align(ty).is_some_and(|sa| sa.size == 16)
                && is_primitive_scalar(types, elems[0])
                && is_primitive_scalar(types, elems[1])
                && types.size_align(elems[0]).is_none_or(|s| s.size <= 8)
                && types.size_align(elems[1]).is_none_or(|s| s.size <= 8)
            {
                if let Some(agg) = types.aggregate(ty) {
                    agg.fields.len() == 2 && agg.fields[0].offset == 0 && agg.fields[1].offset == 8
                } else {
                    true
                }
            } else {
                false
            }
        }
        _ => {
            if sem.is_enum(ty) {
                let sa_ok = types.size_align(ty).is_some_and(|sa| sa.size == 16);
                if !sa_ok {
                    return false;
                }
                if let Some(el) = types.enum_layout(ty) {
                    let tag_ok = matches!(el.encoding, TagEncoding::Direct { .. })
                        && el.tag.is_none_or(|t| {
                            t.offset == 0 && types.size_align(t.ty).is_some_and(|s| s.size == 8)
                        });
                    if !tag_ok {
                        return false;
                    }
                }
                if let Some(agg) = types.aggregate(ty) {
                    return agg.variants.iter().all(|vfields| {
                        vfields.is_empty()
                            || (vfields.len() == 1
                                && vfields[0].offset == 8
                                && is_primitive_scalar(types, vfields[0].ty)
                                && types.size_align(vfields[0].ty).is_some_and(|s| s.size <= 8))
                    });
                }
                return true;
            }
            false
        }
    }
}

/// Admit a direct tag and scalar payload in separate words, or a one-word
/// enum whose entire representation is the tag or the scalar payload. Compact scalar-pair ABI values are different:
/// their logical register lanes need not correspond to memory words.
fn register_enum_local(types: &RecordedTypes, ty: TyId) -> bool {
    let Some(layout) = types.enum_layout(ty) else { return false };
    let Some(tag) = layout.tag else { return false };
    let Some(size) = types.size_align(ty).map(|l| l.size) else { return false };
    let Some(agg) = types.aggregate(ty) else { return false };
    if size == 16 && matches!(layout.encoding, TagEncoding::Direct { .. }) && tag.offset == 0 {
        return types.size_align(tag.ty).is_some_and(|l| matches!(l.size, 1 | 2 | 4 | 8))
            && types.abi_pair(ty).is_none_or(|[a, b]| a.offset == 0 && b.offset == 8)
            && !agg.variants.is_empty() && agg.variants.iter().all(|fields| match fields.as_slice() {
                [] => true,
                [f] => f.offset == 8 && is_primitive_scalar(types, f.ty)
                    && types.size_align(f.ty).is_some_and(|l| matches!(l.size, 1 | 2 | 4 | 8))
                    && !matches!(types.shape(f.ty), TypeShape::Float { .. } | TypeShape::Simd { .. }),
                _ => false,
            });
    }
    if !matches!(size, 1 | 2 | 4 | 8) || tag.offset != 0
        || types.size_align(tag.ty).is_none_or(|l| l.size != size)
        || types.abi_pair(ty).is_some()
    {
        return false;
    }
    match &layout.encoding {
        TagEncoding::Direct { discriminants } => !discriminants.is_empty() &&
            agg.variants.len() == discriminants.len() && agg.variants.iter().all(Vec::is_empty),
        TagEncoding::Niche { untagged_variant, .. } => {
            let Some([payload]) = agg.variants.get(*untagged_variant as usize).map(Vec::as_slice) else { return false };
            payload.offset == 0 && types.size_align(payload.ty).is_some_and(|l| l.size == size)
                && is_primitive_scalar(types, payload.ty)
                && !matches!(types.shape(payload.ty), TypeShape::Float { .. } | TypeShape::Simd { .. })
                && agg.variants.iter().enumerate().all(|(i, v)| i == *untagged_variant as usize || v.is_empty())
        }
        _ => false,
    }
}

/// Recover MIR's split single-field enum initializer before liveness and slot
/// classification. Adjacent statements cannot observe the intermediate partial
/// value. Never invent an operand for an untouched field or cross a block edge.
pub(super) fn enum_constructors(body: &Body) -> std::borrow::Cow<'_, [StatementKind]> {
    let mut stmts = std::borrow::Cow::Borrowed(body.statements.as_slice());
    for block in &body.blocks {
        let range = block.statements.start as usize..block.statements.end as usize;
        for (within, pair) in body.statements[range.clone()].windows(2).enumerate() {
            let [StatementKind::Assign(dst, Rvalue::Use(payload)), StatementKind::SetDiscriminant(place, tag)] = pair else { continue };
            if !place.is_local() || place.local != dst.local { continue; }
            let [ProjectionElem::Downcast(variant), ProjectionElem::Field(index, field_ty)] = body.projection(dst.projection) else { continue };
            let ty = body.local(place.local).ty;
            if variant != tag || index.0 != 0 || body.types.size_align(ty).is_none_or(|l| l.size > 16) { continue; }
            let Some([field]) = body.types.aggregate(ty).and_then(|agg| agg.variants.get(tag.0 as usize)).map(Vec::as_slice) else { continue };
            if field.ty != *field_ty { continue; }
            let i = range.start + within;
            let stmts = stmts.to_mut();
            stmts[i] = StatementKind::Assign(*place, Rvalue::Aggregate(
                AggregateKind::Adt { ty, variant: *tag }, vec![*payload]));
            stmts[i+1] = StatementKind::Nop;
        }
    }
    stmts
}

pub(super) fn classify_slot_locals(body: &Body, statements: &[StatementKind]) -> Vec<bool> {
    let mut needs = vec![false; body.locals.len()];
    for (li, decl) in body.locals.iter().enumerate() {
        if !can_be_pure_ssa(&body.types, decl.ty) && !register_enum_local(&body.types, decl.ty) {
            needs[li] = true;
        }
    }
    if body.abi.ret == PassMode::Indirect
        && !needs.is_empty()
        && crate::ir::Function::vec_width_bits_in(&body.types, body.locals[0].ty).is_none()
    {
        needs[0] = true;
    }
    for (arg_i, mode) in body.abi.args.iter().enumerate() {
        if matches!(*mode, PassMode::Indirect | PassMode::IndirectOnStack)
            && arg_i + 1 < needs.len()
            && crate::ir::Function::vec_width_bits_in(&body.types, body.locals[arg_i + 1].ty)
                .is_none()
        {
            needs[arg_i + 1] = true;
        }
    }

    let check_place_read = |body: &Body, place: Place, needs: &mut [bool]| {
        let proj = body.projection(place.projection);
        let starts_with_deref = matches!(proj.first(), Some(ProjectionElem::Deref));
        for (i, elem) in proj.iter().enumerate() {
            match elem {
                ProjectionElem::Deref => {
                    // `(*(_x.f))` takes address of `_x` before dereferencing!
                    if i > 0 && !starts_with_deref {
                        needs[place.local.index()] = true;
                    }
                    break;
                }
                ProjectionElem::Index(_) | ProjectionElem::Subslice { .. } => {
                    needs[place.local.index()] = true;
                    break;
                }
                _ => {}
            }
        }
    };

    let check_place_write = |body: &Body, place: Place, needs: &mut [bool]| {
        check_place_read(body, place, needs);
        let proj = body.projection(place.projection);
        // `write_place` only handles pure SSA writes for `proj.is_empty()` or a single `Field`.
        // Any other non-Deref-leading write projection (`_x.a.b`, `(_x as Variant).0`, etc.)
        // falls through to `place_address` and therefore requires a stack slot.
        if !proj.is_empty()
            && !matches!(proj.first(), Some(ProjectionElem::Deref))
            && !(proj.len() == 1 && matches!(proj[0], ProjectionElem::Field(..)))
        {
            needs[place.local.index()] = true;
        }
    };

    let check_operand = |body: &Body, op: &Operand, needs: &mut [bool]| {
        if let Operand::Copy(p) | Operand::Move(p) = op {
            check_place_read(body, *p, needs);
        }
    };

    for stmt in statements {
        match stmt {
            StatementKind::Assign(dst, rv) => {
                check_place_write(body, *dst, &mut needs);
                match rv {
                    Rvalue::Ref(_, p) | Rvalue::RawPointer(_, p) => {
                        let proj = body.projection(p.projection);
                        if !matches!(proj.first(), Some(ProjectionElem::Deref)) {
                            needs[p.local.index()] = true;
                        }
                    }
                    Rvalue::Use(o) | Rvalue::Expect(o, _) | Rvalue::Opaque(o) | Rvalue::UnaryOp(_, o) | Rvalue::Cast(_, o, _) | Rvalue::Repeat(o, _) => {
                        check_operand(body, o, &mut needs);
                    }
                    Rvalue::BinaryOp(_, l, r) => {
                        check_operand(body, l, &mut needs);
                        check_operand(body, r, &mut needs);
                    }
                    Rvalue::Aggregate(_, ops)
                    | Rvalue::IntegerIntrinsic(_, ops)
                    | Rvalue::FloatIntrinsic(_, ops)
                    | Rvalue::Simd128(_, ops)
                    | Rvalue::SimdWide { args: ops, .. } => {
                        for o in ops {
                            check_operand(body, o, &mut needs);
                        }
                    }
                    Rvalue::Discriminant(p) | Rvalue::Len(p) => {
                        check_place_read(body, *p, &mut needs);
                    }
                    Rvalue::ThreadLocalRef { .. } | Rvalue::Unsupported(_) => {}
                }
            }
            StatementKind::Assume(o) => check_operand(body, o, &mut needs),
            StatementKind::CopyNonOverlapping {
                src, dst, count, ..
            } => {
                check_operand(body, src, &mut needs);
                check_operand(body, dst, &mut needs);
                check_operand(body, count, &mut needs);
            }
            StatementKind::SetDiscriminant(p, variant) => {
                check_place_write(body, *p, &mut needs);
                if p.is_local() && body.types.semantic().field_count(body.local(p.local).ty, Some(variant.0)) != Some(0) {
                    // A bare tag update may retain an existing payload. The SSA
                    // tag-only constructor is valid for a fieldless variant only.
                    needs[p.local.index()] = true;
                }
            }
            StatementKind::StorageLive(_) | StatementKind::StorageDead(_) | StatementKind::Nop => {}
        }
    }

    for block in &body.blocks {
        match &block.terminator {
            BodyTerm::SwitchInt { discriminant, .. } => {
                check_operand(body, discriminant, &mut needs)
            }
            BodyTerm::Call {
                callee,
                args,
                destination,
                ..
            } => {
                check_operand(body, callee, &mut needs);
                for a in args {
                    check_operand(body, a, &mut needs);
                }
                check_place_write(body, *destination, &mut needs);
                if let Operand::Constant(cid) = callee
                    && let ConstantKind::Function(Callee::Function { abi, .. }) =
                        &body.constant(*cid).kind
                {
                    if abi.ret == PassMode::Indirect {
                        let dproj = body.projection(destination.projection);
                        let is_pure_vec = dproj.is_empty()
                            && crate::ir::Function::vec_width_bits_in(
                                &body.types,
                                body.locals[destination.local.index()].ty,
                            )
                            .is_some();
                        if !is_pure_vec && !matches!(dproj.first(), Some(ProjectionElem::Deref)) {
                            needs[destination.local.index()] = true;
                        }
                    }
                    for (i, a) in args.iter().enumerate() {
                        if matches!(
                            abi.args.get(i),
                            Some(PassMode::Indirect | PassMode::IndirectOnStack)
                        ) && let Operand::Copy(p) | Operand::Move(p) = a
                        {
                            let pproj = body.projection(p.projection);
                            let is_pure_vec = pproj.is_empty()
                                && crate::ir::Function::vec_width_bits_in(
                                    &body.types,
                                    body.locals[p.local.index()].ty,
                                )
                                .is_some();
                            if !is_pure_vec && !matches!(pproj.first(), Some(ProjectionElem::Deref)) {
                                needs[p.local.index()] = true;
                            }
                        }
                    }
                }
            }
            BodyTerm::CallIndirect {
                function,
                abi,
                args,
                destination,
                ..
            } => {
                check_operand(body, function, &mut needs);
                for a in args {
                    check_operand(body, a, &mut needs);
                }
                check_place_write(body, *destination, &mut needs);
                if abi.ret == PassMode::Indirect {
                    let dproj = body.projection(destination.projection);
                    let is_pure_vec = dproj.is_empty()
                        && crate::ir::Function::vec_width_bits_in(
                            &body.types,
                            body.locals[destination.local.index()].ty,
                        )
                        .is_some();
                    if !is_pure_vec && !matches!(dproj.first(), Some(ProjectionElem::Deref)) {
                        needs[destination.local.index()] = true;
                    }
                }
                for (i, a) in args.iter().enumerate() {
                    if matches!(
                        abi.args.get(i),
                        Some(PassMode::Indirect | PassMode::IndirectOnStack)
                    ) && let Operand::Copy(p) | Operand::Move(p) = a
                    {
                        let pproj = body.projection(p.projection);
                        let is_pure_vec = pproj.is_empty()
                            && crate::ir::Function::vec_width_bits_in(
                                &body.types,
                                body.locals[p.local.index()].ty,
                            )
                            .is_some();
                        if !is_pure_vec && !matches!(pproj.first(), Some(ProjectionElem::Deref)) {
                            needs[p.local.index()] = true;
                        }
                    }
                }
            }
            BodyTerm::Assert { condition, .. } => check_operand(body, condition, &mut needs),
            BodyTerm::Drop { place, .. } => check_place_read(body, *place, &mut needs),
            BodyTerm::InlineAsm(asm) => {
                let needs_asm_slot = |ty: TyId| -> bool {
                    body.types.size_align(ty).is_some_and(|l| l.size > 8)
                        && !matches!(
                            body.types.shape(ty),
                            TypeShape::Int {
                                width: kfrc_body::IntegerWidth::W128,
                                ..
                            }
                        )
                        && crate::ir::Function::vec_width_bits_in(&body.types, ty).is_none()
                };
                for op in &asm.operands {
                    match op {
                        kfrc_body::AsmOperand::In { val, ty, .. } => {
                            check_operand(body, val, &mut needs);
                            if needs_asm_slot(*ty)
                                && let Operand::Copy(p) | Operand::Move(p) = val
                            {
                                let pproj = body.projection(p.projection);
                                if !matches!(pproj.first(), Some(ProjectionElem::Deref)) {
                                    needs[p.local.index()] = true;
                                }
                            }
                        }
                        kfrc_body::AsmOperand::Out {
                            place: Some(p),
                            ty,
                            ..
                        } => {
                            check_place_write(body, *p, &mut needs);
                            if ty.is_some_and(&needs_asm_slot) {
                                let pproj = body.projection(p.projection);
                                if !matches!(pproj.first(), Some(ProjectionElem::Deref)) {
                                    needs[p.local.index()] = true;
                                }
                            }
                        }
                        kfrc_body::AsmOperand::InOut {
                            in_val,
                            out_place,
                            in_ty,
                            out_ty,
                            ..
                        } => {
                            check_operand(body, in_val, &mut needs);
                            if needs_asm_slot(*in_ty)
                                && let Operand::Copy(p) | Operand::Move(p) = in_val
                            {
                                let pproj = body.projection(p.projection);
                                if !matches!(pproj.first(), Some(ProjectionElem::Deref)) {
                                    needs[p.local.index()] = true;
                                }
                            }
                            if let Some(p) = out_place {
                                check_place_write(body, *p, &mut needs);
                                if out_ty.is_some_and(&needs_asm_slot) {
                                    let pproj = body.projection(p.projection);
                                    if !matches!(pproj.first(), Some(ProjectionElem::Deref)) {
                                        needs[p.local.index()] = true;
                                    }
                                }
                            }
                        }
                        kfrc_body::AsmOperand::Out { place: None, .. }
                        | kfrc_body::AsmOperand::Const(_)
                        | kfrc_body::AsmOperand::SymFn(_)
                        | kfrc_body::AsmOperand::SymStatic(_) => {}
                    }
                }
            }
            _ => {}
        }
    }

    needs
}

pub(super) fn compute_body_rpo(body: &Body) -> Vec<BodyBlockId> {
    let n = body.blocks.len();
    let mut visited = vec![false; n];
    let mut postorder = Vec::with_capacity(n);
    let mut stack = vec![(BodyBlockId(0), 0usize)];
    visited[0] = true;
    let succs: Vec<Vec<BodyBlockId>> = body
        .blocks
        .iter()
        .map(|b| b.terminator.successors())
        .collect();
    while let Some((bb, idx)) = stack.last_mut() {
        let cur = *bb;
        if *idx < succs[cur.index()].len() {
            let next = succs[cur.index()][*idx];
            *idx += 1;
            if !visited[next.index()] {
                visited[next.index()] = true;
                stack.push((next, 0));
            }
        } else {
            postorder.push(cur);
            stack.pop();
        }
    }
    postorder.reverse();
    postorder
}

/// Cooper-Harvey-Kennedy immediate dominator tree over reachable MIR blocks.
pub(super) fn compute_body_idom(
    body: &Body,
    rpo: &[BodyBlockId],
    preds: &[Vec<BodyBlockId>],
) -> Vec<Option<BodyBlockId>> {
    let n = body.blocks.len();
    let mut rpo_pos = vec![u32::MAX; n];
    for (i, &bb) in rpo.iter().enumerate() {
        rpo_pos[bb.index()] = i as u32;
    }
    let mut idom: Vec<Option<BodyBlockId>> = vec![None; n];
    if !rpo.is_empty() {
        idom[rpo[0].index()] = Some(rpo[0]);
    }
    let intersect = |mut b1: BodyBlockId,
                     mut b2: BodyBlockId,
                     idom: &[Option<BodyBlockId>]|
     -> BodyBlockId {
        while b1 != b2 {
            while rpo_pos[b1.index()] > rpo_pos[b2.index()] {
                b1 = idom[b1.index()].unwrap();
            }
            while rpo_pos[b2.index()] > rpo_pos[b1.index()] {
                b2 = idom[b2.index()].unwrap();
            }
        }
        b1
    };
    let mut changed = true;
    while changed {
        changed = false;
        for &bb in rpo.iter().skip(1) {
            let mut new_idom: Option<BodyBlockId> = None;
            for &p in &preds[bb.index()] {
                if rpo_pos[p.index()] == u32::MAX || idom[p.index()].is_none() {
                    continue;
                }
                new_idom = match new_idom {
                    None => Some(p),
                    Some(cur) => Some(intersect(p, cur, &idom)),
                };
            }
            if new_idom.is_some() && idom[bb.index()] != new_idom {
                idom[bb.index()] = new_idom;
                changed = true;
            }
        }
    }
    if !rpo.is_empty() {
        idom[rpo[0].index()] = None;
    }
    idom
}

pub(super) fn compute_ssa_live_in(
    body: &Body,
    statements: &[StatementKind],
    needs_slot: &[bool],
    rpo: &[BodyBlockId],
) -> (Vec<u64>, usize) {
    let n = body.blocks.len();
    let words = body.locals.len().div_ceil(64);
    if words == 0 {
        return (Vec::new(), 0);
    }
    let mut use_before_def = vec![0u64; n * words];
    let mut def_set = vec![0u64; n * words];

    #[inline]
    fn bit_contains(slice: &[u64], local: LocalId) -> bool {
        let idx = local.index();
        (slice[idx / 64] & (1u64 << (idx % 64))) != 0
    }
    #[inline]
    fn bit_insert(slice: &mut [u64], local: LocalId) {
        let idx = local.index();
        slice[idx / 64] |= 1u64 << (idx % 64);
    }

    let record_use = |local: LocalId, def: &[u64], ubd: &mut [u64]| {
        if !needs_slot[local.index()] && !bit_contains(def, local) {
            bit_insert(ubd, local);
        }
    };
    let record_place_reads = |body: &Body, place: Place, def: &[u64], ubd: &mut [u64]| {
        record_use(place.local, def, ubd);
        for elem in body.projection(place.projection) {
            if let ProjectionElem::Index(idx_local) = elem {
                record_use(*idx_local, def, ubd);
            }
        }
    };
    let record_op = |body: &Body, op: &Operand, def: &[u64], ubd: &mut [u64]| {
        if let Operand::Copy(p) | Operand::Move(p) = op {
            record_place_reads(body, *p, def, ubd);
        }
    };

    for &bb in rpo {
        let base = bb.index() * words;
        let def = &mut def_set[base..base + words];
        let ubd = &mut use_before_def[base..base + words];
        let range = &body.block(bb).statements;
        for stmt in &statements[range.start as usize..range.end as usize] {
            match stmt {
                StatementKind::Assign(dst, rv) => {
                    match rv {
                        Rvalue::Use(o)
                        | Rvalue::Expect(o, _) | Rvalue::Opaque(o)
                        | Rvalue::UnaryOp(_, o)
                        | Rvalue::Cast(_, o, _)
                        | Rvalue::Repeat(o, _) => record_op(body, o, def, ubd),
                        Rvalue::BinaryOp(_, l, r) => {
                            record_op(body, l, def, ubd);
                            record_op(body, r, def, ubd);
                        }
                        Rvalue::Aggregate(_, ops)
                        | Rvalue::IntegerIntrinsic(_, ops)
                        | Rvalue::FloatIntrinsic(_, ops)
                        | Rvalue::Simd128(_, ops)
                        | Rvalue::SimdWide { args: ops, .. } => {
                            for o in ops {
                                record_op(body, o, def, ubd);
                            }
                        }
                        Rvalue::Ref(_, p)
                        | Rvalue::RawPointer(_, p)
                        | Rvalue::Discriminant(p)
                        | Rvalue::Len(p) => record_place_reads(body, *p, def, ubd),
                        Rvalue::ThreadLocalRef { .. } | Rvalue::Unsupported(_) => {}
                    }
                    if dst.is_local() {
                        if !needs_slot[dst.local.index()] {
                            bit_insert(def, dst.local);
                        }
                    } else {
                        // Partial write / deref write still reads the base local!
                        record_place_reads(body, *dst, def, ubd);
                    }
                }
                StatementKind::Assume(o) => record_op(body, o, def, ubd),
                StatementKind::CopyNonOverlapping {
                    src, dst, count, ..
                } => {
                    record_op(body, src, def, ubd);
                    record_op(body, dst, def, ubd);
                    record_op(body, count, def, ubd);
                }
                StatementKind::SetDiscriminant(p, _) => record_place_reads(body, *p, def, ubd),
                StatementKind::StorageLive(_)
                | StatementKind::StorageDead(_)
                | StatementKind::Nop => {}
            }
        }
        match &body.block(bb).terminator {
            BodyTerm::Return => record_use(LocalId::RETURN, def, ubd),
            BodyTerm::SwitchInt { discriminant, .. } => record_op(body, discriminant, def, ubd),
            BodyTerm::Call {
                callee,
                args,
                destination,
                ..
            } => {
                record_op(body, callee, def, ubd);
                for a in args {
                    record_op(body, a, def, ubd);
                }
                if destination.is_local() && !needs_slot[destination.local.index()] {
                    bit_insert(def, destination.local);
                } else {
                    record_place_reads(body, *destination, def, ubd);
                }
            }
            BodyTerm::CallIndirect {
                function,
                args,
                destination,
                ..
            } => {
                record_op(body, function, def, ubd);
                for a in args {
                    record_op(body, a, def, ubd);
                }
                if destination.is_local() && !needs_slot[destination.local.index()] {
                    bit_insert(def, destination.local);
                } else {
                    record_place_reads(body, *destination, def, ubd);
                }
            }
            BodyTerm::Assert { condition, .. } => record_op(body, condition, def, ubd),
            BodyTerm::Drop { place, .. } => record_place_reads(body, *place, def, ubd),
            BodyTerm::InlineAsm(asm) => {
                // Record all reads before writes so `inout` on the same local records a read first.
                for op in &asm.operands {
                    match op {
                        kfrc_body::AsmOperand::In { val, .. } => record_op(body, val, def, ubd),
                        kfrc_body::AsmOperand::InOut { in_val, .. } => {
                            record_op(body, in_val, def, ubd);
                        }
                        _ => {}
                    }
                }
                for op in &asm.operands {
                    let out_place = match op {
                        kfrc_body::AsmOperand::Out { place, .. } => *place,
                        kfrc_body::AsmOperand::InOut { out_place, .. } => *out_place,
                        _ => None,
                    };
                    if let Some(p) = out_place {
                        if p.is_local() && !needs_slot[p.local.index()] {
                            bit_insert(def, p.local);
                        } else {
                            record_place_reads(body, p, def, ubd);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    let mut live_in = use_before_def;
    let mut changed = true;
    while changed {
        changed = false;
        for &bb in rpo.iter().rev() {
            let b_base = bb.index() * words;
            for succ in body.block(bb).terminator.successors() {
                let s_base = succ.index() * words;
                for w in 0..words {
                    let add = live_in[s_base + w] & !def_set[b_base + w];
                    let prev = live_in[b_base + w];
                    let next = prev | add;
                    if next != prev {
                        live_in[b_base + w] = next;
                        changed = true;
                    }
                }
            }
        }
    }
    (live_in, words)
}
