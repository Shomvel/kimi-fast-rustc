//! Backward slice for a single promoted field.
use kfrc_cfg_ir::ir::{BlockId, ValueId};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Source {
    Input,
    Reset,
    Written(ValueId),
}

/// The access collector visits instructions in (RPO, position) order.
/// Find the last earlier write and reset with two monotone cursors.
/// Slot publication can insert instructions later, so use original
/// positions and stable value IDs rather than indexing edited blocks.
pub(super) fn sources<'a>(
    order: &'a [u32],
    stores: &'a [(BlockId, ValueId, ValueId, usize)],
    resets: &'a [(BlockId, usize)],
    loads: &'a [(BlockId, ValueId, usize)],
) -> impl Iterator<Item = (BlockId, ValueId, Source)> + 'a {
    let key = move |bb: BlockId, pos| (order[bb.index()], pos);
    let (mut s, mut r) = (0, 0);
    loads.iter().map(move |&(bb, v, pos)| {
        let loc = key(bb, pos);
        while s < stores.len() && key(stores[s].0, stores[s].3) < loc {
            s += 1;
        }
        while r < resets.len() && key(resets[r].0, resets[r].1) < loc {
            r += 1;
        }
        let store = s > 0 && stores[s - 1].0 == bb;
        let reset = r > 0 && resets[r - 1].0 == bb;
        let src = if reset && (!store || resets[r - 1].1 > stores[s - 1].3) {
            Source::Reset
        } else if store {
            Source::Written(stores[s - 1].2)
        } else {
            Source::Input
        };
        (bb, v, src)
    })
}

/// All seeds are reachable, including the virtual load at publication.
/// A definition is available on every incoming path iff the slice never
/// reaches function entry. Each predecessor is either a definition, a
/// lifetime reset, or another input to trace. Loops require no extra pass.
pub(super) fn trace(
    preds: &[Vec<BlockId>],
    reachable: &[bool],
    stores: &[Option<ValueId>],
    resets: &[bool],
    live: &mut [bool],
    mut work: Vec<BlockId>,
) -> bool {
    let mut used_reset = false;
    while let Some(bb) = work.pop() {
        if bb == BlockId(0) {
            // An uninitialized input can be refined to zero. Finish the
            // other paths: they can still supply a real stored value.
            continue;
        }
        for &p in &preds[bb.index()] {
            let i = p.index();
            if !reachable[i] {
                continue;
            }
            if resets[i] {
                used_reset = true;
            } else if stores[i].is_none() && !live[i] {
                live[i] = true;
                work.push(p);
            }
        }
    }
    used_reset
}

#[test]
fn compare_with_forward_path_states_on_all_three_block_graphs() {
    // Each bit denotes a different route to a load. Start with the
    // uninitialized entry state; a write or reset kills the incoming state.
    const ENTRY: u8 = 1;
    const WRITTEN: u8 = 2;
    const RESET: u8 = 4;
    for edges in 0..512 {
        let mut preds = vec![vec![]; 3];
        for (dst, list) in preds.iter_mut().enumerate() {
            for src in 0..3 {
                if edges & (1 << (src * 3 + dst)) != 0 {
                    list.push(BlockId(src as u32));
                }
            }
        }
        for defs in 0..27 {
            let kinds = [1, 3, 9].map(|d| [0, WRITTEN, RESET][defs / d % 3]);
            let stores = kinds.map(|k| (k == WRITTEN).then_some(ValueId(1)));
            let resets = kinds.map(|k| k == RESET);
            let mut inputs = [ENTRY, 0, 0];
            loop {
                let before = inputs;
                for (dst, list) in preds.iter().enumerate().skip(1) {
                    for p in list {
                        let src = p.index();
                        if before[src] != 0 {
                            inputs[dst] |= if kinds[src] != 0 {
                                kinds[src]
                            } else {
                                before[src]
                            };
                        }
                    }
                }
                if before == inputs {
                    break;
                }
            }
            let reachable = inputs.map(|x| x != 0);
            for loads in 0..8 {
                let mut live = [false; 3];
                let mut work = Vec::new();
                let mut states = 0;
                for i in 0..3 {
                    if reachable[i] && loads & (1 << i) != 0 {
                        live[i] = true;
                        work.push(BlockId(i as u32));
                        states |= inputs[i];
                    }
                }
                let reset = trace(&preds, &reachable, &stores, &resets, &mut live, work);
                assert_eq!(
                    (live[0], reset),
                    (states & ENTRY != 0, states & RESET != 0),
                    "edges={edges} defs={defs} loads={loads}"
                );
                // A live input without a local kill also needs its
                // predecessors, even after a different path reached entry.
                for i in 1..3 {
                    if live[i] {
                        for p in &preds[i] {
                            let j = p.index();
                            assert!(!reachable[j] || kinds[j] != 0 || live[j]);
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn local_sources_follow_execution_order_and_fresh_lifetimes() {
    // Enumerate short streams of reads, writes, resets and unrelated
    // instructions. Split at every position and put block 2 before 1.
    let order = [0, 2, 1];
    for stream in 0..4096 {
        for split in 0..=6 {
            let mut stores = Vec::new();
            let mut resets = Vec::new();
            let mut loads = Vec::new();
            let mut expected = Vec::new();
            let mut source = Source::Input;
            for i in 0..6 {
                if i == split {
                    source = Source::Input;
                }
                let (bb, pos) = if i < split {
                    (BlockId(2), i)
                } else {
                    (BlockId(1), i - split)
                };
                let val = ValueId(i as u32 + 10);
                match (stream >> (i * 2)) & 3 {
                    0 => {
                        loads.push((bb, val, pos));
                        expected.push((bb, val, source));
                    }
                    1 => {
                        stores.push((bb, ValueId(i as u32), val, pos));
                        source = Source::Written(val);
                    }
                    2 => {
                        resets.push((bb, pos));
                        source = Source::Reset;
                    }
                    _ => {}
                }
            }
            assert!(
                sources(&order, &stores, &resets, &loads).eq(expected),
                "stream={stream} split={split}"
            );
        }
    }
}
