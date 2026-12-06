//! Semantic decoding of definition-independent CTFE constants into polymorphic R.
//!
//! R graphs forbid layout-encoded constants (`ConstRepr`) and non-scalar `Const`
//! nodes; aggregate constants must be materialized through pure value constructors
//! (`Aggregate`, `MakeVariant`, `Repeat`, `Undefined`, and scalar `Const` leaves).
//! Any constant requiring symbol relocations, parametric evaluation, unions,
//! floats, SIMD, or 128-bit integers returns `Err` so the definition falls back
//! cleanly to the concrete Body path.

use super::*;
use rustc_abi::{VariantIdx, Variants};
use rustc_middle::mir::interpret::Scalar;
use rustc_middle::ty::layout::LayoutCx;
use rustc_middle::ty::{TypeVisitableExt, TypingEnv};

impl<'tcx> DefinitionCx<'tcx> {
    pub(super) fn constant_operand(
        &mut self,
        constant: &mir::ConstOperand<'tcx>,
    ) -> Result<NodeId, String> {
        let native = constant.const_.ty();
        // Only definition-independent constants are evaluated here.
        // Parametric CTFE requires its own future ConstValue hole.
        if constant.const_.has_non_region_param() || native.has_non_region_param() {
            return Err("generic constant requires a ConstValue hole".into());
        }
        let concrete = self
            .tcx
            .normalize_erasing_regions(TypingEnv::fully_monomorphized(), native);
        if concrete.has_non_region_param() {
            return Err("generic constant requires a ConstValue hole".into());
        }
        let _ = self.ty(native)?;
        let value = constant
            .const_
            .eval(self.tcx, TypingEnv::fully_monomorphized(), constant.span)
            .map_err(|_| "generic constant requires a ConstValue hole")?;
        match value {
            mir::ConstValue::ZeroSized => self.decode_zero_sized_constant(native, concrete),
            mir::ConstValue::Scalar(Scalar::Int(scalar)) => {
                self.decode_scalar_constant(native, concrete, scalar.to_bits(scalar.size()), 0)
            }
            _ => Err("non-scalar constant outside definition R subset".into()),
        }
    }

    fn decode_zero_sized_constant(
        &mut self,
        native: Ty<'tcx>,
        concrete: Ty<'tcx>,
    ) -> Result<NodeId, String> {
        let ty = self.ty(native)?;
        let layout = self
            .tcx
            .layout_of(TypingEnv::fully_monomorphized().as_query_input(concrete))
            .map_err(|_| "zero-sized constant layout outside definition R subset".to_string())?;
        if !layout.is_sized()
            || layout.size.bytes() != 0
            || matches!(layout.backend_repr, rustc_abi::BackendRepr::SimdVector { .. })
        {
            return Err("zero-sized constant disagrees with concrete layout".into());
        }
        match (native.kind(), concrete.kind()) {
            (ty::Tuple(fields), _) if fields.is_empty() => Ok(self.graph.add_node(
                Opcode::Aggregate,
                NodeId::NONE,
                &[],
                0,
                ValueType::Rust(ty),
            )),
            (ty::Tuple(native_fields), ty::Tuple(concrete_fields))
                if native_fields.len() == concrete_fields.len() =>
            {
                let mut values = Vec::with_capacity(native_fields.len());
                for (field_native, field_concrete) in
                    native_fields.iter().zip(concrete_fields.iter())
                {
                    values.push(self.decode_zero_sized_constant(field_native, field_concrete)?);
                }
                Ok(self.graph.add_node(
                    Opcode::Aggregate,
                    NodeId::NONE,
                    &values,
                    0,
                    ValueType::Rust(ty),
                ))
            }
            (ty::Array(native_elem, len), ty::Array(concrete_elem, _)) => {
                let length = len
                    .try_to_target_usize(self.tcx)
                    .ok_or("generic array length needs a ConstValue hole")?;
                let elem_val = if length == 0 {
                    let elem_ty = self.ty(*native_elem)?;
                    self.graph.add_node(
                        Opcode::Undefined,
                        NodeId::NONE,
                        &[],
                        0,
                        ValueType::Rust(elem_ty),
                    )
                } else {
                    self.decode_zero_sized_constant(*native_elem, *concrete_elem)?
                };
                Ok(self.graph.add_node(
                    Opcode::Repeat,
                    NodeId::NONE,
                    &[elem_val],
                    0,
                    ValueType::Rust(ty),
                ))
            }
            (ty::Adt(def, native_args), ty::Adt(concrete_def, concrete_args))
                if def.is_struct() && def.did() == concrete_def.did() =>
            {
                let variant = def.non_enum_variant();
                let mut values = Vec::with_capacity(variant.fields.len());
                for field in &variant.fields {
                    let field_native = field.ty(self.tcx, native_args);
                    let field_concrete = self.tcx.normalize_erasing_regions(
                        TypingEnv::fully_monomorphized(),
                        field.ty(self.tcx, concrete_args),
                    );
                    values.push(self.decode_zero_sized_constant(field_native, field_concrete)?);
                }
                Ok(self.graph.add_node(
                    Opcode::Aggregate,
                    NodeId::NONE,
                    &values,
                    0,
                    ValueType::Rust(ty),
                ))
            }
            (ty::Adt(def, native_args), ty::Adt(concrete_def, concrete_args))
                if def.is_enum() && def.did() == concrete_def.did() =>
            {
                let Variants::Single { index } = layout.variants else {
                    return Err(
                        "zero-sized enum constant requires a unique inhabited variant".into(),
                    );
                };
                let inhabited = def
                    .variant(index)
                    .inhabited_predicate(self.tcx, *def)
                    .instantiate(self.tcx, concrete_args)
                    .apply_ignore_module(self.tcx, TypingEnv::fully_monomorphized());
                if !inhabited {
                    return Err("uninhabited zero-sized enum constant".into());
                }
                let variant = def.variant(index);
                let mut values = Vec::with_capacity(variant.fields.len());
                for field in &variant.fields {
                    let field_native = field.ty(self.tcx, native_args);
                    let field_concrete = self.tcx.normalize_erasing_regions(
                        TypingEnv::fully_monomorphized(),
                        field.ty(self.tcx, concrete_args),
                    );
                    values.push(self.decode_zero_sized_constant(field_native, field_concrete)?);
                }
                Ok(self.graph.add_node(
                    Opcode::MakeVariant,
                    NodeId::NONE,
                    &values,
                    index.as_u32(),
                    ValueType::Rust(ty),
                ))
            }
            _ => Err("non-scalar constant outside definition R subset".into()),
        }
    }

    fn decode_scalar_constant(
        &mut self,
        native: Ty<'tcx>,
        concrete: Ty<'tcx>,
        bits: u128,
        offset: u64,
    ) -> Result<NodeId, String> {
        let ty = self.ty(native)?;
        let layout = self
            .tcx
            .layout_of(TypingEnv::fully_monomorphized().as_query_input(concrete))
            .map_err(|_| "constant layout outside definition R subset".to_string())?;
        if !layout.is_sized()
            || matches!(layout.backend_repr, rustc_abi::BackendRepr::SimdVector { .. })
        {
            return Err("non-scalar constant outside definition R subset".into());
        }
        let size = layout.size.bytes();
        if size > 16 || offset.checked_add(size).is_none_or(|end| end > 16) {
            return Err("constant exceeds scalar representation width".into());
        }
        if offset == 0 && size < 16 && (bits >> (size * 8)) != 0 {
            return Err("constant bits exceed storage width".into());
        }
        if size == 0 {
            return self.decode_zero_sized_constant(native, concrete);
        }
        if super::super::types::scalar_validity_identity_preserved(concrete)
            && !matches!(concrete.kind(), ty::Adt(def, _) if def.is_union())
            && let Some(kfrc_body::ScalarValidity::Scalar(range)) =
                super::super::types::scalar_validity(self.tcx, layout.backend_repr)
        {
            if u64::from(range.bits()) != size * 8 {
                return Err("constant scalar validity width disagrees with layout".into());
            }
            let extracted = extract_bits(bits, offset, size)?;
            if !range.contains(extracted) {
                return Err("constant violates scalar validity range".into());
            }
        }
        match (native.kind(), concrete.kind()) {
            (ty::Bool, ty::Bool) => {
                let value = extract_bits(bits, offset, 1)?;
                if value > 1 {
                    return Err("invalid bool constant".into());
                }
                Ok(self.graph.add_constant(value, ty))
            }
            (ty::Char, ty::Char) => {
                let value = extract_bits(bits, offset, 4)?;
                if u32::try_from(value).ok().and_then(char::from_u32).is_none() {
                    return Err("invalid char constant".into());
                }
                Ok(self.graph.add_constant(value, ty))
            }
            (ty::Int(_), ty::Int(_)) | (ty::Uint(_), ty::Uint(_)) => {
                let value = extract_bits(bits, offset, size)?;
                Ok(self.graph.add_constant(value, ty))
            }
            (ty::Float(f), ty::Float(_)) if matches!(f, ty::FloatTy::F32 | ty::FloatTy::F64) => {
                let value = extract_bits(bits, offset, size)?;
                Ok(self.graph.add_constant(value, ty))
            }
            (ty::Ref(_, _, _), ty::Ref(_, pointee, _))
            | (ty::RawPtr(_, _), ty::RawPtr(pointee, _))
                if pointee.is_sized(self.tcx, TypingEnv::fully_monomorphized()) && size == 8 =>
            {
                let value = extract_bits(bits, offset, 8)?;
                Ok(self.graph.add_constant(value, ty))
            }
            (ty::Tuple(native_fields), ty::Tuple(concrete_fields))
                if native_fields.len() == concrete_fields.len() =>
            {
                let mut values = Vec::with_capacity(native_fields.len());
                for (index, (field_native, field_concrete)) in
                    native_fields.iter().zip(concrete_fields.iter()).enumerate()
                {
                    let field_offset = layout.fields.offset(index).bytes();
                    values.push(self.decode_scalar_constant(
                        field_native,
                        field_concrete,
                        bits,
                        offset + field_offset,
                    )?);
                }
                Ok(self.graph.add_node(
                    Opcode::Aggregate,
                    NodeId::NONE,
                    &values,
                    0,
                    ValueType::Rust(ty),
                ))
            }
            (ty::Array(native_elem, len), ty::Array(concrete_elem, _)) => {
                let length = len
                    .try_to_target_usize(self.tcx)
                    .ok_or("generic array length needs a ConstValue hole")?;
                if length == 0 {
                    return self.decode_zero_sized_constant(native, concrete);
                }
                let elem_layout = self
                    .tcx
                    .layout_of(TypingEnv::fully_monomorphized().as_query_input(*concrete_elem))
                    .map_err(|_| "array constant element lacks layout".to_string())?;
                let elem_size = elem_layout.size.bytes();
                if elem_size == 0 {
                    return self.decode_zero_sized_constant(native, concrete);
                }
                if length.checked_mul(elem_size) != Some(size) {
                    return Err("array constant size disagrees with element stride".into());
                }
                let mut values = Vec::with_capacity(length as usize);
                for index in 0..length {
                    values.push(self.decode_scalar_constant(
                        *native_elem,
                        *concrete_elem,
                        bits,
                        offset + index * elem_size,
                    )?);
                }
                Ok(self.graph.add_node(
                    Opcode::Aggregate,
                    NodeId::NONE,
                    &values,
                    0,
                    ValueType::Rust(ty),
                ))
            }
            (ty::Adt(def, native_args), ty::Adt(concrete_def, concrete_args))
                if def.is_struct() && def.did() == concrete_def.did() =>
            {
                let variant = def.non_enum_variant();
                let mut values = Vec::with_capacity(variant.fields.len());
                for (index, field) in variant.fields.iter().enumerate() {
                    let field_native = field.ty(self.tcx, native_args);
                    let field_concrete = self.tcx.normalize_erasing_regions(
                        TypingEnv::fully_monomorphized(),
                        field.ty(self.tcx, concrete_args),
                    );
                    let field_offset = layout.fields.offset(index).bytes();
                    values.push(self.decode_scalar_constant(
                        field_native,
                        field_concrete,
                        bits,
                        offset + field_offset,
                    )?);
                }
                Ok(self.graph.add_node(
                    Opcode::Aggregate,
                    NodeId::NONE,
                    &values,
                    0,
                    ValueType::Rust(ty),
                ))
            }
            (ty::Adt(def, native_args), ty::Adt(concrete_def, concrete_args))
                if def.is_enum() && def.did() == concrete_def.did() =>
            {
                let description = crate::enum_layout::enum_description(self.tcx, concrete)?
                    .ok_or("enum constant has no layout description")?;
                let active = match description.encoding {
                    crate::enum_layout::EnumEncoding::Empty => {
                        return Err("uninhabited enum constant".into());
                    }
                    crate::enum_layout::EnumEncoding::Single { variant } => variant,
                    crate::enum_layout::EnumEncoding::Direct => {
                        let tag = description.tag.ok_or("direct enum constant lacks tag")?;
                        let tag_size = self
                            .tcx
                            .layout_of(TypingEnv::fully_monomorphized().as_query_input(tag.ty))
                            .map_err(|_| "enum tag lacks layout".to_string())?
                            .size
                            .bytes();
                        let tag_bits = extract_bits(bits, offset + tag.offset, tag_size)?;
                        let mask = width_mask(tag_size)?;
                        description
                            .discriminants
                            .iter()
                            .position(|value| (*value & mask) == tag_bits)
                            .ok_or("enum constant has invalid direct tag")?
                            as u32
                    }
                    crate::enum_layout::EnumEncoding::Niche {
                        untagged_variant,
                        niche_variants,
                        niche_start,
                    } => {
                        let tag = description.tag.ok_or("niche enum constant lacks tag")?;
                        let tag_size = self
                            .tcx
                            .layout_of(TypingEnv::fully_monomorphized().as_query_input(tag.ty))
                            .map_err(|_| "enum tag lacks layout".to_string())?
                            .size
                            .bytes();
                        let tag_bits = extract_bits(bits, offset + tag.offset, tag_size)?;
                        let mask = width_mask(tag_size)?;
                        let relative = tag_bits.wrapping_sub(niche_start) & mask;
                        if relative <= u128::from(*niche_variants.end() - *niche_variants.start()) {
                            *niche_variants.start() + relative as u32
                        } else {
                            untagged_variant
                        }
                    }
                };
                let variant_idx = VariantIdx::from_u32(active);
                let inhabited = def
                    .variant(variant_idx)
                    .inhabited_predicate(self.tcx, *def)
                    .instantiate(self.tcx, concrete_args)
                    .apply_ignore_module(self.tcx, TypingEnv::fully_monomorphized());
                if !inhabited {
                    return Err("uninhabited enum constant variant".into());
                }
                let cx = LayoutCx::new(self.tcx, TypingEnv::fully_monomorphized());
                let variant_layout = layout.for_variant(&cx, variant_idx);
                let variant = def.variant(variant_idx);
                let mut values = Vec::with_capacity(variant.fields.len());
                for (index, field) in variant.fields.iter().enumerate() {
                    let field_native = field.ty(self.tcx, native_args);
                    let field_concrete = self.tcx.normalize_erasing_regions(
                        TypingEnv::fully_monomorphized(),
                        field.ty(self.tcx, concrete_args),
                    );
                    let field_offset = variant_layout.fields.offset(index).bytes();
                    values.push(self.decode_scalar_constant(
                        field_native,
                        field_concrete,
                        bits,
                        offset + field_offset,
                    )?);
                }
                Ok(self.graph.add_node(
                    Opcode::MakeVariant,
                    NodeId::NONE,
                    &values,
                    active,
                    ValueType::Rust(ty),
                ))
            }
            _ => Err("non-scalar constant outside definition R subset".into()),
        }
    }
}

fn width_mask(size: u64) -> Result<u128, String> {
    match size {
        0 => Ok(0),
        1..=15 => Ok((1u128 << (size * 8)) - 1),
        16 => Ok(u128::MAX),
        _ => Err("constant slice exceeds 128 bits".into()),
    }
}

fn extract_bits(bits: u128, offset: u64, size: u64) -> Result<u128, String> {
    if size == 0 {
        return Ok(0);
    }
    if size > 16 || offset.checked_add(size).is_none_or(|end| end > 16) {
        return Err("constant slice exceeds 128 bits".into());
    }
    let mask = width_mask(size)?;
    Ok((bits >> (offset * 8)) & mask)
}

#[cfg(test)]
mod tests {
    use super::super::{Eligibility, convert_definition, instance_eligibility, specialize};
    use kfrc_son::{
        Opcode, build_graph, lower_layout, optimize_specialized_graph, optimize_specialized_seams,
        verify_graph,
    };
    use rustc_middle::mir::mono::MonoItem;
    use rustc_middle::ty::{InstanceKind, TyCtxt};
    use std::path::PathBuf;
    use std::process::Command;

    struct AggregateConstantCheck {
        checked_refcell_vec: bool,
        checked_refcell_opt: bool,
        checked_generic_agg: bool,
        checked_generic_ptr_fallback: bool,
        checked_mono_addr_aggregates: usize,
        checked_write_all: bool,
    }

    impl rustc_driver::Callbacks for AggregateConstantCheck {
        fn after_analysis<'tcx>(
            &mut self,
            _compiler: &rustc_interface::interface::Compiler,
            tcx: TyCtxt<'tcx>,
        ) -> rustc_driver::Compilation {
            let partition = tcx.collect_and_partition_mono_items(());
            for cgu in partition.codegen_units {
                for (item, _) in cgu.items_in_deterministic_order(tcx) {
                    let MonoItem::Fn(instance) = item else {
                        continue;
                    };
                    let name = rustc_middle::ty::print::with_no_trimmed_paths!(format!(
                        "{instance}"
                    ));
                    if name.contains("RefCell::<") && name.ends_with(">::new") {
                        let InstanceKind::Item(def_id) = instance.def else {
                            panic!("expected item for {name}");
                        };
                        let Eligibility::Eligible(definition) =
                            convert_definition(tcx, def_id).expect("convert RefCell::new")
                        else {
                            panic!("RefCell::new should stay eligible for R specialization");
                        };
                        assert!(matches!(
                            instance_eligibility(tcx, &definition, instance),
                            Eligibility::Eligible(())
                        ));
                        let mut spec =
                            specialize(tcx, &definition, instance).expect("specialize RefCell::new");
                        verify_graph(&mut spec.graph).expect("verify specialized RefCell::new");
                        optimize_specialized_seams(
                            &mut spec.graph,
                            &spec.dirty_nodes,
                            &spec.local_slots,
                        )
                        .expect("optimize specialized RefCell::new");
                        lower_layout(&mut spec.graph).expect("lower RefCell::new");
                        verify_graph(&mut spec.graph).expect("verify lowered RefCell::new");
                        if name.contains("Vec<u8>") {
                            self.checked_refcell_vec = true;
                        }
                        if name.contains("Option<DropToken>") {
                            self.checked_refcell_opt = true;
                        }
                    } else if name.starts_with("generic_scalar_aggregates::<") {
                        let InstanceKind::Item(def_id) = instance.def else {
                            panic!("expected item for {name}");
                        };
                        let definition = match convert_definition(tcx, def_id)
                            .expect("convert generic_scalar_aggregates")
                        {
                            Eligibility::Eligible(definition) => definition,
                            Eligibility::NotEligible(reason) => {
                                panic!("generic_scalar_aggregates should be eligible for R: {reason}")
                            }
                        };
                        let mut spec = specialize(tcx, &definition, instance)
                            .expect("specialize generic_scalar_aggregates");
                        verify_graph(&mut spec.graph)
                            .expect("verify specialized generic_scalar_aggregates");
                        lower_layout(&mut spec.graph).expect("lower generic_scalar_aggregates");
                        verify_graph(&mut spec.graph)
                            .expect("verify lowered generic_scalar_aggregates");
                        self.checked_generic_agg = true;
                    } else if name.starts_with("generic_with_ptr_const::<") {
                        let InstanceKind::Item(def_id) = instance.def else {
                            panic!("expected item for {name}");
                        };
                        let eligibility = convert_definition(tcx, def_id)
                            .expect("convert_definition should not hard-error");
                        assert!(
                            matches!(eligibility, Eligibility::NotEligible(_)),
                            "pointer constant in generic definition must fall back to mono Body"
                        );
                        let body = crate::convert::convert_instance(tcx, instance)
                            .expect("mono convert generic_with_ptr_const");
                        let mut graph = build_graph(&body).expect("build generic_with_ptr_const");
                        verify_graph(&mut graph).expect("verify generic_with_ptr_const");
                        optimize_specialized_graph(&mut graph)
                            .expect("optimize generic_with_ptr_const");
                        lower_layout(&mut graph).expect("lower generic_with_ptr_const");
                        verify_graph(&mut graph).expect("verify lowered generic_with_ptr_const");
                        self.checked_generic_ptr_fallback = true;
                    } else if matches!(
                        name.as_str(),
                        "mono_opt_ptr" | "mono_tuple_ptr" | "mono_nonnull_wrap" | "mono_mu_ptr"
                    ) || (name.contains("LocalWriter as") && name.ends_with(">::write_all"))
                    {
                        let body = crate::convert::convert_instance(tcx, instance)
                            .unwrap_or_else(|e| panic!("mono convert {name}: {e}"));
                        let mut graph = build_graph(&body)
                            .unwrap_or_else(|e| panic!("build {name}: {e}"));
                        verify_graph(&mut graph)
                            .unwrap_or_else(|e| panic!("verify {name}: {e}"));
                        assert!(
                            graph.ids().any(|id| graph.op(id) == Opcode::SymbolAddress),
                            "{name} should retain pointer provenance via SymbolAddress"
                        );
                        optimize_specialized_graph(&mut graph)
                            .unwrap_or_else(|e| panic!("optimize {name}: {e}"));
                        lower_layout(&mut graph)
                            .unwrap_or_else(|e| panic!("lower {name}: {e}"));
                        verify_graph(&mut graph)
                            .unwrap_or_else(|e| panic!("verify lowered {name}: {e}"));
                        if name.ends_with(">::write_all") {
                            self.checked_write_all = true;
                        } else {
                            self.checked_mono_addr_aggregates += 1;
                        }
                    }
                }
            }
            rustc_driver::Compilation::Stop
        }
    }

    fn rustc_sysroot() -> PathBuf {
        let output = Command::new("rustc")
            .args(["+1.94.1", "--print", "sysroot"])
            .output()
            .expect("query rustc +1.94.1 sysroot");
        assert!(output.status.success(), "rustc --print sysroot failed");
        PathBuf::from(String::from_utf8(output.stdout).unwrap().trim())
    }

    #[test]
    fn decodes_refcell_new_and_address_encoded_aggregates_from_real_mir() {
        let source = r#"
            use std::cell::{Cell, RefCell};
            use std::cmp::Ordering;
            use std::convert::Infallible;
            use std::io::{self, Write};
            use std::marker::PhantomData;
            use std::mem::MaybeUninit;
            use std::ptr::NonNull;

            pub struct DropToken(pub u64);
            impl Drop for DropToken {
                fn drop(&mut self) {}
            }

            #[derive(Copy, Clone)]
            pub enum SingleZst {
                Only,
                Never(Infallible),
            }

            #[derive(Copy, Clone)]
            pub struct PtrWrap {
                pub marker: PhantomData<u32>,
                pub ptr: NonNull<u8>,
            }

            static BYTES: [u8; 4] = [11, 22, 33, 44];
            static VAL: i64 = 99;

            const C_CELL: Cell<isize> = Cell::new(0);
            const C_ORD: Ordering = Ordering::Less;
            const C_OPT_BOOL: Option<bool> = Some(true);
            const C_OPT_BOOL_NONE: Option<bool> = None;
            const C_TUPLE_ZST: (u32, (), PhantomData<u64>) = (77, (), PhantomData);
            const C_EMPTY: [u32; 0] = [];
            const C_ZST_ARR: [(); 5] = [(); 5];
            const C_SINGLE_ZST: SingleZst = SingleZst::Only;
            const C_DANGLING: NonNull<u32> = NonNull::dangling();

            const C_OPT_PTR: Option<&'static u8> = Some(&BYTES[2]);
            const C_TUPLE_PTR: (&'static i64,) = (&VAL,);
            const C_PTR_WRAP: PtrWrap = PtrWrap { marker: PhantomData, ptr: NonNull::from_ref(&BYTES[1]) };
            const C_MU_PTR: MaybeUninit<&'static u8> = MaybeUninit::new(&BYTES[3]);

            #[inline(never)]
            pub fn generic_scalar_aggregates<T>(
                x: T,
            ) -> (T, Cell<isize>, Ordering, Option<bool>, Option<bool>, (u32, (), PhantomData<u64>), [u32; 0], [(); 5], SingleZst, NonNull<u32>) {
                (x, C_CELL, C_ORD, C_OPT_BOOL, C_OPT_BOOL_NONE, C_TUPLE_ZST, C_EMPTY, C_ZST_ARR, C_SINGLE_ZST, C_DANGLING)
            }

            #[inline(never)]
            pub fn generic_with_ptr_const<T>(x: T) -> (T, Option<&'static u8>) {
                (x, C_OPT_PTR)
            }

            pub fn make_refcells() -> (RefCell<Vec<u8>>, RefCell<Option<DropToken>>) {
                let _ = generic_scalar_aggregates(1u32);
                let _ = generic_with_ptr_const(2u32);
                (RefCell::new(Vec::new()), RefCell::new(None))
            }

            pub struct LocalWriter;
            impl Write for LocalWriter {
                fn write(&mut self, _buf: &[u8]) -> io::Result<usize> { Ok(0) }
                fn flush(&mut self) -> io::Result<()> { Ok(()) }
            }

            pub fn mono_opt_ptr() -> Option<&'static u8> { C_OPT_PTR }
            pub fn mono_tuple_ptr() -> (&'static i64,) { C_TUPLE_PTR }
            pub fn mono_nonnull_wrap() -> PtrWrap { C_PTR_WRAP }
            pub fn mono_mu_ptr() -> MaybeUninit<&'static u8> { C_MU_PTR }
            pub fn use_write_all(buf: &[u8]) -> io::Result<()> { LocalWriter.write_all(buf) }
        "#;
        let dir = std::env::temp_dir().join(format!(
            "kfrc-u3-const-test-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join("u3_fixture.rs");
        std::fs::write(&path, source).expect("write fixture");
        let sysroot = rustc_sysroot();
        let args = vec![
            "rustc".to_owned(),
            "--crate-type=lib".to_owned(),
            "--crate-name=u3_fixture".to_owned(),
            "--edition=2021".to_owned(),
            "-Cpanic=abort".to_owned(),
            "-Zmir-opt-level=0".to_owned(),
            "--sysroot".to_owned(),
            sysroot.to_string_lossy().into_owned(),
            "--out-dir".to_owned(),
            dir.to_string_lossy().into_owned(),
            path.to_string_lossy().into_owned(),
        ];
        let mut callbacks = AggregateConstantCheck {
            checked_refcell_vec: false,
            checked_refcell_opt: false,
            checked_generic_agg: false,
            checked_generic_ptr_fallback: false,
            checked_mono_addr_aggregates: 0,
            checked_write_all: false,
        };
        rustc_driver::run_compiler(&args, &mut callbacks);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(callbacks.checked_refcell_vec, "missed RefCell<Vec<u8>>::new");
        assert!(
            callbacks.checked_refcell_opt,
            "missed RefCell<Option<DropToken>>::new"
        );
        assert!(
            callbacks.checked_generic_agg,
            "missed generic_scalar_aggregates"
        );
        assert!(
            callbacks.checked_generic_ptr_fallback,
            "missed generic_with_ptr_const fallback"
        );
        assert_eq!(
            callbacks.checked_mono_addr_aggregates, 4,
            "missed monomorphic address-encoded aggregate tests"
        );
        assert!(callbacks.checked_write_all, "missed <Stderr as Write>::write_all");
    }
}
