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
        f.analyze_cfg_and_uses();
        for (i, b) in f.blocks.iter().enumerate() {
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
