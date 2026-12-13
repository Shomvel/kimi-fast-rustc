//! Repeated short-circuit tests often rejoin two different paths: the
//! guard failed, or it passed and a later comparison failed. Neither fact
//! holds at the join, but each is available on the incoming edge.
use super::*;

fn guard(f: &Function, bb: BlockId) -> Option<(ValueId, JumpTarget, JumpTarget)> {
    let b = &f.blocks[bb.index()];
    let Terminator::Branch {
        cond,
        then_target,
        else_target,
    } = b.term
    else {
        return None;
    };
    (bb != BlockId(0)
        && !b.is_feature_guard
        && b.params.is_empty()
        && b.insts.iter().all(|&v| f.inst(v).is_dead())
        && then_target.block != bb
        && else_target.block != bb)
        .then_some((cond, then_target, else_target))
}

fn on_edge(
    f: &Function,
    preds: &[Vec<BlockId>],
    mut src: BlockId,
    mut dst: BlockId,
    test: ValueId,
) -> Option<bool> {
    for _ in 0..4 {
        let b = &f.blocks[src.index()];
        if b.is_feature_guard {
            return None;
        }
        if let Terminator::Branch {
            cond,
            then_target,
            else_target,
        } = b.term
            && cond == test
            && then_target.block != else_target.block
        {
            return Some(then_target.block == dst);
        }
        // Don't carry a fact around a loop into a new dynamic definition.
        if src == BlockId(0) || b.params.contains(&test) || b.insts.contains(&test) {
            break;
        }
        let &[parent] = preds[src.index()].as_slice() else {
            break;
        };
        dst = src;
        src = parent;
    }
    None
}

pub(super) fn thread(f: &mut Function, stats: &mut ForwardStats) {
    if !(1..f.blocks.len()).any(|i| guard(f, BlockId(i as u32)).is_some()) {
        return;
    }
    let preds = f.predecessors();
    let mut edits = Vec::new();
    // Prove all edges against one immutable CFG. A single failed guard
    // can bypass an entire chain of retries of the same SSA condition.
    for src in f.compute_rpo() {
        let b = &f.blocks[src.index()];
        let mut term = match &b.term {
            t @ (Terminator::Branch { .. } | Terminator::Goto(_)) => t.clone(),
            _ => continue,
        };
        let mut changed = false;
        term.for_each_target_mut(|target| {
            let edge = *target;
            let Some((test, ..)) = guard(f, edge.block) else {
                return;
            };
            let Some(truth) = on_edge(f, &preds, src, edge.block, test) else {
                return;
            };
            let mut next = edge;
            for _ in 0..16 {
                let Some((cond, yes, no)) = guard(f, next.block) else {
                    break;
                };
                let chosen = if truth { yes } else { no };
                if cond != test
                    || chosen.block == src
                    || chosen.block == BlockId(0)
                    || f.blocks[next.block.index()].required_features != b.required_features
                    || f.blocks[chosen.block.index()].required_features != b.required_features
                {
                    break;
                }
                next = chosen;
            }
            if next != edge {
                *target = next;
                changed = true;
            }
        });
        if changed {
            edits.push((src, term));
        }
    }
    for (src, mut term) in edits {
        term.for_each_target_mut(|t| {
            if !t.args.is_empty() {
                let args = f.edge_arg_slice(t.args).to_vec();
                t.args = f.push_edge_args(&args);
            }
        });
        f.set_term(src, term);
        stats.branches_folded += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kfrc_body::{FunctionAbi, IntegerWidth, PassMode, RecordedTypes, SizeAlign};
    use kfrc_cfg_ir::eval::{EvalValue, eval_function};

    #[test]
    fn distinguishes_guard_failure_from_a_later_miss() {
        let mut types = RecordedTypes::new();
        let word = types.intern(
            TypeShape::Int {
                width: IntegerWidth::W64,
                signed: false,
            },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let mut f = Function::new(
            "retry",
            FunctionAbi {
                args: vec![PassMode::Direct; 2],
                ret: PassMode::Direct,
                c_variadic: false,
            },
            word,
            types,
        );
        let [a, b] = std::array::from_fn(|_| f.add_param(word, ValueFact::Unknown, 0));
        let [start, body, retry, end] = std::array::from_fn(|_| f.new_block());
        let result = f.add_block_param(end, word);
        let edge = |block| JumpTarget {
            block,
            args: RangeU32::default(),
        };
        let hit = JumpTarget {
            block: end,
            args: f.push_edge_args(&[a]),
        };
        let miss = JumpTarget {
            block: end,
            args: f.push_edge_args(&[b]),
        };
        f.set_term(
            start,
            Terminator::Branch {
                cond: a,
                then_target: edge(body),
                else_target: edge(retry),
            },
        );
        f.set_term(
            body,
            Terminator::Branch {
                cond: b,
                then_target: hit,
                else_target: edge(retry),
            },
        );
        let again = JumpTarget {
            block: end,
            args: f.push_edge_args(&[a]),
        };
        f.set_term(
            retry,
            Terminator::Branch {
                cond: a,
                then_target: again,
                else_target: miss,
            },
        );
        f.set_term(end, Terminator::Return(Some(result)));
        let mut blocked = f.clone();
        blocked.blocks[retry.index()].is_feature_guard = true;
        thread(&mut blocked, &mut ForwardStats::default());
        assert!(blocked.compute_rpo().contains(&retry));
        let before = f.clone();
        thread(&mut f, &mut ForwardStats::default());
        f.recompute_uses();
        kfrc_cfg_ir::verify::verify_function(&f).unwrap();
        assert!(!f.compute_rpo().contains(&retry));
        for a in 0..=1 {
            for b in 0..=1 {
                let args = [a, b].map(EvalValue::Scalar);
                let run = |func| {
                    eval_function(func, &args, &Default::default())
                        .unwrap()
                        .value
                };
                assert_eq!(run(&f), run(&before));
            }
        }
    }
}
