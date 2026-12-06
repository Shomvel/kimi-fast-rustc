use super::*;
use crate::{InterpretError, Interpreter, verify_graph};
use kfrc_body::{FunctionAbi, IntegerWidth, PassMode, RecordedTypes, SizeAlign, TyId};

struct Fixture {
    graph: FunctionGraph,
    word: TyId,
    ret: TyId,
    boolean: TyId,
    input: NodeId,
    control: NodeId,
    effect: NodeId,
}

impl Fixture {
    fn new_int(width: IntegerWidth, signed: bool) -> Self {
        let mut types = RecordedTypes::new();
        let bytes = u64::from(width.bits(64) / 8);
        let word = types.intern(
            TypeShape::Int { width, signed },
            Some(SizeAlign {
                size: bytes,
                align: bytes,
            }),
        );
        Self::with_types(types, word, word)
    }

    fn new_char() -> Self {
        let mut types = RecordedTypes::new();
        let ch = types.intern(TypeShape::Char, Some(SizeAlign { size: 4, align: 4 }));
        let ret = types.intern(
            TypeShape::Int {
                width: IntegerWidth::W32,
                signed: false,
            },
            Some(SizeAlign { size: 4, align: 4 }),
        );
        Self::with_types(types, ch, ret)
    }

    fn with_types(mut types: RecordedTypes, word: TyId, ret: TyId) -> Self {
        let boolean = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
        let mut graph = FunctionGraph::new(
            "bitmask",
            FunctionAbi {
                args: vec![PassMode::Direct],
                ret: PassMode::Direct,
                c_variadic: false,
            },
            types,
        );
        graph.level = GraphLevel::Layout;
        let start = graph.add_node(
            Opcode::Start,
            NodeId::NONE,
            &[],
            0,
            ValueType::Tuple(vec![
                ValueType::Control,
                ValueType::Effect,
                ValueType::Rust(word),
            ]),
        );
        graph.start = start;
        let control = graph.add_node(
            Opcode::Projection,
            NodeId::NONE,
            &[start],
            0,
            ValueType::Control,
        );
        let effect = graph.add_node(
            Opcode::Projection,
            NodeId::NONE,
            &[start],
            1,
            ValueType::Effect,
        );
        let input = graph.add_node(
            Opcode::Projection,
            NodeId::NONE,
            &[start],
            2,
            ValueType::Rust(word),
        );
        Self {
            graph,
            word,
            ret,
            boolean,
            input,
            control,
            effect,
        }
    }

    fn eq(&mut self, value: NodeId, constant: u64, ne: bool) -> NodeId {
        let ty = self.graph.rust_type(value).unwrap();
        let c = self.graph.add_constant(u128::from(constant), ty);
        self.graph.add_node(
            Opcode::Compare,
            NodeId::NONE,
            &[value, c],
            if ne { P::NotEqual } else { P::Equal } as u32,
            ValueType::Rust(self.boolean),
        )
    }

    fn interval(&mut self, value: NodeId, low: u64, span: u64) -> NodeId {
        let ty = self.graph.rust_type(value).unwrap();
        let low = self.graph.add_constant(u128::from(low), ty);
        let off = self.graph.add_node(
            Opcode::Sub,
            NodeId::NONE,
            &[value, low],
            0,
            ValueType::Rust(ty),
        );
        let span = self.graph.add_constant(u128::from(span), ty);
        self.graph.add_node(
            Opcode::Compare,
            NodeId::NONE,
            &[off, span],
            P::UnsignedLessEqual as u32,
            ValueType::Rust(self.boolean),
        )
    }

    fn branch(&mut self, control: NodeId, condition: NodeId) -> [NodeId; 2] {
        let br = self.graph.add_node(
            Opcode::If,
            control,
            &[condition],
            0,
            ValueType::Tuple(vec![ValueType::Control; 2]),
        );
        [0, 1].map(|side| {
            self.graph.add_node(
                Opcode::Projection,
                NodeId::NONE,
                &[br],
                side,
                ValueType::Control,
            )
        })
    }

    fn jump(&mut self, control: NodeId) -> NodeId {
        self.graph
            .add_node(Opcode::Jump, control, &[], 0, ValueType::Control)
    }

    fn ret_const(&mut self, control: NodeId, val: u64) {
        let c = self.graph.add_constant(u128::from(val), self.ret);
        self.graph.add_node(
            Opcode::Return,
            control,
            &[self.effect, c],
            0,
            ValueType::Control,
        );
    }

    fn merge_and_return(&mut self, edges: &[NodeId], values: &[u64]) {
        let jumps: Vec<_> = edges.iter().map(|&c| self.jump(c)).collect();
        let region =
            self.graph
                .add_node(Opcode::Region, NodeId::NONE, &jumps, 0, ValueType::Control);
        let mut phi_inputs = vec![region];
        for &v in values {
            phi_inputs.push(self.graph.add_constant(u128::from(v), self.ret));
        }
        let phi = self.graph.add_node(
            Opcode::Phi,
            NodeId::NONE,
            &phi_inputs,
            0,
            ValueType::Rust(self.ret),
        );
        self.graph.add_node(
            Opcode::Return,
            region,
            &[self.effect, phi],
            0,
            ValueType::Control,
        );
    }
}

fn check_differential(
    mut graph: FunctionGraph,
    expected_folds: usize,
    expected_ifs: usize,
    inputs: impl IntoIterator<Item = u64>,
) {
    verify_graph(&mut graph).unwrap();
    let original = graph.clone();
    assert_eq!(super::run(&mut graph), expected_folds, "{}", graph.dump());
    crate::transforms::control::simplify::run(&mut graph).unwrap();
    verify_graph(&mut graph).unwrap();
    assert_eq!(
        graph.ids().filter(|&n| graph.op(n) == Opcode::If).count(),
        expected_ifs,
        "{}",
        graph.dump()
    );
    for input in inputs {
        let before =
            Interpreter::new(&original).run(&[input], &mut |_: &str, _: &[u64]| unreachable!());
        let after =
            Interpreter::new(&graph).run(&[input], &mut |_: &str, _: &[u64]| unreachable!());
        assert_eq!(after, before, "input={input:#x}\n{}", graph.dump());
    }
}

#[test]
fn u8_bitmask_folds_disjoint_3_and_4_case_chains_exhaustively() {
    for cases in [
        vec![1u64, 2, 7],
        vec![6, 8, 9, 14],
        vec![48, 60, 90, 111], // span = 63 (exact u64 window boundary)
    ] {
        for ne in [false, true] {
            let mut f = Fixture::new_int(IntegerWidth::W8, false);
            let mut ctl = f.control;
            let mut hits = Vec::new();
            for &c in &cases {
                let cond = f.eq(f.input, c, ne);
                let edges = f.branch(ctl, cond);
                let hit = usize::from(ne);
                hits.push(edges[hit]);
                ctl = edges[1 - hit];
            }
            let vals = vec![1; hits.len()];
            f.merge_and_return(&hits, &vals);
            f.ret_const(ctl, 0);
            check_differential(f.graph, 1, 1, 0..=255);
        }
    }
}

#[test]
fn span_of_64_is_rejected_without_modification() {
    let mut f = Fixture::new_int(IntegerWidth::W8, false);
    let mut ctl = f.control;
    let mut hits = Vec::new();
    for c in [10u64, 30, 74] {
        // 74 - 10 = 64 -> exceeds 64-bit window
        let cond = f.eq(f.input, c, false);
        let edges = f.branch(ctl, cond);
        hits.push(edges[0]);
        ctl = edges[1];
    }
    f.merge_and_return(&hits, &[1, 1, 1]);
    f.ret_const(ctl, 0);
    check_differential(f.graph, 0, 3, 0..=255);
}

#[test]
fn skips_disjoint_intermediate_case_and_preserves_its_outcome() {
    // Chain: 0->R1, 2->R1, 7->R2, 9->R1, 14->R1, default->R0
    let mut f = Fixture::new_int(IntegerWidth::W8, false);
    let mut ctl = f.control;
    let mut r1 = Vec::new();
    let mut r2 = None;
    for (c, is_r2) in [(0, false), (2, false), (7, true), (9, false), (14, false)] {
        let cond = f.eq(f.input, c, false);
        let edges = f.branch(ctl, cond);
        if is_r2 {
            r2 = Some(edges[0]);
        } else {
            r1.push(edges[0]);
        }
        ctl = edges[1];
    }
    f.merge_and_return(&r1, &[1, 1, 1, 1]);
    f.ret_const(r2.unwrap(), 2);
    f.ret_const(ctl, 0);
    // 4 branches to R1 fold into 1, leaving 2 Ifs total (R1 mask + case 7).
    check_differential(f.graph, 1, 2, 0..=255);
}

#[test]
fn does_not_reorder_across_overlapping_intermediate_interval() {
    // Chain: 1->R1, 2->R1, [5..=10]->R2, 7->R1, 12->R1, default->R0
    // 7 overlaps [5..=10], so 7 MUST still hit R2, NOT R1!
    let mut f = Fixture::new_int(IntegerWidth::W8, false);
    let c1 = f.eq(f.input, 1, false);
    let e1 = f.branch(f.control, c1);
    let c2 = f.eq(f.input, 2, false);
    let e2 = f.branch(e1[1], c2);
    let cmid = f.interval(f.input, 5, 5); // [5..=10]
    let emid = f.branch(e2[1], cmid);
    let c7 = f.eq(f.input, 7, false);
    let e7 = f.branch(emid[1], c7);
    let c12 = f.eq(f.input, 12, false);
    let e12 = f.branch(e7[1], c12);
    f.merge_and_return(&[e1[0], e2[0], e7[0], e12[0]], &[1, 1, 1, 1]);
    f.ret_const(emid[0], 2);
    f.ret_const(e12[1], 0);
    // {1, 2, 12} can fold into 1 (all disjoint from [5..=10]), leaving [5..=10] and 7 = 3 Ifs.
    check_differential(f.graph, 1, 3, 0..=255);
}

#[test]
fn contiguous_equality_plus_interval_folds_without_shift() {
    // v == 45 || (v - 46) <= 9  ==>  (v - 45) <= 10 (no ShiftRightLogical!)
    let mut f = Fixture::new_int(IntegerWidth::W8, false);
    let c1 = f.eq(f.input, 45, false);
    let e1 = f.branch(f.control, c1);
    let c2 = f.interval(f.input, 46, 9);
    let e2 = f.branch(e1[1], c2);
    f.merge_and_return(&[e1[0], e2[0]], &[1, 1]);
    f.ret_const(e2[1], 0);
    verify_graph(&mut f.graph).unwrap();
    let original = f.graph.clone();
    assert_eq!(super::run(&mut f.graph), 1);
    crate::transforms::control::simplify::run(&mut f.graph).unwrap();
    verify_graph(&mut f.graph).unwrap();
    assert!(!f.graph.ids().any(|n| f.graph.op(n) == Opcode::ShiftRightLogical));
    for v in 0..=255 {
        let old = Interpreter::new(&original).run(&[v], &mut |_: &str, _: &[u64]| unreachable!());
        let new = Interpreter::new(&f.graph).run(&[v], &mut |_: &str, _: &[u64]| unreachable!());
        assert_eq!(new, old, "v={v}");
    }
}

#[test]
fn signed_i8_crossing_zero_and_u64_high_bits_are_exact() {
    // Signed i8: {-10, -1, 0, 5, 12}
    let mut f = Fixture::new_int(IntegerWidth::W8, true);
    let mut ctl = f.control;
    let mut hits = Vec::new();
    for raw in [(-10i8) as u8, (-1i8) as u8, 0, 5, 12] {
        let cond = f.eq(f.input, u64::from(raw), false);
        let edges = f.branch(ctl, cond);
        hits.push(edges[0]);
        ctl = edges[1];
    }
    f.merge_and_return(&hits, &[1; 5]);
    f.ret_const(ctl, 0);
    check_differential(f.graph, 1, 1, 0..=255);

    // u64 must stay 64-bit so high bits never alias low values!
    let mut g = Fixture::new_int(IntegerWidth::W64, false);
    let mut ctl = g.control;
    let mut hits = Vec::new();
    for c in [1u64, 2, 7] {
        let cond = g.eq(g.input, c, false);
        let edges = g.branch(ctl, cond);
        hits.push(edges[0]);
        ctl = edges[1];
    }
    g.merge_and_return(&hits, &[1, 1, 1]);
    g.ret_const(ctl, 0);
    check_differential(
        g.graph,
        1,
        1,
        [
            0,
            1,
            2,
            3,
            7,
            8,
            64,
            65,
            1u64 << 32,
            (1u64 << 32) | 1,
            (1u64 << 32) | 7,
            u64::MAX,
        ],
    );
}

#[test]
fn char_whitespace_bitmask_and_poison_observation_are_preserved() {
    let mut f = Fixture::new_char();
    let mut ctl = f.control;
    let mut hits = Vec::new();
    for ch in [' ', '\t', '\n', '\x0c', '\r'] {
        let cond = f.eq(f.input, u64::from(ch as u32), false);
        let edges = f.branch(ctl, cond);
        hits.push(edges[0]);
        ctl = edges[1];
    }
    f.merge_and_return(&hits, &[1; 5]);
    f.ret_const(ctl, 0);
    let mut inputs: Vec<u64> = (0..=127).collect();
    inputs.extend([0x00A0, 0xD7FF, 0xE000, 0x10FFFF, u64::from(u32::MAX)]);
    check_differential(f.graph, 1, 1, inputs);

    // Poison input must still be observed at the branch.
    let mut p = Fixture::new_char();
    let poison = p
        .graph
        .add_node(Opcode::Undefined, NodeId::NONE, &[], 0, ValueType::Rust(p.word));
    let mut ctl = p.control;
    let mut hits = Vec::new();
    for ch in [' ', '\t', '\n'] {
        let cond = p.eq(poison, u64::from(ch as u32), false);
        let edges = p.branch(ctl, cond);
        hits.push(edges[0]);
        ctl = edges[1];
    }
    p.merge_and_return(&hits, &[1, 1, 1]);
    p.ret_const(ctl, 0);
    verify_graph(&mut p.graph).unwrap();
    let before = p.graph.clone();
    assert_eq!(super::run(&mut p.graph), 1);
    crate::transforms::control::simplify::run(&mut p.graph).unwrap();
    verify_graph(&mut p.graph).unwrap();
    let old = Interpreter::new(&before).run(&[0], &mut |_: &str, _: &[u64]| unreachable!());
    let new = Interpreter::new(&p.graph).run(&[0], &mut |_: &str, _: &[u64]| unreachable!());
    assert!(matches!(old, Err(InterpretError::PoisonObserved(_))));
    assert!(matches!(new, Err(InterpretError::PoisonObserved(_))));
}

#[test]
fn different_merge_phi_values_prevent_bitmask_folding() {
    let mut f = Fixture::new_int(IntegerWidth::W8, false);
    let mut ctl = f.control;
    let mut hits = Vec::new();
    for c in [1u64, 2, 7] {
        let cond = f.eq(f.input, c, false);
        let edges = f.branch(ctl, cond);
        hits.push(edges[0]);
        ctl = edges[1];
    }
    f.merge_and_return(&hits, &[1, 2, 3]);
    f.ret_const(ctl, 0);
    check_differential(f.graph, 0, 3, 0..=255);
}
