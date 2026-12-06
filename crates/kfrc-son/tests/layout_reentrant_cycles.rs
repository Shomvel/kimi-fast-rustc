//! Regression tests for U4: loop-carried composite Phis whose backedge reaches
//! a `TransmuteValue` or `LoadValue` re-entrantly during `lower_layout`.
//!
//! Without guarding against re-entrant lowering, the outer `lower_transmute` or
//! `lower_load_value` emitted a second store/load chain on the same control
//! predecessor, forking control and making the duplicate chain unreachable in
//! `Schedule::new`.
use kfrc_body::*;
use kfrc_son::schedule::Schedule;
use kfrc_son::*;

fn make_nonnull_wrapper(types: &mut RecordedTypes) -> (TyId, TyId, TyId, TyId, TyId) {
    let usize_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::Pointer,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    let raw_const = types.intern(
        TypeShape::RawPointer {
            pointee: usize_ty,
            mutability: Mutability::Not,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let raw_mut = types.intern(
        TypeShape::RawPointer {
            pointee: usize_ty,
            mutability: Mutability::Mut,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let wrapper = types.intern(
        TypeShape::Adt {
            name: "NonNullNode".into(),
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    types.record_aggregate(
        wrapper,
        AggregateLayout {
            fields: vec![FieldLayout {
                ty: raw_const,
                offset: 0,
            }],
            variants: vec![],
        },
    );
    (usize_ty, bool_ty, raw_const, raw_mut, wrapper)
}

#[test]
fn loop_carried_transmute_cycle_lowers_once_and_schedules() {
    let mut types = RecordedTypes::new();
    let (usize_ty, bool_ty, raw_const, raw_mut, wrapper) = make_nonnull_wrapper(&mut types);
    let addr_wrapper = types.intern(
        TypeShape::PlaceAddress { pointee: wrapper },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let abi = FunctionAbi {
        args: vec![PassMode::Direct, PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut graph = FunctionGraph::new("btree_transmute_descent", abi, types);
    graph.level = GraphLevel::Specialized;

    let start = graph.add_node(
        Opcode::Start,
        NodeId::NONE,
        &[],
        0,
        ValueType::Tuple(vec![
            ValueType::Control,
            ValueType::Effect,
            ValueType::Rust(usize_ty),
            ValueType::Rust(wrapper),
        ]),
    );
    graph.start = start;
    let entry_ctl = graph.add_node(
        Opcode::Projection,
        NodeId::NONE,
        &[start],
        0,
        ValueType::Control,
    );
    let entry_eff = graph.add_node(
        Opcode::Projection,
        NodeId::NONE,
        &[start],
        1,
        ValueType::Effect,
    );
    let init_depth = graph.add_node(
        Opcode::Projection,
        NodeId::NONE,
        &[start],
        2,
        ValueType::Rust(usize_ty),
    );
    let init_ptr = graph.add_node(
        Opcode::Projection,
        NodeId::NONE,
        &[start],
        3,
        ValueType::Rust(wrapper),
    );

    let entry_jump = graph.add_node(Opcode::Jump, entry_ctl, &[], 0, ValueType::Control);
    let header = graph.add_growable_node(Opcode::Region, NodeId::NONE, 2, 0, ValueType::Control);
    let depth_phi =
        graph.add_growable_node(Opcode::Phi, NodeId::NONE, 3, 0, ValueType::Rust(usize_ty));
    let ptr_phi =
        graph.add_growable_node(Opcode::Phi, NodeId::NONE, 3, 0, ValueType::Rust(wrapper));
    let eff_phi = graph.add_growable_node(Opcode::Phi, NodeId::NONE, 3, 0, ValueType::Effect);

    let zero = graph.add_constant(0, usize_ty);
    let one = graph.add_constant(1, usize_ty);
    let is_leaf = graph.add_node(
        Opcode::Compare,
        NodeId::NONE,
        &[depth_phi, zero],
        ComparePredicate::Equal as u32,
        ValueType::Rust(bool_ty),
    );
    let branch = graph.add_node(
        Opcode::If,
        header,
        &[is_leaf],
        0,
        ValueType::Tuple(vec![ValueType::Control, ValueType::Control]),
    );
    let leaf_ctl = graph.add_node(
        Opcode::Projection,
        NodeId::NONE,
        &[branch],
        0,
        ValueType::Control,
    );
    let internal_ctl = graph.add_node(
        Opcode::Projection,
        NodeId::NONE,
        &[branch],
        1,
        ValueType::Control,
    );

    // Loop body: TransmuteValue(ptr_phi) -> PointerCast -> LoadValue -> backedge to ptr_phi.
    let transmute = graph.add_node(
        Opcode::TransmuteValue,
        internal_ctl,
        &[eff_phi, ptr_phi],
        0,
        ValueType::Tuple(vec![
            ValueType::Control,
            ValueType::Effect,
            ValueType::Rust(raw_mut),
        ]),
    );
    let transmute_ctl = graph.add_node(
        Opcode::Projection,
        NodeId::NONE,
        &[transmute],
        0,
        ValueType::Control,
    );
    let transmute_eff = graph.add_node(
        Opcode::Projection,
        NodeId::NONE,
        &[transmute],
        1,
        ValueType::Effect,
    );
    let transmute_val = graph.add_node(
        Opcode::Projection,
        NodeId::NONE,
        &[transmute],
        2,
        ValueType::Rust(raw_mut),
    );
    let next_addr = graph.add_node(
        Opcode::PointerCast,
        NodeId::NONE,
        &[transmute_val],
        0,
        ValueType::Rust(addr_wrapper),
    );
    let load = graph.add_node(
        Opcode::LoadValue,
        transmute_ctl,
        &[transmute_eff, next_addr],
        0,
        ValueType::Tuple(vec![
            ValueType::Control,
            ValueType::Effect,
            ValueType::Rust(wrapper),
        ]),
    );
    let load_ctl = graph.add_node(
        Opcode::Projection,
        NodeId::NONE,
        &[load],
        0,
        ValueType::Control,
    );
    let load_eff = graph.add_node(
        Opcode::Projection,
        NodeId::NONE,
        &[load],
        1,
        ValueType::Effect,
    );
    let next_ptr = graph.add_node(
        Opcode::Projection,
        NodeId::NONE,
        &[load],
        2,
        ValueType::Rust(wrapper),
    );
    let next_depth = graph.add_node(
        Opcode::Sub,
        NodeId::NONE,
        &[depth_phi, one],
        0,
        ValueType::Rust(usize_ty),
    );
    let back_jump = graph.add_node(Opcode::Jump, load_ctl, &[], 0, ValueType::Control);

    graph.set_inputs(header, &[entry_jump, back_jump]);
    graph.set_inputs(depth_phi, &[header, init_depth, next_depth]);
    graph.set_inputs(ptr_phi, &[header, init_ptr, next_ptr]);
    graph.set_inputs(eff_phi, &[header, entry_eff, load_eff]);

    let result = graph.add_node(
        Opcode::Field,
        NodeId::NONE,
        &[ptr_phi],
        0,
        ValueType::Rust(raw_const),
    );
    graph.add_node(
        Opcode::Return,
        leaf_ctl,
        &[eff_phi, result],
        0,
        ValueType::Control,
    );

    verify_graph(&mut graph).unwrap_or_else(|e| panic!("S verify failed: {e}\n{}", graph.dump()));
    lower_layout(&mut graph).unwrap_or_else(|e| panic!("lower_layout failed: {e}\n{}", graph.dump()));
    verify_graph(&mut graph).unwrap_or_else(|e| panic!("L verify failed: {e}\n{}", graph.dump()));
    let schedule =
        Schedule::new(&graph).unwrap_or_else(|e| panic!("Schedule::new failed: {e}\n{}", graph.dump()));
    assert!(!schedule.blocks.is_empty());
    // TransmuteValue must not be duplicated into two Stores on internal_ctl.
    let store_count = graph
        .ids()
        .filter(|&id| graph.op(id) == Opcode::Store)
        .count();
    assert!(
        store_count <= 1,
        "expected at most 1 store after lowering transmute, got {store_count}:\n{}",
        graph.dump()
    );
}

#[test]
fn loop_carried_load_cycle_lowers_once_and_schedules() {
    let mut types = RecordedTypes::new();
    let (usize_ty, bool_ty, raw_const, _, wrapper) = make_nonnull_wrapper(&mut types);
    let addr_wrapper = types.intern(
        TypeShape::PlaceAddress { pointee: wrapper },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let abi = FunctionAbi {
        args: vec![PassMode::Direct, PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut graph = FunctionGraph::new("linked_list_load_cycle", abi, types);
    graph.level = GraphLevel::Specialized;

    let start = graph.add_node(
        Opcode::Start,
        NodeId::NONE,
        &[],
        0,
        ValueType::Tuple(vec![
            ValueType::Control,
            ValueType::Effect,
            ValueType::Rust(usize_ty),
            ValueType::Rust(wrapper),
        ]),
    );
    graph.start = start;
    let entry_ctl = graph.add_node(
        Opcode::Projection,
        NodeId::NONE,
        &[start],
        0,
        ValueType::Control,
    );
    let entry_eff = graph.add_node(
        Opcode::Projection,
        NodeId::NONE,
        &[start],
        1,
        ValueType::Effect,
    );
    let init_depth = graph.add_node(
        Opcode::Projection,
        NodeId::NONE,
        &[start],
        2,
        ValueType::Rust(usize_ty),
    );
    let init_ptr = graph.add_node(
        Opcode::Projection,
        NodeId::NONE,
        &[start],
        3,
        ValueType::Rust(wrapper),
    );

    let entry_jump = graph.add_node(Opcode::Jump, entry_ctl, &[], 0, ValueType::Control);
    let header = graph.add_growable_node(Opcode::Region, NodeId::NONE, 2, 0, ValueType::Control);
    let depth_phi =
        graph.add_growable_node(Opcode::Phi, NodeId::NONE, 3, 0, ValueType::Rust(usize_ty));
    let ptr_phi =
        graph.add_growable_node(Opcode::Phi, NodeId::NONE, 3, 0, ValueType::Rust(wrapper));
    let eff_phi = graph.add_growable_node(Opcode::Phi, NodeId::NONE, 3, 0, ValueType::Effect);

    let zero = graph.add_constant(0, usize_ty);
    let one = graph.add_constant(1, usize_ty);
    let done = graph.add_node(
        Opcode::Compare,
        NodeId::NONE,
        &[depth_phi, zero],
        ComparePredicate::Equal as u32,
        ValueType::Rust(bool_ty),
    );
    let branch = graph.add_node(
        Opcode::If,
        header,
        &[done],
        0,
        ValueType::Tuple(vec![ValueType::Control, ValueType::Control]),
    );
    let exit_ctl = graph.add_node(
        Opcode::Projection,
        NodeId::NONE,
        &[branch],
        0,
        ValueType::Control,
    );
    let body_ctl = graph.add_node(
        Opcode::Projection,
        NodeId::NONE,
        &[branch],
        1,
        ValueType::Control,
    );

    // Direct load cycle: LoadValue reads from Field[0](ptr_phi), and its result feeds ptr_phi.
    let raw_ptr = graph.add_node(
        Opcode::Field,
        NodeId::NONE,
        &[ptr_phi],
        0,
        ValueType::Rust(raw_const),
    );
    let next_addr = graph.add_node(
        Opcode::PointerCast,
        NodeId::NONE,
        &[raw_ptr],
        0,
        ValueType::Rust(addr_wrapper),
    );
    let load = graph.add_node(
        Opcode::LoadValue,
        body_ctl,
        &[eff_phi, next_addr],
        0,
        ValueType::Tuple(vec![
            ValueType::Control,
            ValueType::Effect,
            ValueType::Rust(wrapper),
        ]),
    );
    let load_ctl = graph.add_node(
        Opcode::Projection,
        NodeId::NONE,
        &[load],
        0,
        ValueType::Control,
    );
    let load_eff = graph.add_node(
        Opcode::Projection,
        NodeId::NONE,
        &[load],
        1,
        ValueType::Effect,
    );
    let next_ptr = graph.add_node(
        Opcode::Projection,
        NodeId::NONE,
        &[load],
        2,
        ValueType::Rust(wrapper),
    );
    let next_depth = graph.add_node(
        Opcode::Sub,
        NodeId::NONE,
        &[depth_phi, one],
        0,
        ValueType::Rust(usize_ty),
    );
    let back_jump = graph.add_node(Opcode::Jump, load_ctl, &[], 0, ValueType::Control);

    graph.set_inputs(header, &[entry_jump, back_jump]);
    graph.set_inputs(depth_phi, &[header, init_depth, next_depth]);
    graph.set_inputs(ptr_phi, &[header, init_ptr, next_ptr]);
    graph.set_inputs(eff_phi, &[header, entry_eff, load_eff]);

    graph.add_node(
        Opcode::Return,
        exit_ctl,
        &[eff_phi, raw_ptr],
        0,
        ValueType::Control,
    );

    verify_graph(&mut graph).unwrap_or_else(|e| panic!("S verify failed: {e}\n{}", graph.dump()));
    lower_layout(&mut graph).unwrap_or_else(|e| panic!("lower_layout failed: {e}\n{}", graph.dump()));
    verify_graph(&mut graph).unwrap_or_else(|e| panic!("L verify failed: {e}\n{}", graph.dump()));
    let schedule =
        Schedule::new(&graph).unwrap_or_else(|e| panic!("Schedule::new failed: {e}\n{}", graph.dump()));
    assert!(!schedule.blocks.is_empty());
    let load_count = graph
        .ids()
        .filter(|&id| graph.op(id) == Opcode::Load)
        .count();
    // 1 load decodes the incoming composite parameter at entry, and 1 load
    // performs the loop step; re-entrancy must not emit a duplicate loop load.
    assert_eq!(
        load_count, 2,
        "expected 1 entry param load + 1 loop load, got {load_count}:\n{}",
        graph.dump()
    );
}

#[test]
fn verifier_rejects_forked_non_branch_control() {
    let mut types = RecordedTypes::new();
    let u64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let addr_u64 = types.intern(
        TypeShape::PlaceAddress { pointee: u64_ty },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let abi = FunctionAbi {
        args: vec![PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut graph = FunctionGraph::new("forked_control", abi, types);
    graph.level = GraphLevel::Layout;

    let start = graph.add_node(
        Opcode::Start,
        NodeId::NONE,
        &[],
        0,
        ValueType::Tuple(vec![
            ValueType::Control,
            ValueType::Effect,
            ValueType::Rust(u64_ty),
        ]),
    );
    graph.start = start;
    let ctl = graph.add_node(
        Opcode::Projection,
        NodeId::NONE,
        &[start],
        0,
        ValueType::Control,
    );
    let eff = graph.add_node(
        Opcode::Projection,
        NodeId::NONE,
        &[start],
        1,
        ValueType::Effect,
    );
    let val = graph.add_node(
        Opcode::Projection,
        NodeId::NONE,
        &[start],
        2,
        ValueType::Rust(u64_ty),
    );
    graph.stack_slots.push(SizeAlign { size: 8, align: 8 });
    let slot = graph.add_node(
        Opcode::StackSlot,
        NodeId::NONE,
        &[],
        0,
        ValueType::Rust(addr_u64),
    );
    // Two Store nodes sharing the same non-branch control predecessor `ctl`.
    let store_a = graph.add_node(
        Opcode::Store,
        ctl,
        &[eff, slot, val],
        0,
        ValueType::Tuple(vec![ValueType::Control, ValueType::Effect]),
    );
    let ctl_a = graph.add_node(
        Opcode::Projection,
        NodeId::NONE,
        &[store_a],
        0,
        ValueType::Control,
    );
    let eff_a = graph.add_node(
        Opcode::Projection,
        NodeId::NONE,
        &[store_a],
        1,
        ValueType::Effect,
    );
    let _store_b = graph.add_node(
        Opcode::Store,
        ctl,
        &[eff, slot, val],
        0,
        ValueType::Tuple(vec![ValueType::Control, ValueType::Effect]),
    );
    graph.add_node(
        Opcode::Return,
        ctl_a,
        &[eff_a, val],
        0,
        ValueType::Control,
    );

    let err = verify_graph(&mut graph).expect_err("forked control must fail verification");
    assert!(
        matches!(err, VerifyError::TypeMismatch { ref detail, .. } if detail.contains("multiple control successors")),
        "unexpected error: {err:?}"
    );
}
