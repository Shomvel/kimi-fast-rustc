//! Heap allocation optimizations (`heapfwd`, plus Perceus/heap2stack in `loops/mod.rs`).

use kfrc_body::fx_hash::HashSet;
use kfrc_cfg_ir::ir::{BlockId, DomTree, Function, Opcode, Terminator, ValueId};

/// 4. `heapfwd`: Forward read-only heap clones (`HeapAlloc` + `CopyBytes` + read-only uses + `HeapFree`)
///    directly to the source pointer and eliminate the temporary allocation + copy + free.
pub fn run_heapfwd(func: &mut Function) -> u32 {
    let mut forwarded = 0u32;
    let dom = DomTree::build(func);

    // Map each ValueId to its owning block and position.
    let mut val_loc: Vec<(BlockId, usize)> = vec![(BlockId::NONE, 0); func.num_insts()];
    for (bi, blk) in func.blocks.iter().enumerate() {
        for &p in &blk.params {
            val_loc[p.index()] = (BlockId(bi as u32), 0);
        }
        for (ii, &v) in blk.insts.iter().enumerate() {
            val_loc[v.index()] = (BlockId(bi as u32), ii);
        }
    }

    // Collect candidate `HeapAlloc` instructions.
    let mut allocs: Vec<(BlockId, usize, ValueId)> = Vec::new();
    for (bi, blk) in func.blocks.iter().enumerate() {
        for (ii, &v) in blk.insts.iter().enumerate() {
            let r = func.inst(v);
            if !r.is_dead() && r.op == Opcode::HeapAlloc {
                allocs.push((BlockId(bi as u32), ii, v));
            }
        }
    }

    for (alloc_bb, alloc_pos, alloc_v) in allocs {
        // Restrict to intra-block patterns (covers the dominant short-lived `String`/`Box<str>` clone
        // compared and dropped in the same block, with exact zero-aliasing proof).
        let blk_insts = &func.blocks[alloc_bb.index()].insts;
        let mut derived: HashSet<ValueId> = HashSet::default();
        derived.insert(alloc_v);

        let mut copy_idx: Option<(usize, ValueId, ValueId)> = None; // (idx, copy_v, src_v)
        let mut free_idx: Option<(usize, ValueId)> = None;
        let mut read_users: Vec<(usize, ValueId)> = Vec::new();
        let mut safe = true;

        let mut src_modified_after_copy = false;
        for (ii, &v) in blk_insts.iter().enumerate().skip(alloc_pos + 1) {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            let mut uses_derived = false;
            func.for_each_operand(v, |op| {
                if derived.contains(&op) {
                    uses_derived = true;
                }
            });

            if uses_derived {
                match rec.op {
                    Opcode::Copy | Opcode::Cast => {
                        if derived.contains(&ValueId(rec.a)) {
                            derived.insert(v);
                        } else {
                            safe = false;
                            break;
                        }
                    }
                    Opcode::CopyBytes if rec.b >= 3 => {
                        let args = func.extra_slice(rec.a, rec.b);
                        let (dst, src) = (ValueId(args[0]), ValueId(args[1]));
                        if derived.contains(&dst) && !derived.contains(&src) && copy_idx.is_none() {
                            // Verify `src` dominates `alloc_bb` (or is earlier in `alloc_bb`).
                            let (src_bb, src_pos) = val_loc[src.index()];
                            if src_bb.is_valid()
                                && (src_bb == alloc_bb && src_pos < ii
                                    || (src_bb != alloc_bb && dom.dominates(src_bb, alloc_bb)))
                            {
                                copy_idx = Some((ii, v, src));
                            } else {
                                safe = false;
                                break;
                            }
                        } else {
                            safe = false;
                            break;
                        }
                    }
                    Opcode::Load => {
                        if copy_idx.is_some()
                            && !src_modified_after_copy
                            && derived.contains(&ValueId(rec.a))
                        {
                            read_users.push((ii, v));
                        } else {
                            safe = false;
                            break;
                        }
                    }
                    Opcode::Call => {
                        let sym = &func.callees[rec.aux as usize].symbol;
                        if (sym == "memcmp" || sym == "bcmp")
                            && copy_idx.is_some()
                            && !src_modified_after_copy
                        {
                            read_users.push((ii, v));
                        } else {
                            safe = false;
                            break;
                        }
                    }
                    Opcode::HeapFree => {
                        let args = func.extra_slice(rec.a, rec.b);
                        if !args.is_empty()
                            && derived.contains(&ValueId(args[0]))
                            && free_idx.is_none()
                        {
                            free_idx = Some((ii, v));
                        } else {
                            safe = false;
                            break;
                        }
                    }
                    _ => {
                        safe = false;
                        break;
                    }
                }
            } else if copy_idx.is_some()
                && free_idx.is_none()
                && matches!(
                    rec.op,
                    Opcode::Store
                        | Opcode::CopyBytes
                        | Opcode::Call
                        | Opcode::CallIndirect
                        | Opcode::InlineAsm
                        | Opcode::HeapFree
                )
            {
                // Any intervening side-effecting memory write could mutate `src`.
                src_modified_after_copy = true;
            }
        }

        if !safe || copy_idx.is_none() || free_idx.is_none() {
            continue;
        }
        // Soundness fix: verify NO value in the complete `derived` set (not just `alloc_v`)
        // is used in any other block or in `alloc_bb`'s terminator!
        let mut escapes_cross_block = false;
        for (bi, blk) in func.blocks.iter().enumerate() {
            if bi != alloc_bb.index() {
                for &v in &blk.insts {
                    if func.inst(v).is_dead() {
                        continue;
                    }
                    func.for_each_operand(v, |op| {
                        if derived.contains(&op) {
                            escapes_cross_block = true;
                        }
                    });
                }
            }
            blk.term.for_each_target(|t| {
                for &a in func.edge_arg_slice(t.args) {
                    if derived.contains(&a) {
                        escapes_cross_block = true;
                    }
                }
            });
            match blk.term {
                Terminator::Return(Some(rv)) if derived.contains(&rv) => {
                    escapes_cross_block = true;
                }
                Terminator::Branch { cond, .. } if derived.contains(&cond) => {
                    escapes_cross_block = true;
                }
                Terminator::Switch { discriminant, .. } if derived.contains(&discriminant) => {
                    escapes_cross_block = true;
                }
                _ => {}
            }
            if escapes_cross_block {
                break;
            }
        }
        if escapes_cross_block {
            continue;
        }

        let (_, copy_v, src_v) = copy_idx.unwrap();
        let (_, free_v) = free_idx.unwrap();
        let src_alias = func.ptr_access_alias(src_v);
        // Rewrite all read users of `derived` to `src_v`, then kill `copy_v`, `free_v`, `alloc_v`.
        for (_, rv) in read_users {
            let mut rec = func.inst(rv);
            match rec.op {
                Opcode::Load => {
                    if derived.contains(&ValueId(rec.a)) {
                        rec.a = src_v.0;
                        rec.alias = src_alias;
                        *func.inst_mut(rv) = rec;
                    }
                }
                Opcode::Call => {
                    let s = rec.a as usize;
                    let e = s + rec.b as usize;
                    for slot in &mut func.extra[s..e] {
                        if derived.contains(&ValueId(*slot)) {
                            *slot = src_v.0;
                        }
                    }
                }
                _ => {}
            }
        }
        func.inst_mut(copy_v).mark_dead();
        func.inst_mut(free_v).mark_dead();
        func.inst_mut(alloc_v).mark_dead();
        for &dv in &derived {
            if dv != alloc_v {
                func.inst_mut(dv).mark_dead();
            }
        }
        forwarded += 1;
    }

    if forwarded > 0 {
        func.recompute_uses();
    }
    forwarded
}

