use super::*;
use crate::ComparePredicate as P;

fn branch_on_root_eq_other(f: &mut Fixture) -> ([NodeId; 2], NodeId) {
    let cond = f.graph.add_node(
        Opcode::Compare,
        NodeId::NONE,
        &[f.root, f.other],
        P::Equal as u32,
        ValueType::Rust(f.boolean),
    );
    let br = f.graph.add_node(
        Opcode::If,
        f.control,
        &[cond],
        0,
        ValueType::Tuple(vec![ValueType::Control; 2]),
    );
    let edges = [0, 1].map(|s| {
        f.graph
            .add_node(Opcode::Projection, NodeId::NONE, &[br], s, ValueType::Control)
    });
    (edges, f.effect)
}

fn store_at(f: &mut Fixture, ctl: NodeId, eff: NodeId, addr: NodeId, val: NodeId) -> (NodeId, NodeId) {
    let st = f.graph.add_node(
        Opcode::StoreValue,
        ctl,
        &[eff, addr, val],
        0,
        ValueType::Tuple(vec![ValueType::Control, ValueType::Effect]),
    );
    let c = f
        .graph
        .add_node(Opcode::Projection, NodeId::NONE, &[st], 0, ValueType::Control);
    let e = f
        .graph
        .add_node(Opcode::Projection, NodeId::NONE, &[st], 1, ValueType::Effect);
    (c, e)
}

fn load_at(
    f: &mut Fixture,
    ctl: NodeId,
    eff: NodeId,
    addr: NodeId,
    ty: TyId,
) -> (NodeId, NodeId, NodeId) {
    let ld = f.graph.add_node(
        Opcode::LoadValue,
        ctl,
        &[eff, addr],
        0,
        ValueType::Tuple(vec![
            ValueType::Control,
            ValueType::Effect,
            ValueType::Rust(ty),
        ]),
    );
    let c = f
        .graph
        .add_node(Opcode::Projection, NodeId::NONE, &[ld], 0, ValueType::Control);
    let e = f
        .graph
        .add_node(Opcode::Projection, NodeId::NONE, &[ld], 1, ValueType::Effect);
    let v = f
        .graph
        .add_node(Opcode::Projection, NodeId::NONE, &[ld], 2, ValueType::Rust(ty));
    (c, e, v)
}

fn merge(f: &mut Fixture, edges: [(NodeId, NodeId); 2]) -> (NodeId, NodeId) {
    let jumps = [edges[0].0, edges[1].0]
        .map(|c| f.graph.add_node(Opcode::Jump, c, &[], 0, ValueType::Control));
    let region =
        f.graph
            .add_node(Opcode::Region, NodeId::NONE, &jumps, 0, ValueType::Control);
    let eff_phi = f.graph.add_node(
        Opcode::Phi,
        NodeId::NONE,
        &[region, edges[0].1, edges[1].1],
        0,
        ValueType::Effect,
    );
    (region, eff_phi)
}

#[test]
fn diamond_store_store_creates_value_phi_and_preserves_both_paths() {
    let mut f = Fixture::new();
    let addr = f.field(f.root, f.pair, 1, f.word);
    let ([t_ctl, f_ctl], base_eff) = branch_on_root_eq_other(&mut f);
    let v1 = f.graph.add_constant(11, f.word);
    let v2 = f.graph.add_constant(22, f.word);
    let t_edge = store_at(&mut f, t_ctl, base_eff, addr, v1);
    let f_edge = store_at(&mut f, f_ctl, base_eff, addr, v2);
    let (region, eff_phi) = merge(&mut f, [t_edge, f_edge]);
    f.control = region;
    f.effect = eff_phi;
    let loaded = f.load(addr, f.word);
    f.ret(loaded);
    let stats = f.check(
        1,
        &[
            Run {
                alias_roots: true,
                ..Run::default()
            },
            Run {
                alias_roots: false,
                ..Run::default()
            },
        ],
    );
    assert_eq!(stats.value_phis_created, 1);
    assert_eq!(stats.effect_phis_crossed, 1);
}

#[test]
fn diamond_load_store_creates_value_phi_and_preserves_both_paths() {
    let mut f = Fixture::new();
    let addr = f.field(f.root, f.pair, 0, f.word);
    // Initial load before branch so the non-writing branch has a valid snapshot.
    let _initial = f.load(addr, f.word);
    let ([t_ctl, f_ctl], base_eff) = branch_on_root_eq_other(&mut f);
    let v_new = f.graph.add_constant(99, f.word);
    let t_edge = store_at(&mut f, t_ctl, base_eff, addr, v_new);
    let f_edge = (f_ctl, base_eff);
    let (region, eff_phi) = merge(&mut f, [t_edge, f_edge]);
    f.control = region;
    f.effect = eff_phi;
    let loaded = f.load(addr, f.word);
    f.ret(loaded);
    let stats = f.check(
        1,
        &[
            Run {
                alias_roots: true,
                ..Run::default()
            },
            Run {
                alias_roots: false,
                ..Run::default()
            },
        ],
    );
    assert_eq!(stats.value_phis_created, 1);
}

#[test]
fn loop_header_backedge_store_is_conservatively_declined() {
    // *p = 0; while *p < 3 { *p = *p + 1; } return *p;
    // Loop-carried Effect Phis keep their header load rather than synthesizing
    // cyclic Value Phis across loop backedges.
    let mut f = Fixture::new();
    let addr = f.field(f.root, f.pair, 0, f.word);
    let zero = f.graph.add_constant(0, f.word);
    let one = f.graph.add_constant(1, f.word);
    let three = f.graph.add_constant(3, f.word);
    f.store(addr, zero);
    let entry_jump = f
        .graph
        .add_node(Opcode::Jump, f.control, &[], 0, ValueType::Control);
    let entry_eff = f.effect;

    let loop_region = f.graph.add_node(
        Opcode::Region,
        NodeId::NONE,
        &[entry_jump, NodeId::NONE],
        0,
        ValueType::Control,
    );
    let loop_eff = f.graph.add_node(
        Opcode::Phi,
        NodeId::NONE,
        &[loop_region, entry_eff, NodeId::NONE],
        0,
        ValueType::Effect,
    );
    let word = f.word;
    let (after_ld_ctl, after_ld_eff, cur_val) = load_at(&mut f, loop_region, loop_eff, addr, word);
    let cmp = f.graph.add_node(
        Opcode::Compare,
        NodeId::NONE,
        &[cur_val, three],
        P::UnsignedLess as u32,
        ValueType::Rust(f.boolean),
    );
    let br = f.graph.add_node(
        Opcode::If,
        after_ld_ctl,
        &[cmp],
        0,
        ValueType::Tuple(vec![ValueType::Control; 2]),
    );
    let body_ctl =
        f.graph
            .add_node(Opcode::Projection, NodeId::NONE, &[br], 0, ValueType::Control);
    let exit_ctl =
        f.graph
            .add_node(Opcode::Projection, NodeId::NONE, &[br], 1, ValueType::Control);
    let next_val = f.graph.add_node(
        Opcode::Add,
        NodeId::NONE,
        &[cur_val, one],
        0,
        ValueType::Rust(f.word),
    );
    let (after_st_ctl, after_st_eff) = store_at(&mut f, body_ctl, after_ld_eff, addr, next_val);
    let back_jump = f
        .graph
        .add_node(Opcode::Jump, after_st_ctl, &[], 0, ValueType::Control);
    f.graph.set_input(loop_region, 1, back_jump);
    f.graph.set_input(loop_eff, 2, after_st_eff);

    f.control = exit_ctl;
    f.effect = after_ld_eff;
    f.ret(cur_val);

    let stats = f.check(0, &[Run::default()]);
    assert_eq!(stats.value_phis_created, 0);
    let exec = execute(&f.graph, &Run::default());
    assert_eq!(exec.result, Ok(SemanticOutcome::Return(Value::Scalar(3))));
    assert_eq!(exec.bytes[0..8], 3u64.to_le_bytes().map(Some));
}

#[test]
fn diamond_poison_is_only_observed_on_the_branch_that_stored_it() {
    let mut f = Fixture::new();
    let addr = f.field(f.root, f.pair, 1, f.word);
    let ([t_ctl, f_ctl], base_eff) = branch_on_root_eq_other(&mut f);
    let poison = f
        .graph
        .add_node(Opcode::Undefined, NodeId::NONE, &[], 0, ValueType::Rust(f.word));
    let good = f.graph.add_constant(42, f.word);
    let t_edge = store_at(&mut f, t_ctl, base_eff, addr, poison);
    let f_edge = store_at(&mut f, f_ctl, base_eff, addr, good);
    let (region, eff_phi) = merge(&mut f, [t_edge, f_edge]);
    f.control = region;
    f.effect = eff_phi;
    let loaded = f.load(addr, f.word);
    f.ret(loaded);
    let stats = f.check(
        1,
        &[
            Run {
                alias_roots: false,
                ..Run::default()
            },
            Run {
                alias_roots: true,
                ..Run::default()
            },
        ],
    );
    assert_eq!(stats.value_phis_created, 1);
    let safe_exec = execute(
        &f.graph,
        &Run {
            alias_roots: false,
            ..Run::default()
        },
    );
    assert_eq!(
        safe_exec.result,
        Ok(SemanticOutcome::Return(Value::Scalar(42)))
    );
}

#[test]
fn aliasing_write_or_require_defined_on_one_branch_rejects_value_phi() {
    // 1) Aliasing write to `other` on one branch.
    let mut f = Fixture::new();
    let addr = f.field(f.root, f.pair, 0, f.word);
    let other_addr = f.field(f.other, f.pair, 0, f.word);
    let ([t_ctl, f_ctl], base_eff) = branch_on_root_eq_other(&mut f);
    let v1 = f.graph.add_constant(11, f.word);
    let v2 = f.graph.add_constant(22, f.word);
    let (t_ctl, t_eff) = store_at(&mut f, t_ctl, base_eff, addr, v1);
    let t_edge = store_at(&mut f, t_ctl, t_eff, other_addr, v2);
    let f_edge = store_at(&mut f, f_ctl, base_eff, addr, v2);
    let (region, eff_phi) = merge(&mut f, [t_edge, f_edge]);
    f.control = region;
    f.effect = eff_phi;
    let loaded = f.load(addr, f.word);
    f.ret(loaded);
    let stats = f.check(
        0,
        &[
            Run {
                alias_roots: true,
                ..Run::default()
            },
            Run {
                alias_roots: false,
                ..Run::default()
            },
        ],
    );
    assert_eq!(stats.value_phis_created, 0);

    // 2) RequireDefined barrier after store on one branch.
    let mut g = Fixture::new();
    let addr = g.field(g.root, g.pair, 0, g.word);
    let ([t_ctl, f_ctl], base_eff) = branch_on_root_eq_other(&mut g);
    let v1 = g.graph.add_constant(11, g.word);
    let v2 = g.graph.add_constant(22, g.word);
    let (t_ctl, t_eff) = store_at(&mut g, t_ctl, base_eff, addr, v1);
    let req = g.graph.add_node(
        Opcode::RequireDefined,
        t_ctl,
        &[t_eff, v1],
        0,
        ValueType::Tuple(vec![ValueType::Control, ValueType::Effect]),
    );
    let t_edge = (
        g.graph
            .add_node(Opcode::Projection, NodeId::NONE, &[req], 0, ValueType::Control),
        g.graph
            .add_node(Opcode::Projection, NodeId::NONE, &[req], 1, ValueType::Effect),
    );
    let f_edge = store_at(&mut g, f_ctl, base_eff, addr, v2);
    let (region, eff_phi) = merge(&mut g, [t_edge, f_edge]);
    g.control = region;
    g.effect = eff_phi;
    let loaded = g.load(addr, g.word);
    g.ret(loaded);
    let stats = g.check(0, &[Run::default()]);
    assert_eq!(stats.value_phis_created, 0);
}
