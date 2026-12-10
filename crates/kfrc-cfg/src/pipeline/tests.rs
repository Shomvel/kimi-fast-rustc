use super::*;
use crate::alias::AliasDomain;
use crate::ir::{CalleeDecl, CallingConv, InstRec, Terminator};
use kfrc_body::{FunctionAbi, IntegerWidth, PassMode, RecordedTypes, SizeAlign, TypeShape};

#[test]
fn wrapper_specialization_needs_a_common_constant_position_in_reachable_calls() {
    fn caller(symbol: &str, reachable: bool) -> Function {
        let mut types = RecordedTypes::new();
        let ty = types.intern(
            TypeShape::Int {
                width: IntegerWidth::W64,
                signed: false,
            },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let abi = FunctionAbi {
            args: vec![PassMode::Direct; 2],
            ret: PassMode::Direct,
            c_variadic: false,
        };
        let mut f = Function::new(symbol, abi.clone(), ty, types);
        let x = f.add_param(ty, ValueFact::Unknown, 0);
        f.add_param(ty, ValueFact::Unknown, 1);
        let b = f.new_block();
        let [a, z] = [42, 120].map(|n| {
            let ci = f.add_const(ConstData::Scalar(u128::from(n)));
            f.append_inst(
                b,
                InstRec::new(Opcode::Const, AliasDomain::NONE, ci.0, 0, 0),
                ty,
                ValueFact::Const(n),
            )
        });
        let edges = if reachable {
            vec![
                ("shared", x, a),
                ("shared", x, z),
                ("mixed", x, a),
                ("mixed", a, x),
            ]
        } else {
            vec![("shared", x, x)]
        };
        for (target, lhs, rhs) in edges {
            let id = f.callees.len() as u32;
            f.callees.push(CalleeDecl {
                symbol: target.into(),
                abi: abi.clone(),
                calling_conv: CallingConv::SysV,
                atomic_kind: None,
            });
            let (args, len) = f.push_extra(&[lhs.0, rhs.0]);
            f.append_inst(
                b,
                InstRec::new(Opcode::Call, AliasDomain::NONE, id, args, len),
                ty,
                ValueFact::Unknown,
            );
        }
        f.blocks[b.index()].term = Terminator::Return(Some(x));
        f
    }

    let mut irs = HashMap::default();
    for (name, live) in [("entry", true), ("unreachable", false)] {
        irs.insert(name.into(), caller(name, live));
    }
    let graph = compute_call_graph_info(
        &irs,
        &HashSet::default(),
        &HashSet::default(),
        &BTreeSet::from(["entry".into()]),
    );
    assert_eq!(graph.incoming["shared"].sites, 2);
    assert_eq!(graph.incoming["shared"].distinct_callers, 1);
    assert!(graph.constant_callers.contains("shared"));
    assert!(!graph.constant_callers.contains("mixed"));

    let private = compute_call_graph_info(&irs, &HashSet::from_iter(["shared".into()]),
        &HashSet::default(), &BTreeSet::from(["entry".into()]));
    assert!(!private.sole.contains_key("shared")); // two sites, same caller

    // A call in a non-cold loop makes the target warm for one more call boundary.
    // Duplicate call instructions from one function still count as one caller.
    let mut loop_caller = caller("loop", false);
    loop_caller.blocks[0].loop_depth = 1;
    irs.insert("loop".into(), loop_caller);
    let roots = BTreeSet::from(["entry".into(), "loop".into()]);
    for cold in [false, true] {
        irs.get_mut("loop").unwrap().blocks[0].is_cold = cold;
        let graph = compute_call_graph_info(
            &irs,
            &HashSet::default(),
            &HashSet::default(),
            &roots,
        );
        let uses = graph.incoming["shared"];
        assert_eq!((uses.sites, uses.distinct_callers), (3, 2));
        assert_eq!(uses.in_hot_loop, !cold);
        assert!(!graph.incoming["mixed"].in_hot_loop);
    }
}
