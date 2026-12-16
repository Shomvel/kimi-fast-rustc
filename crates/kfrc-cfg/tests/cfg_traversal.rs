mod common;

use common::*;
use kfrc_cfg::{alias::EscapeState, ir::BlockId, opt::forward::merge_linear_blocks};

fn graph() -> Function {
    let (types, word, _, _) = make_u64_types();
    Function::new(
        "graph",
        FunctionAbi {
            args: vec![PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        word,
        types,
    )
}

fn edge(block: BlockId) -> JumpTarget {
    JumpTarget {
        block,
        args: RangeU32::EMPTY,
    }
}

#[test]
fn cloned_operands_do_not_alias_the_source_or_parallel_edges() {
    let mut f = graph();
    let a = f.add_param(f.return_ty, ValueFact::Unknown, 0);
    let [entry, copy, exit] = [(); 3].map(|_| f.new_block());
    let word = f.return_ty;
    let pair = f.types.intern_shape(TypeShape::Tuple(vec![word; 2]));
    let cid = f.add_const(ConstData::Scalar(42));
    let b = f.append_inst(entry, InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0), word, ValueFact::Const(42));
    let (start, len) = f.push_extra(&[a.0, a.0]);
    let r = InstRec::new(Opcode::MakeAggregate, AliasDomain::NONE, 0, start, len);
    let src = f.append_inst(entry, r, pair, ValueFact::Unknown);
    f.set_term(entry, Terminator::Goto(edge(copy)));
    let dst = f.clone_inst(copy, src, |_| b);
    let args = f.push_edge_args(&[src]);
    let first = f.clone_edge_args(args, |_| dst);
    f.set_term(copy, Terminator::Switch {
        discriminant: a,
        cases: vec![(3, JumpTarget { block: exit, args: first })],
        otherwise: JumpTarget { block: exit, args },
    });

    let p = f.add_block_param(exit, pair);
    let field = InstRec::new(Opcode::Field, AliasDomain::NONE, 1, p.0, 0);
    let result = f.append_inst(exit, field, word, ValueFact::Unknown);
    f.set_term(exit, Terminator::Return(Some(result)));
    f.analyze_cfg_and_uses();
    verify_function(&f).unwrap();
    for (input, expected) in [(3, 42), (5, 5)] {
        let out = eval_function(&f, &[EvalValue::Scalar(input)], &HashMap::default()).unwrap();
        assert_eq!(out.value, EvalValue::Scalar(expected));
    }
}

#[test]
fn escapes_match_path_reachability_including_irreducible_cycles() {
    // All directed graphs on three labelled blocks. A bit must reach b's
    // input iff entry can visit its source and a nonempty path leads to b.
    let mut f = graph();
    let arg = f.add_param(f.return_ty, ValueFact::Unknown, 0);
    let domains = [
        AliasDomain::local(2),
        AliasDomain::unique(7),
        AliasDomain::LOCAL_OVERFLOW,
    ];
    for domain in domains {
        let b = f.new_block();
        f.append_inst(
            b,
            InstRec::new(Opcode::Escape, domain, 0, arg.0, 0),
            f.return_ty,
            ValueFact::Unknown,
        );
    }
    for graph in 0..512 {
        let mut reach = [[false; 3]; 3];
        for (i, row) in reach.iter_mut().enumerate() {
            let mut successors = Vec::new();
            for (j, connected) in row.iter_mut().enumerate() {
                *connected = graph & (1 << (3 * i + j)) != 0;
                if *connected {
                    successors.push((j as u64, edge(BlockId(j as u32))));
                }
            }
            f.blocks[i].term = match successors.pop() {
                None => Terminator::Return(Some(arg)),
                Some((_, otherwise)) => Terminator::Switch {
                    discriminant: arg,
                    cases: successors,
                    otherwise,
                },
            };
        }
        for k in 0..3 {
            for i in 0..3 {
                for j in 0..3 {
                    reach[i][j] |= reach[i][k] && reach[k][j];
                }
            }
        }
        let mut combined = f.clone();
        f.analyze_cfg_and_uses();
        let (dom, preds) = combined.analyze_cfg_with_dominators();
        assert_eq!(dom.rpo, f.compute_rpo());
        assert_eq!(preds, f.predecessors());
        assert_eq!(combined.has_loops, f.has_loops);
        assert_eq!(combined.single_natural_loop, f.single_natural_loop);
        for (i, b) in f.blocks.iter().enumerate() {
            let c = &combined.blocks[i];
            assert_eq!(
                (c.escape_in, c.escape_out, c.loop_depth),
                (b.escape_in, b.escape_out, b.loop_depth),
                "combined analysis {graph:#x} bb{i}"
            );
            let mut before = EscapeState::EMPTY;
            for (j, domain) in domains.iter().enumerate() {
                if (j == 0 || reach[0][j]) && reach[j][i] {
                    before.mark_escaped(*domain);
                }
            }
            let mut after = before;
            if i == 0 || reach[0][i] {
                after.mark_escaped(domains[i]);
            }
            assert_eq!(
                (b.escape_in, b.escape_out),
                (before, after),
                "{graph:#x} bb{i}"
            );
        }
    }
}

#[test]
fn coalescing_preserves_arguments_on_parallel_edges_and_ignores_dead_predecessors() {
    let mut f = graph();
    let arg = f.add_param(f.return_ty, ValueFact::Unknown, 0);
    let [start, dead, end, pivot, join] = std::array::from_fn(|_| f.new_block());
    let c = f.add_const(ConstData::Scalar(42));
    let other = f.append_inst(
        start,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c.0, 0, 0),
        f.return_ty,
        ValueFact::Const(42),
    );
    let forwarded = f.add_block_param(pivot, f.return_ty);
    let result = f.add_block_param(join, f.return_ty);
    let a = f.push_edge_args(&[arg]);
    f.blocks[start.index()].term = Terminator::Goto(JumpTarget {
        block: pivot,
        args: a,
    });
    f.blocks[dead.index()].term = Terminator::Goto(edge(end));
    f.blocks[pivot.index()].term = Terminator::Goto(edge(end));
    f.blocks[end.index()].term = Terminator::Switch {
        discriminant: arg,
        cases: vec![(
            0,
            JumpTarget {
                block: join,
                args: f.push_edge_args(&[other]),
            },
        )],
        otherwise: JumpTarget {
            block: join,
            args: f.push_edge_args(&[forwarded]),
        },
    };
    f.blocks[join.index()].term = Terminator::Return(Some(result));
    merge_linear_blocks(&mut f);
    assert_eq!(f.compute_rpo(), [start, join]);
    verify_function(&f).unwrap();
    for (input, expected) in [(0, 42), (7, 7), (u64::MAX, u64::MAX)] {
        let actual = eval_function(&f, &[EvalValue::Scalar(input)], &HashMap::default()).unwrap();
        assert_eq!(actual.value, EvalValue::Scalar(expected));
    }
}

#[test]
fn lattice_follows_newly_reachable_exits_even_with_stale_loop_metadata() {
    use kfrc_cfg_opt::lattice::solve_combined_lattice;

    let mut f = graph();
    let ty = f.return_ty;
    f.add_param(ty, ValueFact::Unknown, 0);
    let [start, header, exit] = [(); 3].map(|_| f.new_block());
    let [zero, one] = [0, 1].map(|n| {
        let c = f.add_const(ConstData::Scalar(n));
        f.append_inst(
            start,
            InstRec::new(Opcode::Const, AliasDomain::NONE, c.0, 0, 0),
            ty,
            ValueFact::Const(n as u64),
        )
    });
    let iv = f.add_block_param(header, ty);
    f.blocks[start.index()].term = Terminator::Goto(JumpTarget {
        block: header,
        args: f.push_edge_args(&[zero]),
    });
    let go = JumpTarget { block: header, args: f.push_edge_args(&[one]) };
    f.blocks[header.index()].term = Terminator::Switch {
        discriminant: iv,
        cases: vec![(0, go)],
        otherwise: edge(exit),
    };
    f.blocks[exit.index()].term = Terminator::Return(Some(iv));
    let mut acyclic = f.clone();
    acyclic.blocks[header.index()].term = Terminator::Goto(edge(exit));
    acyclic.has_loops = true;
    let exact = solve_combined_lattice(&mut acyclic);
    assert_eq!(exact.iterations, 1);
    assert_eq!(exact.values[iv.index()].as_const(), Some(0));

    assert!(!f.has_loops);
    let result = solve_combined_lattice(&mut f);
    assert!(result.iterations > 1);
    assert!(result.reachable_blocks[exit.index()]);
    assert_eq!(result.values[iv.index()].as_const(), None);
    let actual = eval_function(&f, &[EvalValue::Scalar(10)], &HashMap::default()).unwrap();
    assert_eq!(actual.value, EvalValue::Scalar(1));
}

#[test]
fn traversal_matches_recursive_dfs_with_mixed_terminators() {
    fn visit(f: &Function, b: BlockId, seen: &mut [bool], out: &mut Vec<BlockId>) {
        if std::mem::replace(&mut seen[b.index()], true) {
            return;
        }
        f.blocks[b.index()]
            .term
            .for_each_target(|t| visit(f, t.block, seen, out));
        out.push(b);
    }
    let mut f = graph();
    let arg = f.add_param(f.return_ty, ValueFact::Unknown, 0);
    let mut seed = 0x1503a1d7_u32;
    let mut draw = || {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        seed >> 8
    };
    for n in 1..=40 {
        f.new_block();
        for _ in 0..128 {
            for b in &mut f.blocks {
                let kind = draw() % 7;
                let mut target = || edge(BlockId(draw() % n));
                b.term = match kind {
                    0 => Terminator::Return(Some(arg)),
                    1 => Terminator::Goto(target()),
                    2 | 3 => Terminator::Branch {
                        cond: arg,
                        then_target: target(),
                        else_target: target(),
                    },
                    _ => Terminator::Switch {
                        discriminant: arg,
                        cases: (0..(kind - 4) * 5).map(|i| (i.into(), target())).collect(),
                        otherwise: target(),
                    },
                }
            }
            let mut reference = Vec::new();
            visit(&f, BlockId(0), &mut vec![false; n as usize], &mut reference);
            reference.reverse();
            assert_eq!(f.compute_rpo(), reference);
        }
    }
}
